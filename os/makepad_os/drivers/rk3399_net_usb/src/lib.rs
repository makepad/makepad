//! RK3399 networking and USB host for the DHO900 board:
//!
//! - [`gmac`]: the Synopsys GMAC (0xfe30_0000) on RMII with a 50 MHz external reference clock,
//!   its Clause 22 PHY at MDIO address 0, and enhanced-descriptor TX/RX rings behind a
//!   raw-frame API.
//! - [`dwc3_xhci`]: the two DWC3 USB 3 controllers (0xfe80_0000 OTG, 0xfe90_0000 host; the front
//!   USB-A socket is on the host one) brought up in host mode, with xHCI reset, port power and a
//!   hot-plug detector; the USB stack proper is `makepad_os_core::xhci::Controller`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dwc3_xhci;
pub mod gmac;
pub mod mmio;

/// One RK3399 GPIO line: bank 0..4, index 0..31 (`A0` = 0, `B0` = 8, `C0` = 16, `D0` = 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pin {
    pub bank: u8,
    pub idx: u8,
}

impl Pin {
    pub const fn new(bank: u8, port: char, n: u8) -> Self {
        let p = match port {
            'A' => 0,
            'B' => 1,
            'C' => 2,
            'D' => 3,
            _ => panic!("GPIO port must be A..D"),
        };
        Self { bank, idx: p * 8 + n }
    }
}

pub trait GpioBus {
    fn set(&mut self, pin: Pin, high: bool);
}
