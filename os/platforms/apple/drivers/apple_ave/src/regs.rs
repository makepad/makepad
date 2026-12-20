//! `AVE` PMGR power-domain bring-up, `dart-ave` firmware/stream mapping, and ASCv4/v6 mailbox I/O.
#![forbid(unsafe_code)]

use makepad_os_apple_core::apple_adt::AdtAve;
use makepad_os_apple_core::apple_dart::{DartError, DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::{power_off_chain, power_on_chain, set_fpag_clock_protect, PmgrBus};
use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;

/// ASCv4 / ASCv6 register offsets inside `/arm-io/ave reg[2]` (16 KiB mailbox block).
pub const ASC_CPU_CONTROL: u32 = 0x44;
pub const ASC_CPU_CONTROL_RUN: u32 = 1 << 4;
pub const ASC_CPU_STATUS: u32 = 0x48;

pub const MBOX_A2I_CONTROL: u32 = 0x110;
pub const MBOX_I2A_CONTROL: u32 = 0x114;
pub const MBOX_A2I_SEND0: u32 = 0x800;
pub const MBOX_A2I_SEND1: u32 = 0x808;
pub const MBOX_I2A_RECV0: u32 = 0x830;
pub const MBOX_I2A_RECV1: u32 = 0x838;

pub const MBOX_CTRL_ENABLE: u32 = 1 << 0;
pub const MBOX_CTRL_FULL: u32 = 1 << 16;
pub const MBOX_CTRL_EMPTY: u32 = 1 << 17;

/// Firmware `segment-ranges` flags bit 0 marks read-only executable `__TEXT`.
pub const FW_SEG_FLAG_TEXT_RO: u32 = 1 << 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AveError {
    MissingHardware,
    InvalidConfig,
    InvalidSurface,
    BadState,
    Timeout,
    MailboxFull,
    RtkitProtocol,
    Dart(DartError),
    Hal(HalError),
    /// Encoder command ring / application-endpoint wire schema awaiting live M4 EL2 trace capture.
    ProtocolUnbound,
}

impl From<HalError> for AveError {
    fn from(e: HalError) -> Self {
        Self::Hal(e)
    }
}

impl From<DartError> for AveError {
    fn from(e: DartError) -> Self {
        Self::Dart(e)
    }
}

/// One 128-bit ASC mailbox message (64-bit payload + 8-bit endpoint).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MboxMsg {
    pub ep: u8,
    pub data: u64,
}

impl MboxMsg {
    pub const fn new(ep: u8, data: u64) -> Self {
        Self { ep, data }
    }
}

/// Pure-safe ASCv4/v6 mailbox accessor over [`Mmio`].
pub struct AscMailbox<M: Mmio> {
    mmio: M,
}

impl<M: Mmio> AscMailbox<M> {
    pub fn new(mmio: M) -> Self {
        Self { mmio }
    }

    pub fn mmio(&self) -> &M {
        &self.mmio
    }

    pub fn enable_outbox(&self) {
        let v = self.mmio.r32(MBOX_I2A_CONTROL);
        if v & MBOX_CTRL_ENABLE == 0 {
            self.mmio.w32(MBOX_I2A_CONTROL, v | MBOX_CTRL_ENABLE);
        }
    }

    /// Releases the ASC coprocessor core from reset (`ASC_CPU_CONTROL.RUN = 1`).
    pub fn start_cpu(&self) {
        let v = self.mmio.r32(ASC_CPU_CONTROL);
        self.mmio.w32(ASC_CPU_CONTROL, v | ASC_CPU_CONTROL_RUN);
    }

    /// Halts the ASC coprocessor core (`ASC_CPU_CONTROL.RUN = 0`).
    pub fn halt_cpu(&self) {
        let v = self.mmio.r32(ASC_CPU_CONTROL);
        self.mmio.w32(ASC_CPU_CONTROL, v & !ASC_CPU_CONTROL_RUN);
    }

    pub fn can_send(&self) -> bool {
        self.mmio.r32(MBOX_A2I_CONTROL) & MBOX_CTRL_FULL == 0
    }

