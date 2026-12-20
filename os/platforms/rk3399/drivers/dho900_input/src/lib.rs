//! DHO900 input devices: the FocalTech FT5422 touch controller (I2C2, address 0x38) and the
//! front-panel MCU on UART0 (keys, knobs, LEDs, power).
//!
//! Both produce typed events and translate them into `VirtioInputEvent`s, the evdev-style
//! events MakepadOS hands to applications. Hardware is reached through small seams
//! ([`I2cBus`], [`GpioBus`], [`UartBus`]) so the decoders run unchanged on the host tests.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod frontpanel;
pub mod ft5422;
pub mod uart;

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
    fn get(&mut self, pin: Pin) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I2cError {
    Nack,
    Bus,
}

/// An I2C master (7-bit addresses).
pub trait I2cBus {
    fn write(&mut self, addr: u8, data: &[u8]) -> Result<(), I2cError>;
    /// Write then repeated-start read.
    fn write_read(&mut self, addr: u8, wr: &[u8], rd: &mut [u8]) -> Result<(), I2cError>;
}

/// A byte stream with non-blocking reads and bounded writes.
pub trait UartBus {
    fn read(&mut self, buf: &mut [u8]) -> usize;
    /// Returns the bytes accepted before completion or a transmit stall.
    fn write(&mut self, data: &[u8]) -> usize;
}

pub use frontpanel::{FrontPanel, Key, Knob, Leds, PanelEvent};
pub use ft5422::{Ft5422, TouchEvent, TouchPoint};
