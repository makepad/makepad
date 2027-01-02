//! `gfx-asc` RTKit v12 boot, `InitData` (`HAL 200`), doorbell encoding, and clean quiesce.
//!
//! Implements the firmware ABI documented in `docs/hw-specs/apple-m4-agx-g16g.md` (§3):
//! endpoints `0x20` (init/control) and `0x21` (doorbells), `InitData` layout & region sizes,
//! DataMaster/DeviceControl doorbells, preloaded-firmware overlap protection, and retryable
//! drain -> power-quiesce -> `GPTBAT` restore state machine for warm `KernelKexec`. The public
//! baseline `InitData` sub-structures (`RegionB`, `RegionC`, `FWStatus`, ...) live in `layout`.
#![forbid(unsafe_code)]

use crate::regs::{
    overlaps_reserved_agx_span, AgxMemError, AgxMmio, UatMemory, PRELOADED_FW_VM_SPAN,
    RTKIT_PRIVATE_VM_BASE,
};
use crate::ring::{
    is_stamp_reached, RingError, RingScratchAddrs, DATA_MASTER_RING_BYTES, DEVICE_CONTROL_RING_BYTES,
};
use crate::uat::{TtbatSnapshot, UatError, UatTableManager, UAT_PAGE_SIZE};

mod layout;
mod boot;
mod handshake;
pub use handshake::*;
pub use boot::*;
pub use layout::*;

/// RTKit application endpoints exposed by `gfx-asc` (`§3.1`).
pub const EP_FW_INIT: u8 = 0x20;
pub const EP_DOORBELL: u8 = 0x21;

/// 64-bit RTKit v12 boot init message & ack constants (`ep = 0x20`).
pub const FW_INIT_MSG_PREFIX: u64 = 0x0081_0000_0000_0000;
pub const FW_INIT_VA_MASK: u64 = 0x0fff_ffff_ffff;
pub const FW_INIT_ACK_VALUE: u64 = 1;

/// Doorbell & async note constants (`ep = 0x21`).
pub const MSG_DM_KICK_PRIMARY: u64 = 0x0083_0000_0000_0000;
pub const MSG_DEVICE_CONTROL_KICK: u64 = 0x0084_0000_0000_0011;
pub const MSG_BLOCK_FOR_RING_EMPTY: u64 = 0x0085_0000_0000_0000;

/// RTKit power states (`ep = 0x00`).
pub const IOP_PWR_SLEEP: u16 = 0x0001;
pub const IOP_PWR_QUIESCED: u16 = 0x0010;
pub const IOP_PWR_ON: u16 = 0x0020;
pub const IOP_PWR_IDLE: u16 = 0x0201;

/// `InitData` header magic (`HAL 200` `t8132`, `§3.2`).
pub const INIT_DATA_MAGIC: u64 = 0x0c89_c357_8392_04b8;
pub const INIT_DATA_BYTE_SIZE: usize = 0xc8;

/// Verified `AGXG16G` shared firmware structure byte sizes (`§3.2`).
pub const G16G_RUNTIME_BIN_SIZE: usize = 0x19_c000;
pub const REGION_B_SIZE: usize = 0x2658;
pub const HW_DATA_A_SIZE: usize = 0x6578;
pub const HW_DATA_B_SIZE: usize = 0xeaf0;
pub const BUFFER_MANAGER_SIZE: usize = 0xc18;
pub const GLOBALS_SIZE: usize = 0x1248;
pub const POWER_SIZE: usize = 0xe10;
pub const FAULT_CONTROL_SIZE: usize = 0x60;
pub const STATS_SIZE: usize = 0x88;
pub const RUNTIME_POINTERS_SIZE: usize = 0x670;
pub const DATA_MASTER_RING_SIZE: usize = DATA_MASTER_RING_BYTES;
pub const DEVICE_CONTROL_RING_SIZE: usize = DEVICE_CONTROL_RING_BYTES;

/// Verified `InitData` header field offsets (`§3.2`).
pub const FW_BASE: u64 = 0xffff_fc20_0000_0000;
pub const ROOT_ADDRESS: u64 = FW_BASE + 0x10_0000;
pub const BUNDLE_ADDRESS: u64 = FW_BASE + 0xc04d_8000;
pub const STATUS_A: u64 = FW_BASE + 0x3_f180;
pub const STATUS_B: u64 = FW_BASE + 0x3_0000;
pub const MAIN_CONFIG: u64 = BUNDLE_ADDRESS + 0x1da40;

pub const REGION_B_OFF_FENDER_A: usize = 0xe88;
pub const REGION_B_OFF_FENDER_B: usize = 0xe90;
pub const REGION_B_OFF_PERF_CFG: usize = 0xec4;
pub const REGION_B_OFF_POWER_CFG: usize = 0xed0;
pub const REGION_B_OFF_FENDER_C: usize = 0xf30;
pub const REGION_B_OFF_TAIL_START: usize = 0x2540;
pub const REGION_B_OFF_TAIL_END: usize = 0x25f8;

const _: () = assert!(REGION_B_OFF_TAIL_END <= REGION_B_SIZE);

/// Hardware `DataMaster` work queue selector (`§3.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DataMaster {
    Ta = 0,
    ThreeD = 1,
    Compute = 2,
}

pub const fn encode_init_msg(init_data_gpu_va: u64) -> u64 {
    FW_INIT_MSG_PREFIX | (init_data_gpu_va & FW_INIT_VA_MASK)
}

pub const fn is_init_ack(rx_msg: u64) -> bool {
    rx_msg == FW_INIT_ACK_VALUE
}

