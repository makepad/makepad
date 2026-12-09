//! Volume magic detection table (`<= 8 KiB` per partition; `<= 16 KiB` total disk probe I/O).
#![forbid(unsafe_code)]

use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{read_u16_le, read_u32_le, read_u64_le};
use fs_common::cache::is_valid_sector_size;
use fs_common::{BlockReader, FsError, FsKind};

const REGION_A_MAX: usize = 4096;
const ISO_PVD_OFFSET: u64 = 32_768;
const ISO_PVD_LEN: usize = 4096;

/// Validates an exFAT boot sector at bytes `0..512`.
pub fn is_valid_exfat_vbr(sec0: &[u8]) -> bool {
    if sec0.len() < 512 || sec0[510] != 0x55 || sec0[511] != 0xAA {
        return false;
    }
    if &sec0[3..11] != b"EXFAT   " {
        return false;
    }
    if !sec0[11..64].iter().all(|&b| b == 0) {
        return false;
    }
    let bps_shift = sec0[108];
    let spc_shift = sec0[109];
    let num_fats = sec0[110];
    (9..=12).contains(&bps_shift) && spc_shift <= 25 - bps_shift && (1..=2).contains(&num_fats)
}

/// Validates an NTFS boot sector at bytes `0..512` (returns `false` for BitLocker `"-FVE-FS-"`).
pub fn is_valid_ntfs_bpb(sec0: &[u8]) -> bool {
    if sec0.len() < 512 || sec0[510] != 0x55 || sec0[511] != 0xAA {
        return false;
    }
    if &sec0[3..11] != b"NTFS    " {
        return false;
    }
    let Ok(bps) = read_u16_le(sec0, 11) else {
        return false;
    };
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return false;
    }
    let spc = sec0[13];
    let valid_spc = (spc != 0 && spc.is_power_of_two() && spc <= 128) || (244..=255).contains(&spc);
    if !valid_spc {
        return false;
    }
    let Ok(total_sectors) = read_u64_le(sec0, 40) else {
        return false;
    };
    let Ok(mft_lcn) = read_u64_le(sec0, 48) else {
        return false;
    };
    total_sectors > 0 && mft_lcn > 0
}

/// Parses a FAT12/FAT16/FAT32 BPB and returns `(FsKind, tot_sec)`.
/// When `has_ext_magic` is true, requires an explicit `"FAT"` signature at offset 54 or 82
/// so a stale ext4 superblock at offset 1080 never shadows a reformatted FAT volume.
pub fn parse_fat_bpb(sec0: &[u8], has_ext_magic: bool) -> Option<(FsKind, u64)> {
    if sec0.len() < 512 || sec0[510] != 0x55 || sec0[511] != 0xAA {
        return None;
    }
    let valid_jump = (sec0[0] == 0xEB && sec0[2] == 0x90) || sec0[0] == 0xE9;
    if !valid_jump {
        return None;
    }
    let bps = read_u16_le(sec0, 11).ok()?;
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return None;
    }
    let spc = sec0[13];
    if spc == 0 || !spc.is_power_of_two() || spc > 128 {
        return None;
    }
    let reserved = read_u16_le(sec0, 14).ok()?;
    let num_fats = sec0[16];
    if reserved == 0 || !(1..=2).contains(&num_fats) {
        return None;
    }
    let root_entries = read_u16_le(sec0, 17).ok()?;
    let tot_sec16 = read_u16_le(sec0, 19).ok()?;
    let fat_sz16 = read_u16_le(sec0, 22).ok()?;
    let tot_sec32 = read_u32_le(sec0, 32).ok()?;
    let fat_sz32 = read_u32_le(sec0, 36).ok()?;

    let tot_sec = if tot_sec16 != 0 {
        u64::from(tot_sec16)
    } else {
        u64::from(tot_sec32)
    };
    let fat_sz = if fat_sz16 != 0 {
        u64::from(fat_sz16)
    } else {
        u64::from(fat_sz32)
    };
    if tot_sec == 0 || fat_sz == 0 {
        return None;
    }

    let has_fat_sig = &sec0[54..57] == b"FAT" || &sec0[82..85] == b"FAT";
    if has_ext_magic && !has_fat_sig {
        return None;
    }

    let bps_u64 = u64::from(bps);
    let root_dir_sectors = u64::from(root_entries)
        .checked_mul(32)?
        .checked_add(bps_u64 - 1)?
        / bps_u64;
    let first_data = u64::from(reserved)
        .checked_add(u64::from(num_fats).checked_mul(fat_sz)?)?
        .checked_add(root_dir_sectors)?;
    if first_data >= tot_sec {
        return None;
    }
    let data_sectors = tot_sec - first_data;
    let count_of_clusters = data_sectors / u64::from(spc);

    let kind = if count_of_clusters < 4085 {
        if fat_sz16 == 0 {
            return None;
        }
        FsKind::Fat12
    } else if count_of_clusters < 65_525 {
        if fat_sz16 == 0 {
            return None;
        }
        FsKind::Fat16
    } else {
        let root_cluster = read_u32_le(sec0, 44).ok()?;
        if root_entries != 0 || fat_sz16 != 0 || root_cluster < 2 {
            return None;
        }
        FsKind::Fat32
    };
    Some((kind, tot_sec))
}

