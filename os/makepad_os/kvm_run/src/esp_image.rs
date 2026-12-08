//! `makepad-kvm disk esp ...`: a bootable EFI system partition image (lane 5D).
//!
//! `create` writes a disk image a UEFI machine boots from: a protective MBR, a GPT with one
//! EFI system partition, and in it a FAT32 volume with long file names that holds
//! `\EFI\BOOT\BOOTX64.EFI` (the loader), `\makepados.elf` (the kernel) and, when given,
//! `\makepad-jit`, `\store.img` and `\makepados.net`. `show` reads such an image back: it
//! checks both GPT copies and lists every file with its size and CRC-32.
//!
//! The output is opened with `create_new`: the command never overwrites a file and never
//! opens a device. Putting the image on a stick is the operator's own act, with their own
//! tool; nothing here writes to a disk.

use makepad_os_core::abi::{crc32_ieee, NetBootCfg};
use makepad_os_core::gpt::{self, GptEntry, LbaWrite, NsGeometry};
use makepad_os_core::hal::HalError;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const SECTOR: u64 = 512;
const MIB_SECTORS: u64 = (1 << 20) / SECTOR;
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
/// Below this many clusters a volume is FAT16 to every reader, whatever its header says.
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
/// 2026-01-01, 00:00: every entry's time stamp. The image does not depend on the clock.
const FAT_DATE: u16 = (46 << 9) | (1 << 5) | 1;
const VOLUME_LABEL: &[u8; 11] = b"MAKEPADOS  ";
const COPY_CHUNK: usize = 1 << 20;

const USAGE: &str = "\
makepad-kvm disk esp create <out.img> --size-mb N --efi <BOOTX64.EFI> --kernel <elf>
                            [--jit <file>] [--store <store.img>] [--net <file>]
makepad-kvm disk esp show <image>";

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
fn random_guid() -> [u8; 16] {
    let mut guid = random_bytes::<16>();
    guid[7] = (guid[7] & 0x0F) | 0x40;
    guid[8] = (guid[8] & 0x3F) | 0x80;
    guid
}

// ---------------------------------------------------------------------------------------------
// What goes on the volume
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

    fn file(name: &str, source: &str) -> Result<Self, String> {
        let meta = std::fs::metadata(source).map_err(|e| format!("{source}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{source}: not a regular file"));
        }
        if meta.len() > u64::from(u32::MAX) {
            return Err(format!("{source}: {} bytes is more than a FAT32 file holds", meta.len()));
        }
        Ok(Self { name: name.into(), node: Node::File { source: source.into(), len: meta.len() }, first_cluster: 0, clusters: 0 })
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
    let fold = |s: &str, max: usize| -> Vec<u8> { s.bytes().filter(|b| *b != b' ' && *b != b'.').map(|b| if b.is_ascii_alphanumeric() { b.to_ascii_uppercase() } else { b'_' }).take(max).collect() };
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
        let chars = &units[piece * LFN_CHARS_PER_ENTRY..][..LFN_CHARS_PER_ENTRY];
        let mut e = [0u8; DIR_ENTRY_LEN];
        e[0] = (piece as u8 + 1) | if piece == pieces - 1 { LFN_LAST } else { 0 };
        e[11] = ATTR_LONG_NAME;
        e[13] = checksum;
        // Thirteen characters in three runs: bytes 1..11, 14..26 and 28..32.
        for (i, &unit) in chars.iter().enumerate() {
            let at = match i {
                0..=4 => 1 + 2 * i,
                5..=10 => 14 + 2 * (i - 5),
                _ => 28 + 2 * (i - 11),
            };
            put16(&mut e, at, unit);
        }
        entries.push(e);
    }
    Ok(entries)
}

