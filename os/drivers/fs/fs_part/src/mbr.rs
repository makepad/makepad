//! MBR primary + extended EBR chain parser, superfloppy VBR disambiguator, and ISO-hybrid detector.
#![forbid(unsafe_code)]

use crate::magic;
use crate::{PartitionTableKind, ProbedPartition, MAX_PARTITIONS};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::read_u32_le;
use fs_common::{BlockReader, FsError, FsKind};

const MBR_RECORDS_AT: usize = 446;
const MBR_RECORD_LEN: usize = 16;
const MBR_SIG_AT: usize = 510;
const MBR_TYPE_PROTECTIVE: u8 = 0xEE;
const MAX_EBR_CHAIN: usize = 60;

#[derive(Clone, Copy)]
struct MbrEntry {
    status: u8,
    part_type: u8,
    lba_start: u32,
    lba_count: u32,
}

fn read_mbr_entries(sector: &[u8]) -> Option<[MbrEntry; 4]> {
    if sector.len() < 512 || sector[MBR_SIG_AT] != 0x55 || sector[MBR_SIG_AT + 1] != 0xAA {
        return None;
    }
    let mut entries = [MbrEntry {
        status: 0,
        part_type: 0,
        lba_start: 0,
        lba_count: 0,
    }; 4];
    for (i, slot) in entries.iter_mut().enumerate() {
        let base = MBR_RECORDS_AT + i * MBR_RECORD_LEN;
        *slot = MbrEntry {
            status: sector[base],
            part_type: sector[base + 4],
            lba_start: read_u32_le(sector, base + 8).ok()?,
            lba_count: read_u32_le(sector, base + 12).ok()?,
        };
    }
    Some(entries)
}

fn is_extended_type(t: u8) -> bool {
    matches!(t, 0x05 | 0x0F | 0x85)
}

fn entry_is_zero(sector: &[u8], i: usize) -> bool {
    let base = MBR_RECORDS_AT + i * MBR_RECORD_LEN;
    sector[base..base + MBR_RECORD_LEN].iter().all(|&b| b == 0)
}

/// Returns true if LBA 0 has an MBR signature (`0x55AA`) and any primary entry with type `0xEE`.
pub fn has_gpt_protective_entry(lba0: &[u8]) -> bool {
    let Some(entries) = read_mbr_entries(lba0) else {
        return false;
    };
    entries.iter().any(|e| e.part_type == MBR_TYPE_PROTECTIVE)
}

/// Quick structural check: whether LBA 0 holds valid non-overlapping MBR primary partitions
/// (excluding `lba_start == 0` ISO-hybrid entries).
fn has_valid_non_overlapping_mbr(lba0: &[u8], total_sectors: u64) -> bool {
    let Some(entries) = read_mbr_entries(lba0) else {
        return false;
    };
    let mut spans: Vec<(u64, u64)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if entry_is_zero(lba0, i) {
            continue;
        }
        if e.status != 0x00 && e.status != 0x80 {
            return false;
        }
        if e.part_type == 0 || e.part_type == MBR_TYPE_PROTECTIVE {
            continue;
        }
        if e.lba_start == 0 || e.lba_count == 0 {
            return false;
        }
        let Some(end) = u64::from(e.lba_start).checked_add(u64::from(e.lba_count)) else {
            return false;
        };
        if end > total_sectors {
            return false;
        }
        if !is_extended_type(e.part_type) {
            let start = u64::from(e.lba_start);
            if spans.iter().any(|&(a, b)| start < b && a < end) {
                return false;
            }
            spans.push((start, end));
        }
    }
    !spans.is_empty()
}

/// Tests whether LBA 0 is an unambiguous partitionless superfloppy VBR (exFAT, NTFS, or FAT).
pub fn looks_like_superfloppy_vbr(lba0: &[u8], disk_sectors: u64) -> bool {
    if lba0.len() < 512 || lba0[MBR_SIG_AT] != 0x55 || lba0[MBR_SIG_AT + 1] != 0xAA {
        return false;
    }
    if magic::is_valid_exfat_vbr(lba0) {
        return true;
    }
    if magic::is_valid_ntfs_bpb(lba0) {
        return true;
    }
    if let Some((_, tot_sec)) = magic::parse_fat_bpb(lba0, false) {
        if tot_sec <= disk_sectors {
            let has_fat_sig = &lba0[54..57] == b"FAT" || &lba0[82..85] == b"FAT";
            let valid_mbr = has_valid_non_overlapping_mbr(lba0, disk_sectors);
            if !valid_mbr && (has_fat_sig || !entries_all_plausible_mbr(lba0, disk_sectors)) {
                return true;
            }
        }
    }
    false
}

fn entries_all_plausible_mbr(lba0: &[u8], total_sectors: u64) -> bool {
    let Some(entries) = read_mbr_entries(lba0) else {
        return false;
    };
    let mut found = false;
    for (i, e) in entries.iter().enumerate() {
        if entry_is_zero(lba0, i) {
            continue;
        }
        if (e.status != 0x00 && e.status != 0x80) || e.part_type == 0 {
            return false;
        }
        let end = u64::from(e.lba_start).checked_add(u64::from(e.lba_count));
        if e.lba_count == 0 || end.is_none_or(|x| x > total_sectors) {
            return false;
        }
        found = true;
    }
    found
}

