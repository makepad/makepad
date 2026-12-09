//! RK3399 display path for the DHO900 board: the two video output processors (VOP), the MIPI-DSI
//! host with its D-PHY and the board's 1024x600 JD9365 panel, the HDMI transmitter, and the
//! Mali-T860's power-up; [`multi_head`] runs the LCD (VOPL) and HDMI (VOPB) heads together.
//!
//! Every module talks to hardware through `makepad_os_core::drv::{Mmio, Clock}` and, for the
//! panel's GPIO and PWM lines, the [`board::DisplayBoard`] seam; the host tests run each block
//! against a register simulator.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod board;
pub mod hdmi;
pub mod mali_t860;
pub mod mipi_dsi;
pub mod mmio;
pub mod multi_head;
pub mod vop;

pub use board::{DisplayBoard, Pin, Timing};
pub use mmio::hiword;
