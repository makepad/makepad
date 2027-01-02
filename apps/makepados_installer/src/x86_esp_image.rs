//! A bootable MakepadOS disk for x86-64 PCs, built and read back in portable Rust: a
//! protective MBR, a GPT with one EFI system partition and in it a FAT32 volume with long
//! file names. It holds `\EFI\BOOT\BOOTX64.EFI` (the loader) and, at the root, the payloads
//! the loader opens (`makepados.elf[.lz4]`, `makepad-jit[.lz4]`, `store.img[.lz4]`,
//! `makepados.net`). The layout is the one `makepad-kvm disk esp` writes
//! (os/kvm_run/src/esp_image.rs); this copy uses only `Seek`, `Read` and `Write`,
//! so it builds and runs on Windows, macOS and Linux alike.
//!
//! A payload comes from a folder (flat, or laid out as an ESP) or from an existing image, and
//! every file is checked as the loader would take it. The builder opens its output with
//! `create_new`: it never overwrites a file and never opens a device. Reading checks both GPT
//! copies, the FAT32 header and both FATs, and lists every file with its CRC-32.

#![forbid(unsafe_code)]

use dho900_pkg::hex;
use makepad_os_core::abi::NetBootCfg;
use makepad_os_core::crc32::{crc32_ieee, Crc32};
use makepad_os_core::gpt::{self, GptEntry, LbaWrite, NsGeometry};
use makepad_os_core::hal::HalError;
use makepad_os_core::lz4_boot::{self, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_HEADER_LEN};
use makepad_os_core::ota::Sha256;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SECTOR: u64 = 512;
pub const MIB: u64 = 1 << 20;
const MIB_SECTORS: u64 = MIB / SECTOR;
const GPT_ENTRY_COUNT: u64 = 128;
const GPT_ENTRY_LEN: u64 = 128;
const GPT_ENTRY_SECTORS: u64 = GPT_ENTRY_COUNT * GPT_ENTRY_LEN / SECTOR;
const GPT_HEADER_LEN: usize = 92;
/// The partition starts on a 1 MiB boundary.
const ESP_FIRST_LBA: u64 = MIB_SECTORS;
/// C12A7328-F81F-11D2-BA4B-00A0C93EC93B, the EFI system partition, as it lies on disk.
const ESP_TYPE_GUID: [u8; 16] = [0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B];
const ESP_NAME: &str = "MakepadOS boot";

const FAT_RESERVED_SECTORS: u64 = 32;
const FAT_COPIES: u64 = 2;
const FAT_FSINFO_SECTOR: u64 = 1;
const FAT_BACKUP_BOOT_SECTOR: u64 = 6;
const FAT32_MIN_CLUSTERS: u64 = 65_525;
const FAT32_MAX_CLUSTERS: u64 = 0x0FFF_FFF4;
const FAT_END_OF_CHAIN: u32 = 0x0FFF_FFFF;
const FAT_MEDIA: u8 = 0xF8;
const ROOT_CLUSTER: u32 = 2;
const DIR_ENTRY_LEN: usize = 32;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = 0x0F;
const LFN_CHARS_PER_ENTRY: usize = 13;
const LFN_LAST: u8 = 0x40;
/// 2026-01-01: every entry carries the same date, so one payload builds the same volume.
const FAT_DATE: u16 = (46 << 9) | (1 << 5) | 1;
const VOLUME_LABEL: &[u8; 11] = b"MAKEPADOS  ";
const COPY_CHUNK: usize = 1 << 20;
/// The smallest image the builder picks by itself (the build script's floor).
const MIN_MEGABYTES: u64 = 48;

pub const LOADER_NAME: &str = "BOOTX64.EFI";
/// The folder of an in-place install on a PC's own ESP (`\EFI\makepados\`): the loader reads
/// its payloads from its own folder first.
pub const ESP_DIR: &str = "makepados";
const PE_MACHINE_X86_64: u16 = 0x8664;
const ELF_MACHINE_X86_64: u16 = 0x3E;

/// What a file is to the loader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadKind {
    Loader,
    Kernel,
    Jit,
    Store,
    Net,
}

/// The payload names the loader opens, in its order of preference: a compressed file first.
pub const PAYLOAD_NAMES: [(&str, PayloadKind); 7] = [
    ("makepados.elf.lz4", PayloadKind::Kernel),
    ("makepados.elf", PayloadKind::Kernel),
    ("makepad-jit.lz4", PayloadKind::Jit),
    ("makepad-jit", PayloadKind::Jit),
    ("store.img.lz4", PayloadKind::Store),
    ("store.img", PayloadKind::Store),
    ("makepados.net", PayloadKind::Net),
];

fn put16(buf: &mut [u8], at: usize, v: u16) {
    buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn get16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}
fn get32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}
fn get64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().expect("8 bytes"))
}

/// `12.3 MiB`.
pub fn mib(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..MIB => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / MIB as f64),
    }
}

/// Random bytes from the standard library's own hash seeds: enough for disk and volume
/// identities, which only have to differ from one image to the next.
fn random_bytes<const N: usize>() -> [u8; N] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; N];
    for (i, chunk) in out.chunks_mut(8).enumerate() {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_usize(i);
        chunk.copy_from_slice(&hasher.finish().to_le_bytes()[..chunk.len()]);
    }
    out
}

/// A random (version 4) GUID in its on-disk byte order.
pub(crate) fn random_guid() -> [u8; 16] {
    let mut guid = random_bytes::<16>();
    guid[7] = (guid[7] & 0x0F) | 0x40;
    guid[8] = (guid[8] & 0x3F) | 0x80;
    guid
}

/// A new, empty folder of this app's own in the temp folder, for staging and simulation.
pub fn scratch_dir(tag: &str) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!("makepados-{tag}-{}-{nanos:08x}-{:04x}", std::process::id(), u16::from_le_bytes(random_bytes::<2>())));
    create_private_dir(&dir)?;
    Ok(dir)
}

/// Staged images and source packs can contain private code.
pub fn create_private_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let made = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let made = std::fs::create_dir(dir);
    made.map_err(|e| format!("{}: {e}", dir.display()))
}

fn regular_len(path: &Path) -> Result<u64, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}: not a regular file (symbolic links are refused)", path.display()));
    }
    Ok(meta.len())
}

fn read_head(path: &Path, len: usize) -> Result<Vec<u8>, String> {
    let mut head = Vec::with_capacity(len);
    File::open(path).and_then(|f| f.take(len as u64).read_to_end(&mut head)).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(head)
}