pub const fn encode_dm_kick(prio: u8, dm: DataMaster, _alt: bool) -> u64 {
    let engine = match dm { DataMaster::Ta | DataMaster::ThreeD => 0, DataMaster::Compute => 2 };
    MSG_DM_KICK_PRIMARY | (((prio as u64) & 0x3) << 2) | engine
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwError {
    BufferTooSmall { needed: usize, got: usize },
    InvalidState,
    InvalidGpuVa(u64),
    OverlapsPreloadedFirmware(u64),
    OverlapsReservedSpan(u64),
    VaTranslationMismatch { va: u64, expected_pa: u64, actual_pa: u64 },
    WorkStillPending,
    /// Firmware reported a fault. Register details require an active GPC power domain.
    GpuFault(Option<crate::regs::SgxFault>),
    GpuTimeout,
    Timeout,
    Transport(&'static str),
    Memory(AgxMemError),
    Uat(UatError),
    Ring(RingError),
}

impl From<RingError> for FwError {
    fn from(e: RingError) -> Self {
        Self::Ring(e)
    }
}

impl From<AgxMemError> for FwError {
    fn from(e: AgxMemError) -> Self {
        Self::Memory(e)
    }
}

impl From<UatError> for FwError {
    fn from(e: UatError) -> Self {
        Self::Uat(e)
    }
}

/// Top-level `InitData` (`HAL 200`) descriptor block (`§3.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitDataHeader {
    pub region_a: u64,
    pub main_config: u64,
    pub region_c: u64,
    pub levels: [UatLevelInfo; 3],
    pub status_a: u64,
    pub status_b: u64,
    pub extra_0: u64,
    pub extra_1: u64,
}

impl Default for InitDataHeader {
    fn default() -> Self {
        Self {
            region_a: FW_BASE + 0x10_8000, main_config: MAIN_CONFIG, region_c: FW_BASE + 0xf_8000,
            levels: m4_43bit_levels(), status_a: STATUS_A, status_b: STATUS_B,
            extra_0: FW_BASE + 0x3_eb00, extra_1: FW_BASE + 0xf_3440,
        }
    }
}

impl InitDataHeader {
    pub fn encode(&self, dst: &mut [u8]) -> Result<(), FwError> {
        if dst.len() < INIT_DATA_BYTE_SIZE {
            return Err(FwError::BufferTooSmall { needed: INIT_DATA_BYTE_SIZE, got: dst.len() });
        }
        dst[..INIT_DATA_BYTE_SIZE].fill(0);
        for (off, value) in [(0, INIT_DATA_MAGIC), (8, self.region_a), (0x18, self.main_config),
            (0x20, self.region_c), (0xa8, self.status_a), (0xb0, self.status_b),
            (0xb8, self.extra_0), (0xc0, self.extra_1)] {
            write_u64_le(dst, off, value)?;
        }
        dst[0x2c..0x34].copy_from_slice(&[1, 0, 0, 0, 0, 0x40, 14, 3]);
        for (chunk, level) in dst[0x34..0x94].chunks_exact_mut(32).zip(self.levels) {
            chunk.copy_from_slice(&level.encode());
        }
        Ok(())
    }

    pub fn decode(src: &[u8]) -> Result<Self, FwError> {
        if src.len() < INIT_DATA_BYTE_SIZE {
            return Err(FwError::BufferTooSmall { needed: INIT_DATA_BYTE_SIZE, got: src.len() });
        }
        if read_u64_le(src, 0)? != INIT_DATA_MAGIC || src[0x2c..0x34] != [1, 0, 0, 0, 0, 0x40, 14, 3] {
            return Err(FwError::InvalidState);
        }
        Ok(Self {
            region_a: read_u64_le(src, 8)?, main_config: read_u64_le(src, 0x18)?,
            region_c: read_u64_le(src, 0x20)?,
            levels: [UatLevelInfo::decode(&src[0x34..])?, UatLevelInfo::decode(&src[0x54..])?,
                UatLevelInfo::decode(&src[0x74..])?],
            status_a: read_u64_le(src, 0xa8)?, status_b: read_u64_le(src, 0xb0)?,
            extra_0: read_u64_le(src, 0xb8)?, extra_1: read_u64_le(src, 0xc0)?,
        })
    }

    pub fn write_to_mem(&self, mem: &mut impl UatMemory, pa: u64) -> Result<(), FwError> {
        let mut buf = [0u8; INIT_DATA_BYTE_SIZE];
        self.encode(&mut buf)?;
        mem.write_bytes(pa, &buf)?;
        mem.dsb_sy();
        Ok(())
    }
}

/// Placement of the G16G boot graph (§3.2–3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedRegionLayout {
    pub root: u64,
    pub bundle: u64,
}

impl SharedRegionLayout {
    pub fn plan(base_va: u64) -> Result<Self, FwError> {
        if (RTKIT_PRIVATE_VM_BASE..RTKIT_PRIVATE_VM_BASE+PRELOADED_FW_VM_SPAN).contains(&base_va) {
            return Err(FwError::OverlapsPreloadedFirmware(base_va));
        }
        if base_va != ROOT_ADDRESS { return Err(FwError::InvalidGpuVa(base_va)); }
        Ok(Self { root: ROOT_ADDRESS, bundle: BUNDLE_ADDRESS })
    }

    pub fn build_init_data(&self, _board_config: u64) -> InitDataHeader {
        InitDataHeader::default()
    }
}

