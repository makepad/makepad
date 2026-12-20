//! Wire protocol for zero-reboot bare-metal probe RPC and Apple Silicon EL2 hypervisor tracing.
//!
//! Pure `#![no_std]`, allocation-free, `#![forbid(unsafe_code)]`, shared identically between
//! Stage-2 (`Track A`), `apple_hv` EL2 (`Track B`), and the host CLI (`apple-img`).
//!
//! Requests travel as the payload of an `OtaHeader` with `PushKind::ProbeRpc`.
//! Targets respond with an `OtaAck` whose `detail` is the reply frame byte length, followed
//! immediately by a CRC-32 protected [`HvReplyFrame`] carrying `HV_WIRE_MAGIC` ("MKHV").
#![forbid(unsafe_code)]

use makepad_os_core::abi::crc32_ieee;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const HV_WIRE_MAGIC: [u8; 4] = *b"MKHV";
pub const HV_WIRE_VERSION: u16 = 1;
pub const HV_REQ_HEADER_LEN: usize = 12;
pub const HV_REPLY_HEADER_LEN: usize = 20;
pub const HV_MAX_PAYLOAD: usize = 65536;
pub const HV_MAX_WATCHPOINTS: usize = 128;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvMode {
    Stage2 = 1,
    HvEl2 = 2,
}

impl HvMode {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Stage2),
            2 => Some(Self::HvEl2),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestState {
    None = 0,
    Loaded = 1,
    Running = 2,
    Paused = 3,
    Faulted = 4,
}

impl GuestState {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Loaded),
            2 => Some(Self::Running),
            3 => Some(Self::Paused),
            4 => Some(Self::Faulted),
            _ => None,
        }
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvStatus {
    Ok = 0,
    InvalidRequest = 1,
    UnsupportedOp = 2,
    Fault = 3,
    Timeout = 4,
    Busy = 5,
    OutOfMemory = 6,
    NotReady = 7,
    BufferTooSmall = 8,
}

impl HvStatus {
    pub const fn from_u16(v: u16) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::InvalidRequest,
            2 => Self::UnsupportedOp,
            3 => Self::Fault,
            4 => Self::Timeout,
            5 => Self::Busy,
            6 => Self::OutOfMemory,
            7 => Self::NotReady,
            8 => Self::BufferTooSmall,
            _ => Self::InvalidRequest,
        }
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvOp {
    PingInfo = 1,
    RegRead = 2,
    RegWrite = 3,
    MemRead = 4,
    MemWrite = 5,
    UatMap = 6,
    UatUnmap = 7,
    AgxSubmit = 8,
    JitExec = 9,
    WatchAdd = 10,
    WatchDel = 11,
    WatchClear = 12,
    WatchList = 13,
    TracePull = 14,
    GuestControl = 15,
    GuestLoad = 16,
    DartTranslate = 17,
    ConsoleWrite = 18,
}

impl HvOp {
    pub const fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            1 => Self::PingInfo,
            2 => Self::RegRead,
            3 => Self::RegWrite,
            4 => Self::MemRead,
            5 => Self::MemWrite,
            6 => Self::UatMap,
            7 => Self::UatUnmap,
            8 => Self::AgxSubmit,
            9 => Self::JitExec,
            10 => Self::WatchAdd,
            11 => Self::WatchDel,
            12 => Self::WatchClear,
            13 => Self::WatchList,
            14 => Self::TracePull,
            15 => Self::GuestControl,
            16 => Self::GuestLoad,
            17 => Self::DartTranslate,
            18 => Self::ConsoleWrite,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestAction {
    Reset = 0,
    Start = 1,
    Pause = 2,
    Step = 3,
    DumpRegs = 4,
}

impl GuestAction {
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Reset,
            1 => Self::Start,
            2 => Self::Pause,
            3 => Self::Step,
            4 => Self::DumpRegs,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestKind {
    RawEl1 = 1,
    MachoXnu = 2,
}

impl GuestKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::RawEl1,
            2 => Self::MachoXnu,
            _ => return None,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxWorkKind {
    Cdm = 0,
    Ta = 1,
    Frag = 2,
}

impl AgxWorkKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Cdm,
            1 => Self::Ta,
            2 => Self::Frag,
            _ => return None,
        })
    }
}

