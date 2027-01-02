//! Tiny `#![forbid(unsafe_code)]` partition table prober (GPT + backup fallback,
//! MBR + EBR chains, superfloppy, ISO-hybrid) and `<= 16 KiB` volume magic detector.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use fs_common::cache::is_valid_sector_size;
use fs_common::{BlockReader, FsError, FsKind};

pub mod gpt;
pub mod magic;
pub mod mbr;

pub use magic::probe_fs_kind;

pub const MAX_PARTITIONS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionTableKind {
    Gpt,
    Mbr,
    Superfloppy,
    IsoHybrid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbedPartition {
    pub index: u32, // 0 for superfloppy (/mnt/usbN); 1-based for GPT/MBR (/mnt/usbNp1..)
    pub start_lba: u64,
    pub sector_count: u64,
    pub mbr_type: u8, // 0 for GPT/superfloppy
    pub gpt_type_guid: [u8; 16],
    pub name: String, // GPT partition label if present
    pub fs_kind: FsKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskProbe {
    pub table_kind: PartitionTableKind,
    pub sector_size: u32,
    pub total_sectors: u64,
    pub partitions: Vec<ProbedPartition>,
}

/// The filesystem kind of one partition among others. A partition that cannot be read or
/// checked is listed as `Unknown`, so it does not hide its neighbours.
fn partition_kind(probed: Result<FsKind, FsError>) -> Result<FsKind, FsError> {
    match probed {
        Err(FsError::DeviceGone) => Err(FsError::DeviceGone),
        other => Ok(other.unwrap_or(FsKind::Unknown)),
    }
}

/// Scans a block device for GPT (primary + backup fallback), MBR (primary + EBR chain),
/// ISO-hybrid, or superfloppy volumes and identifies each partition's `FsKind`.
pub fn scan_disk<B: BlockReader>(dev: &mut B) -> Result<DiskProbe, FsError> {
    let sector_size = dev.sector_size();
    let total_sectors = dev.sector_count();
    if !is_valid_sector_size(sector_size)
        || total_sectors == 0
        || total_sectors.checked_mul(u64::from(sector_size)).is_none()
    {
        return Err(FsError::InvalidArg);
    }

    let mut lba0 = vec![0u8; sector_size as usize];
    dev.read_sectors(0, &mut lba0)?;

    // 1. GPT check (protective/hybrid MBR `0xEE`, or `"EFI PART"` at LBA 1 when not a superfloppy VBR).
    let has_ee = mbr::has_gpt_protective_entry(&lba0);
    let superfloppy_vbr = !has_ee && mbr::looks_like_superfloppy_vbr(&lba0, total_sectors);

    if has_ee || !superfloppy_vbr {
        if let Some(mut parts) = gpt::try_parse_gpt(dev, &lba0, has_ee)? {
            for p in &mut parts {
                let cached = (p.start_lba == 0).then_some(lba0.as_slice());
                p.fs_kind = partition_kind(magic::probe_fs_kind_cached(dev, p.start_lba, p.sector_count, cached, None))?;
            }
            return Ok(DiskProbe {
                table_kind: PartitionTableKind::Gpt,
                sector_size,
                total_sectors,
                partitions: parts,
            });
        }
    }

    // 2. Unambiguous superfloppy VBR at LBA 0 (exFAT / NTFS / FAT).
    if superfloppy_vbr {
        let fs_kind = magic::probe_fs_kind_cached(dev, 0, total_sectors, Some(&lba0), None)?;
        let partitions = if fs_kind != FsKind::Unknown {
            vec![ProbedPartition {
                index: 0,
                start_lba: 0,
                sector_count: total_sectors,
                mbr_type: 0,
                gpt_type_guid: [0; 16],
                name: String::new(),
                fs_kind,
            }]
        } else {
            Vec::new()
        };
        return Ok(DiskProbe {
            table_kind: PartitionTableKind::Superfloppy,
            sector_size,
            total_sectors,
            partitions,
        });
    }

    // 3. MBR (primary + extended EBR chain + ISO-hybrid).
    if let Some((table_kind, mut parts, cached_pvd)) = mbr::try_parse_mbr(dev, &lba0)? {
        for p in &mut parts {
            let cached0 = (p.start_lba == 0).then_some(lba0.as_slice());
            let cached_iso = (p.start_lba == 0).then_some(cached_pvd.as_deref()).flatten();
            p.fs_kind = partition_kind(magic::probe_fs_kind_cached(dev, p.start_lba, p.sector_count, cached0, cached_iso))?;
        }
        return Ok(DiskProbe {
            table_kind,
            sector_size,
            total_sectors,
            partitions: parts,
        });
    }

    // 4. Fallback superfloppy (partitionless ext2/3/4, raw ISO 9660, or unformatted/corrupt).
    let fs_kind = magic::probe_fs_kind_cached(dev, 0, total_sectors, Some(&lba0), None)?;
    let partitions = if fs_kind != FsKind::Unknown {
        vec![ProbedPartition {
            index: 0,
            start_lba: 0,
            sector_count: total_sectors,
            mbr_type: 0,
            gpt_type_guid: [0; 16],
            name: String::new(),
            fs_kind,
        }]
    } else {
        Vec::new()
    };
    Ok(DiskProbe {
        table_kind: PartitionTableKind::Superfloppy,
        sector_size,
        total_sectors,
        partitions,
    })
}