/// Validates an ext2/ext3/ext4 superblock at `region_a[1024..2048]`.
fn parse_ext_superblock(region_a: &[u8]) -> Option<FsKind> {
    if region_a.len() < 2048 {
        return None;
    }
    let sb = &region_a[1024..2048];
    if read_u16_le(sb, 0x38).ok()? != 0xEF53 {
        return None;
    }
    let blocks_lo = read_u32_le(sb, 0x04).ok()?;
    let log_block_size = read_u32_le(sb, 0x18).ok()?;
    let blocks_per_group = read_u32_le(sb, 0x20).ok()?;
    let inodes_per_group = read_u32_le(sb, 0x28).ok()?;
    if log_block_size > 6 || blocks_per_group == 0 || inodes_per_group == 0 {
        return None;
    }
    let compat = read_u32_le(sb, 0x5C).ok()?;
    let incompat = read_u32_le(sb, 0x60).ok()?;
    let ro_compat = read_u32_le(sb, 0x64).ok()?;
    let blocks_hi = if incompat & 0x0080 != 0 {
        read_u32_le(sb, 0x150).ok()?
    } else {
        0
    };
    let blocks_count = u64::from(blocks_lo) | (u64::from(blocks_hi) << 32);
    if blocks_count == 0 {
        return None;
    }

    if (incompat & 0x02C0) != 0 || (ro_compat & 0x0478) != 0 {
        Some(FsKind::Ext4)
    } else if (compat & 0x0004) != 0 {
        Some(FsKind::Ext3)
    } else {
        Some(FsKind::Ext2)
    }
}

/// Validates an ISO 9660 Primary Volume Descriptor at offset 0 of `pvd`.
pub fn is_valid_iso9660_pvd(pvd: &[u8]) -> bool {
    if pvd.len() < 132 {
        return false;
    }
    if pvd[0] != 1 || &pvd[1..6] != b"CD001" || pvd[6] != 1 {
        return false;
    }
    let Ok(lbs) = read_u16_le(pvd, 128) else {
        return false;
    };
    (512..=4096).contains(&lbs) && lbs.is_power_of_two()
}

/// Reads 4 KiB at byte offset `32768` within partition `[start_lba .. start_lba + sector_count)`
/// and returns `Some(buf)` if it holds a valid ISO 9660 Primary Volume Descriptor.
pub fn read_iso9660_pvd_at<B: BlockReader>(
    dev: &mut B,
    start_lba: u64,
    sector_count: u64,
) -> Result<Option<Vec<u8>>, FsError> {
    let ss = u64::from(dev.sector_size());
    let Some(volume_bytes) = sector_count.checked_mul(ss) else {
        return Err(FsError::InvalidArg);
    };
    if volume_bytes < ISO_PVD_OFFSET + ISO_PVD_LEN as u64 {
        return Ok(None);
    }
    let pvd_lba = start_lba
        .checked_add(ISO_PVD_OFFSET / ss)
        .ok_or(FsError::InvalidArg)?;
    let mut pvd = vec![0u8; ISO_PVD_LEN];
    dev.read_sectors(pvd_lba, &mut pvd)?;
    if is_valid_iso9660_pvd(&pvd) {
        Ok(Some(pvd))
    } else {
        Ok(None)
    }
}

