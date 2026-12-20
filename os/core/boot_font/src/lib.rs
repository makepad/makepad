//! Four-bit glyph masks for the MakepadOS boot screen.
#![no_std]
#![forbid(unsafe_code)]

pub static ATLAS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/boot-font.bin"));
