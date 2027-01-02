//! The heap upkeep and the looks at app-main, on a clock of the test's own and without a kernel.
#![cfg(feature = "relax")]
pub use makepad_os_core::abi::KernelPalTable;
#[path = "../src/perf_telemetry.rs"]
pub mod perf_telemetry;
#[path = "../src/ui_watchdog.rs"]
pub mod ui_watchdog;

#[cfg(makepad_os)]
#[path = "support/entropy.rs"]
mod entropy;
#[cfg(makepad_os)]
#[path = "support/code_pal.rs"]
mod code_pal;
