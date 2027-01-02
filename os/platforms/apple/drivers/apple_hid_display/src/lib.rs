//! Display and built-in input of Apple Silicon Macs (M1..M5).
//!
//! * [`simplefb`]: the framebuffer iBoot / m1n1 leave running (`simple-framebuffer`), in
//!   `x8r8g8b8`, `a8r8g8b8` or Apple's native 30-bit `x2r10g10b10`, drawn through a back
//!   buffer with damage tracking, plus a colour-bar and glyph self-test.
//! * [`dcp`]: the Display Coprocessor's AFK ring-buffer endpoint and EPIC message framing over
//!   RTKit, as a host-tested contract for the DCP bring-up.
//! * [`pcon`]: the t8132 HDMI converter's power and reset lines (SMC keys) and hot-plug pin.
//! * [`dp_route`], [`dp_link`]: DisplayPort over USB-C: the route of a Type-C port and the
//!   attach-to-detach order of its link, over traits (no ATC PHY register is known yet).
//! * [`agx`]: the AGX GPU generations G13..G17 and what each offers.
//! * [`spihid`]: the SPI-HID transport of the built-in keyboard and trackpad: 256-byte packets
//!   with CRC-16, message reassembly, and report decoding into `VirtioInputEvent`s.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod agx;
pub mod dcp;
pub mod dcplink;
pub mod dp_link;
pub mod dp_route;
pub mod dptx;
pub mod dptx_phy;
pub mod epic;
pub mod font;
pub mod iomfb;
pub mod pcon;
pub mod plist;
pub mod simplefb;
pub mod spihid;
pub mod splash;

pub use agx::{AgxDescriptor, AgxGen, AGX_TABLE};
pub use simplefb::{PixelFormat, Rect, SimpleFb};
pub use spihid::{SpiHid, SpiHidError};