/// Parses MBR primary partitions, walks at most one extended EBR chain with cycle detection,
/// and detects ISO-hybrid (`start_lba == 0` with ISO 9660 `"CD001"` at offset 32768).
pub fn try_parse_mbr<B: BlockReader>(
    dev: &mut B,
    lba0: &[u8],
) -> Result<Option<(PartitionTableKind, Vec<ProbedPartition>, Option<Vec<u8>>)>, FsError> {
    let Some(entries) = read_mbr_entries(lba0) else {
        return Ok(None);
    };
    let total_sectors = dev.sector_count();
    let ss = dev.sector_size() as usize;

    let mut partitions: Vec<ProbedPartition> = Vec::new();
    let mut non_ext_spans: Vec<(u64, u64)> = Vec::new();
    let mut extended: Option<(u64, u64)> = None;
    let mut is_isohybrid = false;
    let mut cached_pvd: Option<Vec<u8>> = None;

    for (i, e) in entries.iter().enumerate() {
        if entry_is_zero(lba0, i) {
            continue;
        }
        if e.status != 0x00 && e.status != 0x80 {
            return Ok(None);
        }
        if e.part_type == 0 || e.part_type == MBR_TYPE_PROTECTIVE {
            continue;
        }
        if e.lba_count == 0 {
            return Ok(None);
        }
        let start = u64::from(e.lba_start);
        let count = u64::from(e.lba_count);
        let Some(end) = start.checked_add(count) else {
            return Ok(None);
        };
        if end > total_sectors {
            return Ok(None);
        }

        if start == 0 {
            if is_extended_type(e.part_type) {
                return Ok(None);
            }
            if cached_pvd.is_none() {
                cached_pvd = match magic::read_iso9660_pvd_at(dev, 0, count) {
                    Ok(pvd) => pvd,
                    Err(FsError::DeviceGone) => return Err(FsError::DeviceGone),
                    // Unproven, so not listed. The other entries stand on their own.
                    Err(_) => continue,
                };
            }
            if cached_pvd.is_none() {
                return Ok(None);
            }
            is_isohybrid = true;
        }

        if is_extended_type(e.part_type) {
            if extended.is_none() {
                extended = Some((start, end));
            }
        } else {
            // In ISO-hybrid disks, partition 1 covers [0..end) and partition 2 (EFI FAT) often
            // sits inside the ISO image; still reject overlapping regular MBR partitions.
            if start != 0 {
                if non_ext_spans.iter().any(|&(a, b)| a != 0 && start < b && a < end) {
                    return Ok(None);
                }
            }
            non_ext_spans.push((start, end));
            if partitions.len() < MAX_PARTITIONS {
                partitions.push(ProbedPartition {
                    index: (i as u32) + 1,
                    start_lba: start,
                    sector_count: count,
                    mbr_type: e.part_type,
                    gpt_type_guid: [0; 16],
                    name: String::new(),
                    fs_kind: FsKind::Unknown,
                });
            }
        }
    }

    if let Some((ext_base, ext_end)) = extended {
        let mut cur = ext_base;
        let mut visited: Vec<u64> = Vec::new();
        let mut logical_idx: u32 = 5;
        let mut ebr_buf = vec![0u8; ss];

        for _ in 0..MAX_EBR_CHAIN {
            if visited.contains(&cur) || cur < ext_base || cur >= ext_end {
                break;
            }
            visited.push(cur);
            match dev.read_sectors(cur, &mut ebr_buf) {
                Ok(()) => {}
                Err(FsError::DeviceGone) => return Err(FsError::DeviceGone),
                // The rest of the chain is lost, what was found is not.
                Err(_) => break,
            }
            let Some(ebr_entries) = read_mbr_entries(&ebr_buf) else {
                break;
            };

            let e0 = ebr_entries[0];
            if e0.part_type != 0 && !is_extended_type(e0.part_type) && e0.lba_start > 0 && e0.lba_count > 0 {
                if let Some(p_start) = cur.checked_add(u64::from(e0.lba_start)) {
                    if let Some(p_end) = p_start.checked_add(u64::from(e0.lba_count)) {
                        if p_start >= ext_base && p_end <= ext_end && partitions.len() < MAX_PARTITIONS {
                            partitions.push(ProbedPartition {
                                index: logical_idx,
                                start_lba: p_start,
                                sector_count: u64::from(e0.lba_count),
                                mbr_type: e0.part_type,
                                gpt_type_guid: [0; 16],
                                name: String::new(),
                                fs_kind: FsKind::Unknown,
                            });
                            logical_idx += 1;
                        }
                    }
                }
            }

            let e1 = ebr_entries[1];
            if is_extended_type(e1.part_type) && e1.lba_count > 0 {
                let Some(next) = ext_base.checked_add(u64::from(e1.lba_start)) else {
                    break;
                };
                if next < ext_base || next >= ext_end || visited.contains(&next) {
                    break;
                }
                cur = next;
            } else {
                break;
            }
        }
    }

    if partitions.is_empty() {
        return Ok(None);
    }

    let kind = if is_isohybrid {
        PartitionTableKind::IsoHybrid
    } else {
        PartitionTableKind::Mbr
    };
    Ok(Some((kind, partitions, cached_pvd)))
}
