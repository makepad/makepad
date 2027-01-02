//! `AVD` PMGR power-domain bring-up, `ARST` hard reset, and multi-SID `dart-avd` initialization.
#![forbid(unsafe_code)]

use makepad_os_apple_core::apple_adt::AdtAvd;
use makepad_os_apple_core::apple_dart::{DartError, DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::{
    power_off_chain, power_on_chain, pulse_arst_reset, set_fpag_clock_protect, PmgrBus,
};
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;

/// `dart-avd` stream roles (`docs/hw-specs/apple-m4-ave-avd.md` §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AvdStreamRole {
    /// `mapper-avd` (bitstream & decoded pixel surfaces).
    Main = 0,
    /// `mapper-avd-piodma` (PIODMA command-list DMA).
    PioDma = 1,
    /// `mapper-avd-adsbuf` (auxiliary / ADS buffer stream).
    AdsBuf = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvdError {
    MissingHardware,
    UnsupportedCodec,
    InvalidSurface,
    InvalidDpbSlot,
    DpbFull,
    BadState,
    Timeout,
    BitstreamError,
    HardwareFault {
        int_status: u32,
        mctl_status: u32,
        ctulast: u32,
    },
    Dart(DartError),
    Hal(HalError),
    /// Direct MMIO / PIODMA command word format awaiting live M4 EL2 trace capture.
    ProtocolUnbound,
}

impl From<HalError> for AvdError {
    fn from(e: HalError) -> Self {
        Self::Hal(e)
    }
}

impl From<DartError> for AvdError {
    fn from(e: DartError) -> Self {
        Self::Dart(e)
    }
}

/// Powers on `AVD`'s PMGR dependency chain, pulses `function-avd_reset` (`ARST`) before powering
/// any child domains / enabling `dart-avd`'s FPAG clock-protection slice.
pub fn power_up_and_reset_avd(desc: &AdtAvd, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AvdError> {
    let chain = &desc.pmgr_chain[..desc.pmgr_chain_len as usize];
    if let Some(reset_pa) = desc.reset_ps_reg {
        if let Some(pos) = chain.iter().position(|&pa| pa == reset_pa) {
            power_on_chain(pmgr, clock, &chain[..=pos])?;
            pulse_arst_reset(pmgr, clock, reset_pa)?;
            power_on_chain(pmgr, clock, &chain[pos + 1..])?;
        } else {
            power_on_chain(pmgr, clock, chain)?;
            pulse_arst_reset(pmgr, clock, reset_pa)?;
        }
    } else {
        power_on_chain(pmgr, clock, chain)?;
    }
    protect_avd_dart_clock(desc, pmgr)
}

fn protect_avd_dart_clock(desc: &AdtAvd, pmgr: &impl PmgrBus) -> Result<(), AvdError> {
    if let Some(dart) = desc.dart {
        if let Some(fpag) = dart.fpag_reg {
            for &slice in &dart.fpag_slices[..dart.fpag_slice_count as usize] {
                set_fpag_clock_protect(pmgr, fpag.base, slice, true)?;
            }
        }
    }
    Ok(())
}

/// Releases `dart-avd` FPAG slices and powers down `AVD` child-first.
pub fn power_down_avd(desc: &AdtAvd, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), AvdError> {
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

/// Enables all translating SIDs on `dart-avd` (`0=main`, `1=piodma`, `2=adsbuf`) and returns
/// separate 16 KiB-aligned IOVA allocators for main pixel/bitstream DMA and PIODMA command lists.
pub fn init_avd_dart(desc: &AdtAvd, dart: &mut impl DartStreamMapper) -> Result<(IovaAllocator, IovaAllocator), AvdError> {
    let dart_desc = desc.dart.ok_or(AvdError::MissingHardware)?;
    for sid in 0u8..32 {
        if (dart_desc.bypass_mask & (1u32 << sid)) != 0 {
            dart.set_bypass(sid)?;
        }
    }
    for &(src, dst) in &dart_desc.remaps[..dart_desc.remap_count as usize] {
        dart.remap_stream(src, dst)?;
    }
    for &sid in &dart_desc.sids[..dart_desc.sid_count as usize] {
        if (dart_desc.bypass_mask & (1u32 << sid)) == 0 {
            dart.enable_stream(sid)?;
        }
    }
    let main_alloc = IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size);
    let piodma_alloc = IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size);
    Ok((main_alloc, piodma_alloc))
}

/// Enables only `dart-avd` `SID 0` (`mapper-avd`) for Direct-AP `AVD v4` decode (leaving `SID 1`
/// and `SID 2` disabled/unmapped per `docs/hw-specs/apple-m4-avd-decode.md` §2.2).
pub fn init_avd_dart_direct(desc: &AdtAvd, dart: &mut impl DartStreamMapper) -> Result<IovaAllocator, AvdError> {
    let dart_desc = desc.dart.ok_or(AvdError::MissingHardware)?;
    let main_sid = AvdStreamRole::Main as u8;
    if (dart_desc.bypass_mask & (1u32 << main_sid)) != 0 {
        dart.set_bypass(main_sid)?;
    } else {
        dart.enable_stream(main_sid)?;
    }
    Ok(IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size))
}
