//! Sparse exFAT image writer. All offsets are relative to the partition.
//! On-disk fields follow the Microsoft exFAT specification, sections 3–7.
#![forbid(unsafe_code)]

use alloc::{collections::BTreeMap, vec, vec::Vec};
use fs_common::{binary::is_valid_entry_name, FsError};

const SECTOR: usize = 512;
const CLUSTER: usize = 4096;
const FAT_SECTOR: u32 = 24;
const DIRS: [&str; 3] = ["boot", "images", "rescue"];

fn put16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}

fn sum32(sum: u32, byte: u8) -> u32 {
    sum.rotate_right(1).wrapping_add(u32::from(byte))
}

fn sum16(sum: u16, byte: u8) -> u16 {
    sum.rotate_right(1).wrapping_add(u16::from(byte))
}

// exFAT maps each UTF-16 code unit to exactly one code unit. Preserve
// surrogates and characters whose uppercase form requires multiple units.
fn upper(unit: u16) -> u16 {
    let Some(c) = char::from_u32(u32::from(unit)) else { return unit };
    let mut uppercase = c.to_uppercase();
    match (uppercase.next(), uppercase.next()) {
        (Some(c), None) if c.len_utf16() == 1 => c as u16,
        _ => unit,
    }
}

fn upcase_table() -> Vec<u8> {
    let mut table = Vec::new();
    let mut start = 0;
    for code in 0..=u16::MAX {
        let mapped = upper(code);
        if mapped == code && code != u16::MAX {
            continue;
        }
        // Compress runs of identity mappings. End with a literal U+FFFF.
        if code - start > 2 {
            table.extend_from_slice(&u16::MAX.to_le_bytes());
            table.extend_from_slice(&(code - start).to_le_bytes());
        } else {
            for identity in start..code {
                table.extend_from_slice(&identity.to_le_bytes());
            }
        }
        table.extend_from_slice(&mapped.to_le_bytes());
        start = code.saturating_add(1);
    }
    table
}

fn set_checksum(set: &mut [u8]) {
    let sum = set[..2].iter().chain(&set[4..]).copied().fold(0, sum16);
    put16(set, 2, sum);
}

fn entry_bytes(units: usize) -> usize {
    (2 + units.div_ceil(15)) * 32
}

fn append_entry(dir: &mut Vec<u8>, name: &str, first: u32, len: u64, directory: bool) {
    let count = name.encode_utf16().count();
    let bytes = entry_bytes(count);
    let start = dir.len();
    dir.resize(start + bytes, 0);
    let set = &mut dir[start..];
    set[0] = 0x85;
    set[1] = (bytes / 32 - 1) as u8;
    set[4] = if directory { 0x10 } else { 0x20 };
    for at in [10, 14, 18] {
        put16(set, at, 33); // 1980-01-01 at midnight UTC
    }
    set[22..25].fill(0x80);
    let stream = &mut set[32..64];
    stream[0] = 0xc0;
    // Empty files have neither storage nor a NoFatChain allocation.
    stream[1] = if len == 0 { 1 } else { 3 };
    stream[3] = count as u8;
    let hash = name.encode_utf16().map(upper).flat_map(u16::to_le_bytes).fold(0, sum16);
    put16(stream, 4, hash);
    put64(stream, 8, len);
    put32(stream, 20, if len == 0 { 0 } else { first });
    put64(stream, 24, len);
    for (i, unit) in name.encode_utf16().enumerate() {
        let at = 64 + (i / 15) * 32;
        set[at] = 0xc1;
        put16(set, at + 2 + i % 15 * 2, unit);
    }
    set_checksum(set);
}

struct Layout {
    clusters: u32,
    used: u32,
    heap_sector: u32,
    table: Vec<u8>,
    table_first: u32,
    root: u32,
    dirs: [Vec<u8>; 3],
    serial: u32,
}