/// SHA-256 of a whole file, streamed; `progress` hears bytes done of the total.
pub fn sha256_file(path: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let total = f.metadata().map_err(|e| format!("{}: {e}", path.display()))?.len();
    let (mut h, mut buf, mut done) = (Sha256::new(), vec![0u8; COPY_CHUNK], 0u64);
    loop {
        match f.read(&mut buf).map_err(|e| format!("{}: {e}", path.display()))? {
            0 => return Ok(hex(&h.finalize())),
            n => {
                h.update(&buf[..n]);
                done += n as u64;
                progress(done, total);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The payload
// ---------------------------------------------------------------------------------------------

/// One file the loader reads, under the name it reads it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadFile {
    pub name: &'static str,
    pub kind: PayloadKind,
    pub source: PathBuf,
    pub len: u64,
}

/// The files of one MakepadOS for x86-64: the loader first, then the kernel and what the
/// loader finds beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    pub files: Vec<PayloadFile>,
}

/// Checks `path` as the loader would take it under `name`.
fn check_payload_file(name: &'static str, kind: PayloadKind, path: &Path) -> Result<PayloadFile, String> {
    let len = regular_len(path)?;
    if len == 0 || len > u64::from(u32::MAX) {
        return Err(format!("{name}: {len} bytes; a FAT32 file holds 1 byte to 4 GiB"));
    }
    let lz4 = name.ends_with(".lz4");
    match kind {
        PayloadKind::Loader => {
            let head = read_head(path, 4096)?;
            let pe = (head.len() >= 0x40 && &head[..2] == b"MZ").then(|| get32(&head, 0x3C) as usize).filter(|&at| at + 6 <= head.len());
            match pe {
                Some(at) if &head[at..at + 4] == b"PE\0\0" && get16(&head, at + 4) == PE_MACHINE_X86_64 => {}
                _ => return Err(format!("{}: not an x86-64 UEFI application (BOOTX64.EFI)", path.display())),
            }
        }
        _ if lz4 => check_mkplz4(path, len)?,
        PayloadKind::Kernel => {
            let head = read_head(path, 20)?;
            if head.len() < 20 || &head[..4] != b"\x7FELF" || head[4] != 2 || get16(&head, 18) != ELF_MACHINE_X86_64 {
                return Err(format!("{}: not an x86-64 ELF kernel", path.display()));
            }
        }
        PayloadKind::Net => {
            let text = read_head(path, NetBootCfg::MAX_FILE_LEN + 1)?;
            if text.len() > NetBootCfg::MAX_FILE_LEN || NetBootCfg::parse(&text).is_none() {
                return Err(format!("{}: not `ip=a.b.c.d/prefix [gw=a.b.c.d] [watchdog_secs=N]`", path.display()));
            }
        }
        PayloadKind::Jit | PayloadKind::Store => {}
    }
    Ok(PayloadFile { name, kind, source: path.to_path_buf(), len })
}

/// An `MKPLZ401` container's header and block table, as the loader checks them before it reads
/// a block.
fn check_mkplz4(path: &Path, len: u64) -> Result<(), String> {
    let head = read_head(path, MKPLZ4_HEADER_LEN)?;
    let blocks = if head.len() == MKPLZ4_HEADER_LEN { u64::from(get32(&head, 28)) } else { 0 };
    let prefix_len = (MKPLZ4_HEADER_LEN as u64 + blocks * MKPLZ4_BLOCK_ENTRY_LEN as u64).min(len);
    let prefix = read_head(path, prefix_len as usize)?;
    lz4_boot::parse_header_prefix(&prefix, len as usize, usize::MAX as u64).map_err(|e| format!("{}: not a valid MKPLZ401 container ({e:?})", path.display()))?;
    Ok(())
}

impl Payload {
    /// A folder with the payload at its top (`BOOTX64.EFI`, `makepados.elf.lz4`, …) or laid
    /// out as an ESP (`EFI/BOOT/BOOTX64.EFI` or `EFI/makepados/`). The payloads come from the
    /// first of the top and `EFI/makepados` that holds a kernel; of two names for one file the
    /// one the loader prefers is taken.
    pub fn from_dir(dir: &Path) -> Result<Self, String> {
        if !std::fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?.is_dir() {
            return Err(format!("{}: not a folder", dir.display()));
        }
        let present = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        let sub = dir.join("EFI").join(ESP_DIR);
        let has_kernel = |d: &Path| PAYLOAD_NAMES.iter().any(|(n, k)| *k == PayloadKind::Kernel && present(&d.join(n)));
        let from = [dir.to_path_buf(), sub.clone()]
            .into_iter()
            .find(|d| has_kernel(d))
            .ok_or_else(|| format!("{}: no makepados.elf.lz4 or makepados.elf (at its top or in EFI/makepados)", dir.display()))?;
        let loader = [from.join(LOADER_NAME), sub.join(LOADER_NAME), dir.join("EFI").join("BOOT").join(LOADER_NAME)]
            .into_iter()
            .find(|p| present(p))
            .ok_or_else(|| format!("{}: no BOOTX64.EFI (beside the kernel, in EFI/makepados or in EFI/BOOT)", dir.display()))?;
        let mut files = vec![check_payload_file(LOADER_NAME, PayloadKind::Loader, &loader)?];
        for (name, kind) in PAYLOAD_NAMES {
            let path = from.join(name);
            if !files.iter().any(|f| f.kind == kind) && present(&path) {
                files.push(check_payload_file(name, kind, &path)?);
            }
        }
        Ok(Self { files })
    }

    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.len).sum()
    }

    /// `BOOTX64.EFI 0.9 MiB · makepados.elf.lz4 3.1 MiB · …`
    pub fn summary(&self) -> String {
        self.files.iter().map(|f| format!("{} {}", f.name, mib(f.len))).collect::<Vec<_>>().join(" · ")
    }
}

// ---------------------------------------------------------------------------------------------
// The volume's directory tree
// ---------------------------------------------------------------------------------------------

enum Node {
    Dir(Vec<Entry>),
    File { source: PathBuf, len: u64 },
}

struct Entry {
    name: String,
    node: Node,
    /// Where it lies on the volume, set by `Layout::place`.
    first_cluster: u32,
    clusters: u32,
}

impl Entry {
    fn dir(name: &str, entries: Vec<Entry>) -> Self {
        Self { name: name.into(), node: Node::Dir(entries), first_cluster: 0, clusters: 0 }
    }

    fn file(f: &PayloadFile) -> Self {
        Self { name: f.name.into(), node: Node::File { source: f.source.clone(), len: f.len }, first_cluster: 0, clusters: 0 }
    }
}

/// The 11-byte short name of a name that is one already (`BOOTX64.EFI`), else `None`.
fn exact_short_name(name: &str) -> Option<[u8; 11]> {
    let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let plain = |s: &str| s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || !plain(base) || !plain(ext) || (ext.is_empty() && name.contains('.')) {
        return None;
    }
    let mut short = [b' '; 11];
    short[..base.len()].copy_from_slice(base.as_bytes());
    short[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    Some(short)
}

/// A short alias for a long name (`makepados.elf` -> `MAKEPA~1ELF`), unlike every name in
/// `taken`.
fn alias_short_name(name: &str, taken: &[[u8; 11]]) -> Result<[u8; 11], String> {
    let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let fold = |s: &str, max: usize| -> Vec<u8> {
        s.bytes().filter(|b| *b != b' ' && *b != b'.').map(|b| if b.is_ascii_alphanumeric() { b.to_ascii_uppercase() } else { b'_' }).take(max).collect()
    };
    let (base, ext) = (fold(base, 6), fold(ext, 3));
    for n in 1..=9u8 {
        let mut short = [b' '; 11];
        short[..base.len()].copy_from_slice(&base);
        short[base.len()] = b'~';
        short[base.len() + 1] = b'0' + n;
        short[8..8 + ext.len()].copy_from_slice(&ext);
        if !taken.contains(&short) {
            return Ok(short);
        }
    }
    Err(format!("{name}: too many names alike in one directory"))
}

fn short_name_checksum(short: &[u8; 11]) -> u8 {
    short.iter().fold(0u8, |sum, &b| (sum >> 1 | sum << 7).wrapping_add(b))
}

fn short_entry(short: &[u8; 11], attr: u8, first_cluster: u32, len: u32) -> [u8; DIR_ENTRY_LEN] {
    let mut e = [0u8; DIR_ENTRY_LEN];
    e[..11].copy_from_slice(short);
    e[11] = attr;
    put16(&mut e, 16, FAT_DATE); // created
    put16(&mut e, 18, FAT_DATE); // accessed
    put16(&mut e, 20, (first_cluster >> 16) as u16);
    put16(&mut e, 24, FAT_DATE); // written
    put16(&mut e, 26, first_cluster as u16);
    put32(&mut e, 28, len);
    e
}

/// Where long-name character `i` of a piece lies: three runs, bytes 1..11, 14..26 and 28..32.
fn lfn_offset(i: usize) -> usize {
    match i {
        0..=4 => 1 + 2 * i,
        5..=10 => 14 + 2 * (i - 5),
        _ => 28 + 2 * (i - 11),
    }
}

/// The long-name entries of `name`, in the order they lie on disk: the last piece first.
fn long_name_entries(name: &str, short: &[u8; 11]) -> Result<Vec<[u8; DIR_ENTRY_LEN]>, String> {
    if !name.is_ascii() || name.is_empty() || name.len() > 255 {
        return Err(format!("{name:?}: file names on the boot volume are 1 to 255 ASCII characters"));
    }
    let mut units: Vec<u16> = name.bytes().map(u16::from).collect();
    if units.len() % LFN_CHARS_PER_ENTRY != 0 {
        units.push(0);
        units.resize(units.len().next_multiple_of(LFN_CHARS_PER_ENTRY), 0xFFFF);
    }
    let pieces = units.len() / LFN_CHARS_PER_ENTRY;
    let checksum = short_name_checksum(short);
    let mut entries = Vec::with_capacity(pieces);
    for piece in (0..pieces).rev() {
        let mut e = [0u8; DIR_ENTRY_LEN];
        e[0] = (piece as u8 + 1) | if piece == pieces - 1 { LFN_LAST } else { 0 };
        e[11] = ATTR_LONG_NAME;
        e[13] = checksum;
        for (i, &unit) in units[piece * LFN_CHARS_PER_ENTRY..][..LFN_CHARS_PER_ENTRY].iter().enumerate() {
            put16(&mut e, lfn_offset(i), unit);
        }
        entries.push(e);
    }
    Ok(entries)
}

/// The geometry of the FAT32 volume inside the partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    /// Sectors of the whole image and of the partition.
    disk_sectors: u64,
    part_first: u64,
    part_sectors: u64,
    sectors_per_cluster: u64,
    fat_sectors: u64,
    clusters: u64,
}