/// Bitflags controlling EL2 Stage-2 watchpoint behavior.
pub mod watch_flags {
    /// Trap guest loads.
    pub const READ: u32 = 1 << 0;
    /// Trap guest stores.
    pub const WRITE: u32 = 1 << 1;
    /// Observe DART TTBR / TLB-invalidate writes and walk the guest DART table.
    pub const DART_SNOOP: u32 = 1 << 2;
    /// Capture guest DMA buffer bytes on doorbell write.
    pub const DOORBELL_DUMP: u32 = 1 << 3;
    /// Swallow writes matching `mask`/`match_val` (e.g. prevent guest PMGR power-off of debug USB-C).
    pub const SWALLOW_MATCH: u32 = 1 << 4;
    /// Return 0 on reads and ignore writes (shield hidden debug hardware without panicking guest).
    pub const RAZ_WI: u32 = 1 << 5;
    /// Record trace event into the per-CPU SPSC ring on every hit.
    pub const TRACE: u32 = 1 << 6;
    /// Shadow guest writes in EL2 without touching hardware; return shadow value on read (CPU/CPM power guard).
    pub const SHADOW_REG: u32 = 1 << 7;
    /// Emulate a Samsung/Apple S5L vUART page, streaming guest TX bytes to the EL2 debug console & trace ring.
    pub const VUART_S5L: u32 = 1 << 8;
    /// Guard a PMGR power-state register against guest power-down (`TARGET != 0xf`) or reset (`bit 31`),
    /// while passing power-ON writes through and synthesizing `ACTUAL == TARGET` on shadowed reads.
    pub const PMGR_PS_GUARD: u32 = 1 << 9;
    /// Intercept PMGR `CPU_START` (`0x3_8073_4000` on t8132) guest secondary CPU wakes, launching
    /// already-parked EL2 secondary cores into the guest without re-pulsing hardware reset.
    pub const CPU_START: u32 = 1 << 10;
    /// Enforce Stage 1 hardware Read-Only NVMe (`ANS3`) allowlist + zero-desync in-place SQE
    /// defang across linear & legacy SQ doorbells (`docs/hw-specs/apple-m4-el2-gxf-sptm.md` §9.8).
    pub const NVME_RO_GUARD: u32 = 1 << 11;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    Truncated,
    BadMagic,
    BadVersion,
    BadCrc,
    UnknownOp,
    InvalidValue,
    BufferTooSmall,
}

// ---------------------------------------------------------------------------------------------
// Little-endian cursor helpers
// ---------------------------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError::Truncated)?;
        let s = self.buf.get(self.pos..end).ok_or(WireError::Truncated)?;
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, WireError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, WireError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Result<u64, WireError> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }
    fn rest(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }
}

struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let end = self.pos.checked_add(bytes.len()).ok_or(WireError::BufferTooSmall)?;
        self.buf.get_mut(self.pos..end).ok_or(WireError::BufferTooSmall)?.copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
    fn u8(&mut self, v: u8) -> Result<(), WireError> {
        self.put(&[v])
    }
    fn u16(&mut self, v: u16) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> Result<(), WireError> {
        self.put(&v.to_le_bytes())
    }
    fn len(&self) -> usize {
        self.pos
    }
}

// ---------------------------------------------------------------------------------------------
// Structured request & reply payloads
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchSpec {
    pub id: u16,
    pub flags: u32,
    pub pa_base: u64,
    pub len: u64,
    pub dump_len: u32,
    pub mask: u64,
    pub match_val: u64,
}