impl Layout {
    fn new(files: &[(&str, &[u8])]) -> Result<Self, FsError> {
        let mut dir_bytes = [0usize; DIRS.len()];
        let mut entries = BTreeMap::new();
        let mut file_clusters = 0u64;
        let mut serial = 0;
        for &(path, data) in files {
            let (dir, name) = path.strip_prefix('/').and_then(|p| p.split_once('/'))
                .ok_or(FsError::InvalidArg)?;
            let index = DIRS.iter().position(|&d| d == dir).ok_or(FsError::InvalidArg)?;
            if !is_valid_entry_name(name) || name.ends_with([' ', '.'])
                || name.bytes().any(|b| b < 32 || b"\"*:<>?\\|".contains(&b))
            {
                return Err(FsError::InvalidArg);
            }
            let key: Vec<_> = name.encode_utf16().map(upper).collect();
            dir_bytes[index] += entry_bytes(key.len());
            let entry = (name, file_clusters as u32, data.len() as u64);
            if entries.insert((index, key), entry).is_some() {
                return Err(FsError::InvalidArg);
            }
            serial = path.bytes().chain((data.len() as u64).to_le_bytes()).fold(serial, sum32);
            if dir_bytes[index] as u64 > crate::fs::MAX_DIR_BYTES {
                return Err(FsError::NoSpace);
            }
            file_clusters += data.len().div_ceil(CLUSTER) as u64;
            if file_clusters > 0xffff_fff5 {
                return Err(FsError::NoSpace);
            }
        }
        let table = upcase_table();
        let table_clusters = table.len().div_ceil(CLUSTER) as u64;
        let mut non_bitmap = 1 + table_clusters + file_clusters; // root, table, file payloads
        for bytes in &mut dir_bytes {
            *bytes = (*bytes).max(1).next_multiple_of(CLUSTER);
            non_bitmap += (*bytes / CLUSTER) as u64;
        }
        // Reserve one sparse MiB for host metadata and small updates. Each
        // bitmap cluster describes 32768 clusters, including itself.
        let free = (1 << 20) / CLUSTER as u64;
        let bitmap_clusters = (non_bitmap + free).div_ceil(CLUSTER as u64 * 8 - 1);
        let used = non_bitmap + bitmap_clusters;
        let clusters = used + free;
        if clusters > 0xffff_fff5 {
            return Err(FsError::NoSpace);
        }
        let fat_bytes = (clusters + 2) * 4;
        let heap_sector = FAT_SECTOR + fat_bytes.div_ceil(CLUSTER as u64) as u32 * 8;
        let table_first = 2 + bitmap_clusters as u32;
        let root = table_first + table_clusters as u32;
        let file_start = (2 + used - file_clusters) as u32;
        let mut dirs = dir_bytes.map(Vec::with_capacity);
        for ((index, _), (name, rel, length)) in entries {
            append_entry(&mut dirs[index], name, file_start + rel, length, false);
        }
        for (dir, bytes) in dirs.iter_mut().zip(dir_bytes) {
            dir.resize(bytes, 0);
        }
        Ok(Self {
            clusters: clusters as u32, used: used as u32, heap_sector, table, table_first, root,
            dirs, serial,
        })
    }

    fn offset(&self, cluster: u32) -> u64 {
        u64::from(self.heap_sector) * SECTOR as u64 + u64::from(cluster - 2) * CLUSTER as u64
    }

    fn size(&self) -> u64 {
        self.offset(2 + self.clusters)
    }