impl Geometry {
    fn for_disk(megabytes: u64) -> Result<Self, String> {
        let disk_sectors = megabytes.checked_mul(MIB_SECTORS).filter(|&s| s != 0).ok_or("the size is not a number of megabytes")?;
        // The backup GPT takes the last 33 sectors; the partition ends on a 1 MiB boundary.
        let part_end = disk_sectors.saturating_sub(GPT_ENTRY_SECTORS + 1) / MIB_SECTORS * MIB_SECTORS;
        let part_sectors = part_end.saturating_sub(ESP_FIRST_LBA);
        Self::for_partition(disk_sectors, ESP_FIRST_LBA, part_sectors)
    }

    fn for_partition(disk_sectors: u64, part_first: u64, part_sectors: u64) -> Result<Self, String> {
        let megabytes = disk_sectors / MIB_SECTORS;
        if part_first > u32::MAX as u64 || part_sectors > disk_sectors.saturating_sub(part_first) {
            return Err("FAT32 partition lies outside the image".into());
        }
        // 4 KiB clusters when the volume is large enough to stay FAT32 with them, else smaller.
        for sectors_per_cluster in [8u64, 4, 2, 1] {
            let room = part_sectors.saturating_sub(FAT_RESERVED_SECTORS);
            // One entry of 4 bytes per cluster and two spare; sized from an upper bound.
            let fat_sectors = ((room / sectors_per_cluster + 2) * 4).div_ceil(SECTOR);
            let clusters = room.saturating_sub(FAT_COPIES * fat_sectors) / sectors_per_cluster;
            if clusters > FAT32_MAX_CLUSTERS || part_sectors > u64::from(u32::MAX) {
                return Err(format!("{megabytes} MiB is more than this builder's FAT32 volume holds (at most 1 TiB)"));
            }
            if clusters >= FAT32_MIN_CLUSTERS {
                return Ok(Self { disk_sectors, part_first, part_sectors, sectors_per_cluster, fat_sectors, clusters });
            }
        }
        Err(format!("{megabytes} MiB is too small for a FAT32 volume: at least 35 MiB"))
    }

    fn cluster_bytes(&self) -> u64 {
        self.sectors_per_cluster * SECTOR
    }
    /// Sector of the image where the first FAT starts.
    fn fat_start(&self) -> u64 {
        self.part_first + FAT_RESERVED_SECTORS
    }
    fn data_start(&self) -> u64 {
        self.fat_start() + FAT_COPIES * self.fat_sectors
    }
    fn cluster_offset(&self, cluster: u32) -> u64 {
        (self.data_start() + (u64::from(cluster) - 2) * self.sectors_per_cluster) * SECTOR
    }
}

/// Hands out clusters in order and records each chain in the FAT.
struct Layout {
    geo: Geometry,
    fat: Vec<u8>,
    next: u32,
}

impl Layout {
    fn new(geo: Geometry) -> Self {
        let mut fat = vec![0u8; (geo.fat_sectors * SECTOR) as usize];
        put32(&mut fat, 0, 0x0FFF_FF00 | u32::from(FAT_MEDIA));
        put32(&mut fat, 4, FAT_END_OF_CHAIN);
        Self { geo, fat, next: ROOT_CLUSTER }
    }

    fn take(&mut self, bytes: u64, what: &str) -> Result<(u32, u32), String> {
        let count = bytes.div_ceil(self.geo.cluster_bytes());
        if count == 0 {
            return Ok((0, 0));
        }
        if u64::from(self.next) - 2 + count > self.geo.clusters {
            return Err(format!("{what} does not fit: the volume holds {}; choose a larger image", mib(self.geo.clusters * self.geo.cluster_bytes())));
        }
        let first = self.next;
        for cluster in first..first + count as u32 {
            let link = if cluster + 1 == first + count as u32 { FAT_END_OF_CHAIN } else { cluster + 1 };
            put32(&mut self.fat, cluster as usize * 4, link);
        }
        self.next += count as u32;
        Ok((first, count as u32))
    }

    /// Directory entries a directory of these entries needs (`.` and `..` not counted).
    fn dir_slots(entries: &[Entry]) -> usize {
        entries.iter().map(|e| 1 + if exact_short_name(&e.name).is_some() { 0 } else { e.name.len().div_ceil(LFN_CHARS_PER_ENTRY) }).sum()
    }

    /// Gives every entry its clusters, a directory before what it holds.
    fn place(&mut self, entries: &mut [Entry]) -> Result<(), String> {
        for e in entries.iter_mut() {
            let bytes = match &e.node {
                Node::Dir(children) => ((2 + Self::dir_slots(children)) * DIR_ENTRY_LEN) as u64,
                Node::File { len, .. } => *len,
            };
            (e.first_cluster, e.clusters) = self.take(bytes, &e.name)?;
        }
        for e in entries.iter_mut() {
            if let Node::Dir(children) = &mut e.node {
                self.place(children)?;
            }
        }
        Ok(())
    }
}

