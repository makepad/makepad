//! Read-only GPT parser with primary + backup header fallback, IEEE CRC-32 validation,
//! protective/hybrid MBR support, and UTF-16LE partition name decoding.
#![forbid(unsafe_code)]

use crate::{ProbedPartition, MAX_PARTITIONS};
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{decode_utf16le_nul, read_u32_le, read_u64_le, Crc32};
use fs_common::{BlockReader, FsError, FsKind};

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_REVISION: u32 = 0x0001_0000;
const GPT_HEADER_MIN_LEN: usize = 92;
const GPT_MIN_ENTRY_SIZE: u32 = 128;
const GPT_MAX_ENTRY_SIZE: u32 = 4096;
const GPT_MAX_ENTRIES: u32 = 16_384;
const GPT_MAX_ARRAY_BYTES: u64 = 2 * 1024 * 1024;
const GPT_STREAM_CHUNK: usize = 4096;

struct GptHeader {
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    num_entries: u32,
    entry_size: u32,
    entries_crc: u32,
}

fn decode_header(lba: &[u8], expected_my_lba: u64, sector_size: usize, total_sectors: u64) -> Option<GptHeader> {
    if lba.len() < GPT_HEADER_MIN_LEN || &lba[0..8] != GPT_SIGNATURE {
        return None;
    }
    if read_u32_le(lba, 8).ok()? != GPT_REVISION {
        return None;
    }
    let header_size = read_u32_le(lba, 12).ok()? as usize;
    if header_size < GPT_HEADER_MIN_LEN || header_size > sector_size || header_size > lba.len() {
        return None;
    }
    let expected_crc = read_u32_le(lba, 16).ok()?;
    let mut crc = Crc32::new();
    crc.update(&lba[0..16]);
    crc.update(&[0u8; 4]);
    crc.update(&lba[20..header_size]);
    if crc.finish() != expected_crc {
        return None;
    }

    let my_lba = read_u64_le(lba, 24).ok()?;
    if my_lba != expected_my_lba {
        return None;
    }
    let first_usable = read_u64_le(lba, 40).ok()?;
    let last_usable = read_u64_le(lba, 48).ok()?;
    if first_usable < 2 || first_usable > last_usable || last_usable >= total_sectors {
        return None;
    }

    let entries_lba = read_u64_le(lba, 72).ok()?;
    let num_entries = read_u32_le(lba, 80).ok()?;
    let entry_size = read_u32_le(lba, 84).ok()?;
    let entries_crc = read_u32_le(lba, 88).ok()?;

    if num_entries == 0 || num_entries > GPT_MAX_ENTRIES {
        return None;
    }
    if !(GPT_MIN_ENTRY_SIZE..=GPT_MAX_ENTRY_SIZE).contains(&entry_size) || !entry_size.is_power_of_two() {
        return None;
    }
    let array_bytes = u64::from(num_entries).checked_mul(u64::from(entry_size))?;
    if array_bytes == 0 || array_bytes > GPT_MAX_ARRAY_BYTES {
        return None;
    }
    let array_lbas = array_bytes.div_ceil(sector_size as u64);
    let array_end = entries_lba.checked_add(array_lbas)?;
    if entries_lba < 2 || array_end > total_sectors {
        return None;
    }

    Some(GptHeader {
        first_usable,
        last_usable,
        entries_lba,
        num_entries,
        entry_size,
        entries_crc,
    })
}

