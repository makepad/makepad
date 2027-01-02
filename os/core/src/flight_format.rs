//! Versioned crash flight records for recovery-owned memory, read back by the next boot.
//!
//! A retained region holds, at fixed offsets ([`RegionLayout`]):
//!
//! ```text
//!   0     header copy A        written for even header generations
//!   64    header copy B        written for odd header generations
//!   128   first-fatal slot     claimed once per boot, never written by ordinary telemetry
//!   768   per-source rings     each a `FlightRing<ring_slots>` in its own memory layout
//! ```
//!
//! Every field is explicit little-endian at a fixed offset; nothing is cast from memory. A torn
//! header write leaves the other copy valid, a torn ring slot keeps its odd sequence and a
//! first-fatal claim that never finished reads as incomplete evidence, not as a record.
//! Fields a platform cannot supply carry a cleared validity bit: an unknown GPU fault address
//! reads back as `None`, never as a placeholder value.
#![forbid(unsafe_code)]

use crate::abi::crc32_ieee;
use crate::flight_ring::{FlightEvent, RING_IMAGE_HEADER, RING_IMAGE_SLOT};
use crate::policy::health::{RecoveryTier, SubsystemId};
use core::ops::Range;
use core::sync::atomic::{fence, AtomicU64, Ordering};