/// One directory's table. `own` holds its and its parent's first clusters; the root has
/// neither a `.` nor a `..`, and starts with the volume label.
fn dir_table(entries: &[Entry], own: Option<(u32, u32)>, bytes: usize) -> Result<Vec<u8>, String> {
    let mut table = Vec::with_capacity(bytes);
    let mut taken: Vec<[u8; 11]> = Vec::new();
    match own {
        Some((own, parent)) => {
            table.extend_from_slice(&short_entry(b".          ", ATTR_DIRECTORY, own, 0));
            table.extend_from_slice(&short_entry(b"..         ", ATTR_DIRECTORY, parent, 0));
        }
        None => table.extend_from_slice(&short_entry(VOLUME_LABEL, ATTR_VOLUME, 0, 0)),
    }
    for e in entries {
        let short = match exact_short_name(&e.name) {
            Some(short) => short,
            None => {
                // Firmware can open config.txt by its 8.3 name as well as by its LFN.
                let short = match exact_short_name(&e.name.to_ascii_uppercase()) {
                    Some(short) if !taken.contains(&short) => short,
                    _ => alias_short_name(&e.name, &taken)?,
                };
                for piece in long_name_entries(&e.name, &short)? {
                    table.extend_from_slice(&piece);
                }
                short
            }
        };
        taken.push(short);
        let (attr, len) = match &e.node {
            Node::Dir(_) => (ATTR_DIRECTORY, 0),
            Node::File { len, .. } => (ATTR_ARCHIVE, *len as u32),
        };
        table.extend_from_slice(&short_entry(&short, attr, e.first_cluster, len));
    }
    if table.len() > bytes {
        return Err("a directory outgrew the clusters planned for it".into());
    }
    table.resize(bytes, 0);
    Ok(table)
}

fn write_at(out: &mut File, bytes: &[u8], offset: u64) -> Result<(), String> {
    out.seek(SeekFrom::Start(offset)).and_then(|_| out.write_all(bytes)).map_err(|e| format!("write: {e}"))
}

/// Writes every directory table and file below `entries`; `done` counts file bytes written.
fn write_tree(out: &mut File, geo: &Geometry, entries: &[Entry], own: u32, done: &mut u64, total: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
    for e in entries {
        match &e.node {
            Node::Dir(children) => {
                // A directory right under the root names cluster 0 as its parent.
                let parent = if own == ROOT_CLUSTER { 0 } else { own };
                let table = dir_table(children, Some((e.first_cluster, parent)), (u64::from(e.clusters) * geo.cluster_bytes()) as usize)?;
                write_at(out, &table, geo.cluster_offset(e.first_cluster))?;
                write_tree(out, geo, children, e.first_cluster, done, total, progress)?;
            }
            Node::File { source, len } => {
                let mut file = File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
                let mut buf = vec![0u8; COPY_CHUNK.min(*len as usize)];
                let mut at = 0u64;
                out.seek(SeekFrom::Start(geo.cluster_offset(e.first_cluster))).map_err(|e| format!("write: {e}"))?;
                while at < *len {
                    let n = buf.len().min((*len - at) as usize);
                    // A source that shrank since it was measured would leave a hole: refuse.
                    file.read_exact(&mut buf[..n]).map_err(|e| format!("{}: {e}", source.display()))?;
                    out.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
                    at += n as u64;
                    *done += n as u64;
                    progress(*done, total);
                }
            }
        }
    }
    Ok(())
}

fn boot_sector(geo: &Geometry, volume_id: u32) -> [u8; SECTOR as usize] {
    let mut s = [0u8; SECTOR as usize];
    s[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    s[3..11].copy_from_slice(b"MAKEPAD ");
    put16(&mut s, 11, SECTOR as u16);
    s[13] = geo.sectors_per_cluster as u8;
    put16(&mut s, 14, FAT_RESERVED_SECTORS as u16);
    s[16] = FAT_COPIES as u8;
    s[21] = FAT_MEDIA;
    put16(&mut s, 24, 63);
    put16(&mut s, 26, 255);
    put32(&mut s, 28, geo.part_first as u32);
    put32(&mut s, 32, geo.part_sectors as u32);
    put32(&mut s, 36, geo.fat_sectors as u32);
    put32(&mut s, 44, ROOT_CLUSTER);
    put16(&mut s, 48, FAT_FSINFO_SECTOR as u16);
    put16(&mut s, 50, FAT_BACKUP_BOOT_SECTOR as u16);
    s[64] = 0x80;
    s[66] = 0x29;
    put32(&mut s, 67, volume_id);
    s[71..82].copy_from_slice(VOLUME_LABEL);
    s[82..90].copy_from_slice(b"FAT32   ");
    s[510] = 0x55;
    s[511] = 0xAA;
    s
}

fn fsinfo_sector(free_clusters: u32, next_free: u32) -> [u8; SECTOR as usize] {
    let mut s = [0u8; SECTOR as usize];
    put32(&mut s, 0, 0x4161_5252);
    put32(&mut s, 484, 0x6141_7272);
    put32(&mut s, 488, free_clusters);
    put32(&mut s, 492, next_free);
    put32(&mut s, 508, 0xAA55_0000);
    s
}

/// The image file as the sectors `gpt::write_named_table` writes.
struct Sectors<'a>(&'a mut File);

impl LbaWrite for Sectors<'_> {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        write_at(self.0, buf, lba * SECTOR).map_err(|_| HalError::Io)
    }
}

/// The protective MBR and both GPT copies with the one partition: written by the same code that
/// writes the test disks the kernel's GPT reader is checked against.
fn write_partition_tables(out: &mut File, geo: &Geometry) -> Result<(), String> {
    let esp = GptEntry { type_guid: ESP_TYPE_GUID, unique_guid: random_guid(), first_lba: geo.part_first, last_lba: geo.part_first + geo.part_sectors - 1, attrs: 0 };
    let disk = NsGeometry { lba_count: geo.disk_sectors, lba_shift: 9 };
    gpt::write_named_table(&mut Sectors(out), &disk, random_guid(), &[esp], &[ESP_NAME]).map_err(|e| format!("the partition tables: {e:?}"))
}

/// Refuses an output that names a device: `create_new` refuses anything that exists, and this
/// also keeps a new file out of `/dev` and away from Windows device paths.
pub fn refuse_device_path(out: &Path) -> Result<(), String> {
    let text = out.to_string_lossy();
    if text.starts_with(r"\\.\") || text.starts_with(r"\\?\") || text.starts_with("//./") || text.starts_with("//?/") {
        return Err(format!("{text}: a device path; the image builder writes image files only"));
    }
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if parent.starts_with("/dev") || out.starts_with("/dev") {
        return Err(format!("{text}: refusing to write under /dev; the image builder writes image files only"));
    }
    Ok(())
}

/// Megabytes of an image that holds `payload_bytes` with room to spare.
pub fn auto_megabytes(payload_bytes: u64) -> u64 {
    (payload_bytes + payload_bytes / 8 + 4 * MIB).div_ceil(MIB).max(MIN_MEGABYTES)
}

/// What an image holds, read back from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    /// `\EFI\BOOT\BOOTX64.EFI`, its length and CRC-32; directories are not listed.
    pub files: Vec<(String, u64, u32)>,
}

impl ImageInfo {
    pub fn detail(&self) -> String {
        let mut lines = vec![format!("{} · {} · SHA-256 {}", self.path.display(), mib(self.bytes), self.sha256)];
        lines.extend(self.files.iter().map(|(p, len, crc)| format!("{p:<28} {:>10} crc32 {crc:08x}", mib(*len))));
        lines.join("\n")
    }
}

/// Populate a zero-filled FAT32 partition with a flat set of boot files.
pub fn write_fat32_root(file: &mut File, first_lba: u64, sectors: u64, files: &[(&str, PathBuf)],
    progress: &mut dyn FnMut(u64, u64)) -> Result<(), String>
{
    let disk = file.metadata().map_err(|e| e.to_string())?.len() / SECTOR;
    let geo = Geometry::for_partition(disk, first_lba, sectors)?;
    let mut root = Vec::new();
    let mut total = 0;
    for &(name, ref path) in files {
        let len = regular_len(path)?;
        if len == 0 || len > u32::MAX as u64 { return Err(format!("{name}: invalid FAT32 file size")); }
        root.push(Entry { name: name.into(), node: Node::File { source: path.clone(), len }, first_cluster: 0, clusters: 0 });
        total += len;
    }
    write_volume(file, geo, root, total, progress)
}

