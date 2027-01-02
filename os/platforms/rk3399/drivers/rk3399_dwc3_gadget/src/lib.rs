//! USB 2 peripheral functions for the rear OTG controller.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod audio_monitor;
pub mod audio_tap;
pub mod descriptors;
pub mod dwc3_dev;
pub mod front_sim;
pub mod gadget;
pub mod otg0;
pub mod passthrough;
pub mod port;
pub mod simulator;
pub mod telemetry;
pub mod usb2;
mod virtual_host;
pub use virtual_host::{Peripheral, VirtualHostSim};

#[cfg(test)]
mod tests;
