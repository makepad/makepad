//! Broadcom BCM57762 Ethernet over a BAR0 mapping and coherent device-visible memory.
//!
//! The BCM57765-family standard RX ring uses BAR0 offset 0x2450 and accepts 1522-byte
//! frames. With little-endian descriptor word swapping, the 32-byte status block
//! carries the interrupt tag in the low byte of its second word.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod nic;
mod phy;
pub mod regs;
#[cfg(test)]
mod tests;

pub use makepad_os_core::net_proto::{NetDevice, NetLink};
use makepad_os_core::{
    drv::{Clock, DmaAlloc, Mmio},
    hal::HalError,
};
pub use nic::{halt, Bcm57762};
pub use regs::{RxBd, StatusBlock, StatusSnapshot, TxBd};

pub const PCI_VENDOR_BROADCOM: u16 = 0x14e4;
pub const PCI_DEV_BCM57762: u16 = 0x1682;
pub const MIN_BAR0_LEN: u64 = 0x1_0000;
pub const PHY_ADDR: u8 = 1;
pub const RING_LEN: usize = 512;
pub const BUF_LEN: usize = 2048;
pub const RX_MAX_FRAME: u32 = 1522;
pub const CRC_LEN: usize = 4;

pub fn driver_probe<M: Mmio, A: DmaAlloc>(
    mmio: M, dma: &mut A, clock: &impl Clock, adt_mac: Option<[u8; 6]>,
) -> Result<Bcm57762<M, A::Buf>, HalError> {
    Bcm57762::start(mmio, dma, clock, adt_mac)
}

/// Waits only during bring-up, link management and shutdown.
fn settle(clock: &impl Clock, ns: u64) {
    let start = clock.now_ns();
    loop {
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= ns {
            break;
        }
        clock.wait(ns - elapsed);
    }
}

fn wait_until(clock: &impl Clock, timeout_ns: u64, step_ns: u64, mut done: impl FnMut() -> bool) -> Result<(), HalError> {
    let start = clock.now_ns();
    while !done() {
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return Err(HalError::Io);
        }
        clock.wait(step_ns);
    }
    Ok(())
}
