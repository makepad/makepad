#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod bpb;
mod dir;
mod fat;
mod fs;
mod lfn;

pub use fs::FatFs;