fn write_volume(file: &mut File, geo: Geometry, mut root: Vec<Entry>, total: u64,
    progress: &mut dyn FnMut(u64, u64)) -> Result<(), String>
{
    let mut layout = Layout::new(geo);
    let (root_first, root_clusters) = layout.take(((1 + Layout::dir_slots(&root)) * DIR_ENTRY_LEN) as u64, "the root directory")?;
    debug_assert_eq!(root_first, ROOT_CLUSTER);
    layout.place(&mut root)?;

    let boot = boot_sector(&geo, u32::from_le_bytes(random_bytes::<4>()));
    let fsinfo = fsinfo_sector(geo.clusters as u32 - (layout.next - ROOT_CLUSTER), layout.next);
    for copy in [0, FAT_BACKUP_BOOT_SECTOR] {
        write_at(file, &boot, (geo.part_first + copy) * SECTOR)?;
        write_at(file, &fsinfo, (geo.part_first + copy + FAT_FSINFO_SECTOR) * SECTOR)?;
    }
    for copy in 0..FAT_COPIES {
        write_at(file, &layout.fat, (geo.fat_start() + copy * geo.fat_sectors) * SECTOR)?;
    }
    let table = dir_table(&root, None, (u64::from(root_clusters) * geo.cluster_bytes()) as usize)?;
    write_at(file, &table, geo.cluster_offset(ROOT_CLUSTER))?;
    write_tree(file, &geo, &root, ROOT_CLUSTER, &mut 0, total, progress)?;
    Ok(())
}

/// Builds a bootable stick image at `out` (a new file): `\EFI\BOOT\BOOTX64.EFI` and the payloads
/// at the root. `megabytes` defaults to the payload with room to spare. The image is read back
/// and checked before this returns; a failed build leaves no file behind.
pub fn build_image(payload: &Payload, out: &Path, megabytes: Option<u64>, progress: &mut dyn FnMut(u64, u64)) -> Result<ImageInfo, String> {
    let geo = Geometry::for_disk(megabytes.unwrap_or_else(|| auto_megabytes(payload.bytes())))?;
    let loader = payload.files.iter().find(|f| f.kind == PayloadKind::Loader).ok_or("the payload has no BOOTX64.EFI")?;
    let mut root = vec![Entry::dir("EFI", vec![Entry::dir("BOOT", vec![Entry::file(loader)])])];
    root.extend(payload.files.iter().filter(|f| f.kind != PayloadKind::Loader).map(Entry::file));
    refuse_device_path(out)?;
    let mut file = OpenOptions::new().read(true).write(true).create_new(true).open(out).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("{}: exists already; nothing is overwritten (name a new file)", out.display()),
        _ => format!("{}: {e}", out.display()),
    })?;
    // From here on the file is this build's own: a failed build does not leave half of one.
    let written = (|| {
        file.set_len(geo.disk_sectors * SECTOR).map_err(|e| format!("{}: {e}", out.display()))?;
        write_partition_tables(&mut file, &geo)?;
        write_volume(&mut file, geo, root, payload.bytes(), progress)?;
        file.sync_all().map_err(|e| format!("{}: {e}", out.display()))?;
        drop(file);
        let info = verify_image(out)?;
        for f in &payload.files {
            let at = if f.kind == PayloadKind::Loader { format!("\\EFI\\BOOT\\{}", f.name) } else { format!("\\{}", f.name) };
            if !info.files.iter().any(|(p, len, _)| *p == at && *len == f.len) {
                return Err(format!("{at} did not read back from the image"));
            }
        }
        Ok(info)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(out);
    }
    written
}

// ---------------------------------------------------------------------------------------------
// Reading an image back
// ---------------------------------------------------------------------------------------------

/// A file or directory found on the volume.
#[derive(Clone, Debug)]
pub struct Found {
    /// `\EFI\BOOT\BOOTX64.EFI`
    pub path: String,
    pub is_dir: bool,
    pub len: u64,
    first_cluster: u32,
}

pub struct EspImage {
    file: File,
    geo: Geometry,
    fat: Vec<u8>,
}

