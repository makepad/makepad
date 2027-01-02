//! Audio of Apple Silicon Macs.
//!
//! * [`protect`]: the speaker protection state machine: when an internal speaker may make a
//!   sound, how loud, and what mutes it.
//!
//! Written from the contract in `docs/hw-specs/apple-m1-m6-hardware-paper.md` (1.2 and 11.2).
//! Nothing here touches an amplifier, and no board values are included: they are all unknown
//! until measured, so no internal speaker can be enabled with this crate alone.
//!
//! The crate does not link `alloc`, so no path in it can allocate.
#![no_std]
#![forbid(unsafe_code)]

pub mod protect;
