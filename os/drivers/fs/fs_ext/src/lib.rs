#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod blocks;
mod dir;
mod fs;
mod inode;
mod superblock;

pub use fs::ExtFs;
