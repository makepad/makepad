//! Clean-room Apple Silicon `SCALER0` hardware color-space converter & scaler driver foundation (`M1..M5`).
//!
//! Written strictly against the factual Stage-A hardware specification in
//! `docs/hw-specs/apple-m4-ave-avd.md`:
//! - [`regs`]: PMGR `MSR -> MSR_ASE_CORE` power-domain bring-up, `ARST` hard reset
//!   (`function-device_reset`), FPAG clock-protection slice, and `dart-scaler` dual-SID
//!   (`0=pixel`, `1=piodma`) setup;
//! - [`scaler`]: Q12 fixed-point BT.601 / BT.709 / BT.2020 CSC matrices (RGB <-> YCbCr),
//!   BGRA/RGBX/NV12/P010 surface validation, PIODMA descriptor ring, and [`ScalerDriver`] lifecycle.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod apiodma;
pub mod regs;
pub mod scaler;

pub use apiodma::{
    build_bgra_to_nv12_cmdlist, encode_piodma_go, encode_piodma_write_hdr, idle_scaler_fabric,
    init_scaler_hw, kick_piodma_frame, q10_22_ratio, submit_piodma_frame, wait_piodma_frame,
    ApiOdmaCmdBuilder, SCALER_RATIO_ONE,
};
pub use regs::{init_scaler_dart, power_down_scaler, power_up_and_reset_scaler, ScalerError, ScalerStreamRole};
pub use scaler::{
    ColorRange, ColorSpace, CscMatrix3x4, ScalerDriver, ScalerDriverState, ScalerJob,
    ScalerPixelFormat, ScalerRect, ScalerSurface,
};
