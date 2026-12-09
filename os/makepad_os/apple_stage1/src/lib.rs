#![cfg_attr(not(test), no_std)]

#[cfg(any(test, feature = "host-test"))]
pub mod adt;
#[cfg(any(test, feature = "host-test"))]
pub mod pmu_boot;