/// Safe RTKit v12 transport seam for `gfx-asc` (expects prior RTKit v12 `HELLO`/`EPMAP` completion).
///
/// `set_iop_power` and `set_ap_power` MUST block/wait for the hardware power-state ACK before
/// returning `Ok(())`.
pub trait GfxRtkitTransport {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError>;
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError>;
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError>;
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError>;
    fn set_iop_power(&mut self, state: u16) -> Result<(), FwError>;
    fn set_ap_power(&mut self, state: u16) -> Result<(), FwError>;
    fn delay_ms(&mut self, ms: u32);
    fn poll_wait(&mut self) {}
    /// Whether [`Self::restart`] can bring the coprocessor back.
    fn can_restart(&self) -> bool { false }
    /// Leaves the coprocessor as it was before the first boot: halted, its handoff page cold, its
    /// endpoints closed and no message kept. It sleeps, or an earlier restart got no further.
    fn restart(&mut self, _mem: &mut impl UatMemory) -> Result<(), FwError> {
        Err(FwError::Transport("this transport cannot restart gfx-asc"))
    }
    /// The device is open. From here its owner services the rings.
    fn running(&mut self) {}
}

#[derive(Clone, Copy, Debug)]
pub struct PendingWork {
    pub lane: crate::ring::SubmittedLane,
    pub driver_stamp: u64,
    pub target: u32,
    pub notifier: u64,
    pub shared_notifier: u64,
    pub total: u32,
    pub render: bool,
}

/// Active rings and stamps that [`AgxSession::quiesce`] must observe drained before power-off.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuiesceDrainTarget<'a> {
    pub rings: &'a [RingScratchAddrs],
    pub work: &'a [PendingWork],
    pub pending_stamps: &'a [(u64, u32)],
    pub max_drain_polls: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxSessionState {
    Uninitialized,
    Booting,
    Running,
    Draining,
    PoweringDown,
    Quiesced,
    Faulted,
}

/// Lifecycle state machine for `gfx-asc` boot, doorbells, and warm-kexec quiesce (`§3.1`, `§3.4`).
pub struct AgxSession {
    state: AgxSessionState,
    init_ack_msg: Option<u64>,
    ep_init_started: bool,
    ep_doorbell_started: bool,
    ap_quiesced: bool,
    iop_asleep: bool,
    max_ack_polls: u32,
}

impl AgxSession {
    pub const fn new(max_ack_polls: u32) -> Self {
        Self {
            state: AgxSessionState::Uninitialized,
            init_ack_msg: None,
            ep_init_started: false,
            ep_doorbell_started: false,
            ap_quiesced: false,
            iop_asleep: false,
            max_ack_polls,
        }
    }

    pub const fn state(&self) -> AgxSessionState {
        self.state
    }

    pub const fn init_ack_msg(&self) -> Option<u64> {
        self.init_ack_msg
    }

    /// The device stopped answering: no more work goes to it, and [`Self::quiesce`] waits for none.
    pub fn fail(&mut self) {
        if self.state == AgxSessionState::Running { self.state = AgxSessionState::Faulted; }
    }

    /// Validates placement, verifies UAT translation, writes `InitData`, starts endpoints, and awaits ack.
    pub fn boot(
        &mut self,
        transport: &mut impl GfxRtkitTransport,
        mem: &mut impl UatMemory,
        uat: &UatTableManager,
        init_data_pa: u64,
        init_data_va: u64,
        init_data: &InitDataHeader,
    ) -> Result<u64, FwError> {
        if !matches!(self.state, AgxSessionState::Uninitialized | AgxSessionState::Quiesced) {
            return Err(FwError::InvalidState);
        }
        validate_init_placement(mem, uat, init_data_pa, init_data_va)?;
        SharedRegionLayout::plan(init_data_va)?;
        if *init_data != InitDataHeader::default() { return Err(FwError::InvalidState); }
        let status = uat.resolve(mem, None, STATUS_A+0x14)?;
        if mem.read_u32(status)? != 0 { return Err(FwError::InvalidState); }


        self.init_ack_msg = None;
        self.ap_quiesced = false;
        self.iop_asleep = false;
        self.state = AgxSessionState::Booting;
        if let Err(err) = init_data.write_to_mem(mem, init_data_pa) {
            self.state = AgxSessionState::Faulted;
            return Err(err);
        }
        mem.dsb_sy();

        if let Err(err) = transport.start_endpoint(EP_FW_INIT) {
            self.state = AgxSessionState::Faulted;
            return Err(err);
        }
        self.ep_init_started = true;
        if let Err(err) = transport.start_endpoint(EP_DOORBELL) {
            if transport.stop_endpoint(EP_FW_INIT).is_ok() {
                self.ep_init_started = false;
            }
            self.state = AgxSessionState::Faulted;
            return Err(err);
        }
        self.ep_doorbell_started = true;

        if let Err(err) = transport.send_ep(EP_FW_INIT, encode_init_msg(init_data_va)) {
            self.state = AgxSessionState::Faulted;
            return Err(err);
        }

        let samples = self.max_ack_polls.clamp(1, 3000);
        for i in 0..=samples {
            match mem.read_u32(status) {
                Ok(1) => {
                    self.init_ack_msg = Some(1);
                    self.state = AgxSessionState::Running;
                    return Ok(1);
                }
                Ok(_) if i < samples => transport.delay_ms((3000 * (i+1))/samples - (3000*i)/samples),
                Ok(_) => {}
                Err(err) => { self.state = AgxSessionState::Faulted; return Err(err.into()); }
            }
        }
        self.state = AgxSessionState::Faulted;
        Err(FwError::Timeout)
    }

    /// Publish an installed boot graph after RTKit negotiation and open the device (§3.1–3.4).
    pub fn open(&mut self, transport: &mut impl GfxRtkitTransport, mem: &mut impl UatMemory,
        uat: &mut UatTableManager, mmio: &impl AgxMmio, handshake: &GfxHandshake)
        -> Result<crate::uat::AddressSpace, FwError>
    {
        if !handshake.ready() { return Err(FwError::InvalidState); }
        let pa = uat.resolve(mem, None, ROOT_ADDRESS)?;
        self.boot(transport, mem, uat, pa, ROOT_ADDRESS, &InitDataHeader::default())?;
        let result = (|| {
            let opening = prepare_control(mem, uat)?;
            open_control(mem, uat, mmio, transport, self.max_ack_polls)?;
            submit_barrier(mem, uat, mmio, transport, self.max_ack_polls)?;
            Ok(opening)
        })();
        if result.is_err() { self.state = AgxSessionState::Faulted; }
        result
    }

