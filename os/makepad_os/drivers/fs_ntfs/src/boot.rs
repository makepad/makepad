//! NTFS boot sector (BPB) validation, signed record-size decoding and BitLocker detection.
#![forbid(unsafe_code)]

use fs_common::binary::{read_slice, read_u16_le, read_u64_le, read_u8};
use fs_common::FsError;

/// The update sequence stride: every 512 B of a `FILE`/`INDX` record ends in the USN.
pub const USA_STRIDE: usize = 512;
/// Largest MFT record or index block this driver accepts.
pub const MAX_RECORD_SIZE: u32 = 64 * 1024;
/// Largest cluster this driver accepts (NTFS allows up to 2 MiB).
pub const MAX_CLUSTER_SIZE: u32 = 2 * 1024 * 1024;

pub const NTFS_OEM_ID: &[u8; 8] = b"NTFS    ";
pub const BITLOCKER_OEM_ID: &[u8; 8] = b"-FVE-FS-";

/// Validated geometry from the NTFS volume boot record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NtfsBoot {
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub cluster_size: u32,
    pub total_sectors: u64,
    pub total_clusters: u64,
    pub mft_lcn: u64,
    pub mftmirr_lcn: u64,
    pub mft_record_size: u32,
    pub index_block_size: u32,
    pub serial: u64,
}

/// Decodes the signed `clusters_per_mft_record` / `clusters_per_index_block` byte:
/// a positive value counts clusters, a negative value `-n` means `2^n` bytes.
pub fn decode_record_size(raw: u8, cluster_size: u32) -> Result<u32, FsError> {
    let v = raw as i8;
    let size = if v > 0 {
        (v as u32).checked_mul(cluster_size).ok_or(FsError::Corrupt)?
    } else if v < 0 {
        let shift = u32::from(v.unsigned_abs());
        if shift > 31 {
            return Err(FsError::Corrupt);
        }
        1u32 << shift
    } else {
        return Err(FsError::Corrupt);
    };
    if !size.is_power_of_two() || (size as usize) < USA_STRIDE || size > MAX_RECORD_SIZE {
        return Err(FsError::Corrupt);
    }
    Ok(size)
}

/// Parses and validates the first 512 bytes of an NTFS volume of `volume_bytes` bytes.
///
/// A BitLocker-encrypted volume (`-FVE-FS-`) returns `Err(FsError::Unsupported)`; any other
/// non-NTFS or inconsistent boot sector returns `Err(FsError::Corrupt)`.
pub fn parse_boot(sector: &[u8], volume_bytes: u64) -> Result<NtfsBoot, FsError> {
    let oem = read_slice(sector, 3, 8)?;
    if oem == BITLOCKER_OEM_ID {
        return Err(FsError::Unsupported);
    }
    if oem != NTFS_OEM_ID || read_u16_le(sector, 510)? != 0xAA55 {
        return Err(FsError::Corrupt);
    }
    let bytes_per_sector = u32::from(read_u16_le(sector, 0x0B)?);
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return Err(FsError::Corrupt);
    }
    // Sectors per cluster: 1..=128 as a power of two, or (newer NTFS) `2^(256 - raw)` above 128.
    let spc_raw = read_u8(sector, 0x0D)?;
    let sectors_per_cluster = match spc_raw {
        0 => return Err(FsError::Corrupt),
        1..=128 => u32::from(spc_raw),
        _ => {
            let shift = 256 - u32::from(spc_raw);
            if shift > 20 {
                return Err(FsError::Corrupt);
            }
            1u32 << shift
        }
    };
    if !sectors_per_cluster.is_power_of_two() {
        return Err(FsError::Corrupt);
    }
    let cluster_size = bytes_per_sector.checked_mul(sectors_per_cluster).ok_or(FsError::Corrupt)?;
    if cluster_size > MAX_CLUSTER_SIZE {
        return Err(FsError::Corrupt);
    }
    let total_sectors = read_u64_le(sector, 0x28)?;
    let total_bytes = total_sectors.checked_mul(u64::from(bytes_per_sector)).ok_or(FsError::Corrupt)?;
    if total_sectors == 0 || total_bytes > volume_bytes {
        return Err(FsError::Corrupt);
    }
    let total_clusters = total_sectors / u64::from(sectors_per_cluster);
    let mft_lcn = read_u64_le(sector, 0x30)?;
    let mftmirr_lcn = read_u64_le(sector, 0x38)?;
    if mft_lcn == 0 || mft_lcn >= total_clusters || mftmirr_lcn >= total_clusters {
        return Err(FsError::Corrupt);
    }
    let mft_record_size = decode_record_size(read_u8(sector, 0x40)?, cluster_size)?;
    let index_block_size = decode_record_size(read_u8(sector, 0x44)?, cluster_size)?;
    Ok(NtfsBoot {
        bytes_per_sector,
        sectors_per_cluster,
        cluster_size,
        total_sectors,
        total_clusters,
        mft_lcn,
        mftmirr_lcn,
        mft_record_size,
        index_block_size,
        serial: read_u64_le(sector, 0x48)?,
    })
}
