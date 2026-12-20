#![cfg_attr(not(any(test, feature = "cli")), no_std)]
#![forbid(unsafe_code)]

//! MPFS v1. A mount owns the device. Mutations are visible immediately on
//! that mount, durable together at commit_txg, and discarded on unmount.
//! After an ambiguous barrier failure, reopen the device and mount again.
extern crate alloc;

#[cfg(any(test, feature = "cli"))]
pub mod accessor;
#[cfg(test)]
mod accessor_tests;
#[path = "alloc.rs"]
mod space;
mod btree;
mod format;
mod fs;
pub mod fsck;
#[cfg(test)]
mod tests;

pub use format::{Block, Superblock, BLOCK_SIZE};
pub use fs::{DirEntry, FileType, Inode, Rename, Snapshot, StatFs, ROOT, INLINE_LIMIT};

use alloc::{collections::BTreeMap, sync::Arc};
use btree::{Clean, Node};
use space::Space;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io, Corrupt, Invalid, NotFound, Exists, NoSpace, TooLarge,
    NotDirectory, IsDirectory, NotEmpty, Busy, NeedsRemount,
}

/// Block numbers count 4096-byte blocks relative to the volume. A successful
/// flush makes all preceding writes durable, including after power loss.
pub trait MpfsBlockDevice {
    fn block_count(&self) -> u64;
    fn read_block(&mut self, block: u64, out: &mut Block) -> Result<()>;
    fn write_block(&mut self, block: u64, data: &Block) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

impl<D: MpfsBlockDevice + ?Sized> MpfsBlockDevice for &mut D {
    fn block_count(&self) -> u64 { (**self).block_count() }
    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<()> { (**self).read_block(b, out) }
    fn write_block(&mut self, b: u64, data: &Block) -> Result<()> { (**self).write_block(b, data) }
    fn flush(&mut self) -> Result<()> { (**self).flush() }
}

pub struct Mpfs<D> {
    dev: D,
    sb: Superblock,
    space: Option<Space>,
    dirty: BTreeMap<u64, Arc<Node>>,
    clean: Clean,
    open: BTreeMap<u64, u32>,
    dir_cursor: Option<(u64, u64, alloc::string::String)>,
    reclaim: bool,
    poisoned: bool,
}