    pub fn try_send(&self, msg: MboxMsg) -> Result<(), AveError> {
        if !self.can_send() {
            return Err(AveError::MailboxFull);
        }
        self.mmio.w64(MBOX_A2I_SEND0, msg.data);
        self.mmio.w64(MBOX_A2I_SEND1, u64::from(msg.ep));
        Ok(())
    }

    pub fn try_recv(&self) -> Option<MboxMsg> {
        if self.mmio.r32(MBOX_I2A_CONTROL) & MBOX_CTRL_EMPTY != 0 {
            return None;
        }
        let data = self.mmio.r64(MBOX_I2A_RECV0);
        let word1 = self.mmio.r64(MBOX_I2A_RECV1);
        Some(MboxMsg { ep: (word1 & 0xff) as u8, data })
    }
}

/// Powers up `AVE`'s parent-first PMGR dependency chain and enables `dart-ave` FPAG clock-protection
/// slices (`docs/hw-specs/apple-m4-ave-avd.md` §2.3).
pub fn power_up_ave(desc: &AdtAve, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AveError> {
    power_on_chain(pmgr, clock, &desc.pmgr_chain[..desc.pmgr_chain_len as usize])?;
    if let Some(dart) = desc.dart {
        if let Some(fpag) = dart.fpag_reg {
            for &slice in &dart.fpag_slices[..dart.fpag_slice_count as usize] {
                set_fpag_clock_protect(pmgr, fpag.base, slice, true)?;
            }
        }
    }
    Ok(())
}

/// Releases `dart-ave` FPAG clock-protection slices and powers down `AVE`'s PMGR domains child-first.
pub fn power_down_ave(desc: &AdtAve, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AveError> {
    if let Some(dart) = desc.dart {
        if let Some(fpag) = dart.fpag_reg {
            for &slice in &dart.fpag_slices[..dart.fpag_slice_count as usize] {
                set_fpag_clock_protect(pmgr, fpag.base, slice, false)?;
            }
        }
    }
    power_off_chain(pmgr, clock, &desc.pmgr_chain[..desc.pmgr_chain_len as usize])?;
    Ok(())
}

/// Configures `dart-ave` bypass SIDs (`bypass-15`), stream remaps (`1 -> 0`), maps pre-loaded
/// `__TEXT`/`__DATA` firmware segments into SID 0 (`remap` IOVA), enables translating SIDs, and
/// returns an [`IovaAllocator`] with all firmware spans reserved.
pub fn init_ave_dart(desc: &AdtAve, dart: &mut impl DartStreamMapper) -> Result<IovaAllocator, AveError> {
    let dart_desc = desc.dart.ok_or(AveError::MissingHardware)?;
    let mut alloc = IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size);

    for sid in 0u8..32 {
        if (dart_desc.bypass_mask & (1u32 << sid)) != 0 {
            dart.set_bypass(sid)?;
        }
    }
    for &sid in &dart_desc.sids[..dart_desc.sid_count as usize] {
        if (dart_desc.bypass_mask & (1u32 << sid)) == 0 {
            dart.enable_stream(sid)?;
        }
    }
    for &(src, dst) in &dart_desc.remaps[..dart_desc.remap_count as usize] {
        dart.remap_stream(src, dst)?;
    }

    let primary_sid = if dart_desc.sid_count > 0 { dart_desc.sids[0] } else { 0 };
    if desc.preloaded_fw {
        for seg in &desc.fw_segments[..desc.fw_segment_count as usize] {
            if seg.size == 0 || seg.phys == 0 {
                continue;
            }
            let target_iova = if seg.remap != 0 { seg.remap } else { seg.iova };
            let writable = (seg.flags & FW_SEG_FLAG_TEXT_RO) == 0;
            dart.map_range(primary_sid, target_iova, seg.phys, seg.size as usize, true, writable)?;
            alloc.reserve(target_iova, u64::from(seg.size))?;
        }
    }
    Ok(alloc)
}
