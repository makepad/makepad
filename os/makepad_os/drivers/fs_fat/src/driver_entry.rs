#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod bpb;
mod dir;
mod fat;
mod fs;
mod lfn;

use fs_common::FsKind;
use makepados_driver_api::report;
use makepados_fs_api::{register_fs, unregister_fs, PalBlockReader};

const KINDS: &[FsKind] = &[FsKind::Fat12, FsKind::Fat16, FsKind::Fat32];

pub fn driver_probe() -> u64 {
    if register_fs::<fs::FatFs<PalBlockReader>>(KINDS) {
        report(1)
    } else {
        unregister_fs(KINDS);
        // The driver manager treats an entry returning without a report as failed.
        0
    }
}

pub fn driver_remove() -> u64 {
    unregister_fs(KINDS);
    report(0)
}