    pub fn service_events(&mut self, uat: &UatTableManager, mem: &mut impl UatMemory, mmio: &impl AgxMmio,
        handle: impl FnMut(crate::ring::G16Event) -> Result<(),FwError>) -> Result<(),FwError>
    {
        self.service_rx(uat, mem, mmio, handle, None)
    }

    /// Also observe the first little-endian word of each Stats entry as a candidate type.
    /// Keep the callback nonblocking. Unreadable entries and invalid Stats cursors skip
    /// observation so firmware acknowledgements and event handling can proceed.
    pub fn service_events_with_stats(&mut self, uat: &UatTableManager, mem: &mut impl UatMemory,
        mmio: &impl AgxMmio, handle: impl FnMut(crate::ring::G16Event) -> Result<(),FwError>,
        mut observe: impl FnMut(u32)) -> Result<(),FwError>
    {
        self.service_rx(uat, mem, mmio, handle, Some(&mut observe))
    }

    fn service_rx(&mut self, uat: &UatTableManager, mem: &mut impl UatMemory, mmio: &impl AgxMmio,
        mut handle: impl FnMut(crate::ring::G16Event) -> Result<(),FwError>,
        stats: Option<&mut dyn FnMut(u32)>) -> Result<(),FwError>
    {
        use crate::ring::G16Event;
        crate::ring::drain_rx_with_stats(mem, uat, stats, |event| match event {
            G16Event::Fault => {
                self.state = AgxSessionState::Faulted;
                Err(FwError::GpuFault(crate::regs::SgxRegs::new(mmio).fault_if_powered()))
            }
            // G16G reports faults as timeouts too (§6.1): only valid fault registers tell them apart.
            G16Event::Timeout => {
                self.state = AgxSessionState::Faulted;
                let fault = crate::regs::SgxRegs::new(mmio).fault_if_powered().filter(|f| f.valid);
                Err(fault.map_or(FwError::GpuTimeout, |f| FwError::GpuFault(Some(f))))
            }
            _ => handle(event),
        })
    }

    pub fn kick_dm(
        &self,
        transport: &mut impl GfxRtkitTransport,
        prio: u8,
        dm: DataMaster,
        alt: bool,
    ) -> Result<(), FwError> {
        if self.state != AgxSessionState::Running {
            return Err(FwError::InvalidState);
        }
        transport.send_ep(EP_DOORBELL, encode_dm_kick(prio, dm, alt))
    }

    pub fn kick_device_control(&self, transport: &mut impl GfxRtkitTransport) -> Result<(), FwError> {
        if self.state != AgxSessionState::Running {
            return Err(FwError::InvalidState);
        }
        transport.send_ep(EP_DOORBELL, MSG_DEVICE_CONTROL_KICK)
    }

    pub fn block_for_ring_empty(&self, transport: &mut impl GfxRtkitTransport) -> Result<(), FwError> {
        if self.state != AgxSessionState::Running {
            return Err(FwError::InvalidState);
        }
        transport.send_ep(EP_DOORBELL, MSG_BLOCK_FOR_RING_EMPTY)
    }

    /// Retryable warm-kexec quiesce sequence (`§3.4`):
    /// Drain all submissions, quiesce AP, sleep IOP, then release the translations.
    pub fn quiesce(
        &mut self,
        transport: &mut impl GfxRtkitTransport,
        mmio: &impl AgxMmio,
        mem: &mut impl UatMemory,
        uat: &mut UatTableManager,
        drain: &QuiesceDrainTarget<'_>,
        snapshot: Option<&TtbatSnapshot>,
        transient_ctx_ids: &[u8],
    ) -> Result<(), FwError> {
        if self.state == AgxSessionState::Quiesced {
            return Ok(());
        }

        if matches!(self.state, AgxSessionState::Running | AgxSessionState::Draining | AgxSessionState::Faulted)
            && self.ep_doorbell_started
        {
            if self.state == AgxSessionState::Running {
                self.state = AgxSessionState::Draining;
            }
            if !self.wait_drained(transport, mem, mmio, uat, drain)? {
                self.state = AgxSessionState::Draining;
                return Err(FwError::WorkStillPending);
            }
        }

        if self.state != AgxSessionState::Uninitialized {
            self.state = AgxSessionState::PoweringDown;
            if !self.ap_quiesced {
                transport.set_ap_power(IOP_PWR_QUIESCED)?;
                self.ap_quiesced = true;
            }
            if !self.iop_asleep {
                transport.set_iop_power(IOP_PWR_SLEEP)?;
                self.iop_asleep = true;
            }
            self.ep_doorbell_started = false;
            self.ep_init_started = false;
        }
        for &ctx_id in transient_ctx_ids {
            if ctx_id != 0 {
                uat.clear_context(mem, ctx_id)?;
            }
        }
        if let Some(snap) = snapshot {
            uat.restore_and_release(mem, snap)?;
        } else {
            uat.free_all_tables(mem)?;
        }
        self.state = AgxSessionState::Quiesced;
        Ok(())
    }

