//! RK3399 PCIe root complex and Xilinx XDMA (PG195) driver for MakepadOS.
//!
//! Two layers, both written against `makepad_os_core::drv::{Mmio, DmaMem, Clock}` so the same
//! code runs on the board (kernel `makepad_os_core::drv::PhysMmio`/`MmioBar`) and in host tests
//! (mock hardware):
//!
//! - [`pcie_rc`]: PHY, resets, PERST#, link training (Gen2 x2 with the DHO900 FPGA), the outbound
//!   and inbound address translation, enumeration of `0000:01:00.0` and BAR assignment, and a
//!   teardown that leaves the bus quiet before the FPGA is rebooted.
//! - [`xdma`]: the XDMA scatter-gather engine on BAR0 (descriptor rings, C2H stream write-back,
//!   transfers split into 4 MiB descriptors, poll or IRQ completion) and [`xdma::Bar1Bus`], the
//!   32-bit register window of the FPGA on BAR1.
//!
//! Memory rule: the RK3399's PCIe is not cache coherent. Every `DmaMem` handed to this crate must be
//! mapped non-cacheable (the kernel's `dma_alloc` does that), so no cache maintenance happens here.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod mmio;
pub mod pcie_rc;
pub mod xdma;

pub use pcie_rc::{EndpointBars, LinkInfo, PcieBoard, PcieError, PcieRc, PcieResets};
pub use xdma::{Bar1Bus, C2hWriteback, Completion, DmaRing, Xdma, XdmaDesc, XdmaError};
