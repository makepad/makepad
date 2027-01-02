//! A USB 2.0 port as a device: Ethernet (CDC-ECM) and a serial port (CDC-ACM) over one cable, on a
//! Synopsys DWC3 controller. macOS and Linux need no driver for either.
//!
//! Written from the USB 2.0 and CDC 1.2 specifications with its ECM and PSTN subclasses,
//! `os/docs/hw/rk3566/rk3566-soc-io-map.md` (registers, DMA order) and
//! `os/docs/hw/rk3566/microduck-face-board-v1.md` (the port). Register fields, commands and TRBs
//! follow this repository's own RK3399 driver of the same core.
//!
//! The board powers the port, wires it for USB 2.0 alone and gives registers, a clock and one
//! piece of DMA memory. One thread owns [`UsbGadget`]; an interrupt handler needs only
//! [`dwc3::mask_events`]. `UsbGadget::exchange` fits the kernel's raw Ethernet rings.
//!
//! DOD budget:
//! - Layout: TRBs, buffers and events at fixed places of one DMA block; six flat ring states.
//! - Alloc/lock: none. The crate does not link `alloc`.
//! - Reuse: one copy between DMA memory and a queue; the longest frame fits one TRB.
//! - Forbid: a transfer per packet, waits on the data path, unbounded waits anywhere.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod cdc_acm;
pub mod cdc_ecm;
pub mod dwc3;
pub mod ep0;
pub mod gadget;
pub mod port_watch;
pub mod usb_desc;

#[cfg(test)]
mod tests;

pub use dwc3::{Error, GadgetDma, DMA_BYTES};
pub use gadget::{Queues, UsbGadget};
pub use port_watch::{News, PortReport, PortStatus, PortWatch};
pub use usb_desc::Identity;