/// Probes the filesystem kind of partition `[start_lba .. start_lba + sector_count)`.
/// Reads at most 4 KiB (FAT/exFAT/ext/NTFS) or 8 KiB (ISO 9660).
pub fn probe_fs_kind<B: BlockReader>(
    dev: &mut B,
    start_lba: u64,
    sector_count: u64,
) -> Result<FsKind, FsError> {
    probe_fs_kind_cached(dev, start_lba, sector_count, None, None)
}

/// Like [`probe_fs_kind`], optionally reusing already-read LBA 0 and/or ISO 9660 PVD bytes
/// so whole-disk probing never reads the same sector twice.
pub(crate) fn probe_fs_kind_cached<B: BlockReader>(
    dev: &mut B,
    start_lba: u64,
    sector_count: u64,
    cached_lba0: Option<&[u8]>,
    cached_pvd: Option<&[u8]>,
) -> Result<FsKind, FsError> {
    let ss = dev.sector_size();
    if !is_valid_sector_size(ss) || sector_count == 0 {
        return Err(FsError::InvalidArg);
    }
    let ss_u64 = u64::from(ss);
    let ss_usize = ss as usize;
    let volume_bytes = sector_count.checked_mul(ss_u64).ok_or(FsError::InvalidArg)?;
    let end_lba = start_lba.checked_add(sector_count).ok_or(FsError::InvalidArg)?;
    if end_lba > dev.sector_count() {
        return Err(FsError::InvalidArg);
    }

    // Region A: first min(4096, volume_bytes) bytes.
    let reg_a_len = (volume_bytes.min(REGION_A_MAX as u64)) as usize;
    let mut reg_a = vec![0u8; reg_a_len];
    if let Some(lba0) = cached_lba0.filter(|b| b.len() == ss_usize && ss_usize <= reg_a_len) {
        reg_a[..ss_usize].copy_from_slice(lba0);
        if reg_a_len > ss_usize {
            dev.read_sectors(start_lba + 1, &mut reg_a[ss_usize..])?;
        }
    } else {
        dev.read_sectors(start_lba, &mut reg_a)?;
    }

    // Priority 1: exFAT
    if is_valid_exfat_vbr(&reg_a) {
        return Ok(FsKind::ExFat);
    }

    // Priority 2: BitLocker (skip cleanly as Unknown) or NTFS
    if reg_a.len() >= 512 && &reg_a[3..11] == b"-FVE-FS-" {
        return Ok(FsKind::Unknown);
    }
    if is_valid_ntfs_bpb(&reg_a) {
        return Ok(FsKind::Ntfs);
    }

    // Priority 3: FAT12 / FAT16 / FAT32 (with stale-ext4 disambiguation)
    let has_ext_magic = reg_a.len() >= 1024 + 0x3A
        && reg_a[1024 + 0x38] == 0x53
        && reg_a[1024 + 0x39] == 0xEF;
    if let Some((fat_kind, _)) = parse_fat_bpb(&reg_a, has_ext_magic) {
        return Ok(fat_kind);
    }

    // Priority 4: ext2 / ext3 / ext4
    if let Some(ext_kind) = parse_ext_superblock(&reg_a) {
        return Ok(ext_kind);
    }

    // Priority 5: ISO 9660 at offset 32768 (Region B)
    if let Some(pvd) = cached_pvd {
        if is_valid_iso9660_pvd(pvd) {
            return Ok(FsKind::Iso9660);
        }
    } else if read_iso9660_pvd_at(dev, start_lba, sector_count)?.is_some() {
        return Ok(FsKind::Iso9660);
    }

    // Priority 6: Unknown / unformatted
    Ok(FsKind::Unknown)
}
