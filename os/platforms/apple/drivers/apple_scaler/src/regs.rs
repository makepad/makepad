//! `SCALER0` PMGR power-domain bring-up, `ARST` hard reset, and dual-SID `dart-scaler` setup.
#![forbid(unsafe_code)]

use makepad_os_apple_core::apple_adt::AdtScaler;
use makepad_os_apple_core::apple_dart::{DartError, DartStreamMapper, IovaAllocator};
use makepad_os_apple_core::apple_pmgr::{
    power_off_chain, power_on_chain, pulse_arst_reset, set_fpag_clock_protect, PmgrBus,
};
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;

/// `dart-scaler` stream roles (`docs/hw-specs/apple-m4-ave-avd.md` §4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ScalerStreamRole {
    /// `mapper-scaler` (source & destination pixel surfaces).
    Pixel = 0,
    /// `mapper-scaler-piodma` (PIODMA descriptor ring).
    PioDma = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalerError {
    MissingHardware,
    InvalidSurface,
    InvalidCrop,
    BadState,
    Timeout,
    Dart(DartError),
    Hal(HalError),
    /// Direct MMIO / PIODMA descriptor layout awaiting live M4 EL2 trace capture.
    ProtocolUnbound,
}

impl From<HalError> for ScalerError {
    fn from(e: HalError) -> Self {
        Self::Hal(e)
    }
}

impl From<DartError> for ScalerError {
    fn from(e: DartError) -> Self {
        Self::Dart(e)
    }
}

/// Powers up `SCALER0`'s PMGR chain (`MSR -> MSR_ASE_CORE`), pulsing `function-device_reset`
/// (`ARST`) on the parent domain before powering child domains, then enables `dart-scaler`'s FPAG slice.
pub fn power_up_and_reset_scaler(desc: &AdtScaler, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), ScalerError> {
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
    if let Some(dart) = desc.dart {
        if let Some(fpag) = dart.fpag_reg {
            for &slice in &dart.fpag_slices[..dart.fpag_slice_count as usize] {
                set_fpag_clock_protect(pmgr, fpag.base, slice, true)?;
            }
        }
    }
    Ok(())
}

/// Releases `dart-scaler` FPAG slices and powers down `SCALER0` child-first.
pub fn power_down_scaler(desc: &AdtScaler, pmgr: &impl PmgrBus, clock: &impl Clock) -> Result<(), ScalerError> {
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

/// Enables translating SIDs (`0=pixel`, `1=piodma`) on `dart-scaler` and returns IOVA allocators.
pub fn init_scaler_dart(
    desc: &AdtScaler,
    dart: &mut impl DartStreamMapper,
) -> Result<(IovaAllocator, IovaAllocator), ScalerError> {
    let dart_desc = desc.dart.ok_or(ScalerError::MissingHardware)?;
    for &sid in &dart_desc.sids[..dart_desc.sid_count as usize] {
        if (dart_desc.bypass_mask & (1u32 << sid)) == 0 {
            dart.enable_stream(sid)?;
        }
    }
    Ok((
        IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size),
        IovaAllocator::new(dart_desc.vm_base, dart_desc.vm_size),
    ))
}
