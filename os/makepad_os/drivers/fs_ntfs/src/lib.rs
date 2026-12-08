//! Read-only NTFS driver for MakepadOS: 100% safe Rust, compiled on demand under the Relax JIT.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod attr;
pub mod boot;
pub mod fs;
pub mod index;
pub mod mft;

pub use fs::NtfsFs;