impl EspImage {
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; len];
        let mut f = &self.file;
        f.seek(SeekFrom::Start(offset)).and_then(|_| f.read_exact(&mut buf)).map_err(|e| format!("read at {offset:#x}: {e}"))?;
        Ok(buf)
    }

    /// Checks one GPT copy and returns `(first, last)` LBA of its EFI system partition.
    fn check_gpt(&self, own_lba: u64, what: &str) -> Result<(u64, u64), String> {
        let mut h = self.read_at(own_lba * SECTOR, SECTOR as usize).map_err(|e| format!("the {what} GPT header: {e}"))?;
        let stored = get32(&h, 16);
        put32(&mut h, 16, 0);
        if &h[..8] != b"EFI PART" || get32(&h, 12) as usize != GPT_HEADER_LEN || crc32_ieee(&h[..GPT_HEADER_LEN]) != stored {
            return Err(format!("the {what} GPT header is damaged"));
        }
        let (other, entries_lba) = (get64(&h, 32), get64(&h, 72));
        // The primary names the backup in the last sector, and the backup the primary in sector 1.
        if get64(&h, 24) != own_lba || other != self.geo.disk_sectors - own_lba || get32(&h, 80) as u64 != GPT_ENTRY_COUNT || get32(&h, 84) as u64 != GPT_ENTRY_LEN {
            return Err(format!("the {what} GPT header does not describe this disk"));
        }
        let entries = self.read_at(entries_lba * SECTOR, (GPT_ENTRY_SECTORS * SECTOR) as usize).map_err(|e| format!("the {what} GPT entries: {e}"))?;
        if crc32_ieee(&entries) != get32(&h, 88) {
            return Err(format!("the {what} GPT entries are damaged"));
        }
        let esp = entries.chunks_exact(GPT_ENTRY_LEN as usize).find(|e| e[..16] == ESP_TYPE_GUID).ok_or(format!("the {what} GPT lists no EFI system partition"))?;
        let (first, last) = (get64(esp, 32), get64(esp, 40));
        if first < get64(&h, 40) || last > get64(&h, 48) || first > last {
            return Err(format!("the {what} GPT's EFI system partition lies outside the usable sectors"));
        }
        Ok((first, last))
    }

    /// Opens an image read-only and checks its partition tables and the volume's header.
    pub fn open(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let file = File::open(path).map_err(|e| format!("{shown}: {e}"))?;
        let disk_sectors = file.metadata().map_err(|e| format!("{shown}: {e}"))?.len() / SECTOR;
        if disk_sectors < 2 * MIB_SECTORS {
            return Err(format!("{shown}: too small for a boot image"));
        }
        let mut image = Self { file, geo: Geometry { disk_sectors, part_first: 0, part_sectors: 0, sectors_per_cluster: 1, fat_sectors: 0, clusters: 0 }, fat: vec![] };
        let mbr = image.read_at(0, SECTOR as usize)?;
        if mbr[510..] != [0x55, 0xAA] || mbr[450] != 0xEE || get32(&mbr, 454) != 1 {
            return Err(format!("{shown}: no protective MBR (not a GPT disk image)"));
        }
        let primary = image.check_gpt(1, "primary").map_err(|e| format!("{shown}: {e}"))?;
        let backup = image.check_gpt(disk_sectors - 1, "backup").map_err(|e| format!("{shown}: {e}"))?;
        if primary != backup {
            return Err(format!("{shown}: the two GPT copies disagree"));
        }
        let (part_first, part_sectors) = (primary.0, primary.1 - primary.0 + 1);
        let boot = image.read_at(part_first * SECTOR, SECTOR as usize)?;
        let backup_boot = image.read_at((part_first + FAT_BACKUP_BOOT_SECTOR) * SECTOR, SECTOR as usize)?;
        let (sectors_per_cluster, fat_sectors) = (u64::from(boot[13]), u64::from(get32(&boot, 36)));
        let header_ok = boot[510..] == [0x55, 0xAA]
            && boot == backup_boot
            && u64::from(get16(&boot, 11)) == SECTOR
            && sectors_per_cluster.is_power_of_two()
            && u64::from(get16(&boot, 14)) == FAT_RESERVED_SECTORS
            && u64::from(boot[16]) == FAT_COPIES
            && u64::from(get32(&boot, 28)) == part_first
            && u64::from(get32(&boot, 32)) == part_sectors
            && get32(&boot, 44) == ROOT_CLUSTER
            && &boot[82..90] == b"FAT32   ";
        if !header_ok {
            return Err(format!("{shown}: the EFI system partition holds no FAT32 volume of this builder's shape"));
        }
        let clusters = part_sectors.saturating_sub(FAT_RESERVED_SECTORS + FAT_COPIES * fat_sectors) / sectors_per_cluster;
        if clusters < FAT32_MIN_CLUSTERS || (clusters + 2) * 4 > fat_sectors * SECTOR {
            return Err(format!("{shown}: {clusters} clusters is not a FAT32 volume"));
        }
        image.geo = Geometry { disk_sectors, part_first, part_sectors, sectors_per_cluster, fat_sectors, clusters };
        let fat_bytes = (fat_sectors * SECTOR) as usize;
        let fat = image.read_at(image.geo.fat_start() * SECTOR, fat_bytes)?;
        if fat != image.read_at((image.geo.fat_start() + fat_sectors) * SECTOR, fat_bytes)? {
            return Err(format!("{shown}: the two FAT copies differ"));
        }
        image.fat = fat;
        Ok(image)
    }

    /// The clusters of a chain, in order.
    fn chain(&self, first: u32) -> Result<Vec<u32>, String> {
        let mut chain = Vec::new();
        let mut cluster = first;
        while cluster < 0x0FFF_FFF8 {
            if cluster < 2 || u64::from(cluster) >= self.geo.clusters + 2 || chain.len() as u64 > self.geo.clusters {
                return Err(format!("a cluster chain leaves the volume at cluster {cluster}"));
            }
            chain.push(cluster);
            cluster = get32(&self.fat, cluster as usize * 4) & 0x0FFF_FFFF;
        }
        Ok(chain)
    }

    /// Streams `len` bytes (all of the chain when `None`) into `out`.
    fn copy_chain(&self, first: u32, len: Option<u64>, out: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
        let chain = if first == 0 { Vec::new() } else { self.chain(first)? };
        let cluster_bytes = self.geo.cluster_bytes();
        let mut left = len.unwrap_or(chain.len() as u64 * cluster_bytes);
        if left > chain.len() as u64 * cluster_bytes {
            return Err("a file is longer than its cluster chain".into());
        }
        // Runs of consecutive clusters are read at once.
        let mut i = 0;
        while left > 0 {
            let mut run = 1;
            while i + run < chain.len() && chain[i + run] == chain[i] + run as u32 && (run as u64) * cluster_bytes < COPY_CHUNK as u64 {
                run += 1;
            }
            let n = (run as u64 * cluster_bytes).min(left);
            out(&self.read_at(self.geo.cluster_offset(chain[i]), n as usize)?)?;
            left -= n;
            i += run;
        }
        Ok(())
    }

    fn walk(&self, dir_cluster: u32, prefix: &str, found: &mut Vec<Found>) -> Result<(), String> {
        let mut table = Vec::new();
        self.copy_chain(dir_cluster, None, &mut |b| {
            table.extend_from_slice(b);
            Ok(())
        })?;
        // Long-name pieces seen since the last short entry: `(order, checksum, 13 units)`.
        let mut pieces: Vec<(u8, u8, [u16; LFN_CHARS_PER_ENTRY])> = Vec::new();
        for e in table.chunks_exact(DIR_ENTRY_LEN) {
            match (e[0], e[11]) {
                (0x00, _) => break,
                (0xE5, _) => pieces.clear(),
                (order, ATTR_LONG_NAME) => {
                    let mut units = [0u16; LFN_CHARS_PER_ENTRY];
                    for (i, unit) in units.iter_mut().enumerate() {
                        *unit = get16(e, lfn_offset(i));
                    }
                    pieces.push((order & 0x3F, e[13], units));
                }
                (_, attr) if attr & ATTR_VOLUME != 0 => pieces.clear(),
                (_, attr) => {
                    let short: [u8; 11] = e[..11].try_into().expect("11 bytes");
                    let long = std::mem::take(&mut pieces);
                    if &short == b".          " || &short == b"..         " {
                        continue;
                    }
                    // The long name counts only when every piece is there, in order, for this
                    // very short name.
                    let whole = !long.is_empty() && long.iter().rev().enumerate().all(|(i, p)| usize::from(p.0) == i + 1 && p.1 == short_name_checksum(&short));
                    let name = if whole {
                        let units: Vec<u16> = long.iter().rev().flat_map(|p| p.2).take_while(|&u| u != 0).collect();
                        String::from_utf16(&units).map_err(|_| "a long file name is not UTF-16".to_string())?
                    } else {
                        let (base, ext) = (String::from_utf8_lossy(&short[..8]), String::from_utf8_lossy(&short[8..]));
                        let (base, ext) = (base.trim_end(), ext.trim_end());
                        if ext.is_empty() { base.to_string() } else { format!("{base}.{ext}") }
                    };
                    let path = format!("{prefix}\\{name}");
                    let first_cluster = u32::from(get16(e, 20)) << 16 | u32::from(get16(e, 26));
                    let is_dir = attr & ATTR_DIRECTORY != 0;
                    found.push(Found { path: path.clone(), is_dir, len: u64::from(get32(e, 28)), first_cluster });
                    if is_dir {
                        if found.len() > 4096 {
                            return Err("more directories than a boot volume holds".into());
                        }
                        self.walk(first_cluster, &path, found)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Everything on the volume, a directory before its contents.
    pub fn list(&self) -> Result<Vec<Found>, String> {
        let mut found = Vec::new();
        self.walk(ROOT_CLUSTER, "", &mut found)?;
        Ok(found)
    }

    /// Streams one file into `out`; returns its CRC-32.
    pub fn copy_out(&self, found: &Found, out: &mut dyn Write) -> Result<u32, String> {
        let mut crc = Crc32::new();
        self.copy_chain(found.first_cluster, Some(found.len), &mut |b| {
            crc.update(b);
            out.write_all(b).map_err(|e| format!("{}: {e}", found.path))
        })?;
        Ok(crc.finish())
    }
}

/// Which folder of a volume holds the payloads: `\EFI\makepados` when it has a kernel, else
/// the root; the loader from there, else `\EFI\BOOT`.
fn payload_paths(found: &[Found]) -> Result<Vec<(&'static str, PayloadKind, &Found)>, String> {
    let at = |dir: &str, name: &str| found.iter().find(|f| !f.is_dir && f.path.eq_ignore_ascii_case(&format!("{dir}\\{name}")));
    let sub = format!("\\EFI\\{ESP_DIR}");
    let kernel_in = |dir: &str| PAYLOAD_NAMES.iter().any(|(n, k)| *k == PayloadKind::Kernel && at(dir, n).is_some());
    let dir = if kernel_in(&sub) {
        sub.as_str()
    } else if kernel_in("") {
        ""
    } else {
        return Err("the image holds no makepados.elf.lz4 or makepados.elf".into());
    };
    let loader = at(dir, LOADER_NAME).or_else(|| at("\\EFI\\BOOT", LOADER_NAME)).ok_or("the image holds no BOOTX64.EFI")?;
    let mut picked = vec![(LOADER_NAME, PayloadKind::Loader, loader)];
    for (name, kind) in PAYLOAD_NAMES {
        if let Some(f) = at(dir, name).filter(|_| !picked.iter().any(|p| p.1 == kind)) {
            picked.push((name, kind, f));
        }
    }
    Ok(picked)
}

/// Opens an image, checks it and lists its files with their CRC-32, and the SHA-256 of the
/// whole image. An image that would not boot (no loader, no kernel) is refused.
pub fn verify_image(path: &Path) -> Result<ImageInfo, String> {
    let image = EspImage::open(path)?;
    let found = image.list()?;
    payload_paths(&found).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut files = Vec::new();
    for f in found.iter().filter(|f| !f.is_dir) {
        files.push((f.path.clone(), f.len, image.copy_out(f, &mut std::io::sink())?));
    }
    let bytes = image.geo.disk_sectors * SECTOR;
    Ok(ImageInfo { path: path.to_path_buf(), bytes, sha256: sha256_file(path, &mut |_, _| {})?, files })
}

/// Copies the payload of an image into `dir` (a new, empty folder) and checks it as
/// `Payload::from_dir` does.
pub fn extract_payload(image_path: &Path, dir: &Path) -> Result<Payload, String> {
    let image = EspImage::open(image_path)?;
    let found = image.list()?;
    for (name, _, f) in payload_paths(&found).map_err(|e| format!("{}: {e}", image_path.display()))? {
        let dest = dir.join(name);
        let mut out = OpenOptions::new().write(true).create_new(true).open(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        image.copy_out(f, &mut out)?;
        out.sync_all().map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    Payload::from_dir(dir)
}

/// One staged file: its name on the ESP, length and SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedFile {
    pub name: &'static str,
    pub len: u64,
    pub sha256: String,
}

/// A checked copy of a payload in this app's scratch folder: every write reads from it, so what
/// was checked is what is written. Whoever made it removes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedFiles {
    /// The folder or image it came from.
    pub source: PathBuf,
    pub dir: PathBuf,
    pub payload: Payload,
    pub files: Vec<StagedFile>,
}

/// Staged files with the bootable stick image: the source itself when it is one, else one built
/// from the payload in `dir`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedPayload {
    pub staged: StagedFiles,
    pub image: ImageInfo,
    pub image_is_source: bool,
}

impl std::ops::Deref for StagedPayload {
    type Target = StagedFiles;
    fn deref(&self) -> &StagedFiles {
        &self.staged
    }
}

impl StagedPayload {
    pub fn bytes(&self) -> u64 {
        self.payload.bytes()
    }

    pub fn detail(&self) -> String {
        let image = format!("{} · SHA-256 {}…", mib(self.image.bytes), &self.image.sha256[..16]);
        let mut lines = vec![match self.image_is_source {
            true => format!("Image {} · {image}", self.source.display()),
            false => format!("Folder {} → stick image {image}", self.source.display()),
        }];
        lines.extend(self.files.iter().map(|f| format!("{:<20} {:>10}  sha256 {}…", f.name, mib(f.len), &f.sha256[..16])));
        lines.join("\n")
    }
}

fn copy_hashed(src: &Path, dst: &Path) -> Result<String, String> {
    let mut from = File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let mut to = OpenOptions::new().write(true).create_new(true).open(dst).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("{}: exists already; nothing is overwritten (name a new file)", dst.display()),
        _ => format!("{}: {e}", dst.display()),
    })?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; COPY_CHUNK]);
    loop {
        match from.read(&mut buf).map_err(|e| format!("{}: {e}", src.display()))? {
            0 => break,
            n => {
                h.update(&buf[..n]);
                to.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", dst.display()))?;
            }
        }
    }
    to.sync_all().map_err(|e| format!("{}: {e}", dst.display()))?;
    Ok(hex(&h.finalize()))
}