    fn wait_drained(
        &self,
        transport: &mut impl GfxRtkitTransport,
        mem: &mut impl UatMemory,
        mmio: &impl AgxMmio,
        uat: &UatTableManager,
        drain: &QuiesceDrainTarget<'_>,
    ) -> Result<bool, FwError> {
        for _ in 0..=drain.max_drain_polls {
            let mut all_idle = true;
            for work in drain.work {
                if !work.lane.retired(mem, mmio, uat, work.driver_stamp, work.target, work.notifier,
                    work.shared_notifier, work.total, work.render)? { all_idle = false; break; }
            }
            for ring in drain.rings {
                let r = mem.read_u32_coherent(ring.read_idx_pa)?;
                let w = mem.read_u32_coherent(ring.write_idx_pa)?;
                if r != w {
                    all_idle = false;
                    break;
                }
            }
            if all_idle {
                for &(stamp_pa, expected) in drain.pending_stamps {
                    let obs = mem.read_u32_coherent(stamp_pa)?;
                    if (expected != 0 && obs == 0) || !is_stamp_reached(obs, expected) {
                        all_idle = false;
                        break;
                    }
                }
            }
            if all_idle {
                return Ok(true);
            }
            transport.poll_wait();
        }
        Ok(false)
    }
}

fn validate_init_placement(
    mem: &impl UatMemory,
    uat: &UatTableManager,
    init_data_pa: u64,
    init_data_va: u64,
) -> Result<(), FwError> {
    let span = INIT_DATA_BYTE_SIZE as u64;
    let min_va = RTKIT_PRIVATE_VM_BASE + PRELOADED_FW_VM_SPAN;
    let Some(va_last) = init_data_va.checked_add(span - 1) else {
        return Err(FwError::InvalidGpuVa(init_data_va));
    };
    if (init_data_va & 0x3f) != 0 || init_data_va < RTKIT_PRIVATE_VM_BASE || crate::uat::VaSpace::classify(va_last) != Some(crate::uat::VaSpace::Ttbr1) {
        return Err(FwError::InvalidGpuVa(init_data_va));
    }
    if init_data_va < min_va {
        return Err(FwError::OverlapsPreloadedFirmware(init_data_va));
    }
    if init_data_pa.checked_add(span - 1).is_none() {
        return Err(FwError::Memory(AgxMemError::OutOfBounds));
    }
    if overlaps_reserved_agx_span(init_data_pa, span) {
        return Err(FwError::OverlapsReservedSpan(init_data_pa));
    }
    let page_mask = UAT_PAGE_SIZE - 1;
    let mut cur_va = init_data_va;
    loop {
        let off = cur_va - init_data_va;
        let expected_pa = init_data_pa + off;
        let translated = uat.translate_firmware(mem, cur_va)?;
        if translated.phys_addr != expected_pa {
            return Err(FwError::VaTranslationMismatch {
                va: cur_va,
                expected_pa,
                actual_pa: translated.phys_addr,
            });
        }
        let next_page_va = (cur_va & !page_mask) + UAT_PAGE_SIZE;
        if next_page_va > va_last {
            break;
        }
        cur_va = next_page_va;
    }
    Ok(())
}

fn write_u64_le(dst: &mut [u8], off: usize, val: u64) -> Result<(), FwError> {
    let got = dst.len();
    let slice = dst.get_mut(off..off + 8).ok_or(FwError::BufferTooSmall {
        needed: off + 8,
        got,
    })?;
    slice.copy_from_slice(&val.to_le_bytes());
    Ok(())
}