    fn boot_region(&self, partition_lba: u64) -> [u8; SECTOR * 12] {
        let mut b = [0; SECTOR * 12];
        b[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        put64(&mut b, 64, partition_lba);
        put64(&mut b, 72, self.size() / SECTOR as u64);
        put32(&mut b, 80, FAT_SECTOR);
        put32(&mut b, 84, self.heap_sector - FAT_SECTOR);
        put32(&mut b, 88, self.heap_sector);
        put32(&mut b, 92, self.clusters);
        put32(&mut b, 96, self.root);
        put32(&mut b, 100, self.serial);
        put16(&mut b, 104, 0x0100);
        b[108..112].copy_from_slice(&[9, 3, 1, 0x80]);
        b[112] = (u64::from(self.used) * 100 / u64::from(self.clusters)) as u8;
        b[120..510].fill(0xf4);
        for sector in 0..=8 {
            put16(&mut b, sector * SECTOR + 510, 0xaa55);
        }
        let sum = b[..11 * SECTOR].iter().enumerate()
            .filter(|(i, _)| !matches!(i, 106 | 107 | 112))
            .map(|(_, &byte)| byte).fold(0, sum32);
        for word in b[11 * SECTOR..].chunks_exact_mut(4) {
            word.copy_from_slice(&sum.to_le_bytes());
        }
        b
    }
}

/// Logical length in bytes of the freshly formatted volume.
pub fn volume_size(files: &[(&str, &[u8])]) -> Result<u64, FsError> {
    Ok(Layout::new(files)?.size())
}

/// Populate a zero-filled partition of `volume_size(files)` bytes at an aligned
/// disk LBA (512-byte sectors). The sink receives disjoint writes in increasing
/// byte order. The three top-level directories exist even with no children.
pub fn format(
    files: &[(&str, &[u8])],
    partition_lba: u64,
    mut write: impl FnMut(u64, &[u8]) -> Result<(), FsError>,
) -> Result<(), FsError> {
    let l = Layout::new(files)?;
    if partition_lba % 8 != 0 || partition_lba.checked_add(l.size() / SECTOR as u64).is_none() {
        return Err(FsError::InvalidArg);
    }
    let boot = l.boot_region(partition_lba);
    write(0, &boot)?;
    write(boot.len() as u64, &boot)?;

    // Only the bitmap, up-case table and root have FAT chains.
    let mut fat = vec![0; (l.root as usize + 1) * 4];
    put32(&mut fat, 0, 0xffff_fff8);
    for c in 1..=l.root {
        let end = c == 1 || c + 1 == l.table_first || c + 1 == l.root || c == l.root;
        put32(&mut fat, c as usize * 4, if end { u32::MAX } else { c + 1 });
    }
    write(u64::from(FAT_SECTOR) * SECTOR as u64, &fat)?;
    let mut bitmap = [0xff; CLUSTER];
    for start in (0..l.used).step_by(CLUSTER * 8) {
        let bits = (l.used - start).min((CLUSTER * 8) as u32);
        let bytes = bits.div_ceil(8) as usize;
        if bits % 8 != 0 {
            bitmap[bytes - 1] = (1 << (bits % 8)) - 1;
        }
        write(l.offset(2) + u64::from(start / 8), &bitmap[..bytes])?;
    }
    write(l.offset(l.table_first), &l.table)?;

    let mut root = vec![0; 96];
    root[0] = 0x83;
    root[1] = 9;
    for (i, unit) in "MAKEPADOS".encode_utf16().enumerate() {
        put16(&mut root, 2 + i * 2, unit);
    }
    root[32] = 0x81;
    put32(&mut root, 32 + 20, 2);
    put64(&mut root, 32 + 24, u64::from(l.clusters).div_ceil(8));
    root[64] = 0x82;
    put32(&mut root, 64 + 4, l.table.iter().copied().fold(0, sum32));
    put32(&mut root, 64 + 20, l.table_first);
    put64(&mut root, 64 + 24, l.table.len() as u64);
    let mut next = l.root + 1;
    for (name, dir) in DIRS.iter().zip(&l.dirs) {
        append_entry(&mut root, name, next, dir.len() as u64, true);
        next += (dir.len() / CLUSTER) as u32;
    }
    write(l.offset(l.root), &root)?;
    let mut at = l.offset(l.root + 1);
    for dir in &l.dirs {
        write(at, dir)?;
        at += dir.len() as u64;
    }
    for &(_, data) in files {
        let mut start = 0;
        for (i, block) in data.chunks(CLUSTER).enumerate() {
            if block == &[0; CLUSTER][..block.len()] {
                let end = i * CLUSTER;
                if start < end {
                    write(at + start as u64, &data[start..end])?;
                }
                start = end + block.len();
            }
        }
        if start < data.len() {
            write(at + start as u64, &data[start..])?;
        }
        at += data.len().div_ceil(CLUSTER) as u64 * CLUSTER as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ExFatFs;
    use fs_common::{
        binary::{read_u32_le, read_u64_le},
        cache::{BlockCache, MemBlockReader},
        path::resolve_path,
        ReadOnlyFs,
    };

    fn image(files: &[(&str, &[u8])]) -> Vec<u8> {
        let size = volume_size(files).unwrap() as usize;
        let mut bytes = vec![0; size];
        let mut end = 0;
        format(files, 2048, |offset, data| {
            let at = offset as usize;
            assert!(at >= end);
            end = at + data.len();
            bytes[at..end].copy_from_slice(data);
            Ok(())
        }).unwrap();
        bytes
    }

    fn mount(bytes: Vec<u8>) -> Result<ExFatFs<MemBlockReader>, FsError> {
        ExFatFs::mount(BlockCache::new(MemBlockReader::new(bytes, 512)?, 65536)?)
    }

    #[test]
    fn format_read_boot_and_sparse_images() {
        let mut home = vec![0; 3 * CLUSTER];
        home[1] = 12;
        home[2 * CLUSTER] = 9;
        let files: &[(&str, &[u8])] = &[
            ("/boot/makepados.toml", b"slot = \"A\""),
            ("/boot/makepad-jit-aarch64.elf.lz4", b"jit"),
            ("/images/home.mpfs", &home),
            ("/rescue/résumé.txt", b"Recovery"),
            ("/boot/empty", &[]),
        ];
        let mut bytes = image(files);
        assert_eq!(&bytes[..6144], &bytes[6144..12288]);
        assert_eq!(read_u64_le(&bytes, 64), Ok(2048));
        assert_eq!(read_u64_le(&bytes, 72), Ok(bytes.len() as u64 / 512));
        let mut fs = mount(bytes.clone()).unwrap();
        let stats = fs.statfs().unwrap();
        assert_eq!(stats.label, "MAKEPADOS");
        assert_eq!(stats.free_blocks, 256);
        for &(path, expected) in files {
            let ino = resolve_path(&mut fs, &path.to_uppercase(), true).unwrap().ino;
            let file = fs.open_file(ino).unwrap();
            let mut out = vec![0; expected.len()];
            assert_eq!(fs.read_file(file, 0, &mut out), Ok(out.len()));
            assert_eq!(out, expected);
            fs.close_file(file);
            let runs = fs.file_extents(path).unwrap();
            if expected.is_empty() {
                assert!(runs.is_empty());
            } else {
                assert_eq!(bytes[ino as usize + 33], 3);
                assert_eq!(runs.len(), 1);
                let (off, len) = runs[0];
                assert_eq!((off % 4096, len), (0, expected.len() as u64));
                assert_eq!(&bytes[off as usize..(off + len) as usize], expected);
            }
        }
        assert_eq!(fs.file_extents("/boot"), Err(FsError::IsADir));
        bytes[11 * 512] ^= 1;
        assert!(mount(bytes.clone()).unwrap().file_extents("/images/home.mpfs").is_ok());
        bytes[23 * 512] ^= 1;
        assert!(matches!(mount(bytes), Err(FsError::Corrupt)));
    }

    #[test]
    fn multi_cluster_bitmap_and_directory_omit_sparse_payloads() {
        // Share one payload so the 128 MiB logical image stays small in memory.
        let zero = vec![0; 1 << 20];
        let names: Vec<_> = (0..128).map(|i| format!("/boot/part-{i:03}")).collect();
        let files: Vec<_> = names.iter().map(|s| (s.as_str(), zero.as_slice())).collect();
        let mut prefix = Vec::new();
        format(&files, 0, |offset, data| {
            let at = offset as usize;
            assert!(at + data.len() < zero.len());
            prefix.resize(at, 0);
            prefix.extend_from_slice(data);
            Ok(())
        }).unwrap();
        let fat = FAT_SECTOR as usize * SECTOR;
        assert_eq!(read_u32_le(&prefix, fat + 8), Ok(3));
        assert_eq!(read_u32_le(&prefix, fat + 12), Ok(u32::MAX));
        let heap = read_u32_le(&prefix, 88).unwrap() as usize * SECTOR;
        let root = read_u32_le(&prefix, 96).unwrap() as usize;
        assert_eq!(prefix[heap + CLUSTER], 0xff);
        let boot = heap + (root - 1) * CLUSTER;
        assert_eq!(prefix[boot + 127 * 96], 0x85);
        let first = read_u32_le(&prefix, boot + 52).unwrap() as usize;
        assert_eq!(prefix.len(), heap + (first - 2) * CLUSTER);
    }

    #[test]
    fn fragmented_runs_coalesce_in_order_and_require_exact_termination() {
        let path = "/images/home.mpfs";
        let mut bytes = image(&[(path, &vec![7; 3 * CLUSTER + 3])]);
        let mut fs = mount(bytes.clone()).unwrap();
        let start = fs.file_extents(path).unwrap()[0].0;
        let ino = resolve_path(&mut fs, path, true).unwrap().ino as usize;
        let first = read_u32_le(&bytes, ino + 52).unwrap();
        bytes[ino + 33] = 1;
        set_checksum(&mut bytes[ino..ino + 96]);
        let fat = FAT_SECTOR as usize * SECTOR + first as usize * 4;
        put32(&mut bytes, fat, first + 2);
        put32(&mut bytes, fat + 8, first + 3);
        put32(&mut bytes, fat + 12, first + 1);
        put32(&mut bytes, fat + 4, u32::MAX);
        let mut fs = mount(bytes.clone()).unwrap();
        assert_eq!(fs.file_extents(path).unwrap(), [
            (start, 4096), (start + 8192, 8192), (start + 4096, 3),
        ]);
        for (link, next) in [(0, u32::MAX), (0, 0xffff_fff7), (4, first), (4, first + 4)] {
            let mut bad = bytes.clone();
            put32(&mut bad, fat + link, next);
            assert_eq!(mount(bad).unwrap().file_extents(path), Err(FsError::Corrupt));
        }
    }

    #[test]
    fn reject_cross_links_free_clusters_and_uninitialized_bytes() {
        let path = "/images/home.mpfs";
        let mut bytes = image(&[(path, &[1; CLUSTER]), ("/boot/kernel", &[2; CLUSTER])]);
        let mut fs = mount(bytes.clone()).unwrap();
        let ino = resolve_path(&mut fs, path, true).unwrap().ino as usize;
        let first = read_u32_le(&bytes, ino + 52).unwrap();
        let root = read_u32_le(&bytes, 96).unwrap();
        for other in [2, root, root + 2, first + 1] {
            let mut bad = bytes.clone();
            put32(&mut bad, ino + 52, other);
            set_checksum(&mut bad[ino..ino + 96]);
            assert_eq!(mount(bad).unwrap().file_extents(path), Err(FsError::Corrupt));
        }
        let mut partial = bytes.clone();
        put64(&mut partial, ino + 40, 100);
        set_checksum(&mut partial[ino..ino + 96]);
        assert_eq!(mount(partial).unwrap().file_extents(path), Err(FsError::Unsupported));
        let bitmap = read_u32_le(&bytes, 88).unwrap() as usize * SECTOR;
        bytes[bitmap + (first - 2) as usize / 8] &= !(1 << ((first - 2) % 8));
        assert_eq!(mount(bytes).unwrap().file_extents(path), Err(FsError::Corrupt));
    }

    #[test]
    fn reject_bad_paths_and_propagate_write_failure() {
        for path in ["/other/name", "/boot/../file", "/images/.", "/images/a*", "boot/test"] {
            assert_eq!(volume_size(&[(path, &[])]), Err(FsError::InvalidArg));
        }
        assert_eq!(volume_size(&[("/boot/X", &[]), ("/boot/x", &[])]), Err(FsError::InvalidArg));
        assert_eq!(format(&[], 3, |_, _| Ok(())), Err(FsError::InvalidArg));
        assert_eq!(format(&[], 8, |_, _| Err(FsError::Io)), Err(FsError::Io));
    }
}