pub const FLIGHT_SCHEMA: u16 = 1;
pub const HEADER_MAGIC: [u8; 8] = *b"MKPFLH01";
pub const FATAL_MAGIC: [u8; 8] = *b"MKPFAT01";
pub const HEADER_LEN: usize = 64;
/// Optional words a fatal record reserves, one validity bit each.
pub const FATAL_OPTIONAL_WORDS: usize = 64;
pub const FATAL_RECORD_LEN: usize = 64 + FATAL_OPTIONAL_WORDS * 8 + 8;
const FATAL_CRC_AT: usize = 64 + FATAL_OPTIONAL_WORDS * 8;
const FATAL_SLOT_WORDS: usize = FATAL_RECORD_LEN / 8;
/// Bytes of a first-fatal slot's image: its state, its count of later fatals, the record.
pub const FATAL_SLOT_LEN: usize = 16 + FATAL_RECORD_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatError {
    Short,
    Magic,
    /// Written by a schema this reader does not know.
    UnsupportedSchema(u16),
    Crc,
    Invalid(&'static str),
}

fn rd16(b: &[u8], at: usize) -> u16 { u16::from_le_bytes([b[at], b[at + 1]]) }
fn rd32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn rd64(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }
fn wr16(b: &mut [u8], at: usize, v: u16) { b[at..at + 2].copy_from_slice(&v.to_le_bytes()) }
fn wr32(b: &mut [u8], at: usize, v: u32) { b[at..at + 4].copy_from_slice(&v.to_le_bytes()) }
fn wr64(b: &mut [u8], at: usize, v: u64) { b[at..at + 8].copy_from_slice(&v.to_le_bytes()) }

fn check_magic_schema(b: &[u8], magic: &[u8; 8], len: usize) -> Result<(), FormatError> {
    if b.len() < len {
        return Err(FormatError::Short);
    }
    if b[..8] != magic[..] {
        return Err(FormatError::Magic);
    }
    match rd16(b, 8) {
        FLIGHT_SCHEMA if usize::from(rd16(b, 10)) == len => Ok(()),
        FLIGHT_SCHEMA => Err(FormatError::Invalid("length")),
        schema => Err(FormatError::UnsupportedSchema(schema)),
    }
}

/// Packs a ring event's tag: which source wrote it, what kind of event, and its own detail.
pub const fn event_tag(source: u16, kind: u16, detail: u32) -> u64 {
    (source as u64) << 48 | (kind as u64) << 32 | detail as u64
}

/// `(source, kind, detail)` of an [`event_tag`].
pub const fn split_event_tag(tag: u64) -> (u16, u16, u32) {
    ((tag >> 48) as u16, (tag >> 32) as u16, tag as u32)
}

macro_rules! coded_enum {
    ($(#[$meta:meta])* $name:ident: $raw:ty { $($(#[$doc:meta])* $variant:ident = $code:literal),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[$doc])* $variant,)*
            /// A code this schema does not name, kept as written.
            Other($raw),
        }

        impl $name {
            pub const fn code(self) -> $raw {
                match self {
                    $(Self::$variant => $code,)*
                    Self::Other(code) => code,
                }
            }

            pub const fn from_code(code: $raw) -> Self {
                match code {
                    $($code => Self::$variant,)*
                    code => Self::Other(code),
                }
            }
        }
    };
}

coded_enum! {
    /// What an event in a kernel's per-CPU ring records. Its source is the CPU's index. The
    /// driver framework and the executive tag theirs with sources of their own.
    KernelEvent: u16 {
        /// A boot step: detail is the step, the arguments its numbers.
        Milestone = 1,
        /// A fatal path started: detail is its `FatalCause` code.
        Fatal = 2,
        /// The watchdog acted: detail is its seconds or 0, arg0 the subsystem.
        Watchdog = 3,
        /// The clock this CPU last ran at: detail is MHz, the arguments the APERF and MPERF
        /// cycles it was measured over.
        Clock = 4,
        /// A step of a board's service loop or display path: detail is the board's step code,
        /// arg0 a count, arg1 the time it took in microseconds.
        Stage = 5,
        /// A GPU pass retired: detail is its session, arg0 its frame, arg1 the time since its
        /// submission in nanoseconds.
        GpuPass = 6,
    }
}

impl KernelEvent {
    /// The ring record of this event on `cpu`, at `now_ns` of the kernel's monotonic clock.
    pub const fn on(self, cpu: usize, now_ns: u64, detail: u32, arg0: u64, arg1: u64) -> FlightEvent {
        FlightEvent { tsc_ns: now_ns, tag: event_tag(cpu as u16, self.code(), detail), arg0, arg1 }
    }
}

coded_enum! {
    /// Why the previous boot ended, as its header or a hardware latch says.
    ResetCause: u32 {
        Unknown = 0,
        PowerOn = 1,
        HardwareWatchdog = 2,
        SupervisorWatchdog = 3,
        Panic = 4,
        Requested = 5,
        TrialRollback = 6,
        Brownout = 7,
        Thermal = 8,
    }
}

coded_enum! {
    /// The stable reason a fatal record names.
    FatalCause: u32 {
        Panic = 1,
        CpuException = 2,
        DeviceDeadline = 3,
        FirmwareDeadline = 4,
        LockStall = 5,
        WorkerStall = 6,
        GpuFault = 7,
        StorageFault = 8,
        WatchdogExpiry = 9,
        BootTrialFailed = 10,
        MachineCheck = 11,
    }
}

coded_enum! {
    /// How directly the record's state was observed.
    Evidence: u16 {
        /// The failing CPU captured its own state.
        Direct = 0,
        /// Another CPU captured the failing CPU's published state.
        Remote = 1,
        /// The last state the subsystem published before it stopped.
        LastPublished = 2,
        /// Derived from the supervisor's model, with no captured state.
        Inferred = 3,
    }
}

coded_enum! {
    RecoveryAction: u16 {
        None = 0,
        Retry = 1,
        TargetedRestart = 2,
        DeviceReset = 3,
        Fallback = 4,
        MachineReset = 5,
        Rollback = 6,
        Rescue = 7,
    }
}

impl From<RecoveryTier> for RecoveryAction {
    fn from(tier: RecoveryTier) -> Self {
        match tier {
            RecoveryTier::Targeted => Self::TargetedRestart,
            RecoveryTier::Reset => Self::DeviceReset,
            RecoveryTier::Fallback => Self::Fallback,
            RecoveryTier::MachineReset => Self::MachineReset,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Header A/B
// ---------------------------------------------------------------------------------------------

/// What the next boot reads first. Generation G lives in copy `G & 1`, so a torn write of the
/// newer header leaves the older copy whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlightHeader {
    pub generation: u64,
    pub boot_id: u64,
    pub exec_generation: u64,
    pub reset_cause: ResetCause,
    /// Optional payloads dropped outside the rings (each ring counts its own losses).
    pub lost_optional_events: u64,
    pub sources: u32,
    pub ring_slots: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderCopy {
    A,
    B,
}

impl HeaderCopy {
    pub const fn for_generation(generation: u64) -> Self {
        if generation & 1 == 0 { Self::A } else { Self::B }
    }

    pub const fn range(self) -> Range<usize> {
        match self {
            Self::A => 0..HEADER_LEN,
            Self::B => HEADER_LEN..2 * HEADER_LEN,
        }
    }
}

impl FlightHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0; HEADER_LEN];
        b[..8].copy_from_slice(&HEADER_MAGIC);
        wr16(&mut b, 8, FLIGHT_SCHEMA);
        wr16(&mut b, 10, HEADER_LEN as u16);
        wr32(&mut b, 12, self.reset_cause.code());
        wr64(&mut b, 16, self.generation);
        wr64(&mut b, 24, self.boot_id);
        wr64(&mut b, 32, self.exec_generation);
        wr64(&mut b, 40, self.lost_optional_events);
        wr32(&mut b, 48, self.sources);
        wr32(&mut b, 52, self.ring_slots);
        let crc = crc32_ieee(&b[..60]);
        wr32(&mut b, 60, crc);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, FormatError> {
        check_magic_schema(b, &HEADER_MAGIC, HEADER_LEN)?;
        if rd32(b, 60) != crc32_ieee(&b[..60]) {
            return Err(FormatError::Crc);
        }
        Ok(Self {
            reset_cause: ResetCause::from_code(rd32(b, 12)),
            generation: rd64(b, 16),
            boot_id: rd64(b, 24),
            exec_generation: rd64(b, 32),
            lost_optional_events: rd64(b, 40),
            sources: rd32(b, 48),
            ring_slots: rd32(b, 52),
        })
    }

    /// The same header one write later, for the other copy.
    pub fn next(&self) -> Self {
        Self { generation: self.generation.wrapping_add(1), ..*self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderChoice {
    pub header: FlightHeader,
    pub copy: HeaderCopy,
    /// The other copy, when it was rejected: a torn or never-written header.
    pub rejected: Option<(HeaderCopy, FormatError)>,
}

fn decode_copy(bytes: &[u8], copy: HeaderCopy) -> Result<FlightHeader, FormatError> {
    let header = FlightHeader::decode(bytes)?;
    if HeaderCopy::for_generation(header.generation) != copy {
        return Err(FormatError::Invalid("header copy"));
    }
    Ok(header)
}

/// The valid copy with the higher generation, or both copies' errors.
pub fn select_header(a: &[u8], b: &[u8]) -> Result<HeaderChoice, [FormatError; 2]> {
    match (decode_copy(a, HeaderCopy::A), decode_copy(b, HeaderCopy::B)) {
        (Ok(ha), Ok(hb)) => Ok(if hb.generation > ha.generation {
            HeaderChoice { header: hb, copy: HeaderCopy::B, rejected: None }
        } else {
            HeaderChoice { header: ha, copy: HeaderCopy::A, rejected: None }
        }),
        (Ok(header), Err(e)) => Ok(HeaderChoice { header, copy: HeaderCopy::A, rejected: Some((HeaderCopy::B, e)) }),
        (Err(e), Ok(header)) => Ok(HeaderChoice { header, copy: HeaderCopy::B, rejected: Some((HeaderCopy::A, e)) }),
        (Err(ea), Err(eb)) => Err([ea, eb]),
    }
}

// ---------------------------------------------------------------------------------------------
// The first-fatal record
// ---------------------------------------------------------------------------------------------

/// Identity beyond the record's mandatory boot and generation. Digests are their first 8 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdentityState {
    pub resident_digest: Option<u64>,
    pub source_digest: Option<u64>,
    pub device_generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuState {
    pub thread: Option<u64>,
    pub ip: Option<u64>,
    pub sp: Option<u64>,
    pub fp: Option<u64>,
    pub privilege: Option<u8>,
    pub irqs_masked: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedState {
    pub last_switch_ns: Option<u64>,
    pub effective_priority: Option<u32>,
    pub budget_ns: Option<u64>,
    pub ready_ns: Option<u64>,
    pub missed_deadline_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockState {
    pub held_spin_mask: Option<u64>,
    pub held_mutex_mask: Option<u64>,
    pub awaited_rank: Option<u8>,
    pub owner: Option<u64>,
    pub wait_start_ns: Option<u64>,
    pub acquire_site: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmState {
    pub fault_va: Option<u64>,
    pub mapping_pa: Option<u64>,
    pub page_shift: Option<u8>,
    pub translation_epoch: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqState {
    pub controller: Option<u32>,
    pub native_id: Option<u32>,
    pub vector: Option<u32>,
    pub delivered_ns: Option<u64>,
    pub masked: Option<bool>,
    pub pending_seq: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceState {
    pub engine: Option<u32>,
    pub queue: Option<u32>,
    pub command: Option<u64>,
    pub submitted: Option<u64>,
    pub completed: Option<u64>,
    pub status: Option<u64>,
}

/// GPU trap state, distinct from the host CPU's last call into the submission path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuState {
    /// Whether the GPU reported a fault at all; `None` when that is unknown.
    pub fault_present: Option<bool>,
    pub trap_pc: Option<u64>,
    /// Only a genuine faulting address: a fault whose source gives none leaves this `None`.
    pub fault_va: Option<u64>,
    pub channel: Option<u32>,
    pub address_space: Option<u32>,
    pub kernel_id: Option<u64>,
    pub firmware_status: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FirmwareState {
    pub endpoint: Option<u32>,
    pub message: Option<u32>,
    pub reply_required: Option<bool>,
    pub deadline_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageState {
    pub op: Option<u32>,
    pub lba: Option<u64>,
    pub txn_generation: Option<u64>,
    pub durability: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerState {
    pub requested_khz: Option<u32>,
    pub measured_khz: Option<u32>,
    pub temperature_mc: Option<i32>,
    pub sensor_age_ns: Option<u64>,
    pub votes: Option<u64>,
    pub throttle: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryState {
    pub prior_attempts: Option<u32>,
    pub retained_resources: Option<u64>,
    pub reset_outcome: Option<u32>,
    pub next_boot: Option<u32>,
}

/// The mandatory record of the first fatal event of a boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FatalRecord {
    pub boot_id: u64,
    pub exec_generation: u64,
    pub timestamp_ns: u64,
    pub cpu: u32,
    pub cause: FatalCause,
    pub subsystem: SubsystemId,
    pub evidence: Evidence,
    pub action: RecoveryAction,
    pub identity: IdentityState,
    pub cpu_state: CpuState,
    pub sched: SchedState,
    pub lock: LockState,
    pub mm: MmState,
    pub irq: IrqState,
    pub device: DeviceState,
    pub gpu: GpuState,
    pub firmware: FirmwareState,
    pub storage: StorageState,
    pub power: PowerState,
    pub recovery: RecoveryState,
}

/// Writes optional words in order, each with the next validity bit.
struct Put<'a> {
    words: &'a mut [u8],
    valid: u64,
    bit: usize,
}

impl Put<'_> {
    fn word(&mut self, value: Option<u64>) {
        if let Some(v) = value {
            self.valid |= 1 << self.bit;
            wr64(self.words, self.bit * 8, v);
        }
        self.bit += 1;
    }
    fn u32(&mut self, v: Option<u32>) { self.word(v.map(u64::from)) }
    fn u8(&mut self, v: Option<u8>) { self.word(v.map(u64::from)) }
    fn flag(&mut self, v: Option<bool>) { self.word(v.map(u64::from)) }
    fn i32(&mut self, v: Option<i32>) { self.word(v.map(|v| i64::from(v) as u64)) }
}

/// Reads optional words in the order [`Put`] wrote them.
struct Get<'a> {
    words: &'a [u8],
    valid: u64,
    bit: usize,
}

impl Get<'_> {
    fn word(&mut self) -> Option<u64> {
        let bit = self.bit;
        self.bit += 1;
        (self.valid >> bit & 1 != 0).then(|| rd64(self.words, bit * 8))
    }
    fn u32(&mut self) -> Result<Option<u32>, FormatError> {
        self.word().map(|v| u32::try_from(v).map_err(|_| FormatError::Invalid("u32 field"))).transpose()
    }
    fn u8(&mut self) -> Result<Option<u8>, FormatError> {
        self.word().map(|v| u8::try_from(v).map_err(|_| FormatError::Invalid("u8 field"))).transpose()
    }
    fn flag(&mut self) -> Result<Option<bool>, FormatError> {
        self.word().map(|v| match v { 0 => Ok(false), 1 => Ok(true), _ => Err(FormatError::Invalid("flag field")) }).transpose()
    }
    fn i32(&mut self) -> Result<Option<i32>, FormatError> {
        self.word().map(|v| i32::try_from(v as i64).map_err(|_| FormatError::Invalid("i32 field"))).transpose()
    }
}

impl FatalRecord {
    /// A record with its mandatory fields and every optional field unavailable.
    pub fn new(boot_id: u64, exec_generation: u64, timestamp_ns: u64, cpu: u32, cause: FatalCause, subsystem: SubsystemId) -> Self {
        Self {
            boot_id, exec_generation, timestamp_ns, cpu, cause, subsystem,
            evidence: Evidence::Direct,
            action: RecoveryAction::None,
            identity: IdentityState::default(),
            cpu_state: CpuState::default(),
            sched: SchedState::default(),
            lock: LockState::default(),
            mm: MmState::default(),
            irq: IrqState::default(),
            device: DeviceState::default(),
            gpu: GpuState::default(),
            firmware: FirmwareState::default(),
            storage: StorageState::default(),
            power: PowerState::default(),
            recovery: RecoveryState::default(),
        }
    }

    // One list, read and written in this order: appending fields keeps old bits meaning the same.
    fn put_optional(&self, p: &mut Put<'_>) {
        let i = &self.identity;
        p.word(i.resident_digest); p.word(i.source_digest); p.word(i.device_generation);
        let c = &self.cpu_state;
        p.word(c.thread); p.word(c.ip); p.word(c.sp); p.word(c.fp); p.u8(c.privilege); p.flag(c.irqs_masked);
        let s = &self.sched;
        p.word(s.last_switch_ns); p.u32(s.effective_priority); p.word(s.budget_ns); p.word(s.ready_ns); p.word(s.missed_deadline_ns);
        let l = &self.lock;
        p.word(l.held_spin_mask); p.word(l.held_mutex_mask); p.u8(l.awaited_rank); p.word(l.owner); p.word(l.wait_start_ns); p.word(l.acquire_site);
        let m = &self.mm;
        p.word(m.fault_va); p.word(m.mapping_pa); p.u8(m.page_shift); p.word(m.translation_epoch);
        let q = &self.irq;
        p.u32(q.controller); p.u32(q.native_id); p.u32(q.vector); p.word(q.delivered_ns); p.flag(q.masked); p.word(q.pending_seq);
        let d = &self.device;
        p.u32(d.engine); p.u32(d.queue); p.word(d.command); p.word(d.submitted); p.word(d.completed); p.word(d.status);
        let g = &self.gpu;
        p.flag(g.fault_present); p.word(g.trap_pc); p.word(g.fault_va); p.u32(g.channel); p.u32(g.address_space); p.word(g.kernel_id); p.word(g.firmware_status);
        let f = &self.firmware;
        p.u32(f.endpoint); p.u32(f.message); p.flag(f.reply_required); p.word(f.deadline_ns);
        let st = &self.storage;
        p.u32(st.op); p.word(st.lba); p.word(st.txn_generation); p.u8(st.durability);
        let w = &self.power;
        p.u32(w.requested_khz); p.u32(w.measured_khz); p.i32(w.temperature_mc); p.word(w.sensor_age_ns); p.word(w.votes); p.u32(w.throttle);
        let r = &self.recovery;
        p.u32(r.prior_attempts); p.word(r.retained_resources); p.u32(r.reset_outcome); p.u32(r.next_boot);
    }

    fn get_optional(&mut self, g: &mut Get<'_>) -> Result<(), FormatError> {
        self.identity = IdentityState { resident_digest: g.word(), source_digest: g.word(), device_generation: g.word() };
        self.cpu_state = CpuState { thread: g.word(), ip: g.word(), sp: g.word(), fp: g.word(), privilege: g.u8()?, irqs_masked: g.flag()? };
        self.sched = SchedState { last_switch_ns: g.word(), effective_priority: g.u32()?, budget_ns: g.word(), ready_ns: g.word(), missed_deadline_ns: g.word() };
        self.lock = LockState { held_spin_mask: g.word(), held_mutex_mask: g.word(), awaited_rank: g.u8()?, owner: g.word(), wait_start_ns: g.word(), acquire_site: g.word() };
        self.mm = MmState { fault_va: g.word(), mapping_pa: g.word(), page_shift: g.u8()?, translation_epoch: g.word() };
        self.irq = IrqState { controller: g.u32()?, native_id: g.u32()?, vector: g.u32()?, delivered_ns: g.word(), masked: g.flag()?, pending_seq: g.word() };
        self.device = DeviceState { engine: g.u32()?, queue: g.u32()?, command: g.word(), submitted: g.word(), completed: g.word(), status: g.word() };
        self.gpu = GpuState { fault_present: g.flag()?, trap_pc: g.word(), fault_va: g.word(), channel: g.u32()?, address_space: g.u32()?, kernel_id: g.word(), firmware_status: g.word() };
        self.firmware = FirmwareState { endpoint: g.u32()?, message: g.u32()?, reply_required: g.flag()?, deadline_ns: g.word() };
        self.storage = StorageState { op: g.u32()?, lba: g.word(), txn_generation: g.word(), durability: g.u8()? };
        self.power = PowerState { requested_khz: g.u32()?, measured_khz: g.u32()?, temperature_mc: g.i32()?, sensor_age_ns: g.word(), votes: g.word(), throttle: g.u32()? };
        self.recovery = RecoveryState { prior_attempts: g.u32()?, retained_resources: g.word(), reset_outcome: g.u32()?, next_boot: g.u32()? };
        Ok(())
    }

    pub fn encode(&self) -> [u8; FATAL_RECORD_LEN] {
        let mut b = [0; FATAL_RECORD_LEN];
        b[..8].copy_from_slice(&FATAL_MAGIC);
        wr16(&mut b, 8, FLIGHT_SCHEMA);
        wr16(&mut b, 10, FATAL_RECORD_LEN as u16);
        wr32(&mut b, 12, self.cpu);
        wr64(&mut b, 24, self.boot_id);
        wr64(&mut b, 32, self.exec_generation);
        wr64(&mut b, 40, self.timestamp_ns);
        wr32(&mut b, 48, self.cause.code());
        wr32(&mut b, 52, self.subsystem.0);
        wr16(&mut b, 56, self.evidence.code());
        wr16(&mut b, 58, self.action.code());
        let mut put = Put { words: &mut b[64..FATAL_CRC_AT], valid: 0, bit: 0 };
        self.put_optional(&mut put);
        let valid = put.valid;
        wr64(&mut b, 16, valid);
        let crc = crc32_ieee(&b[..FATAL_CRC_AT]);
        wr32(&mut b, FATAL_CRC_AT, crc);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, FormatError> {
        check_magic_schema(b, &FATAL_MAGIC, FATAL_RECORD_LEN)?;
        if rd32(b, FATAL_CRC_AT) != crc32_ieee(&b[..FATAL_CRC_AT]) {
            return Err(FormatError::Crc);
        }
        let mut record = Self::new(rd64(b, 24), rd64(b, 32), rd64(b, 40), rd32(b, 12),
            FatalCause::from_code(rd32(b, 48)), SubsystemId(rd32(b, 52)));
        record.evidence = Evidence::from_code(rd16(b, 56));
        record.action = RecoveryAction::from_code(rd16(b, 58));
        let mut get = Get { words: &b[64..FATAL_CRC_AT], valid: rd64(b, 16), bit: 0 };
        record.get_optional(&mut get)?;
        if get.bit < 64 && get.valid >> get.bit != 0 {
            return Err(FormatError::Invalid("validity bits past the schema's fields"));
        }
        Ok(record)
    }
}

// ---------------------------------------------------------------------------------------------
// The claim-once slot
// ---------------------------------------------------------------------------------------------

const SLOT_CLAIMED: u64 = 1 << 63;
const SLOT_PUBLISHED: u64 = 1 << 62;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatalSlotState {
    Empty,
    /// A CPU claimed the slot and has not finished its record.
    Claimed { cpu: u32 },
    Published { cpu: u32 },
}

impl FatalSlotState {
    fn decode(word: u64) -> Result<Self, FormatError> {
        let cpu = word as u32;
        match word & !u64::from(u32::MAX) {
            0 if word == 0 => Ok(Self::Empty),
            SLOT_CLAIMED => Ok(Self::Claimed { cpu }),
            w if w == SLOT_CLAIMED | SLOT_PUBLISHED => Ok(Self::Published { cpu }),
            _ => Err(FormatError::Invalid("fatal slot state")),
        }
    }
}

/// Dedicated storage for the first fatal record of a boot. The first claim wins for the rest
/// of the boot; later fatals are only counted. Ordinary telemetry has no path into it.
#[repr(C)]
pub struct FirstFatalSlot {
    state: AtomicU64,
    later: AtomicU64,
    words: [AtomicU64; FATAL_SLOT_WORDS],
}

const _: () = assert!(core::mem::size_of::<FirstFatalSlot>() == FATAL_SLOT_LEN && FATAL_RECORD_LEN % 8 == 0);

/// The right to write the slot's one record.
pub struct FatalClaim<'a> {
    slot: &'a FirstFatalSlot,
    cpu: u32,
}

impl FirstFatalSlot {
    pub const fn new() -> Self {
        Self { state: AtomicU64::new(0), later: AtomicU64::new(0), words: [const { AtomicU64::new(0) }; FATAL_SLOT_WORDS] }
    }

    /// Claims the slot for `cpu`, without waiting. A later fatal gets the current state back
    /// and is counted; it records its event in its own ring instead.
    pub fn claim(&self, cpu: u32) -> Result<FatalClaim<'_>, FatalSlotState> {
        match self.state.compare_exchange(0, SLOT_CLAIMED | u64::from(cpu), Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(FatalClaim { slot: self, cpu }),
            Err(current) => {
                self.later.fetch_add(1, Ordering::Relaxed);
                Err(FatalSlotState::decode(current).unwrap_or(FatalSlotState::Claimed { cpu: current as u32 }))
            }
        }
    }

    pub fn state(&self) -> FatalSlotState {
        let word = self.state.load(Ordering::Acquire);
        FatalSlotState::decode(word).unwrap_or(FatalSlotState::Claimed { cpu: word as u32 })
    }

    /// Fatal claims refused because the slot was already taken.
    pub fn later_fatals(&self) -> u64 {
        self.later.load(Ordering::Relaxed)
    }

    /// The published record, if it is whole.
    pub fn record(&self) -> Option<FatalRecord> {
        let mut image = [0; FATAL_SLOT_LEN];
        self.write_image(&mut image)?;
        match read_fatal_image(&image) {
            FatalEvidence::Complete { record, .. } => Some(record),
            _ => None,
        }
    }

    /// Copies the slot as retained memory holds it. `None` when `out` is too short.
    pub fn write_image(&self, out: &mut [u8]) -> Option<usize> {
        let out = out.get_mut(..FATAL_SLOT_LEN)?;
        let state = self.state.load(Ordering::Acquire);
        wr64(out, 0, state);
        wr64(out, 8, self.later.load(Ordering::Relaxed));
        for (word, dst) in self.words.iter().zip(out[16..].chunks_exact_mut(8)) {
            dst.copy_from_slice(&word.load(Ordering::Relaxed).to_le_bytes());
        }
        Some(FATAL_SLOT_LEN)
    }

    /// Empties the slot for a new boot. Only after the previous record was reported or persisted.
    pub fn reset(&self) {
        for word in &self.words {
            word.store(0, Ordering::Relaxed);
        }
        self.later.store(0, Ordering::Relaxed);
        self.state.store(0, Ordering::Release);
    }
}

impl Default for FirstFatalSlot {
    fn default() -> Self { Self::new() }
}

impl FatalClaim<'_> {
    pub fn cpu(&self) -> u32 { self.cpu }

    /// Writes the record, then marks it published. A claimant that dies before this leaves the
    /// slot claimed: the next boot reads that as incomplete evidence from this CPU.
    pub fn publish(self, record: &FatalRecord) {
        let bytes = record.encode();
        for (word, src) in self.slot.words.iter().zip(bytes.chunks_exact(8)) {
            word.store(u64::from_le_bytes(src.try_into().unwrap()), Ordering::Relaxed);
        }
        fence(Ordering::Release);
        self.slot.state.store(SLOT_CLAIMED | SLOT_PUBLISHED | u64::from(self.cpu), Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatalEvidence {
    /// No fatal was claimed.
    None,
    /// A CPU claimed the slot but never finished: reset, power loss or a nested fault.
    Incomplete { cpu: u32, later_fatals: u64 },
    Complete { record: FatalRecord, later_fatals: u64 },
    /// The slot says published but its record does not validate.
    Corrupt(FormatError),
}

/// Reads a first-fatal slot image as the next boot finds it.
pub fn read_fatal_image(bytes: &[u8]) -> FatalEvidence {
    if bytes.len() < FATAL_SLOT_LEN {
        return FatalEvidence::Corrupt(FormatError::Short);
    }
    let later_fatals = rd64(bytes, 8);
    match FatalSlotState::decode(rd64(bytes, 0)) {
        Err(e) => FatalEvidence::Corrupt(e),
        Ok(FatalSlotState::Empty) => FatalEvidence::None,
        Ok(FatalSlotState::Claimed { cpu }) => FatalEvidence::Incomplete { cpu, later_fatals },
        Ok(FatalSlotState::Published { cpu }) => match FatalRecord::decode(&bytes[16..FATAL_SLOT_LEN]) {
            Ok(record) if record.cpu == cpu => FatalEvidence::Complete { record, later_fatals },
            Ok(_) => FatalEvidence::Corrupt(FormatError::Invalid("claimant CPU")),
            Err(e) => FatalEvidence::Corrupt(e),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Ring images
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveredEvent {
    /// The source's own sequence number for this record.
    pub ticket: u64,
    pub event: FlightEvent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingStats {
    pub recovered: u64,
    /// Slots a writer was changing when the image was taken.
    pub torn: u64,
    /// Reserved tickets whose record never landed (a collision) or was replaced.
    pub missing: u64,
    /// The ring's own count of collisions.
    pub lost: u64,
}

/// A source's ring as retained memory holds it (`FlightRing`'s layout).
#[derive(Clone, Copy, Debug)]
pub struct RingImage<'a> {
    slots: &'a [u8],
    head: u64,
    lost: u64,
}

impl<'a> RingImage<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, FormatError> {
        let slots = bytes.get(RING_IMAGE_HEADER..).ok_or(FormatError::Short)?;
        if slots.is_empty() || slots.len() % RING_IMAGE_SLOT != 0 {
            return Err(FormatError::Invalid("ring length"));
        }
        Ok(Self { slots, head: rd64(bytes, 0), lost: rd64(bytes, 8) })
    }

    pub fn slot_count(&self) -> usize { self.slots.len() / RING_IMAGE_SLOT }
    /// Tickets the source reserved since its ring was created.
    pub fn head(&self) -> u64 { self.head }
    pub fn lost(&self) -> u64 { self.lost }

    fn window(&self) -> Range<u64> {
        self.head - self.head.min(self.slot_count() as u64)..self.head
    }

    fn slot(&self, ticket: u64) -> (u64, &'a [u8]) {
        let at = (ticket % self.slot_count() as u64) as usize * RING_IMAGE_SLOT;
        let slot = &self.slots[at..at + RING_IMAGE_SLOT];
        (rd64(slot, 0), slot)
    }

    /// The most recent window's whole records, in the source's order.
    pub fn events(&self) -> impl Iterator<Item = RecoveredEvent> + 'a {
        let image = *self;
        self.window().filter_map(move |ticket| {
            let (sequence, slot) = image.slot(ticket);
            (sequence == ticket.wrapping_add(1) << 1).then(|| RecoveredEvent {
                ticket,
                event: FlightEvent { tsc_ns: rd64(slot, 8), tag: rd64(slot, 16), arg0: rd64(slot, 24), arg1: rd64(slot, 32) },
            })
        })
    }

    pub fn stats(&self) -> RingStats {
        let mut stats = RingStats { lost: self.lost, ..RingStats::default() };
        for ticket in self.window() {
            let ready = ticket.wrapping_add(1) << 1;
            match self.slot(ticket).0 {
                s if s == ready => stats.recovered += 1,
                s if s == ready | 1 => stats.torn += 1,
                _ => stats.missing += 1,
            }
        }
        stats
    }
}

// ---------------------------------------------------------------------------------------------
// The whole region
// ---------------------------------------------------------------------------------------------

/// Offsets of the retained region for a count of sources with rings of `ring_slots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionLayout {
    pub sources: u32,
    pub ring_slots: u32,
}

impl RegionLayout {
    pub const FATAL: Range<usize> = 2 * HEADER_LEN..2 * HEADER_LEN + FATAL_SLOT_LEN;
    pub const FIRST_RING: usize = (2 * HEADER_LEN + FATAL_SLOT_LEN).next_multiple_of(64);

    /// A ring's stride: its image rounded up to the ring's 64-byte alignment.
    pub fn ring_stride(&self) -> usize {
        (RING_IMAGE_HEADER + self.ring_slots as usize * RING_IMAGE_SLOT).next_multiple_of(64)
    }

    pub fn ring(&self, source: u32) -> Option<Range<usize>> {
        (source < self.sources && self.ring_slots > 0).then(|| {
            let start = Self::FIRST_RING + source as usize * self.ring_stride();
            start..start + RING_IMAGE_HEADER + self.ring_slots as usize * RING_IMAGE_SLOT
        })
    }

    pub fn len(&self) -> usize {
        Self::FIRST_RING + self.sources as usize * self.ring_stride()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionReport {
    pub header: HeaderChoice,
    pub fatal: FatalEvidence,
    /// The header's dropped payloads plus every ring's collisions.
    pub lost_optional_events: u64,
    /// Ring slots a writer was changing when the region was last written.
    pub torn_events: u64,
    pub missing_events: u64,
}

/// What the next boot reports before it clears or recycles the region.
pub fn read_region(bytes: &[u8]) -> Result<RegionReport, FormatError> {
    if bytes.len() < RegionLayout::FIRST_RING {
        return Err(FormatError::Short);
    }
    let header = select_header(&bytes[HeaderCopy::A.range()], &bytes[HeaderCopy::B.range()]).map_err(|[a, _]| a)?;
    let layout = RegionLayout { sources: header.header.sources, ring_slots: header.header.ring_slots };
    if bytes.len() < layout.len() {
        return Err(FormatError::Short);
    }
    let mut report = RegionReport {
        header,
        fatal: read_fatal_image(&bytes[RegionLayout::FATAL]),
        lost_optional_events: header.header.lost_optional_events,
        torn_events: 0,
        missing_events: 0,
    };
    for source in 0..layout.sources {
        let stats = RingImage::parse(&bytes[layout.ring(source).unwrap()])?.stats();
        report.lost_optional_events = report.lost_optional_events.saturating_add(stats.lost);
        report.torn_events += stats.torn;
        report.missing_events += stats.missing;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_ring::FlightRing;
    use std::vec;

    #[test]
    fn kernel_events_keep_the_codes_older_crash_slots_hold() {
        use KernelEvent::*;
        for (event, code) in [(Milestone, 1), (Fatal, 2), (Watchdog, 3), (Clock, 4), (Stage, 5), (GpuPass, 6)] {
            let record = event.on(9, 77, 0xffff_fff0, 5, 6);
            assert_eq!(split_event_tag(record.tag), (9, code, 0xffff_fff0));
            assert_eq!((record.tsc_ns, record.arg0, record.arg1), (77, 5, 6));
            assert_eq!(KernelEvent::from_code(code), event);
        }
        assert_eq!(KernelEvent::from_code(7), Other(7));
    }

    fn header(generation: u64) -> FlightHeader {
        FlightHeader {
            generation, boot_id: 417, exec_generation: 84, reset_cause: ResetCause::HardwareWatchdog,
            lost_optional_events: 3, sources: 2, ring_slots: 4,
        }
    }

    fn gpu_fatal() -> FatalRecord {
        let mut record = FatalRecord::new(417, 84, 9_000, 3, FatalCause::DeviceDeadline, SubsystemId(7));
        record.evidence = Evidence::LastPublished;
        record.action = RecoveryAction::DeviceReset;
        record.device = DeviceState { engine: Some(1), submitted: Some(9064), completed: Some(9063), ..DeviceState::default() };
        // A fault was reported, but the native source gives no faulting address.
        record.gpu = GpuState { fault_present: Some(true), channel: Some(5), ..GpuState::default() };
        record.power.temperature_mc = Some(-12_500);
        record
    }

    fn full_fatal() -> FatalRecord {
        let mut r = gpu_fatal();
        r.identity = IdentityState { resident_digest: Some(1), source_digest: Some(2), device_generation: Some(3) };
        r.cpu_state = CpuState { thread: Some(4), ip: Some(5), sp: Some(6), fp: Some(7), privilege: Some(1), irqs_masked: Some(true) };
        r.sched = SchedState { last_switch_ns: Some(8), effective_priority: Some(9), budget_ns: Some(10), ready_ns: Some(11), missed_deadline_ns: Some(12) };
        r.lock = LockState { held_spin_mask: Some(1 << 25), held_mutex_mask: Some(1 << 20), awaited_rank: Some(120), owner: Some(13), wait_start_ns: Some(14), acquire_site: Some(15) };
        r.mm = MmState { fault_va: Some(16), mapping_pa: Some(17), page_shift: Some(14), translation_epoch: Some(18) };
        r.irq = IrqState { controller: Some(19), native_id: Some(20), vector: Some(21), delivered_ns: Some(22), masked: Some(false), pending_seq: Some(23) };
        r.device = DeviceState { engine: Some(24), queue: Some(25), command: Some(26), submitted: Some(27), completed: Some(28), status: Some(u64::MAX) };
        r.gpu = GpuState { fault_present: Some(true), trap_pc: Some(29), fault_va: Some(30), channel: Some(31), address_space: Some(32), kernel_id: Some(33), firmware_status: Some(34) };
        r.firmware = FirmwareState { endpoint: Some(20), message: Some(35), reply_required: Some(true), deadline_ns: Some(36) };
        r.storage = StorageState { op: Some(37), lba: Some(38), txn_generation: Some(39), durability: Some(2) };
        r.power = PowerState { requested_khz: Some(40), measured_khz: Some(41), temperature_mc: Some(i32::MIN), sensor_age_ns: Some(42), votes: Some(43), throttle: Some(44) };
        r.recovery = RecoveryState { prior_attempts: Some(45), retained_resources: Some(46), reset_outcome: Some(47), next_boot: Some(48) };
        r
    }

    #[test]
    fn header_copies_fall_back_past_a_torn_or_corrupt_write() {
        let (older, newer) = (header(6).encode(), header(7).encode());
        assert_eq!(HeaderCopy::for_generation(6), HeaderCopy::A);
        let choice = select_header(&older, &newer).unwrap();
        assert_eq!((choice.copy, choice.header, choice.rejected), (HeaderCopy::B, header(7), None));

        // Power fails halfway through writing generation 8 over copy A.
        let mut torn = header(8).encode();
        torn[HEADER_LEN / 2..].copy_from_slice(&older[HEADER_LEN / 2..]);
        let choice = select_header(&torn, &newer).unwrap();
        assert_eq!((choice.copy, choice.header.generation), (HeaderCopy::B, 7), "the older copy is whole");
        assert_eq!(choice.rejected, Some((HeaderCopy::A, FormatError::Crc)));

        // One flipped bit in an otherwise complete copy is rejected by its CRC alone.
        let mut flipped = newer;
        flipped[24] ^= 1;
        assert_eq!(FlightHeader::decode(&flipped), Err(FormatError::Crc));
        assert_eq!(select_header(&older, &flipped).unwrap().header, header(6));

        // A whole header in the wrong copy is not trusted, nor an unknown schema or a blank copy.
        assert_eq!(select_header(&newer, &[0; HEADER_LEN]), Err([FormatError::Invalid("header copy"), FormatError::Magic]));
        let mut future = older;
        future[8] = 2;
        assert_eq!(FlightHeader::decode(&future), Err(FormatError::UnsupportedSchema(2)));
        assert_eq!(FlightHeader::decode(&older[..10]), Err(FormatError::Short));
        assert_eq!(header(7).next(), header(8));
        assert_eq!(ResetCause::from_code(99), ResetCause::Other(99));
        assert_eq!(ResetCause::Other(99).code(), 99);
    }

    #[test]
    fn fatal_record_keeps_validity_bits_exact() {
        let record = gpu_fatal();
        let decoded = FatalRecord::decode(&record.encode()).unwrap();
        assert_eq!(decoded, record);
        assert_eq!((decoded.gpu.fault_present, decoded.gpu.fault_va), (Some(true), None), "fault present, address unavailable");
        assert_eq!(decoded.power.temperature_mc, Some(-12_500));
        assert_eq!(FatalRecord::decode(&full_fatal().encode()).unwrap(), full_fatal());
        let bare = FatalRecord::new(1, 2, 3, 0, FatalCause::Other(77), SubsystemId(0));
        assert_eq!(FatalRecord::decode(&bare.encode()).unwrap(), bare);
        assert_eq!(rd64(&bare.encode(), 16), 0, "nothing claimed valid");

        // CRC rejection, then bits a schema-1 reader does not know.
        let mut bytes = record.encode();
        bytes[100] ^= 0x40;
        assert_eq!(FatalRecord::decode(&bytes), Err(FormatError::Crc));
        let mut bytes = record.encode();
        let valid = rd64(&bytes, 16) | 1 << 63;
        wr64(&mut bytes, 16, valid);
        let crc = crc32_ieee(&bytes[..FATAL_CRC_AT]);
        wr32(&mut bytes, FATAL_CRC_AT, crc);
        assert_eq!(FatalRecord::decode(&bytes), Err(FormatError::Invalid("validity bits past the schema's fields")));
    }

    #[test]
    fn first_fatal_is_claimed_once_and_never_overwritten() {
        let slot = FirstFatalSlot::new();
        let ring = FlightRing::<4>::new();
        assert_eq!(slot.state(), FatalSlotState::Empty);
        let claim = slot.claim(3).unwrap();
        // A second fatal while the first is still being written is refused, not queued.
        assert!(matches!(slot.claim(1), Err(FatalSlotState::Claimed { cpu: 3 })));
        let mut image = [0; FATAL_SLOT_LEN];
        slot.write_image(&mut image).unwrap();
        assert_eq!(read_fatal_image(&image), FatalEvidence::Incomplete { cpu: 3, later_fatals: 1 });
        claim.publish(&gpu_fatal());
        assert_eq!(slot.record(), Some(gpu_fatal()));

        // Ordinary telemetry and later fatals change nothing in the slot.
        for n in 0..1000 {
            let _ = ring.push(FlightEvent { tsc_ns: n, tag: event_tag(3, 1, n as u32), arg0: n, arg1: !n });
        }
        assert!(matches!(slot.claim(0), Err(FatalSlotState::Published { cpu: 3 })));
        slot.write_image(&mut image).unwrap();
        assert_eq!(read_fatal_image(&image), FatalEvidence::Complete { record: gpu_fatal(), later_fatals: 2 });

        // A flipped bit in the retained record is reported, never read as a record.
        image[16 + 200] ^= 1;
        assert_eq!(read_fatal_image(&image), FatalEvidence::Corrupt(FormatError::Crc));
        wr64(&mut image, 0, 1 << 62);
        assert_eq!(read_fatal_image(&image), FatalEvidence::Corrupt(FormatError::Invalid("fatal slot state")));
        slot.reset();
        assert_eq!((slot.state(), slot.later_fatals(), slot.record()), (FatalSlotState::Empty, 0, None));
        assert!(slot.claim(0).is_ok());
    }

    #[test]
    fn concurrent_fatals_elect_exactly_one_writer() {
        let slot = FirstFatalSlot::new();
        let winners = std::thread::scope(|s| {
            let workers: std::vec::Vec<_> = (0..8u32).map(|cpu| {
                let slot = &slot;
                s.spawn(move || match slot.claim(cpu) {
                    Ok(claim) => {
                        let mut record = full_fatal();
                        record.cpu = cpu;
                        claim.publish(&record);
                        1
                    }
                    Err(_) => 0,
                })
            }).collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum::<u32>()
        });
        assert_eq!((winners, slot.later_fatals()), (1, 7));
        let FatalSlotState::Published { cpu } = slot.state() else { panic!("published") };
        assert_eq!(slot.record(), Some(FatalRecord { cpu, ..full_fatal() }));
    }

    #[test]
    fn ring_images_report_torn_missing_and_lost_records() {
        let ring = FlightRing::<4>::new();
        let event = |n: u64| FlightEvent { tsc_ns: 100 + n, tag: event_tag(2, 9, n as u32), arg0: n, arg1: n * n };
        for n in 0..6 {
            assert!(ring.push(event(n)));
        }
        let mut bytes = vec![0; FlightRing::<4>::image_len()];
        assert_eq!(ring.write_image(&mut bytes[..10]), None);
        ring.write_image(&mut bytes).unwrap();
        let image = RingImage::parse(&bytes).unwrap();
        assert_eq!((image.head(), image.slot_count()), (6, 4));
        let tickets: std::vec::Vec<_> = image.events().map(|e| (e.ticket, e.event)).collect();
        assert_eq!(tickets, [(2, event(2)), (3, event(3)), (4, event(4)), (5, event(5))]);
        assert_eq!(split_event_tag(tickets[0].1.tag), (2, 9, 2));

        // A writer interrupted mid-record at the crash: its slot reads as torn, never as data.
        let torn_at = RING_IMAGE_HEADER + (5 % 4) * RING_IMAGE_SLOT;
        wr64(&mut bytes, torn_at, (6u64 << 1) | 1);
        wr64(&mut bytes, torn_at + 16, 0xdead);
        // A reservation whose record never landed: the slot still holds ticket 0's sequence.
        wr64(&mut bytes, RING_IMAGE_HEADER + (4 % 4) * RING_IMAGE_SLOT, 1 << 1);
        wr64(&mut bytes, 8, 1);
        let image = RingImage::parse(&bytes).unwrap();
        assert_eq!(image.events().map(|e| e.ticket).collect::<std::vec::Vec<_>>(), [2, 3]);
        assert_eq!(image.stats(), RingStats { recovered: 2, torn: 1, missing: 1, lost: 1 });
        assert!(RingImage::parse(&bytes[..RING_IMAGE_HEADER + 7]).is_err());
        assert!(RingImage::parse(&bytes[..RING_IMAGE_HEADER]).is_err());
    }

    #[test]
    fn ring_images_taken_during_writes_never_mix_records() {
        let ring = FlightRing::<8>::new();
        let event = |n: u64| FlightEvent { tsc_ns: n, tag: !n, arg0: n.rotate_left(7), arg1: n ^ 0x55aa };
        let mut bytes = vec![0; FlightRing::<8>::image_len()];
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=20_000 {
                    assert!(ring.push(event(n)));
                }
            });
            for _ in 0..2_000 {
                ring.write_image(&mut bytes).unwrap();
                let image = RingImage::parse(&bytes).unwrap();
                let mut last = None;
                for e in image.events() {
                    assert_eq!(e.event, event(e.event.tsc_ns), "a whole record");
                    assert_eq!(e.ticket + 1, e.event.tsc_ns, "the ticket is the source's sequence");
                    assert!(last.is_none_or(|t| t < e.ticket), "in the source's order");
                    last = Some(e.ticket);
                }
            }
        });
        ring.write_image(&mut bytes).unwrap();
        let image = RingImage::parse(&bytes).unwrap();
        assert_eq!(image.stats(), RingStats { recovered: 8, ..RingStats::default() });
    }

    #[test]
    fn region_report_combines_header_fatal_and_ring_losses() {
        let layout = RegionLayout { sources: 2, ring_slots: 4 };
        assert_eq!(RegionLayout::FIRST_RING % 64, 0);
        assert!(layout.ring(1).unwrap().end <= layout.len() && layout.ring(2).is_none());
        let mut region = vec![0; layout.len()];
        region[HeaderCopy::A.range()].copy_from_slice(&header(6).encode());
        // Copy B was being rewritten when the machine reset: only its first half landed.
        region[HEADER_LEN..HEADER_LEN + HEADER_LEN / 2].copy_from_slice(&header(7).encode()[..HEADER_LEN / 2]);
        let slot = FirstFatalSlot::new();
        slot.claim(3).unwrap().publish(&gpu_fatal());
        slot.write_image(&mut region[RegionLayout::FATAL]).unwrap();
        let rings = [FlightRing::<4>::new(), FlightRing::<4>::new()];
        for n in 0..3 {
            assert!(rings[1].push(FlightEvent { tsc_ns: n, ..FlightEvent::default() }));
        }
        for (source, ring) in rings.iter().enumerate() {
            ring.write_image(&mut region[layout.ring(source as u32).unwrap()]).unwrap();
        }
        let report = read_region(&region).unwrap();
        assert_eq!((report.header.header.generation, report.header.rejected.map(|r| r.0)), (6, Some(HeaderCopy::B)));
        assert_eq!(report.fatal, FatalEvidence::Complete { record: gpu_fatal(), later_fatals: 0 });
        assert_eq!((report.lost_optional_events, report.torn_events, report.missing_events), (3, 0, 0));
        assert_eq!(read_region(&region[..layout.len() - 1]), Err(FormatError::Short));
    }
}
