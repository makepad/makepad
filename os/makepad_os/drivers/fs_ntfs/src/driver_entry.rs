//! Relax JIT root of the NTFS driver: registers `NtfsFs` with `makepados_fs_api`.
#![forbid(unsafe_code)]
extern crate alloc;

pub mod attr;
pub mod boot;
pub mod fs;
pub mod index;
pub mod mft;

use fs_common::FsKind;
use makepados_fs_api::{register_fs, unregister_fs, PalBlockReader};

const KINDS: &[FsKind] = &[FsKind::Ntfs];

pub fn driver_probe() -> u64 {
    u64::from(register_fs::<fs::NtfsFs<PalBlockReader>>(KINDS))
}

pub fn driver_remove() -> u64 {
    unregister_fs(KINDS);
    0
}