fn read_u64_le(src: &[u8], off: usize) -> Result<u64, FwError> {
    let slice = src.get(off..off + 8).ok_or(FwError::BufferTooSmall {
        needed: off + 8,
        got: src.len(),
    })?;
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(slice);
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::mock::{MockAgxMmio, MockUatMemory};
    use crate::regs::{
        FNDR_GPC_IRQ_ENABLE, FNDR_GPC_IRQ_STATUS, GPTBAT_PA,
    };
    use crate::uat::UatMapFlags;
    use alloc::vec::Vec;

    struct MockGfxRtkit {
        started: Vec<u8>,
        stopped: Vec<u8>,
        tx: Vec<(u8, u64)>,
        status: Option<(MockUatMemory,u64)>,
        pwr_seq: Vec<(&'static str, u16)>,
    }

    impl MockGfxRtkit {
        fn new(status: Option<(MockUatMemory,u64)>) -> Self {
            Self {
                started: Vec::new(),
                stopped: Vec::new(),
                tx: Vec::new(),
                status,
                pwr_seq: Vec::new(),
            }
        }
    }

    impl GfxRtkitTransport for MockGfxRtkit {
        fn delay_ms(&mut self, _: u32) {}
        fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
            self.started.push(ep);
            Ok(())
        }
        fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> {
            self.stopped.push(ep);
            Ok(())
        }
        fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
            self.tx.push((ep, msg));
            if ep == EP_FW_INIT && msg == encode_init_msg(ROOT_ADDRESS) {
                if let Some((mem,pa)) = &mut self.status { mem.write_u32(*pa,1)?; }
            }
            Ok(())
        }
        fn recv_ep(&mut self, _: u8) -> Result<Option<u64>, FwError> { Ok(None) }
        fn set_iop_power(&mut self, state: u16) -> Result<(), FwError> {
            self.pwr_seq.push(("iop", state));
            Ok(())
        }
        fn set_ap_power(&mut self, state: u16) -> Result<(), FwError> {
            self.pwr_seq.push(("ap", state));
            Ok(())
        }
    }

    #[test]
    fn init_data_layout_rejects_preloaded_fw_overlap() {
        assert_eq!(
            SharedRegionLayout::plan(RTKIT_PRIVATE_VM_BASE),
            Err(FwError::OverlapsPreloadedFirmware(RTKIT_PRIVATE_VM_BASE))
        );
        assert_eq!(
            SharedRegionLayout::plan(RTKIT_PRIVATE_VM_BASE + 0x10_0000),
            Err(FwError::OverlapsPreloadedFirmware(RTKIT_PRIVATE_VM_BASE + 0x10_0000))
        );

        let layout = SharedRegionLayout::plan(ROOT_ADDRESS).unwrap();
        let hdr = layout.build_init_data(0xdead_beef);
        let mut raw = [0xffu8; INIT_DATA_BYTE_SIZE];
        hdr.encode(&mut raw).unwrap();
        assert_eq!(u64::from_le_bytes(raw[0..8].try_into().unwrap()), INIT_DATA_MAGIC);
        assert_eq!(InitDataHeader::decode(&raw).unwrap(), hdr);

        assert_eq!(encode_init_msg(0xffff_fc00_0020_0000), 0x0081_0c00_0020_0000);
        assert!(is_init_ack(1));
        assert!(!is_init_ack(0x0020_0000_0000_0000));
        assert!(!is_init_ack(0));
        assert_eq!(encode_dm_kick(2, DataMaster::ThreeD, false), 0x0083_0000_0000_0008);
        assert_eq!(encode_dm_kick(1, DataMaster::Ta, true), 0x0083_0000_0000_0004);
    }

    fn rx_memory() -> (MockUatMemory, UatTableManager) {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        mem.reserve_fixed_region(GPTBAT_PA, 2 * UAT_PAGE_SIZE);
        let mut uat = UatTableManager::from_boot_regions(GPTBAT_PA, GPTBAT_PA + UAT_PAGE_SIZE).unwrap();
        uat.allocate_buffer(&mut mem, None, crate::ring::EVENT_STATE & !(UAT_PAGE_SIZE - 1),
            UAT_PAGE_SIZE, UatMapFlags::FW_SHARED_RW).unwrap();
        (mem, uat)
    }

    #[test]
    fn stats_observer_reads_only_published_headers_across_wrap() {
        use crate::ring::{main_channels, G16Event, EVENT_RING, EVENT_STATE};

        let (mut mem, mut uat) = rx_memory();
        let [_, _, state, ring] = main_channels()[14];
        uat.allocate_buffer(&mut mem, None, ring & !(UAT_PAGE_SIZE - 1),
            2 * UAT_PAGE_SIZE, UatMapFlags::FW_SHARED_RW).unwrap();
        let cursor = uat.resolve(&mem, None, state).unwrap();
        let mut firmware = mem.firmware_view();
        mem.write_u32(cursor, 255).unwrap();
        mem.write_u32(cursor + 0x20, 1).unwrap();
        let headers = [255, 0, 1].map(|i| uat.resolve(&mem, None, ring + i * 0x48).unwrap());
        for (pa, kind) in headers.into_iter().zip([0x1234_5678, 0, 7]) {
            mem.write_u32(pa, kind).unwrap();
            mem.write_u32(pa + 4, u32::MAX).unwrap();
        }
        uat.write_virtual(&mut mem, None, EVENT_RING, &1u32.to_le_bytes()).unwrap();
        uat.write_virtual(&mut mem, None, EVENT_STATE + 0x20, &1u32.to_le_bytes()).unwrap();
        let mut session = AgxSession::new(1);
        let mmio = MockAgxMmio::new();
        let mut kinds = Vec::new();
        let mut events = Vec::new();
        session.service_events_with_stats(&uat, &mut mem, &mmio, |e| { events.push(e); Ok(()) }, |kind| {
            assert_eq!(firmware.read_u32(cursor).unwrap(), 255);
            firmware.write_u32(cursor + 0x20, 2).unwrap();
            kinds.push(kind);
        }).unwrap();
        assert_eq!(events, [G16Event::Completion]);
        assert_eq!(kinds, [0x1234_5678, 0]);
        assert_eq!(mem.read_u32(cursor).unwrap(), 1);
        assert_eq!(mem.cache_invalidates, [(headers[0], 4), (headers[1], 4)]);
        session.service_events(&uat, &mut mem, &mmio, |_| panic!()).unwrap();
        assert_eq!(mem.read_u32(cursor).unwrap(), 2);
        assert_eq!(mem.cache_invalidates.len(), 2);
    }

    #[test]
    fn stats_observation_never_blocks_ack_or_fault_delivery() {
        let (mut mem, uat) = rx_memory();
        let cursor = uat.resolve(&mem, None, crate::ring::main_channels()[14][2]).unwrap();
        let mmio = MockAgxMmio::new();
        let mut session = AgxSession::new(1);
        for (rd, head) in [(0, 1), (256, 1), (0, 256), (1, 1)] {
            mem.write_u32(cursor, rd).unwrap();
            mem.write_u32(cursor + 0x20, head).unwrap();
            session.service_events_with_stats(&uat, &mut mem, &mmio, |_| panic!(), |_| panic!()).unwrap();
            assert_eq!(mem.read_u32(cursor).unwrap(), head);
        }
        uat.write_virtual(&mut mem, None, crate::ring::EVENT_STATE + 0x20, &1u32.to_le_bytes()).unwrap();
        assert_eq!(session.service_events_with_stats(&uat, &mut mem, &mmio, |_| panic!(), |_| panic!()),
            Err(FwError::GpuFault(None)));
        assert_eq!(session.state(), AgxSessionState::Faulted);
    }

    #[test]
    fn firmware_fault_survives_gpc_power_down() {
        use crate::regs::{FNDR_GPC_PSTATE_CTL, FNDR_GPC_PSTATE_GATED};
        let (mut mem, uat) = rx_memory();
        let cursor = uat.resolve(&mem, None, crate::ring::EVENT_STATE).unwrap();
        // A zero-filled ring entry is a fault event.
        let states = [0, 0x100, FNDR_GPC_PSTATE_GATED | 7, u32::MAX, 7];
        mem.write_u32(cursor + 0x20, states.len() as u32).unwrap();
        for (i, state) in states.into_iter().enumerate() {
            let mmio = MockAgxMmio::new();
            mmio.set(FNDR_GPC_PSTATE_CTL, state);
            mmio.set(0xd8c0, 1);
            mmio.set(0x17030, 99);
            let mut session = AgxSession::new(1);
            session.state = AgxSessionState::Running;
            let err = session.service_events(&uat, &mut mem, &mmio, |_| panic!()).unwrap_err();
            assert_eq!(session.state(), AgxSessionState::Faulted);
            assert_eq!(mem.read_u32(cursor).unwrap(), i as u32 + 1);
            if state == 7 {
                let FwError::GpuFault(Some(fault)) = err else { panic!("{err:?}") };
                assert!(fault.valid);
                assert_eq!(fault.status, 99);
                assert_eq!(mmio.reads(), [FNDR_GPC_PSTATE_CTL, 0xd8c0, 0xd8c8, 0xd8cc, 0x17030]);
            } else {
                assert_eq!(err, FwError::GpuFault(None));
                assert_eq!(mmio.reads(), [FNDR_GPC_PSTATE_CTL]);
            }
        }
    }

    #[test]
    fn a_timeout_event_with_valid_fault_registers_is_a_fault() {
        use crate::regs::FNDR_GPC_PSTATE_CTL;
        let (mut mem, uat) = rx_memory();
        let cursor = uat.resolve(&mem, None, crate::ring::EVENT_STATE).unwrap();
        for i in 0..3u64 {
            uat.write_virtual(&mut mem, None, crate::ring::EVENT_RING + i * 0x48, &4u32.to_le_bytes()).unwrap();
        }
        mem.write_u32(cursor + 0x20, 3).unwrap();
        // Powered with a fault latched, powered without one, and gated.
        for (power, info, fault) in [(7, 1 | 2 << 17, Some(2)), (7, 0, None), (0x10, 1, None)] {
            let mmio = MockAgxMmio::new();
            mmio.set(FNDR_GPC_PSTATE_CTL, power);
            mmio.set(0xd8c0, info);
            let mut session = AgxSession::new(1);
            session.state = AgxSessionState::Running;
            let err = session.service_events(&uat, &mut mem, &mmio, |_| panic!()).unwrap_err();
            assert_eq!(session.state(), AgxSessionState::Faulted);
            match fault {
                Some(slot) => assert!(matches!(err, FwError::GpuFault(Some(f)) if f.vm_slot == slot), "{err:?}"),
                None => assert_eq!(err, FwError::GpuTimeout),
            }
        }
    }

    #[test]
    fn boot_drain_retry_and_kexec_quiesce_roundtrip() {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);
        let pre_l1_pa = 0x20_0000_0000u64;
        mem.reserve_fixed_region(pre_l1_pa, UAT_PAGE_SIZE);
        let pre_slot0 = crate::uat::encode_ttbat_entry(pre_l1_pa, 0).unwrap();
        mem.write_u64(GPTBAT_PA + 8, pre_slot0).unwrap();
        let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();

        let mmio = MockAgxMmio::new();
        mmio.set(FNDR_GPC_IRQ_ENABLE, 0x7);
        mmio.set(FNDR_GPC_IRQ_STATUS, 0x3);

        let firmware = GPTBAT_PA - 0x8000;
        mem.reserve_fixed_region(firmware, UAT_PAGE_SIZE);
        let mut uat = UatTableManager::from_boot_regions(GPTBAT_PA, firmware).unwrap();
        let init_pa = mem.alloc_page_16k().unwrap();
        let scratch_pa = mem.alloc_page_16k().unwrap();
        let init_va = ROOT_ADDRESS;
        uat.map_firmware(&mut mem, init_va, init_pa, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();

        let layout = SharedRegionLayout::plan(init_va).unwrap();
        let init_hdr = layout.build_init_data(0x1234);

        uat.allocate_buffer(&mut mem, None, STATUS_A & !0x3fff, 0x4000, UatMapFlags::FW_SHARED_RW).unwrap();
        let status_pa = uat.resolve(&mem,None,STATUS_A+0x14).unwrap();
        let mut transport = MockGfxRtkit::new(Some((mem.firmware_view(),status_pa)));
        let mut session = AgxSession::new(4);
        let ack = session.boot(&mut transport, &mut mem, &uat, init_pa, init_va, &init_hdr).unwrap();
        assert!(is_init_ack(ack));
        assert_eq!(session.state(), AgxSessionState::Running);

        // Outstanding stamp blocks quiesce in Draining without freeing UAT tables.
        let scratch = RingScratchAddrs {
            read_idx_pa: scratch_pa,
            write_idx_pa: scratch_pa + 4,
            cfi_idx_pa: scratch_pa + 8,
        };
        let stamp_pa = scratch_pa + 0x40;
        mem.write_u32(scratch.read_idx_pa, 1).unwrap();
        mem.write_u32(scratch.write_idx_pa, 2).unwrap();
        let drain = QuiesceDrainTarget {
            rings: &[scratch],
            work: &[],
            pending_stamps: &[(stamp_pa, 5)],
            max_drain_polls: 1,
        };
        assert_eq!(
            session.quiesce(&mut transport, &mmio, &mut mem, &mut uat, &drain, Some(&snap), &[]),
            Err(FwError::WorkStillPending)
        );
        assert_eq!(session.state(), AgxSessionState::Draining);
        assert_eq!(
            session.kick_dm(&mut transport, 0, DataMaster::ThreeD, false),
            Err(FwError::InvalidState)
        );
        assert!(uat.translate_firmware(&mem, init_va).is_ok());

        // Once ring and stamp drain, retry quiesce completes cleanly.
        mem.write_u32(scratch.read_idx_pa, 2).unwrap();
        mem.write_u32(stamp_pa, 5).unwrap();
        session.quiesce(&mut transport, &mmio, &mut mem, &mut uat, &drain, Some(&snap), &[]).unwrap();
        assert_eq!(session.state(), AgxSessionState::Quiesced);
        assert!(transport.stopped.is_empty());
        assert_eq!(transport.pwr_seq, [("ap", IOP_PWR_QUIESCED), ("iop", IOP_PWR_SLEEP)]);
        assert_eq!(mem.read_u64(GPTBAT_PA + 8).unwrap(), pre_slot0);
        assert!(mem.maintenance.borrow().contains(&("aside1os", 0)));

        mem.free_page_16k(init_pa).unwrap();
        mem.free_page_16k(scratch_pa).unwrap();
        assert_eq!(mem.live_allocated_pages(), 0);
    }

    #[test]
    fn boot_timeout_still_quiesces_and_frees_tables() {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);
        let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();
        let mmio = MockAgxMmio::new();
        let firmware = GPTBAT_PA - 0x8000;
        mem.reserve_fixed_region(firmware, UAT_PAGE_SIZE);
        let mut uat = UatTableManager::from_boot_regions(GPTBAT_PA, firmware).unwrap();
        let init_pa = mem.alloc_page_16k().unwrap();
        let init_va = ROOT_ADDRESS;
        uat.map_firmware(&mut mem, init_va, init_pa, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();

        uat.allocate_buffer(&mut mem, None, STATUS_A & !0x3fff, 0x4000, UatMapFlags::FW_SHARED_RW).unwrap();
        let mut transport = MockGfxRtkit::new(None);
        let mut session = AgxSession::new(2);
        assert_eq!(
            session.boot(&mut transport, &mut mem, &uat, init_pa, init_va, &InitDataHeader::default()),
            Err(FwError::Timeout)
        );
        assert_eq!(session.state(), AgxSessionState::Faulted);

        session
            .quiesce(&mut transport, &mmio, &mut mem, &mut uat, &QuiesceDrainTarget::default(), Some(&snap), &[])
            .unwrap();
        assert_eq!(session.state(), AgxSessionState::Quiesced);
        assert_eq!(transport.pwr_seq, [("ap", IOP_PWR_QUIESCED), ("iop", IOP_PWR_SLEEP)]);
        mem.free_page_16k(init_pa).unwrap();
        assert_eq!(mem.live_allocated_pages(), 0);
    }

    #[test]
    fn boot_validates_complete_init_data_span_across_page_boundary() {
        let mut mem = MockUatMemory::new(0x10_0000_0000);
        mem.reserve_fixed_region(GPTBAT_PA, UAT_PAGE_SIZE);
        let mmio = MockAgxMmio::new();
        let firmware = GPTBAT_PA - 0x8000;
        mem.reserve_fixed_region(firmware, UAT_PAGE_SIZE);
        let mut uat = UatTableManager::from_boot_regions(GPTBAT_PA, firmware).unwrap();
        let page0_pa = mem.alloc_page_16k().unwrap();
        let page1_pa = mem.alloc_page_16k().unwrap();
        let page0_va = RTKIT_PRIVATE_VM_BASE + 0x40_0000;
        let page1_va = page0_va + UAT_PAGE_SIZE;
        uat.map_firmware(&mut mem, page0_va, page0_pa, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();

        // `0xc8`-byte header starting at `page + 0x3fc0` crosses into `page1_va`.
        let cross_va = page0_va + UAT_PAGE_SIZE - 0x40;
        let cross_pa = page0_pa + UAT_PAGE_SIZE - 0x40;
        uat.allocate_buffer(&mut mem, None, STATUS_A & !0x3fff, 0x4000, UatMapFlags::FW_SHARED_RW).unwrap();
        let status_pa = uat.resolve(&mem,None,STATUS_A+0x14).unwrap();
        let mut transport = MockGfxRtkit::new(Some((mem.firmware_view(),status_pa)));
        let mut session = AgxSession::new(2);
        assert_eq!(
            session.boot(&mut transport, &mut mem, &uat, cross_pa, cross_va, &InitDataHeader::default()),
            Err(FwError::Uat(UatError::NotMapped(page1_va)))
        );

        // Non-contiguous second physical page is also rejected before writing.
        let disjoint_pa = mem.alloc_page_16k().unwrap();
        uat.map_firmware(&mut mem, page1_va, disjoint_pa, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();
        assert_eq!(
            session.boot(&mut transport, &mut mem, &uat, cross_pa, cross_va, &InitDataHeader::default()),
            Err(FwError::VaTranslationMismatch {
                va: page1_va,
                expected_pa: page0_pa + UAT_PAGE_SIZE,
                actual_pa: disjoint_pa,
            })
        );

        // Translation succeeds across the boundary, but only the fixed root can be published.
        uat.unmap_firmware(&mut mem, page1_va, UAT_PAGE_SIZE).unwrap();
        uat.map_firmware(&mut mem, page1_va, page1_pa, UAT_PAGE_SIZE, UatMapFlags::SHARED_RW).unwrap();
        assert_eq!(page1_pa, page0_pa + UAT_PAGE_SIZE);
        validate_init_placement(&mem,&uat,cross_pa,cross_va).unwrap();
        assert_eq!(session.boot(&mut transport,&mut mem,&uat,cross_pa,cross_va,&InitDataHeader::default()),
            Err(FwError::InvalidGpuVa(cross_va)));
        assert!(transport.tx.is_empty());

        let snap = TtbatSnapshot::capture(&mem, GPTBAT_PA).unwrap();
        session
            .quiesce(&mut transport, &mmio, &mut mem, &mut uat, &QuiesceDrainTarget::default(), Some(&snap), &[])
            .unwrap();
        mem.free_page_16k(page0_pa).unwrap();
        mem.free_page_16k(page1_pa).unwrap();
        mem.free_page_16k(disjoint_pa).unwrap();
        assert_eq!(mem.live_allocated_pages(), 0);
    }
}