fn parse_gpt_at<B: BlockReader>(
    dev: &mut B,
    header_lba: u64,
    pre_read_header: Option<&[u8]>,
) -> Result<Option<Vec<ProbedPartition>>, FsError> {
    let ss = dev.sector_size() as usize;
    let total_sectors = dev.sector_count();

    let hdr_buf;
    let hdr_slice = match pre_read_header {
        Some(buf) => buf,
        None => {
            let mut b = vec![0u8; ss];
            dev.read_sectors(header_lba, &mut b)?;
            hdr_buf = b;
            &hdr_buf
        }
    };

    let Some(hdr) = decode_header(hdr_slice, header_lba, ss, total_sectors) else {
        return Ok(None);
    };

    let entry_size = hdr.entry_size as usize;
    let array_bytes = u64::from(hdr.num_entries) * u64::from(hdr.entry_size);
    let total_lbas = array_bytes.div_ceil(ss as u64);
    let chunk_lbas = (GPT_STREAM_CHUNK / ss) as u64;
    let mut scratch = vec![0u8; GPT_STREAM_CHUNK];

    let mut crc = Crc32::new();
    let mut parts = Vec::new();
    let mut cur_lba = hdr.entries_lba;
    let mut rem_lbas = total_lbas;
    let mut seen_entries: u32 = 0;

    while rem_lbas > 0 {
        let take_lbas = rem_lbas.min(chunk_lbas);
        let byte_len = (take_lbas as usize) * ss;
        dev.read_sectors(cur_lba, &mut scratch[..byte_len])?;

        let rem_entries = (hdr.num_entries - seen_entries) as usize;
        let entries_in_chunk = rem_entries.min(byte_len / entry_size);
        let used_bytes = entries_in_chunk * entry_size;
        crc.update(&scratch[..used_bytes]);

        for chunk in scratch[..used_bytes].chunks_exact(entry_size) {
            let slot_idx = seen_entries;
            seen_entries += 1;

            let mut type_guid = [0u8; 16];
            type_guid.copy_from_slice(&chunk[0..16]);
            if type_guid == [0u8; 16] {
                continue;
            }
            let first_lba = read_u64_le(chunk, 32).unwrap_or(u64::MAX);
            let last_lba = read_u64_le(chunk, 40).unwrap_or(0);
            if first_lba > last_lba
                || first_lba < hdr.first_usable
                || last_lba > hdr.last_usable
                || last_lba >= total_sectors
            {
                continue;
            }
            let Some(sector_count) = last_lba.checked_sub(first_lba).and_then(|d| d.checked_add(1)) else {
                continue;
            };
            if parts.len() < MAX_PARTITIONS {
                let name = decode_utf16le_nul(&chunk[56..128]);
                parts.push(ProbedPartition {
                    index: slot_idx + 1,
                    start_lba: first_lba,
                    sector_count,
                    mbr_type: 0,
                    gpt_type_guid: type_guid,
                    name,
                    fs_kind: FsKind::Unknown,
                });
            }
        }

        cur_lba += take_lbas;
        rem_lbas -= take_lbas;
    }

    if seen_entries != hdr.num_entries || crc.finish() != hdr.entries_crc {
        return Ok(None);
    }

    Ok(Some(parts))
}

/// Attempts to parse a GPT from LBA 1, falling back to the backup GPT at `total_sectors - 1`
/// if the primary header or entry array is corrupted or cannot be read.
pub fn try_parse_gpt<B: BlockReader>(
    dev: &mut B,
    _lba0: &[u8],
    has_ee: bool,
) -> Result<Option<Vec<ProbedPartition>>, FsError> {
    let total_sectors = dev.sector_count();
    let ss = dev.sector_size() as usize;
    if total_sectors < 6 {
        return Ok(None);
    }

    let mut lba1 = vec![0u8; ss];
    let primary = match dev.read_sectors(1, &mut lba1) {
        Err(FsError::DeviceGone) => return Err(FsError::DeviceGone),
        read => read,
    };

    // Without a protective/hybrid `0xEE` MBR entry, require `"EFI PART"` at LBA 1 before
    // trying GPT (avoids extra I/O on non-GPT disks).
    if !has_ee && (primary.is_err() || &lba1[0..8] != GPT_SIGNATURE) {
        return Ok(None);
    }

    let primary = primary.and_then(|()| parse_gpt_at(dev, 1, Some(&lba1)));
    if matches!(primary, Ok(Some(_)) | Err(FsError::DeviceGone)) {
        return primary;
    }

    // Primary GPT failed (e.g. damaged LBA 1 or entry array): try backup GPT at last LBA.
    // Without either copy, an unreadable primary is an error and not an empty disk.
    match parse_gpt_at(dev, total_sectors - 1, None)? {
        Some(parts) => Ok(Some(parts)),
        None => primary,
    }
}
