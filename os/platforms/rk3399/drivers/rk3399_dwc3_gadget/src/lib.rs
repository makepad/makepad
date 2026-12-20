//! USB 2 peripheral functions for the rear OTG controller.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod descriptors;
pub mod dwc3_dev;
pub mod gadget;
pub mod telemetry;
pub mod usb2;
mod virtual_host;
pub use virtual_host::VirtualHostSim;

#[cfg(test)]
mod tests;
