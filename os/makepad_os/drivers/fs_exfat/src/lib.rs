#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod boot;
mod dir;
mod fs;
mod upcase;

pub use fs::ExFatFs;
