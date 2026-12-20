//! Exercise the same register drivers as the freestanding kernel on a host.
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod affinity;
pub mod crash_ring;
pub mod fb_console;
pub mod gic;
pub mod mailbox;
pub mod memory;
pub mod pm_wdog;
pub mod sdhci;
pub mod uart_pl011;
