//! Shared Apple Silicon boot and hardware contracts.
#![no_std]

#[cfg(test)]
extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod apple_adt;
pub mod apple_boot_args;
pub mod apple_dart;
pub mod apple_dwc3;
pub mod apple_handoff;
pub mod apple_hv_s2;
pub mod apple_log;
pub mod apple_macho;
pub mod apple_magic;
pub mod apple_pcie_adt;
pub mod apple_pmgr;
pub mod apple_pmp;
pub mod apple_silicon;
#[cfg(target_has_atomic = "64")]
pub mod apple_trace;
pub mod hv_wire;
pub mod xnu_patch;
pub mod video_handoff;