impl WatchSpec {
    pub const WIRE_LEN: usize = 42;

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u16(self.id)?;
        w.u32(self.flags)?;
        w.u64(self.pa_base)?;
        w.u64(self.len)?;
        w.u32(self.dump_len)?;
        w.u64(self.mask)?;
        w.u64(self.match_val)?;
        Ok(w.len())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        Ok(Self {
            id: r.u16()?,
            flags: r.u32()?,
            pa_base: r.u64()?,
            len: r.u64()?,
            dump_len: r.u32()?,
            mask: r.u64()?,
            match_val: r.u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvRequest<'a> {
    PingInfo,
    RegRead { pa: u64, width: u8 },
    RegWrite { pa: u64, width: u8, val: u64 },
    MemRead { pa: u64, len: u32 },
    MemWrite { pa: u64, data: &'a [u8] },
    UatMap { gpu_va: u64, pa: u64, pages: u32, flags: u32 },
    UatUnmap { gpu_va: u64, pages: u32 },
    AgxSubmit { kind: AgxWorkKind, timeout_ms: u32, work_bytes: &'a [u8] },
    JitExec { arg0: u64, arg1: u64, code: &'a [u8] },
    WatchAdd(WatchSpec),
    WatchDel { id: u16 },
    WatchClear,
    WatchList,
    TracePull { max_bytes: u32 },
    GuestControl { action: GuestAction },
    GuestLoad { kind: GuestKind, entry_hint: u64, offset: u64, total_len: u64, chunk: &'a [u8] },
    /// Translate `(dart_pa, sid, iova)` via live EL2/SPTM DART tables (`dart_pa == 0` scans snooped DARTs; `sid == u32::MAX` scans active SIDs).
    DartTranslate { dart_pa: u64, sid: u32, iova: u64 },
    /// Inject RX input bytes into the EL2 virtual `uart0` console (e.g. interactive `-s` `/bin/sh`).
    ConsoleWrite { bytes: &'a [u8] },
}

impl<'a> HvRequest<'a> {
    pub const fn op(&self) -> HvOp {
        match self {
            Self::PingInfo => HvOp::PingInfo,
            Self::RegRead { .. } => HvOp::RegRead,
            Self::RegWrite { .. } => HvOp::RegWrite,
            Self::MemRead { .. } => HvOp::MemRead,
            Self::MemWrite { .. } => HvOp::MemWrite,
            Self::UatMap { .. } => HvOp::UatMap,
            Self::UatUnmap { .. } => HvOp::UatUnmap,
            Self::AgxSubmit { .. } => HvOp::AgxSubmit,
            Self::JitExec { .. } => HvOp::JitExec,
            Self::WatchAdd(_) => HvOp::WatchAdd,
            Self::WatchDel { .. } => HvOp::WatchDel,
            Self::WatchClear => HvOp::WatchClear,
            Self::WatchList => HvOp::WatchList,
            Self::TracePull { .. } => HvOp::TracePull,
            Self::GuestControl { .. } => HvOp::GuestControl,
            Self::GuestLoad { .. } => HvOp::GuestLoad,
            Self::DartTranslate { .. } => HvOp::DartTranslate,
            Self::ConsoleWrite { .. } => HvOp::ConsoleWrite,
        }
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.put(&HV_WIRE_MAGIC)?;
        w.u16(HV_WIRE_VERSION)?;
        w.u16(self.op() as u16)?;
        w.u32(0)?; // body_len placeholder
        let body_start = w.len();
        match *self {
            Self::PingInfo | Self::WatchClear | Self::WatchList => {}
            Self::RegRead { pa, width } => {
                w.u64(pa)?;
                w.u8(width)?;
            }
            Self::RegWrite { pa, width, val } => {
                w.u64(pa)?;
                w.u8(width)?;
                w.u64(val)?;
            }
            Self::MemRead { pa, len } => {
                w.u64(pa)?;
                w.u32(len)?;
            }
            Self::MemWrite { pa, data } => {
                w.u64(pa)?;
                w.u32(data.len() as u32)?;
                w.put(data)?;
            }
            Self::UatMap { gpu_va, pa, pages, flags } => {
                w.u64(gpu_va)?;
                w.u64(pa)?;
                w.u32(pages)?;
                w.u32(flags)?;
            }
            Self::UatUnmap { gpu_va, pages } => {
                w.u64(gpu_va)?;
                w.u32(pages)?;
            }
            Self::AgxSubmit { kind, timeout_ms, work_bytes } => {
                w.u8(kind as u8)?;
                w.u32(timeout_ms)?;
                w.u32(work_bytes.len() as u32)?;
                w.put(work_bytes)?;
            }
            Self::JitExec { arg0, arg1, code } => {
                w.u64(arg0)?;
                w.u64(arg1)?;
                w.u32(code.len() as u32)?;
                w.put(code)?;
            }
            Self::WatchAdd(spec) => {
                let mut tmp = [0u8; WatchSpec::WIRE_LEN];
                spec.encode(&mut tmp)?;
                w.put(&tmp)?;
            }
            Self::WatchDel { id } => w.u16(id)?,
            Self::TracePull { max_bytes } => w.u32(max_bytes)?,
            Self::GuestControl { action } => w.u8(action as u8)?,
            Self::GuestLoad { kind, entry_hint, offset, total_len, chunk } => {
                w.u8(kind as u8)?;
                w.u64(entry_hint)?;
                w.u64(offset)?;
                w.u64(total_len)?;
                w.u32(chunk.len() as u32)?;
                w.put(chunk)?;
            }
            Self::DartTranslate { dart_pa, sid, iova } => {
                w.u64(dart_pa)?;
                w.u32(sid)?;
                w.u64(iova)?;
            }
            Self::ConsoleWrite { bytes } => {
                w.u32(bytes.len() as u32)?;
                w.put(bytes)?;
            }
        }
        let total = w.len();
        let body_len = (total - body_start) as u32;
        out[8..12].copy_from_slice(&body_len.to_le_bytes());
        Ok(total)
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != HV_WIRE_MAGIC {
            return Err(WireError::BadMagic);
        }
        if r.u16()? != HV_WIRE_VERSION {
            return Err(WireError::BadVersion);
        }
        let op = HvOp::from_u16(r.u16()?).ok_or(WireError::UnknownOp)?;
        let body_len = r.u32()? as usize;
        let body = r.take(body_len)?;
        let mut b = Reader::new(body);
        Ok(match op {
            HvOp::PingInfo => Self::PingInfo,
            HvOp::RegRead => {
                let pa = b.u64()?;
                let width = b.u8()?;
                if !matches!(width, 1 | 2 | 4 | 8) {
                    return Err(WireError::InvalidValue);
                }
                Self::RegRead { pa, width }
            }
            HvOp::RegWrite => {
                let pa = b.u64()?;
                let width = b.u8()?;
                if !matches!(width, 1 | 2 | 4 | 8) {
                    return Err(WireError::InvalidValue);
                }
                let val = b.u64()?;
                Self::RegWrite { pa, width, val }
            }
            HvOp::MemRead => Self::MemRead { pa: b.u64()?, len: b.u32()? },
            HvOp::MemWrite => {
                let pa = b.u64()?;
                let len = b.u32()? as usize;
                let data = b.take(len)?;
                Self::MemWrite { pa, data }
            }
            HvOp::UatMap => Self::UatMap { gpu_va: b.u64()?, pa: b.u64()?, pages: b.u32()?, flags: b.u32()? },
            HvOp::UatUnmap => Self::UatUnmap { gpu_va: b.u64()?, pages: b.u32()? },
            HvOp::AgxSubmit => {
                let kind = AgxWorkKind::from_u8(b.u8()?).ok_or(WireError::InvalidValue)?;
                let timeout_ms = b.u32()?;
                let len = b.u32()? as usize;
                let work_bytes = b.take(len)?;
                Self::AgxSubmit { kind, timeout_ms, work_bytes }
            }
            HvOp::JitExec => {
                let arg0 = b.u64()?;
                let arg1 = b.u64()?;
                let len = b.u32()? as usize;
                let code = b.take(len)?;
                Self::JitExec { arg0, arg1, code }
            }
            HvOp::WatchAdd => Self::WatchAdd(WatchSpec::decode(b.take(WatchSpec::WIRE_LEN)?)?),
            HvOp::WatchDel => Self::WatchDel { id: b.u16()? },
            HvOp::WatchClear => Self::WatchClear,
            HvOp::WatchList => Self::WatchList,
            HvOp::TracePull => Self::TracePull { max_bytes: b.u32()? },
            HvOp::GuestControl => {
                let action = GuestAction::from_u8(b.u8()?).ok_or(WireError::InvalidValue)?;
                Self::GuestControl { action }
            }
            HvOp::GuestLoad => {
                let kind = GuestKind::from_u8(b.u8()?).ok_or(WireError::InvalidValue)?;
                let entry_hint = b.u64()?;
                let offset = b.u64()?;
                let total_len = b.u64()?;
                let len = b.u32()? as usize;
                let chunk = b.take(len)?;
                Self::GuestLoad { kind, entry_hint, offset, total_len, chunk }
            }
            HvOp::DartTranslate => {
                let dart_pa = b.u64()?;
                let sid = b.u32()?;
                let iova = b.u64()?;
                Self::DartTranslate { dart_pa, sid, iova }
            }
            HvOp::ConsoleWrite => {
                let len = b.u32()? as usize;
                let bytes = b.take(len)?;
                Self::ConsoleWrite { bytes }
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingInfoReply {
    pub mode: HvMode,
    pub guest_state: GuestState,
    pub el: u8,
    pub chip_id: u32,
    pub watch_count: u16,
    pub ring_used: u32,
    pub ring_drops: u32,
    pub guest_pc: u64,
    pub guest_esr: u64,
    pub guest_far: u64,
    pub guest_hpfar: u64,
}

impl PingInfoReply {
    pub const WIRE_LEN: usize = 50;

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u8(self.mode as u8)?;
        w.u8(self.guest_state as u8)?;
        w.u8(self.el)?;
        w.u8(0)?;
        w.u32(self.chip_id)?;
        w.u16(self.watch_count)?;
        w.u32(self.ring_used)?;
        w.u32(self.ring_drops)?;
        w.u64(self.guest_pc)?;
        w.u64(self.guest_esr)?;
        w.u64(self.guest_far)?;
        w.u64(self.guest_hpfar)?;
        Ok(w.len())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        let mode = HvMode::from_u8(r.u8()?).ok_or(WireError::InvalidValue)?;
        let guest_state = GuestState::from_u8(r.u8()?).ok_or(WireError::InvalidValue)?;
        let el = r.u8()?;
        let _pad = r.u8()?;
        Ok(Self {
            mode,
            guest_state,
            el,
            chip_id: r.u32()?,
            watch_count: r.u16()?,
            ring_used: r.u32()?,
            ring_drops: r.u32()?,
            guest_pc: r.u64()?,
            guest_esr: r.u64()?,
            guest_far: r.u64()?,
            guest_hpfar: r.u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgxSubmitReply {
    pub retired: bool,
    pub elapsed_us: u32,
    pub fault_unit: u32,
    pub fault_va: u64,
    pub fault_raw: u64,
}

impl AgxSubmitReply {
    pub const WIRE_LEN: usize = 25;

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u8(u8::from(self.retired))?;
        w.u32(self.elapsed_us)?;
        w.u32(self.fault_unit)?;
        w.u64(self.fault_va)?;
        w.u64(self.fault_raw)?;
        Ok(w.len())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        Ok(Self {
            retired: r.u8()? != 0,
            elapsed_us: r.u32()?,
            fault_unit: r.u32()?,
            fault_va: r.u64()?,
            fault_raw: r.u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JitExecReply {
    pub ret0: u64,
    pub ret1: u64,
    pub elapsed_us: u32,
}

impl JitExecReply {
    pub const WIRE_LEN: usize = 20;

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u64(self.ret0)?;
        w.u64(self.ret1)?;
        w.u32(self.elapsed_us)?;
        Ok(w.len())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        Ok(Self { ret0: r.u64()?, ret1: r.u64()?, elapsed_us: r.u32()? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DartTranslateReply {
    pub pa: u64,
    pub pte: u64,
    pub dart_pa: u64,
    pub sid: u32,
}

impl DartTranslateReply {
    pub const WIRE_LEN: usize = 28;

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u64(self.pa)?;
        w.u64(self.pte)?;
        w.u64(self.dart_pa)?;
        w.u32(self.sid)?;
        Ok(w.len())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        Ok(Self { pa: r.u64()?, pte: r.u64()?, dart_pa: r.u64()?, sid: r.u32()? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HvReplyHeader {
    pub op: HvOp,
    pub status: HvStatus,
    pub body_len: u32,
    pub crc32: u32,
}

/// Encodes a complete reply frame `[HV_REPLY_HEADER_LEN | body]` with CRC-32 over header (with
/// `crc32 = 0`) + body.
pub fn encode_reply_frame(op: HvOp, status: HvStatus, body: &[u8], out: &mut [u8]) -> Result<usize, WireError> {
    let total = HV_REPLY_HEADER_LEN.checked_add(body.len()).ok_or(WireError::BufferTooSmall)?;
    if out.len() < total {
        return Err(WireError::BufferTooSmall);
    }
    out[0..4].copy_from_slice(&HV_WIRE_MAGIC);
    out[4..6].copy_from_slice(&HV_WIRE_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(op as u16).to_le_bytes());
    out[8..10].copy_from_slice(&(status as u16).to_le_bytes());
    out[10..12].copy_from_slice(&0u16.to_le_bytes());
    out[12..16].copy_from_slice(&(body.len() as u32).to_le_bytes());
    out[16..20].copy_from_slice(&0u32.to_le_bytes());
    out[HV_REPLY_HEADER_LEN..total].copy_from_slice(body);
    let crc = crc32_ieee(&out[..total]);
    out[16..20].copy_from_slice(&crc.to_le_bytes());
    Ok(total)
}

/// Decodes and CRC-verifies a reply frame, returning `(header, body)`.
pub fn decode_reply_frame(bytes: &[u8]) -> Result<(HvReplyHeader, &[u8]), WireError> {
    if bytes.len() < HV_REPLY_HEADER_LEN {
        return Err(WireError::Truncated);
    }
    if bytes[0..4] != HV_WIRE_MAGIC {
        return Err(WireError::BadMagic);
    }
    let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
    if ver != HV_WIRE_VERSION {
        return Err(WireError::BadVersion);
    }
    let op = HvOp::from_u16(u16::from_le_bytes([bytes[6], bytes[7]])).ok_or(WireError::UnknownOp)?;
    let status = HvStatus::from_u16(u16::from_le_bytes([bytes[8], bytes[9]]));
    let body_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    let stored_crc = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let total = HV_REPLY_HEADER_LEN.checked_add(body_len).ok_or(WireError::Truncated)?;
    if bytes.len() < total {
        return Err(WireError::Truncated);
    }
    let body = &bytes[HV_REPLY_HEADER_LEN..total];
    let mut hdr = [0u8; HV_REPLY_HEADER_LEN];
    hdr.copy_from_slice(&bytes[..HV_REPLY_HEADER_LEN]);
    hdr[16..20].fill(0);
    // Incremental IEEE CRC-32 across zeroed-crc header + body.
    let mut crc = !0u32;
    for &b in hdr.iter().chain(body.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    if !crc != stored_crc {
        return Err(WireError::BadCrc);
    }
    Ok((HvReplyHeader { op, status, body_len: body_len as u32, crc32: stored_crc }, body))
}

// ---------------------------------------------------------------------------------------------
// Trace records & lock-free SPSC trace ring
// ---------------------------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceKind {
    Mmio = 1,
    DartUpdate = 2,
    DmaDump = 3,
    GuestEvent = 4,
    Console = 5,
}

impl TraceKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Mmio,
            2 => Self::DartUpdate,
            3 => Self::DmaDump,
            4 => Self::GuestEvent,
            5 => Self::Console,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceRecord<'a> {
    Mmio {
        ts_ticks: u64,
        cpu: u8,
        is_write: bool,
        width: u8,
        watch_id: u16,
        ipa: u64,
        pc: u64,
        val: u64,
    },
    DartUpdate {
        ts_ticks: u64,
        dart_pa: u64,
        sid: u16,
        level: u8,
        iova: u64,
        pte: u64,
    },
    DmaDump {
        ts_ticks: u64,
        trigger_ipa: u64,
        iova: u64,
        pa: u64,
        bytes: &'a [u8],
    },
    GuestEvent {
        ts_ticks: u64,
        cpu: u8,
        kind: u8,
        pc: u64,
        esr: u64,
        far: u64,
        hpfar: u64,
    },
    Console {
        ts_ticks: u64,
        bytes: &'a [u8],
    },
}

impl<'a> TraceRecord<'a> {
    /// Encodes `[u16 payload_len | u8 kind | u8 reserved | payload...]`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        let mut w = Writer::new(out);
        w.u16(0)?; // payload_len placeholder
        match *self {
            Self::Mmio { ts_ticks, cpu, is_write, width, watch_id, ipa, pc, val } => {
                w.u8(TraceKind::Mmio as u8)?;
                w.u8(0)?;
                w.u64(ts_ticks)?;
                w.u8(cpu)?;
                w.u8(u8::from(is_write))?;
                w.u8(width)?;
                w.u8(0)?;
                w.u16(watch_id)?;
                w.u64(ipa)?;
                w.u64(pc)?;
                w.u64(val)?;
            }
            Self::DartUpdate { ts_ticks, dart_pa, sid, level, iova, pte } => {
                w.u8(TraceKind::DartUpdate as u8)?;
                w.u8(0)?;
                w.u64(ts_ticks)?;
                w.u64(dart_pa)?;
                w.u16(sid)?;
                w.u8(level)?;
                w.u8(0)?;
                w.u64(iova)?;
                w.u64(pte)?;
            }
            Self::DmaDump { ts_ticks, trigger_ipa, iova, pa, bytes } => {
                w.u8(TraceKind::DmaDump as u8)?;
                w.u8(0)?;
                w.u64(ts_ticks)?;
                w.u64(trigger_ipa)?;
                w.u64(iova)?;
                w.u64(pa)?;
                w.u32(bytes.len() as u32)?;
                w.put(bytes)?;
            }
            Self::GuestEvent { ts_ticks, cpu, kind, pc, esr, far, hpfar } => {
                w.u8(TraceKind::GuestEvent as u8)?;
                w.u8(0)?;
                w.u64(ts_ticks)?;
                w.u8(cpu)?;
                w.u8(kind)?;
                w.u64(pc)?;
                w.u64(esr)?;
                w.u64(far)?;
                w.u64(hpfar)?;
            }
            Self::Console { ts_ticks, bytes } => {
                w.u8(TraceKind::Console as u8)?;
                w.u8(0)?;
                w.u64(ts_ticks)?;
                w.u32(bytes.len() as u32)?;
                w.put(bytes)?;
            }
        }
        let total = w.len();
        let payload_len = u16::try_from(total - 4).map_err(|_| WireError::BufferTooSmall)?;
        out[0..2].copy_from_slice(&payload_len.to_le_bytes());
        Ok(total)
    }

    /// Decodes one framed trace record and returns `(record, bytes_consumed)`.
    pub fn decode(bytes: &'a [u8]) -> Result<(Self, usize), WireError> {
        let mut r = Reader::new(bytes);
        let payload_len = r.u16()? as usize;
        let kind = TraceKind::from_u8(r.u8()?).ok_or(WireError::InvalidValue)?;
        let _res = r.u8()?;
        let body = r.take(payload_len)?;
        let mut b = Reader::new(body);
        let rec = match kind {
            TraceKind::Mmio => {
                let ts_ticks = b.u64()?;
                let cpu = b.u8()?;
                let is_write = b.u8()? != 0;
                let width = b.u8()?;
                let _pad = b.u8()?;
                let watch_id = b.u16()?;
                let ipa = b.u64()?;
                let pc = b.u64()?;
                let val = b.u64()?;
                Self::Mmio { ts_ticks, cpu, is_write, width, watch_id, ipa, pc, val }
            }
            TraceKind::DartUpdate => {
                let ts_ticks = b.u64()?;
                let dart_pa = b.u64()?;
                let sid = b.u16()?;
                let level = b.u8()?;
                let _pad = b.u8()?;
                let iova = b.u64()?;
                let pte = b.u64()?;
                Self::DartUpdate { ts_ticks, dart_pa, sid, level, iova, pte }
            }
            TraceKind::DmaDump => {
                let ts_ticks = b.u64()?;
                let trigger_ipa = b.u64()?;
                let iova = b.u64()?;
                let pa = b.u64()?;
                let len = b.u32()? as usize;
                let data = b.take(len)?;
                Self::DmaDump { ts_ticks, trigger_ipa, iova, pa, bytes: data }
            }
            TraceKind::GuestEvent => {
                let ts_ticks = b.u64()?;
                let cpu = b.u8()?;
                let kind = b.u8()?;
                let pc = b.u64()?;
                let esr = b.u64()?;
                let far = b.u64()?;
                let hpfar = b.u64()?;
                Self::GuestEvent { ts_ticks, cpu, kind, pc, esr, far, hpfar }
            }
            TraceKind::Console => {
                let ts_ticks = b.u64()?;
                let len = b.u32()? as usize;
                let data = b.take(len)?;
                Self::Console { ts_ticks, bytes: data }
            }
        };
        let _ = b.rest();
        Ok((rec, 4 + payload_len))
    }
}

/// Lock-free single-producer single-consumer byte ring storing length-prefixed [`TraceRecord`]s.
///
/// Designed for per-CPU EL2 trap producers (never locks, drops cleanly on full) drained by the
/// USB-C host polling loop. Capacity `N` must be a power of two >= 64.
pub struct TraceRing<const N: usize> {
    head: AtomicUsize, // monotonic producer byte counter
    tail: AtomicUsize, // monotonic consumer byte counter
    drops: AtomicU32,
    slots: [AtomicU32; N], // N * 4 bytes stored as atomic u32 words so push/pop stay lock-free & safe
}

impl<const N: usize> TraceRing<N> {
    pub const BYTE_CAP: usize = N * 4;

    pub const fn new() -> Self {
        const ZERO: AtomicU32 = AtomicU32::new(0);
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            drops: AtomicU32::new(0),
            slots: [ZERO; N],
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.head.load(Ordering::Acquire).wrapping_sub(self.tail.load(Ordering::Acquire))
    }

    pub fn drops(&self) -> u32 {
        self.drops.load(Ordering::Relaxed)
    }

    /// Push one encoded record (`record.len()` must be >= 4 and <= `BYTE_CAP`). Records are padded
    /// to 4-byte word boundaries inside the ring; `pop_batch` strips the padding cleanly.
    pub fn push_encoded(&self, record: &[u8]) -> bool {
        if record.len() < 4 || N == 0 || !N.is_power_of_two() {
            self.drops.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let words = record.len().div_ceil(4);
        let need_bytes = (words + 1) * 4; // +1 word for exact byte length header
        if need_bytes > Self::BYTE_CAP {
            self.drops.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail);
        if Self::BYTE_CAP - used < need_bytes {
            self.drops.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mask = N - 1;
        let mut widx = (head >> 2) & mask;
        self.slots[widx].store(record.len() as u32, Ordering::Relaxed);
        widx = (widx + 1) & mask;
        for chunk in record.chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            self.slots[widx].store(u32::from_le_bytes(b), Ordering::Relaxed);
            widx = (widx + 1) & mask;
        }
        self.head.store(head.wrapping_add(need_bytes), Ordering::Release);
        true
    }

    /// Drain as many complete encoded [`TraceRecord`]s as fit in `out`, returning bytes written.
    pub fn pop_batch(&self, out: &mut [u8]) -> usize {
        if N == 0 || !N.is_power_of_two() {
            return 0;
        }
        let mask = N - 1;
        let mut tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let mut written = 0usize;
        while head.wrapping_sub(tail) >= 4 {
            let mut widx = (tail >> 2) & mask;
            let rec_len = self.slots[widx].load(Ordering::Relaxed) as usize;
            let words = rec_len.div_ceil(4);
            let slot_bytes = (words + 1) * 4;
            if head.wrapping_sub(tail) < slot_bytes {
                break;
            }
            if written + rec_len > out.len() {
                break;
            }
            widx = (widx + 1) & mask;
            let mut rem = rec_len;
            while rem != 0 {
                let word = self.slots[widx].load(Ordering::Relaxed).to_le_bytes();
                let take = rem.min(4);
                out[written..written + take].copy_from_slice(&word[..take]);
                written += take;
                rem -= take;
                widx = (widx + 1) & mask;
            }
            tail = tail.wrapping_add(slot_bytes);
        }
        self.tail.store(tail, Ordering::Release);
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::ota::{OtaHeader, PushKind, OTA_FLAG_EXPECT_ACK};

    #[test]
    fn request_roundtrip_all_variants() {
        let mut buf = [0u8; 512];
        let spec = WatchSpec {
            id: 7,
            flags: watch_flags::WRITE | watch_flags::DOORBELL_DUMP | watch_flags::TRACE,
            pa_base: 0x2_04d0_0000,
            len: 0x4000,
            dump_len: 1024,
            mask: 0xffff,
            match_val: 0x1,
        };
        let cases = [
            HvRequest::PingInfo,
            HvRequest::RegRead { pa: 0x4_0228_c120, width: 4 },
            HvRequest::RegWrite { pa: 0x2_04d0_0800, width: 8, val: 0xdead_beef_cafe_babe },
            HvRequest::MemRead { pa: 0x100_1000_0000, len: 256 },
            HvRequest::MemWrite { pa: 0x100_1000_0000, data: b"probe-payload" },
            HvRequest::UatMap { gpu_va: 0x10_0000_0000, pa: 0x100_2000_0000, pages: 4, flags: 0x3 },
            HvRequest::UatUnmap { gpu_va: 0x10_0000_0000, pages: 4 },
            HvRequest::AgxSubmit { kind: AgxWorkKind::Cdm, timeout_ms: 30, work_bytes: &[1, 2, 3, 4] },
            HvRequest::JitExec { arg0: 0x11, arg1: 0x22, code: &[0xc0, 0x03, 0x5f, 0xd6] },
            HvRequest::WatchAdd(spec),
            HvRequest::WatchDel { id: 7 },
            HvRequest::WatchClear,
            HvRequest::WatchList,
            HvRequest::TracePull { max_bytes: 16384 },
            HvRequest::GuestControl { action: GuestAction::Pause },
            HvRequest::GuestLoad {
                kind: GuestKind::RawEl1,
                entry_hint: 0x100_0800_0000,
                offset: 0x4000,
                total_len: 0x10_0000,
                chunk: b"arm64-image-chunk",
            },
            HvRequest::DartTranslate {
                dart_pa: 0x4_2108_0000,
                sid: 0,
                iova: 0x1000_4000,
            },
        ];
        for req in cases {
            let n = req.encode(&mut buf).unwrap();
            let decoded = HvRequest::decode(&buf[..n]).unwrap();
            assert_eq!(decoded, req);
            let ota = OtaHeader::for_payload(PushKind::ProbeRpc, OTA_FLAG_EXPECT_ACK, 42, &buf[..n]);
            assert_eq!(ota.push_kind(), Some(PushKind::ProbeRpc));
        }
    }

    #[test]
    fn reply_frame_crc_and_structured_replies() {
        let info = PingInfoReply {
            mode: HvMode::HvEl2,
            guest_state: GuestState::Running,
            el: 2,
            chip_id: 0x8132,
            watch_count: 3,
            ring_used: 128,
            ring_drops: 0,
            guest_pc: 0xffff_fe00_0700_1234,
            guest_esr: 0x9200_0047,
            guest_far: 0x2_04d0_0800,
            guest_hpfar: 0x204d_00,
        };
        let mut body = [0u8; 64];
        let bn = info.encode(&mut body).unwrap();
        let mut frame = [0u8; 128];
        let fn_len = encode_reply_frame(HvOp::PingInfo, HvStatus::Ok, &body[..bn], &mut frame).unwrap();
        let (hdr, dec_body) = decode_reply_frame(&frame[..fn_len]).unwrap();
        assert_eq!(hdr.op, HvOp::PingInfo);
        assert_eq!(hdr.status, HvStatus::Ok);
        assert_eq!(PingInfoReply::decode(dec_body).unwrap(), info);

        // Corrupt a single payload bit -> BadCrc.
        frame[HV_REPLY_HEADER_LEN + 3] ^= 1;
        assert_eq!(decode_reply_frame(&frame[..fn_len]), Err(WireError::BadCrc));

        let agx = AgxSubmitReply { retired: true, elapsed_us: 412, fault_unit: 0, fault_va: 0, fault_raw: 0 };
        let an = agx.encode(&mut body).unwrap();
        assert_eq!(AgxSubmitReply::decode(&body[..an]).unwrap(), agx);

        let jit = JitExecReply { ret0: 0xaa, ret1: 0xbb, elapsed_us: 12 };
        let jn = jit.encode(&mut body).unwrap();
        assert_eq!(JitExecReply::decode(&body[..jn]).unwrap(), jit);

        let dt = DartTranslateReply {
            pa: 0x101_0a00_4123,
            pte: 0xfff0_0001_010a_0001,
            dart_pa: 0x4_2108_0000,
            sid: 0,
        };
        let dn = dt.encode(&mut body).unwrap();
        assert_eq!(dn, DartTranslateReply::WIRE_LEN);
        assert_eq!(DartTranslateReply::decode(&body[..dn]).unwrap(), dt);

        let cw = HvRequest::ConsoleWrite { bytes: b"uname -a\n" };
        let cn = cw.encode(&mut body).unwrap();
        assert_eq!(HvRequest::decode(&body[..cn]).unwrap(), cw);
    }

    #[test]
    fn trace_ring_wrap_and_drop_accounting() {
        let ring: TraceRing<64> = TraceRing::new(); // 256 bytes capacity
        let rec1 = TraceRecord::Mmio {
            ts_ticks: 1000,
            cpu: 2,
            is_write: true,
            width: 4,
            watch_id: 1,
            ipa: 0x2_04d0_0800,
            pc: 0xffff_fe00_1234,
            val: 0x55aa_1234,
        };
        let rec2 = TraceRecord::DmaDump {
            ts_ticks: 2000,
            trigger_ipa: 0x2_04d0_0800,
            iova: 0x10_0000_4000,
            pa: 0x100_4000_4000,
            bytes: b"cdm-cmdbuf-01234567",
        };
        let mut e1 = [0u8; 64];
        let mut e2 = [0u8; 96];
        let n1 = rec1.encode(&mut e1).unwrap();
        let n2 = rec2.encode(&mut e2).unwrap();

        // Fill until full, verifying clean drop accounting without panicking.
        let mut pushed = 0usize;
        for i in 0..10 {
            let ok = if i % 2 == 0 { ring.push_encoded(&e1[..n1]) } else { ring.push_encoded(&e2[..n2]) };
            if ok { pushed += 1; }
        }
        assert!(pushed >= 4);
        assert_eq!(ring.drops() as usize, 10 - pushed);

        // Drain and verify every record decodes identically.
        let mut out = [0u8; 512];
        let got = ring.pop_batch(&mut out);
        assert_eq!(ring.used_bytes(), 0);
        let mut pos = 0usize;
        let mut count = 0usize;
        while pos < got {
            let (dec, consumed) = TraceRecord::decode(&out[pos..got]).unwrap();
            let expected = if count % 2 == 0 { rec1 } else { rec2 };
            assert_eq!(dec, expected);
            pos += consumed;
            count += 1;
        }
        assert_eq!(count, pushed);

        // Push again across wrap boundary.
        for _ in 0..3 {
            assert!(ring.push_encoded(&e2[..n2]));
        }
        let got2 = ring.pop_batch(&mut out);
        let mut pos = 0usize;
        let mut count2 = 0usize;
        while pos < got2 {
            let (dec, consumed) = TraceRecord::decode(&out[pos..got2]).unwrap();
            assert_eq!(dec, rec2);
            pos += consumed;
            count2 += 1;
        }
        assert_eq!(count2, 3);
    }
}