/// The image `stage_payload` builds from a payload folder, in its scratch folder.
pub const STAGED_IMAGE: &str = "makepados-x86.img";

/// Checks a payload folder or image and copies its payload into a new scratch folder, with the
/// SHA-256 of every file. A failed check leaves no folder behind.
pub fn stage_files(source: &Path) -> Result<StagedFiles, String> {
    let meta = std::fs::metadata(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let dir = scratch_dir("x86-payload")?;
    let staged = (|| {
        let payload = if meta.is_dir() {
            for f in Payload::from_dir(source)?.files {
                copy_hashed(&f.source, &dir.join(f.name))?;
            }
            Payload::from_dir(&dir)?
        } else {
            extract_payload(source, &dir)?
        };
        let files = payload.files.iter().map(|f| Ok(StagedFile { name: f.name, len: f.len, sha256: sha256_file(&f.source, &mut |_, _| {})? })).collect::<Result<_, String>>()?;
        Ok(StagedFiles { source: source.to_path_buf(), dir: dir.clone(), payload, files })
    })();
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    staged
}

/// `stage_files`, and the stick image: a folder's payload is built into one in the scratch folder.
pub fn stage_payload(source: &Path, progress: &mut dyn FnMut(u64, u64)) -> Result<StagedPayload, String> {
    let staged = stage_files(source)?;
    let image_is_source = !source.is_dir();
    let image = match image_is_source {
        true => verify_image(source),
        false => build_image(&staged.payload, &staged.dir.join(STAGED_IMAGE), None, progress),
    };
    match image {
        Ok(image) => Ok(StagedPayload { staged, image, image_is_source }),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staged.dir);
            Err(e)
        }
    }
}

