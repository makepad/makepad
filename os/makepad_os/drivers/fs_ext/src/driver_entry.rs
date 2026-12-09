#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod blocks;
mod dir;
mod fs;
mod inode;
mod superblock;

use fs_common::FsKind;
use makepados_fs_api::{register_fs, unregister_fs, PalBlockReader};

const KINDS: &[FsKind] = &[FsKind::Ext2, FsKind::Ext3, FsKind::Ext4];

pub fn driver_probe() -> u64 {
    if register_fs::<fs::ExtFs<PalBlockReader>>(KINDS) {
        makepados_driver_api::report(1)
    } else {
        unregister_fs(KINDS);
        0
    }
}

pub fn driver_remove() -> u64 {
    unregister_fs(KINDS);
    makepados_driver_api::report(1)
}