/// The geometry of the FAT32 volume inside the partition.
#[derive(Clone, Copy, Debug)]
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
                return Ok(Self { disk_sectors, part_first: ESP_FIRST_LBA, part_sectors, sectors_per_cluster, fat_sectors, clusters });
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
            return Err(format!("{what} does not fit: the volume has {} MiB; pass a larger --size-mb", self.geo.clusters * self.geo.cluster_bytes() >> 20));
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
    fn dir_slots(entries: &[Entry]) -> Result<usize, String> {
        let mut slots = 0;
        for e in entries {
            slots += 1 + if exact_short_name(&e.name).is_some() { 0 } else { e.name.len().div_ceil(LFN_CHARS_PER_ENTRY) };
            if !e.name.is_ascii() {
                return Err(format!("{:?}: file names on the boot volume are ASCII", e.name));
            }
        }
        Ok(slots)
    }

    /// Gives every entry its clusters, a directory before what it holds.
    fn place(&mut self, entries: &mut [Entry]) -> Result<(), String> {
        for e in entries.iter_mut() {
            let bytes = match &e.node {
                Node::Dir(children) => ((2 + Self::dir_slots(children)?) * DIR_ENTRY_LEN) as u64,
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

/// One directory's table. `own` and `parent` are its and its parent's first clusters; the
/// root has neither a `.` nor a `..`, and starts with the volume label.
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
                let short = alias_short_name(&e.name, &taken)?;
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

fn write_at(out: &File, bytes: &[u8], offset: u64) -> Result<(), String> {
    out.write_all_at(bytes, offset).map_err(|e| format!("write: {e}"))
}

/// Writes every directory table and file below `entries`.
fn write_tree(out: &File, geo: &Geometry, entries: &[Entry], own: u32) -> Result<(), String> {
    for e in entries {
        match &e.node {
            Node::Dir(children) => {
                // A directory right under the root names cluster 0 as its parent.
                let parent = if own == ROOT_CLUSTER { 0 } else { own };
                let table = dir_table(children, Some((e.first_cluster, parent)), (u64::from(e.clusters) * geo.cluster_bytes()) as usize)?;
                write_at(out, &table, geo.cluster_offset(e.first_cluster))?;
                write_tree(out, geo, children, e.first_cluster)?;
            }
            Node::File { source, len } => {
                let file = File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
                let mut buf = vec![0u8; COPY_CHUNK.min(*len as usize)];
                let mut done = 0u64;
                while done < *len {
                    let n = buf.len().min((*len - done) as usize);
                    // A source that shrank since it was measured would leave a hole: refuse.
                    file.read_exact_at(&mut buf[..n], done).map_err(|e| format!("{}: {e}", source.display()))?;
                    write_at(out, &buf[..n], geo.cluster_offset(e.first_cluster) + done)?;
                    done += n as u64;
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

/// The image file as the sectors `gpt::write_table` writes.
struct Sectors<'a>(&'a File);

impl LbaWrite for Sectors<'_> {
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
        self.0.write_all_at(buf, lba * SECTOR).map_err(|_| HalError::Io)
    }
}

/// The protective MBR and both GPT copies, with the one partition: written by the same code
/// that writes the test disks the kernel's GPT reader is checked against.
fn write_partition_tables(out: &File, geo: &Geometry) -> Result<(), String> {
    let esp = GptEntry { type_guid: ESP_TYPE_GUID, unique_guid: random_guid(), first_lba: geo.part_first, last_lba: geo.part_first + geo.part_sectors - 1, attrs: 0 };
    let disk = NsGeometry { lba_count: geo.disk_sectors, lba_shift: 9 };
    gpt::write_named_table(&mut Sectors(out), &disk, random_guid(), &[esp], &[ESP_NAME]).map_err(|e| format!("the partition tables: {e:?}"))
}

struct CreateArgs<'a> {
    out: &'a str,
    megabytes: u64,
    efi: &'a str,
    kernel: &'a str,
    jit: Option<&'a str>,
    store: Option<&'a str>,
    net: Option<&'a str>,
}

/// The first bytes of `path` must be `magic`: a kernel in the loader's place boots nothing.
fn expect_magic(path: &str, magic: &[u8], what: &str) -> Result<(), String> {
    let mut head = vec![0u8; magic.len()];
    let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    if file.read_exact_at(&mut head, 0).is_err() || head != magic {
        return Err(format!("{path}: not {what}"));
    }
    Ok(())
}

/// Refuses an output that is, or would lie among, device nodes. `create_new` already refuses
/// anything that exists; this also keeps a new file out of `/dev`.
fn refuse_device_path(out: &str) -> Result<(), String> {
    let path = Path::new(out);
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if parent.starts_with("/dev") || path.starts_with("/dev") {
        return Err(format!("{out}: refusing to write under /dev; write an image file and copy it to the device yourself"));
    }
    Ok(())
}

fn create(args: &CreateArgs) -> Result<Geometry, String> {
    let geo = Geometry::for_disk(args.megabytes)?;
    expect_magic(args.efi, b"MZ", "an EFI application (no MZ header)")?;
    expect_magic(args.kernel, b"\x7FELF", "an ELF kernel")?;
    if let Some(net) = args.net {
        let text = std::fs::read(net).map_err(|e| format!("{net}: {e}"))?;
        if text.len() > NetBootCfg::MAX_FILE_LEN || NetBootCfg::parse(&text).is_none() {
            return Err(format!("{net}: not a network identity the loader accepts (`ip=a.b.c.d/prefix [gw=a.b.c.d]`, at most {} bytes)", NetBootCfg::MAX_FILE_LEN));
        }
    }
    let mut root = vec![
        Entry::dir("EFI", vec![Entry::dir("BOOT", vec![Entry::file("BOOTX64.EFI", args.efi)?])]),
        Entry::file("makepados.elf", args.kernel)?,
    ];
    for (name, source) in [("makepad-jit", args.jit), ("store.img", args.store), ("makepados.net", args.net)] {
        if let Some(source) = source {
            root.push(Entry::file(name, source)?);
        }
    }
    let mut layout = Layout::new(geo);
    let (root_first, root_clusters) = layout.take(((1 + Layout::dir_slots(&root)?) * DIR_ENTRY_LEN) as u64, "the root directory")?;
    debug_assert_eq!(root_first, ROOT_CLUSTER);
    layout.place(&mut root)?;

    refuse_device_path(args.out)?;
    let out = OpenOptions::new().read(true).write(true).create_new(true).open(args.out).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => format!("{}: exists already; this command never overwrites (remove it yourself, or name another file)", args.out),
        _ => format!("{}: {e}", args.out),
    })?;
    // From here on the file is this command's own: a failed build does not leave half of one.
    let written = (|| {
        out.set_len(geo.disk_sectors * SECTOR).map_err(|e| format!("{}: {e}", args.out))?;
        write_partition_tables(&out, &geo)?;
        let boot = boot_sector(&geo, u32::from_le_bytes(random_bytes::<4>()));
        let used = layout.next - ROOT_CLUSTER;
        let fsinfo = fsinfo_sector(geo.clusters as u32 - used, layout.next);
        for copy in [0, FAT_BACKUP_BOOT_SECTOR] {
            write_at(&out, &boot, (geo.part_first + copy) * SECTOR)?;
            write_at(&out, &fsinfo, (geo.part_first + copy + FAT_FSINFO_SECTOR) * SECTOR)?;
        }
        for copy in 0..FAT_COPIES {
            write_at(&out, &layout.fat, (geo.fat_start() + copy * geo.fat_sectors) * SECTOR)?;
        }
        let table = dir_table(&root, None, (u64::from(root_clusters) * geo.cluster_bytes()) as usize)?;
        write_at(&out, &table, geo.cluster_offset(ROOT_CLUSTER))?;
        write_tree(&out, &geo, &root, ROOT_CLUSTER)?;
        out.sync_all().map_err(|e| format!("{}: {e}", args.out))
    })();
    if let Err(why) = written {
        drop(out);
        let _ = std::fs::remove_file(args.out);
        return Err(why);
    }
    Ok(geo)
}

// ---------------------------------------------------------------------------------------------
// Reading an image back
// ---------------------------------------------------------------------------------------------

/// A file or directory found on the volume.
pub struct Found {
    /// `\EFI\BOOT\BOOTX64.EFI`
    pub path: String,
    pub is_dir: bool,
    pub len: u64,
    first_cluster: u32,
}

pub struct Image {
    file: File,
    geo: Geometry,
}

impl Image {
    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; len];
        self.file.read_exact_at(&mut buf, offset).map_err(|e| format!("read at {offset:#x}: {e}"))?;
        Ok(buf)
    }

    /// Checks one GPT copy and returns `(first, last)` LBA of its EFI system partition.
    fn check_gpt(file: &File, disk_sectors: u64, own_lba: u64, what: &str) -> Result<(u64, u64), String> {
        let mut h = [0u8; SECTOR as usize];
        file.read_exact_at(&mut h, own_lba * SECTOR).map_err(|e| format!("the {what} GPT header: {e}"))?;
        let stored = get32(&h, 16);
        put32(&mut h, 16, 0);
        if &h[..8] != b"EFI PART" || get32(&h, 12) as usize != GPT_HEADER_LEN || crc32_ieee(&h[..GPT_HEADER_LEN]) != stored {
            return Err(format!("the {what} GPT header is damaged"));
        }
        let (other, entries_lba) = (get64(&h, 32), get64(&h, 72));
        if get64(&h, 24) != own_lba || other != disk_sectors - own_lba || get32(&h, 80) as u64 != GPT_ENTRY_COUNT || get32(&h, 84) as u64 != GPT_ENTRY_LEN {
            return Err(format!("the {what} GPT header does not describe this disk"));
        }
        let mut entries = vec![0u8; (GPT_ENTRY_SECTORS * SECTOR) as usize];
        file.read_exact_at(&mut entries, entries_lba * SECTOR).map_err(|e| format!("the {what} GPT entries: {e}"))?;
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
    pub fn open(path: &str) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let disk_sectors = file.metadata().map_err(|e| format!("{path}: {e}"))?.len() / SECTOR;
        if disk_sectors < 2 * MIB_SECTORS {
            return Err(format!("{path}: too small for a boot image"));
        }
        let mut mbr = [0u8; SECTOR as usize];
        file.read_exact_at(&mut mbr, 0).map_err(|e| format!("{path}: {e}"))?;
        if mbr[510..] != [0x55, 0xAA] || mbr[450] != 0xEE || get32(&mbr, 454) != 1 {
            return Err(format!("{path}: no protective MBR"));
        }
        let primary = Self::check_gpt(&file, disk_sectors, 1, "primary")?;
        let backup = Self::check_gpt(&file, disk_sectors, disk_sectors - 1, "backup")?;
        if primary != backup {
            return Err(format!("{path}: the two GPT copies disagree"));
        }
        let (part_first, part_sectors) = (primary.0, primary.1 - primary.0 + 1);
        let mut boot = [0u8; SECTOR as usize];
        file.read_exact_at(&mut boot, part_first * SECTOR).map_err(|e| format!("{path}: {e}"))?;
        let mut backup_boot = [0u8; SECTOR as usize];
        file.read_exact_at(&mut backup_boot, (part_first + FAT_BACKUP_BOOT_SECTOR) * SECTOR).map_err(|e| format!("{path}: {e}"))?;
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
            return Err(format!("{path}: the EFI system partition holds no FAT32 volume of this builder's shape"));
        }
        let clusters = part_sectors.saturating_sub(FAT_RESERVED_SECTORS + FAT_COPIES * fat_sectors) / sectors_per_cluster;
        if clusters < FAT32_MIN_CLUSTERS || (clusters + 2) * 4 > fat_sectors * SECTOR {
            return Err(format!("{path}: {clusters} clusters is not a FAT32 volume"));
        }
        let image = Self { file, geo: Geometry { disk_sectors, part_first, part_sectors, sectors_per_cluster, fat_sectors, clusters } };
        let fats = (image.geo.fat_sectors * SECTOR) as usize;
        if image.read_at(image.geo.fat_start() * SECTOR, fats)? != image.read_at((image.geo.fat_start() + image.geo.fat_sectors) * SECTOR, fats)? {
            return Err(format!("{path}: the two FAT copies differ"));
        }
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
            cluster = get32(&self.read_at(self.geo.fat_start() * SECTOR + u64::from(cluster) * 4, 4)?, 0) & 0x0FFF_FFFF;
        }
        Ok(chain)
    }

    fn read_chain(&self, first: u32, len: Option<u64>) -> Result<Vec<u8>, String> {
        let chain = if first == 0 { Vec::new() } else { self.chain(first)? };
        let cluster_bytes = self.geo.cluster_bytes();
        let len = len.unwrap_or(chain.len() as u64 * cluster_bytes);
        if len > chain.len() as u64 * cluster_bytes {
            return Err("a file is longer than its cluster chain".into());
        }
        let mut out = Vec::with_capacity(len as usize);
        for cluster in chain {
            let n = cluster_bytes.min(len - out.len() as u64);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&self.read_at(self.geo.cluster_offset(cluster), n as usize)?);
        }
        Ok(out)
    }

    fn walk(&self, dir_cluster: u32, prefix: &str, found: &mut Vec<Found>) -> Result<(), String> {
        let table = self.read_chain(dir_cluster, None)?;
        // Long-name pieces seen since the last short entry: `(order, checksum, 13 units)`.
        let mut pieces: Vec<(u8, u8, [u16; LFN_CHARS_PER_ENTRY])> = Vec::new();
        for e in table.chunks_exact(DIR_ENTRY_LEN) {
            match (e[0], e[11]) {
                (0x00, _) => break,
                (0xE5, _) => pieces.clear(),
                (order, ATTR_LONG_NAME) => {
                    let mut units = [0u16; LFN_CHARS_PER_ENTRY];
                    for (i, unit) in units.iter_mut().enumerate() {
                        let at = match i {
                            0..=4 => 1 + 2 * i,
                            5..=10 => 14 + 2 * (i - 5),
                            _ => 28 + 2 * (i - 11),
                        };
                        *unit = get16(e, at);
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

    pub fn read(&self, found: &Found) -> Result<Vec<u8>, String> {
        self.read_chain(found.first_cluster, Some(found.len))
    }
}

fn show(path: &str) -> Result<(), String> {
    let image = Image::open(path)?;
    let geo = image.geo;
    println!("{path}: {} MiB, GPT ok (primary and backup), EFI system partition at sector {} of {} MiB", geo.disk_sectors / MIB_SECTORS, geo.part_first, geo.part_sectors / MIB_SECTORS);
    println!("FAT32: {} clusters of {} bytes, two FATs of {} sectors", geo.clusters, geo.cluster_bytes(), geo.fat_sectors);
    for found in image.list()? {
        if found.is_dir {
            println!("{}\\", found.path);
        } else {
            println!("{}  {} bytes  crc32 {:08x}", found.path, found.len, crc32_ieee(&image.read(&found)?));
        }
    }
    Ok(())
}

/// `makepad-kvm disk esp ...`.
pub fn command(args: &[String]) -> Result<i32, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["show", path] => show(path)?,
        ["create", out, ref options @ ..] => {
            let mut create_args = CreateArgs { out, megabytes: 0, efi: "", kernel: "", jit: None, store: None, net: None };
            let mut options = options.iter();
            while let Some(&option) = options.next() {
                let value = *options.next().ok_or_else(|| format!("{option}: missing value\nusage:\n{USAGE}"))?;
                match option {
                    "--size-mb" => create_args.megabytes = value.parse().ok().filter(|&m| m != 0).ok_or_else(|| format!("size `{value}`: expected megabytes"))?,
                    "--efi" => create_args.efi = value,
                    "--kernel" => create_args.kernel = value,
                    "--jit" => create_args.jit = Some(value),
                    "--store" => create_args.store = Some(value),
                    "--net" => create_args.net = Some(value),
                    _ => return Err(format!("{option}: unknown option\nusage:\n{USAGE}")),
                }
            }
            if create_args.megabytes == 0 || create_args.efi.is_empty() || create_args.kernel.is_empty() {
                return Err(format!("--size-mb, --efi and --kernel are required\nusage:\n{USAGE}"));
            }
            let geo = create(&create_args)?;
            println!("{out}: {} MiB, EFI system partition of {} MiB (FAT32, {} byte clusters)", create_args.megabytes, geo.part_sectors / MIB_SECTORS, geo.cluster_bytes());
            show(out)?;
        }
        _ => return Err(format!("usage:\n{USAGE}")),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh directory for one test's files, removed when the test ends (also a failed one).
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("makepad_esp_{tag}_{}_{:016x}", std::process::id(), u64::from_le_bytes(random_bytes::<8>())));
            std::fs::create_dir(&dir).expect("a fresh scratch directory");
            Self(dir)
        }
        fn path(&self, name: &str) -> String {
            self.0.join(name).to_str().expect("a UTF-8 path").to_string()
        }
        fn write(&self, name: &str, bytes: &[u8]) -> String {
            let path = self.path(name);
            std::fs::write(&path, bytes).expect("write a source file");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pattern(magic: &[u8], len: usize, seed: u32) -> Vec<u8> {
        let mut bytes: Vec<u8> = (0..len as u32).map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed) >> 13) as u8).collect();
        bytes[..magic.len()].copy_from_slice(magic);
        bytes
    }

    #[test]
    fn esp_image_fat32_lfn_roundtrip_and_gpt_valid() {
        let scratch = Scratch::new("roundtrip");
        // Sizes on both sides of a cluster border, and one file of several megabytes.
        let efi = pattern(b"MZ", 70_000, 1);
        let kernel = pattern(b"\x7FELF", 300_001, 2);
        let jit = pattern(b"\x7FELF", 512, 3);
        let store = pattern(b"", (2 << 20) + 13, 4);
        let net = b"ip=192.0.2.10/24 gw=192.0.2.1\n".to_vec();
        let sources = [("BOOTX64.EFI", &efi), ("kernel.elf", &kernel), ("jit", &jit), ("store.img", &store), ("net.txt", &net)].map(|(name, bytes)| scratch.write(name, bytes));
        let out = scratch.path("esp.img");
        let args = CreateArgs { out: &out, megabytes: 40, efi: &sources[0], kernel: &sources[1], jit: Some(&sources[2]), store: Some(&sources[3]), net: Some(&sources[4]) };
        let geo = create(&args).expect("a 40 MiB image");
        assert_eq!(std::fs::metadata(&out).unwrap().len(), 40 << 20, "the image is exactly its size");
        assert!(geo.clusters >= FAT32_MIN_CLUSTERS, "{} clusters would read as FAT16", geo.clusters);
        assert_eq!((geo.part_first, geo.part_first % MIB_SECTORS, (geo.part_first + geo.part_sectors) % MIB_SECTORS), (2048, 0, 0), "the partition is aligned to 1 MiB");

        // `open` checks the protective MBR, both GPT copies with their CRCs, the volume header
        // against its backup and the two FATs against each other.
        let image = Image::open(&out).expect("the image reads back");
        let found = image.list().expect("the directory tree");
        let names: Vec<(&str, bool, u64)> = found.iter().map(|f| (f.path.as_str(), f.is_dir, f.len)).collect();
        assert_eq!(
            names,
            [
                ("\\EFI", true, 0),
                ("\\EFI\\BOOT", true, 0),
                ("\\EFI\\BOOT\\BOOTX64.EFI", false, 70_000),
                ("\\makepados.elf", false, 300_001),
                ("\\makepad-jit", false, 512),
                ("\\store.img", false, (2 << 20) + 13),
                ("\\makepados.net", false, net.len() as u64),
            ],
            "every file under its long name, with its size"
        );
        for (path, want) in [("\\EFI\\BOOT\\BOOTX64.EFI", &efi), ("\\makepados.elf", &kernel), ("\\makepad-jit", &jit), ("\\store.img", &store), ("\\makepados.net", &net)] {
            let entry = found.iter().find(|f| f.path == path).unwrap();
            assert!(image.read(entry).unwrap() == *want, "{path} reads back byte for byte");
        }

        // The names a firmware's FAT driver sees: long names in pieces before a unique alias.
        assert_eq!(exact_short_name("BOOTX64.EFI"), Some(*b"BOOTX64 EFI"));
        assert_eq!((exact_short_name("makepados.elf"), exact_short_name("TOOLONGNAME"), exact_short_name("A.B.C")), (None, None, None));
        let alias = alias_short_name("makepados.elf", &[]).unwrap();
        assert_eq!((&alias, alias_short_name("makepados.net", &[alias]).unwrap()), (b"MAKEPA~1ELF", *b"MAKEPA~1NET"));
        assert_eq!(alias_short_name("makepad-jit", &[*b"MAKEPA~1   "]).unwrap(), *b"MAKEPA~2   ");
        let pieces = long_name_entries("makepados.elf", &alias).unwrap();
        assert_eq!((pieces.len(), pieces[0][0], pieces[0][11], pieces[0][13]), (1, 1 | LFN_LAST, ATTR_LONG_NAME, short_name_checksum(&alias)));
        let pieces = long_name_entries("a-name-of-exactly-26-chars", &alias).unwrap();
        assert_eq!((pieces.len(), pieces[0][0], pieces[1][0]), (2, 2 | LFN_LAST, 1), "13 characters per piece, the last piece first");

        // The partition tables, as a firmware reads them.
        let raw = std::fs::read(&out).unwrap();
        let sector = |lba: u64| &raw[(lba * SECTOR) as usize..][..SECTOR as usize];
        let last = raw.len() as u64 / SECTOR - 1;
        assert_eq!((&sector(1)[..8], get64(sector(1), 24), get64(sector(1), 32)), (&b"EFI PART"[..], 1, last));
        assert_eq!((get64(sector(last), 24), get64(sector(last), 32), get64(sector(last), 72)), (last, 1, last - GPT_ENTRY_SECTORS), "the backup header points back at the primary");
        assert_eq!(&sector(2)[..16], &ESP_TYPE_GUID, "the one partition is an EFI system partition");
        assert_ne!(&sector(2)[16..32], &[0u8; 16], "with an identity of its own");
        let name: Vec<u8> = ESP_NAME.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(sector(2)[56..].starts_with(&name) && sector(last - GPT_ENTRY_SECTORS)[56..].starts_with(&name), "and its name, in both copies");
        assert!(sector(2)[GPT_ENTRY_LEN as usize..].iter().all(|&b| b == 0), "and no second entry");
        let boot = sector(geo.part_first);
        assert_eq!((&boot[3..11], &boot[82..90], get32(boot, 28) as u64), (&b"MAKEPAD "[..], &b"FAT32   "[..], geo.part_first));
        let fsinfo = sector(geo.part_first + FAT_FSINFO_SECTOR);
        let used = found.iter().map(|f| if f.is_dir { 1 } else { f.len.div_ceil(geo.cluster_bytes()) }).sum::<u64>() + 1;
        assert_eq!((get32(fsinfo, 0), u64::from(get32(fsinfo, 488)), u64::from(get32(fsinfo, 492))), (0x4161_5252, geo.clusters - used, 2 + used), "the free count is what the files left");

        // Damage is noticed, not listed around.
        let damaged = scratch.path("damaged.img");
        let mut bytes = raw.clone();
        bytes[(last * SECTOR) as usize + 40] ^= 1;
        std::fs::write(&damaged, &bytes).unwrap();
        assert!(Image::open(&damaged).err().is_some_and(|e| e.contains("backup GPT header is damaged")), "a flipped bit in the backup header");

        // What cannot become a bootable volume is refused before a file exists.
        let refused = |megabytes: u64, efi: &str, kernel: &str, net: Option<&str>| {
            let out = scratch.path("refused.img");
            let result = create(&CreateArgs { out: &out, megabytes, efi, kernel, jit: None, store: None, net });
            assert!(!Path::new(&out).exists(), "a refused build left a file");
            result.err().expect("the build is refused")
        };
        assert!(refused(16, &sources[0], &sources[1], None).contains("too small"), "16 MiB is no FAT32 volume");
        assert!(refused(40, &sources[1], &sources[1], None).contains("not an EFI application"), "a kernel in the loader's place");
        assert!(refused(40, &sources[0], &sources[0], None).contains("not an ELF kernel"), "a loader in the kernel's place");
        let bad_net = scratch.write("bad-net.txt", b"ip=192.0.2.10\n");
        assert!(refused(40, &sources[0], &sources[1], Some(&bad_net)).contains("not a network identity"), "an identity the loader would ignore");
        let big = scratch.path("big.bin");
        File::create(&big).unwrap().set_len(64 << 20).unwrap();
        let out = scratch.path("full.img");
        let full = create(&CreateArgs { out: &out, megabytes: 40, efi: &sources[0], kernel: &sources[1], jit: None, store: Some(&big), net: None });
        assert!(full.err().is_some_and(|e| e.contains("does not fit")) && !Path::new(&out).exists(), "a store larger than the volume");
    }

    #[test]
    fn esp_image_refuses_existing_output() {
        let scratch = Scratch::new("refuse");
        let efi = scratch.write("BOOTX64.EFI", &pattern(b"MZ", 4096, 1));
        let kernel = scratch.write("kernel.elf", &pattern(b"\x7FELF", 4096, 2));
        let args = |out: &str| create(&CreateArgs { out, megabytes: 36, efi: &efi, kernel: &kernel, jit: None, store: None, net: None }).map(|_| ());

        // A file that is there stays exactly as it is, whatever it holds.
        let precious = scratch.write("precious.img", b"somebody's disk image");
        let refusal = args(&precious).err().expect("an existing output is refused");
        assert!(refusal.contains("exists already"), "{refusal}");
        assert_eq!(std::fs::read(&precious).unwrap(), b"somebody's disk image", "the existing file is untouched");
        // So does an image this command wrote itself a moment ago.
        let out = scratch.path("esp.img");
        args(&out).expect("the first build");
        let first = std::fs::read(&out).unwrap();
        assert!(args(&out).err().is_some_and(|e| e.contains("exists already")), "the second build onto the first");
        assert!(std::fs::read(&out).unwrap() == first, "the first image is untouched");
        // A link counts as existing, also one that leads nowhere: nothing is written through it.
        let link = scratch.path("link.img");
        std::os::unix::fs::symlink(scratch.path("nowhere.img"), &link).unwrap();
        assert!(args(&link).err().is_some_and(|e| e.contains("exists already")) && !Path::new(&scratch.path("nowhere.img")).exists(), "a dangling link");
        // Device nodes and anything among them: refused by name, before anything is opened.
        for device in ["/dev/null", "/dev/makepad-esp-test.img"] {
            let refusal = args(device).err().expect("a path under /dev is refused");
            assert!(refusal.contains("/dev") && !Path::new("/dev/makepad-esp-test.img").exists(), "{device}: {refusal}");
        }
        // The usage errors a script would hit.
        let run = |words: &[&str]| command(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert!(run(&["create", &scratch.path("x.img"), "--size-mb", "36"]).is_err_and(|e| e.contains("--efi and --kernel are required")));
        assert!(run(&["create", &scratch.path("x.img"), "--size-mb"]).is_err_and(|e| e.contains("missing value")));
        assert!(run(&["erase", &out]).is_err_and(|e| e.starts_with("usage:")));
        assert!(!Path::new(&scratch.path("x.img")).exists());
    }
}
