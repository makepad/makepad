//! Operational policy as pure functions of published state: no hardware access, no locks, no
//! allocation. Kernels feed them snapshots and act on their decisions.
#![forbid(unsafe_code)]

pub mod boot_generation;
pub mod health;
