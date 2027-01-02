//! Raspberry Pi 5 I/O. See docs/hw-specs/rpi5-{bcm2712-soc,rp1-io}.md.
//!
//! The board owns the Device mappings, clock and physical DMA pool. Use
//! NormalNcDma for shared rings and contexts. Give each indexed root port
//! to one owner and quiesce bus masters before handing memory back.
#![no_std]
#![deny(unsafe_code)]

#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod bringup;
pub mod dma;
pub mod gem_eth;
pub mod gpio_clk;
pub mod msix;
pub mod net;
pub mod pcie;
pub mod pcie_nvme;
pub mod phy_bcm54213;
pub mod rp1;
pub mod rp1_xhci;

#[cfg(test)]
mod mock;

/// Complete posted CPU accesses before handing a register or descriptor to a device.
#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[inline]
fn dsb() {
    // SAFETY: a full-system barrier takes no operands and preserves registers and flags.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline]
fn dsb() {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

fn wait_ns(clock: &impl makepad_os_core::drv::Clock, ns: u64) {
    let start = clock.now_ns();
    loop {
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= ns {
            return;
        }
        clock.wait(ns - elapsed);
    }
}