/// Publishes a staged image as a new file at `out` and checks the copy's SHA-256.
pub fn publish_image(image: &ImageInfo, out: &Path) -> Result<(), String> {
    refuse_device_path(out)?;
    let sha = copy_hashed(&image.path, out)?;
    if sha != image.sha256 {
        let _ = std::fs::remove_file(out);
        return Err(format!("{}: the copy's SHA-256 {sha} is not the image's {}: the staged image changed; check the payload again", out.display(), image.sha256));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal PE32+ x86-64 header: what the loader check reads.
    pub(crate) fn test_efi(body_len: usize) -> Vec<u8> {
        let mut efi = vec![0u8; 0x80 + body_len];
        efi[..2].copy_from_slice(b"MZ");
        put32(&mut efi, 0x3C, 0x40);
        efi[0x40..0x44].copy_from_slice(b"PE\0\0");
        put16(&mut efi, 0x44, PE_MACHINE_X86_64);
        for (i, b) in efi[0x80..].iter_mut().enumerate() {
            *b = (i * 7 % 251) as u8;
        }
        efi
    }

    /// An x86-64 ELF64 header followed by a patterned body.
    pub(crate) fn test_kernel(body_len: usize) -> Vec<u8> {
        let mut elf = vec![0u8; 64 + body_len];
        elf[..4].copy_from_slice(b"\x7FELF");
        elf[4] = 2;
        put16(&mut elf, 18, ELF_MACHINE_X86_64);
        for (i, b) in elf[64..].iter_mut().enumerate() {
            *b = (i * 13 % 241) as u8;
        }
        elf
    }

    /// A payload folder: the loader, an LZ4 kernel, an LZ4 JIT image, a plain store and a
    /// network identity.
    pub(crate) fn test_payload_dir(tag: &str) -> PathBuf {
        let dir = scratch_dir(tag).unwrap();
        std::fs::write(dir.join(LOADER_NAME), test_efi(70_000)).unwrap();
        std::fs::write(dir.join("makepados.elf.lz4"), dho900_pkg::entries::test_mkplz4(&test_kernel(300_000))).unwrap();
        std::fs::write(dir.join("makepad-jit.lz4"), dho900_pkg::entries::test_mkplz4(&[9u8; 150_000])).unwrap();
        std::fs::write(dir.join("store.img"), vec![5u8; 1_000_003]).unwrap();
        std::fs::write(dir.join("makepados.net"), b"ip=192.0.2.10/24 gw=192.0.2.1\n").unwrap();
        dir
    }

    #[test]
    fn payload_folders_are_checked_as_the_loader_takes_them() {
        let dir = test_payload_dir("payload");
        // A plain kernel beside the LZ4 one is not taken: the loader opens the LZ4 one first.
        std::fs::write(dir.join("makepados.elf"), test_kernel(10)).unwrap();
        let p = Payload::from_dir(&dir).unwrap();
        let names: Vec<_> = p.files.iter().map(|f| f.name).collect();
        assert_eq!(names, [LOADER_NAME, "makepados.elf.lz4", "makepad-jit.lz4", "store.img", "makepados.net"]);
        assert!(p.summary().starts_with("BOOTX64.EFI 68.5 KiB · makepados.elf.lz4") && p.summary().ends_with("makepados.net 30 B"), "{}", p.summary());
        // An ESP-shaped folder: the payload in EFI/makepados.
        let esp = scratch_dir("payload-esp").unwrap();
        let sub = esp.join("EFI").join(ESP_DIR);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(LOADER_NAME), test_efi(10)).unwrap();
        std::fs::write(sub.join("makepados.elf"), test_kernel(10)).unwrap();
        assert_eq!(Payload::from_dir(&esp).unwrap().files.len(), 2);
        // Refusals: an AArch64 kernel, a damaged LZ4 header, a loader that is not x86-64, a bad
        // network identity, no kernel at all.
        let refuse = |file: &str, bytes: Vec<u8>, want: &str| {
            let d = test_payload_dir("payload-bad");
            std::fs::remove_file(d.join("makepados.elf.lz4")).unwrap();
            std::fs::write(d.join("makepados.elf"), test_kernel(10)).unwrap();
            std::fs::write(d.join(file), bytes).unwrap();
            let err = Payload::from_dir(&d).unwrap_err();
            assert!(err.contains(want), "{file}: {err}");
            std::fs::remove_dir_all(&d).unwrap();
        };
        refuse("makepados.elf", dho900_pkg::entries::test_elf(&[1; 8]), "not an x86-64 ELF kernel");
        let mut lz4 = dho900_pkg::entries::test_mkplz4(&[1; 100]);
        lz4[20] ^= 1;
        refuse("makepad-jit.lz4", lz4, "not a valid MKPLZ401");
        let mut arm = test_efi(10);
        put16(&mut arm, 0x44, 0xAA64);
        refuse(LOADER_NAME, arm, "not an x86-64 UEFI application");
        refuse("makepados.net", b"ip=nonsense".to_vec(), "not `ip=");
        let empty = scratch_dir("payload-empty").unwrap();
        assert!(Payload::from_dir(&empty).unwrap_err().contains("no makepados.elf"));
        for d in [dir, esp, empty] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn images_build_read_back_and_extract_byte_for_byte() {
        let dir = test_payload_dir("image");
        let payload = Payload::from_dir(&dir).unwrap();
        let out = dir.join("stick.img");
        let mut last = (0, 0);
        // 36 MiB: the smallest FAT32 volume this builder makes, so the test stays quick.
        let info = build_image(&payload, &out, Some(36), &mut |done, total| last = (done, total)).unwrap();
        assert_eq!(last, (payload.bytes(), payload.bytes()), "progress reaches the payload's size");
        assert_eq!(info.bytes, 36 * MIB);
        assert_eq!((auto_megabytes(payload.bytes()), auto_megabytes(400 * MIB)), (MIN_MEGABYTES, 454), "a 48 MiB floor, else the payload and an eighth");
        assert_eq!(info.sha256, sha256_file(&out, &mut |_, _| {}).unwrap());
        let paths: Vec<&str> = info.files.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(paths, ["\\EFI\\BOOT\\BOOTX64.EFI", "\\makepados.elf.lz4", "\\makepad-jit.lz4", "\\store.img", "\\makepados.net"]);
        assert!(info.detail().contains("crc32"));
        // Every file reads back byte for byte, extracted into a staging folder.
        let staged = scratch_dir("image-staged").unwrap();
        let back = extract_payload(&out, &staged).unwrap();
        for (a, b) in payload.files.iter().zip(&back.files) {
            assert_eq!((a.name, a.len), (b.name, b.len));
            assert_eq!(std::fs::read(&a.source).unwrap(), std::fs::read(&b.source).unwrap(), "{}", a.name);
        }
        // Never over an existing file; never too small; a damaged table is caught.
        assert!(build_image(&payload, &out, None, &mut |_, _| {}).unwrap_err().contains("exists already"));
        assert!(build_image(&payload, &dir.join("tiny.img"), Some(20), &mut |_, _| {}).unwrap_err().contains("too small"));
        assert!(!dir.join("tiny.img").exists());
        let bad = dir.join("bad.img");
        std::fs::copy(&out, &bad).unwrap();
        let mut f = OpenOptions::new().write(true).open(&bad).unwrap();
        write_at(&mut f, &[0xFF], info.bytes - SECTOR + 30).unwrap();
        drop(f);
        assert!(verify_image(&bad).unwrap_err().contains("backup GPT header is damaged"));
        assert!(refuse_device_path(Path::new(r"\\.\PhysicalDrive1")).is_err());
        #[cfg(unix)]
        assert!(refuse_device_path(Path::new("/dev/new-image")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(staged).unwrap();
    }

    #[test]
    fn staging_copies_a_folder_or_an_image_with_every_files_sha256() {
        let dir = test_payload_dir("stage");
        let from_dir = stage_payload(&dir, &mut |_, _| {}).unwrap();
        assert!(!from_dir.image_is_source && from_dir.dir.starts_with(std::env::temp_dir()));
        assert_eq!((from_dir.image.path.clone(), from_dir.image.bytes), (from_dir.dir.join(STAGED_IMAGE), MIN_MEGABYTES * MIB));
        assert_eq!(from_dir.files.len(), 5);
        assert_eq!(from_dir.files[0].sha256, hex(&dho900_pkg::sha256(&test_efi(70_000))));
        assert!(from_dir.detail().starts_with("Folder ") && from_dir.detail().contains("→ stick image 48.0 MiB"));
        let out = dir.join("stick.img");
        build_image(&from_dir.payload, &out, Some(36), &mut |_, _| {}).unwrap();
        let from_image = stage_payload(&out, &mut |_, _| {}).unwrap();
        assert_eq!(from_image.files, from_dir.files, "the image carries the very same files");
        assert!(from_image.detail().starts_with("Image ") && from_image.image_is_source && from_image.image.path == out);
        std::fs::write(dir.join("not.img"), [0u8; 4096]).unwrap();
        assert!(stage_payload(&dir.join("not.img"), &mut |_, _| {}).is_err());
        let published = dir.join("published.img");
        publish_image(&from_dir.image, &published).unwrap();
        assert_eq!(sha256_file(&published, &mut |_, _| {}).unwrap(), from_dir.image.sha256);
        assert!(publish_image(&from_dir.image, &published).unwrap_err().contains("exists already"));
        for d in [&dir, &from_dir.dir, &from_image.dir] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }
}
