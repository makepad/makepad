#![forbid(unsafe_code)]
//! Sparse .mkpos.img construction and inspection. The host supplies a fresh
//! zero-filled destination and fs_exfat's MakepadVolume (feature mkpos-img).
//! All offsets outside the filesystem adapter are bytes from the start of disk.
//!
//! The cache store carries an installed pool archive (`MKPPOOL3`), its prelinked slabs and the CodeDB
//! generations sealed beside it, for the JIT the image boots. A store with neither is a valid cold store. A
//! retired `MKPJIT01` manifest an older install left is still reported, so an installer can
//! clear it.

use alloc::{format, string::String, vec, vec::Vec};
use crate::abi::{BootArch, crc32_ieee};
use crate::gpt::{self, GptEntry, GptHeader, NsGeometry, GPT_ENTRY_LEN, GPT_TABLE_ENTRIES};
use crate::hal::HalError;
use crate::jit_cache_pack::{inspect_stored, install, installed, ArchiveApp, ArchiveError, ArchiveSource, CodeDb, Install, InstallOutcome, SlabsBundle};
use crate::jit_manifest::{hash_target_tag, pool_app_digest, JitBootManifest, PoolApp, PoolTarget, JIT_CODE_SNAP_PATH, JIT_MANIFEST_BYTES,
    JIT_MANIFEST_PATH};
use crate::pool_wire::{Digest32, GenTuple, NeverCancel, SelectorV2, WireError};
use crate::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE as B};

const SECTOR: u64 = 512;
const ESP_LBA: u64 = 2048;
const ESP_TYPE: [u8; 16] = [0x28,0x73,0x2a,0xc1,0x1f,0xf8,0xd2,0x11,0xba,0x4b,0x00,0xa0,0xc9,0x3e,0xc9,0x3b];
const BASIC_DATA: [u8; 16] = [0xa2,0xa0,0xd0,0xeb,0xe5,0xb9,0x33,0x44,0x87,0xc0,0x68,0xb6,0xb7,0x26,0x99,0xc7];
const TABLE_BYTES: usize = GPT_TABLE_ENTRIES as usize * GPT_ENTRY_LEN;
const CONFIG: &str = "/boot/makepados.toml";
const HOME: &str = "/images/home.mpfs";
const RESCUE: &str = "/rescue/README.txt";
const README: &[u8] = b"Hold Alt or Option at startup and choose Rescue to check home.mpfs with mpfs fsck.\r\n";

type Result<T> = core::result::Result<T, HalError>;
pub type WriteAt<'a> = dyn FnMut(u64, &[u8]) -> Result<()> + 'a;

/// Keeps the core independent of filesystem driver crates.
pub trait ImageVolume {
    fn check_home(image: &[u8]) -> Result<()>;
    fn volume_size(files: &[(&str, &[u8])]) -> Result<u64>;
    fn format(files: &[(&str, &[u8])], partition_lba: u64, write: &mut WriteAt<'_>) -> Result<()>;
    /// Mount MAKEPADOS and read all boot and rescue files. Return verified
    /// partition-relative runs for the files in /boot, /images and /rescue.
    fn inspect(volume: &[u8]) -> Result<Vec<VolumeFile>>;
}

pub struct VolumeFile {
    pub path: String,
    pub runs: Vec<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot { A, B }

pub struct BootConfig<'a> {
    pub arch: BootArch,
    pub active_slot: Slot,
    pub default_app: &'a str,
    pub target_tag: &'a str,
    pub bootargs: &'a str,
    pub next_picker: bool,
}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && !name.contains("..") && name != "."
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

impl BootConfig<'_> {
    fn arch_name(&self) -> &'static str {
        match self.arch { BootArch::X86_64 => "x86_64", BootArch::Aarch64 => "aarch64" }
    }

    /// The exact bytes to bind with ed25519::boot_message.
    pub fn toml(&self) -> Result<String> {
        if !name_ok(self.target_tag) || !name_ok(self.default_app) || self.bootargs.chars().any(char::is_control) {
            return Err(HalError::InvalidArg);
        }
        let arch = self.arch_name();
        let slot = match self.active_slot { Slot::A => "A", Slot::B => "B" };
        let args = self.bootargs.replace('\\', "\\\\").replace('"', "\\\"");
        let mut text = format!("active_slot = \"{slot}\"\narch = \"{arch}\"\ndefault_app = \"{}\"\ntarget_tag = \"{}\"\nbootargs = \"{args}\"\n",
            self.default_app, self.target_tag);
        if self.next_picker { text.push_str("boot_next = \"picker\"\n"); }
        Ok(text)
    }
}

pub struct Kernel<'a> {
    pub bytes: &'a [u8],
    pub signature: Option<&'a [u8; 64]>,
}

pub struct MkposImage<'a> {
    /// Fresh per image. The partition IDs derive from this disk GUID.
    pub disk_guid: [u8; 16],
    pub config: BootConfig<'a>,
    pub kernel: Kernel<'a>,
    pub previous: Option<Kernel<'a>>,
    pub jit_lz4: &'a [u8],
    pub std_bundle: &'a [u8],
    pub git_pack: &'a [u8],
    pub commercial_pack: Option<&'a [u8]>,
    pub boot_x64: Option<&'a [u8]>,
    pub boot_aa64: Option<&'a [u8]>,
    pub cache_store: &'a [u8],
    pub home_mpfs: &'a [u8],
}

/// Create a fresh, empty MKPSTORE on a zero-filled buffer: a cold store. The JIT compiles from
/// source and publishes to a pool of its own.
pub fn seed_cold_cache_store(image: &mut [u8]) -> Result<()> { seed(image, |_| Ok(())) }

/// Create a fresh MKPSTORE on a zero-filled buffer holding the sealed CodeDB generations of `db`.
pub fn seed_codedb_store(image: &mut [u8], db: &CodeDb) -> Result<()> { seed(image, |store| put_codedb(store, db)) }

/// Create a fresh MKPSTORE on a zero-filled buffer holding the pool archive `archive` streams,
/// for a MakepadOS `target`. All of it is checked before the store selects it. `NoSpace` means a
/// larger buffer may fit. Returns the store's selector.
pub fn seed_pool_cache_store<S: ArchiveSource>(image: &mut [u8], archive: S, how: Install) -> Result<SelectorV2> {
    if !how.target.makepados() { return Err(HalError::InvalidArg); }
    seed(image, |store| match install(store, archive, how, &mut vec![0; BOUNCE], &NeverCancel).map_err(hal_error)? {
        InstallOutcome::Committed { selector, .. } => Ok(selector),
        InstallOutcome::Unknown => Err(HalError::Io),
        InstallOutcome::AlreadySelected { .. } => Err(HalError::Corrupt),
    })
}

/// Writes the files of `db`, every generation's root after its segments.
pub fn put_codedb<D: BlockDevice>(store: &mut Store<'_, D>, db: &CodeDb) -> Result<()> {
    db.files().into_iter().try_for_each(|(key, value)| store.put_kv(key.as_bytes(), value))
}

/// Writes the files of `slabs`, every launch record after the slabs it names. They go in before their
/// archive: its [`install`] keeps the slabs of the archives it selects and drops all others.
pub fn put_slabs<D: BlockDevice>(store: &mut Store<'_, D>, slabs: &SlabsBundle) -> Result<()> {
    slabs.files().into_iter().try_for_each(|(key, value)| store.put_kv(key.as_bytes(), value))
}

fn seed<T>(image: &mut [u8], fill: impl FnOnce(&mut Store<'_, &mut [u8]>) -> Result<T>) -> Result<T> {
    if image.len() % B != 0 { return Err(HalError::InvalidArg); }
    let mut work = vec![0; workspace_len((image.len() / B) as u64)];
    let mut store = Store::format(image, &mut work)?;
    let out = fill(&mut store)?;
    store.flush()?;
    Ok(out)
}

/// The JIT code a cache store holds for an image's target and default app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheState {
    /// The transitional `MKPJIT01` manifest, read by its own decoder only.
    pub legacy: Option<JitBootManifest>,
    pub pool: PoolState,
}

/// The pool archives a cache store has installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolState {
    /// Nothing is installed: a valid cold store.
    Cold,
    /// The selected archive, and the one it replaced, each read and checked in full. The
    /// selected one holds the image's app.
    Warm { current: PoolGeneration, previous: Option<PoolGeneration> },
}

/// An installed archive that has the root its selector names and whose apps the image's target
/// boots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolGeneration {
    /// The file's length and root hash.
    pub tuple: GenTuple,
    pub apps: u32,
    /// The image's app.
    pub app: Option<ArchiveApp>,
}

/// Store reads stream through this many bytes, a whole number of blocks.
const BOUNCE: usize = 16 * B;

/// Keeps what a caller can act on (I/O, space, memory). Any other refusal is damage.
fn hal_error(e: ArchiveError) -> HalError {
    match e {
        ArchiveError::Store(e @ (HalError::Io | HalError::NoSpace | HalError::OutOfMemory)) => e,
        ArchiveError::Io => HalError::Io,
        ArchiveError::Wire(WireError::NoRoom { .. }) => HalError::OutOfMemory,
        _ => HalError::Corrupt,
    }
}

fn invalid(field: &'static str) -> ArchiveError {
    ArchiveError::Wire(WireError::Invalid { field })
}

/// The JIT code `store` holds for an image built for `target_tag` and `app`.
/// The `MKPJIT01` manifest and the installed archives are reported side by side
/// ([`inspect_pool_store`] for the archives).
pub fn inspect_cache_store<D: BlockDevice>(store: &mut Store<'_, D>, target_tag: &str, app: &str) -> Result<CacheState> {
    let legacy = if store.stat_kv(JIT_MANIFEST_PATH.as_bytes())?.is_some() {
        let mut bytes = [0; JIT_MANIFEST_BYTES];
        let len = store.get_kv(JIT_MANIFEST_PATH.as_bytes(), &mut bytes)?;
        let manifest = JitBootManifest::from_bytes(&bytes[..len]).map_err(|_| HalError::Corrupt)?;
        if manifest.target_tag_hash != hash_target_tag(target_tag)
            || (manifest.has_code_snapshot() && store.open_kv_read(JIT_CODE_SNAP_PATH.as_bytes())?.is_empty()) {
            return Err(HalError::Corrupt);
        }
        Some(manifest)
    } else {
        None
    };
    let pool = inspect_pool_store(store, target_tag, app).map_err(hal_error)?;
    Ok(CacheState { legacy, pool })
}

/// The installed archives of `store` for an image built for `target_tag` and `app`. No selector
/// is a cold pool. A selector is warm only when it decodes, the archives it names have the roots
/// it names, and the current one holds `app`. Anything less is refused, never reported cold or
/// warm.
pub fn inspect_pool_store<D: BlockDevice>(store: &mut Store<'_, D>, target_tag: &str, app: &str)
    -> core::result::Result<PoolState, ArchiveError> {
    let Some(selector) = installed(store)? else { return Ok(PoolState::Cold) };
    let target = PoolTarget::parse(target_tag).filter(|t| t.makepados()).ok_or(invalid("pool target"))?;
    let app = pool_app_digest(PoolApp::parse(app).ok_or(invalid("pool app"))?.id());
    let mut bounce = vec![0; BOUNCE];
    let current = inspect_generation(store, selector.current, target, app, &mut bounce)?;
    if current.app.is_none() { return Err(invalid("archive without the image's app")); }
    let previous = selector.previous.map(|tuple| inspect_generation(store, tuple, target, app, &mut bounce)).transpose()?;
    Ok(PoolState::Warm { current, previous })
}

fn inspect_generation<D: BlockDevice>(store: &mut Store<'_, D>, tuple: GenTuple, target: PoolTarget, app: Digest32, bounce: &mut [u8])
    -> core::result::Result<PoolGeneration, ArchiveError> {
    let info = inspect_stored(store, &tuple, target, bounce, &NeverCancel)?;
    Ok(PoolGeneration { tuple, apps: info.apps.len() as u32, app: info.app(&app).copied() })
}

fn check_images<F: ImageVolume>(cache: &[u8], home: &[u8], target_tag: &str, app: &str) -> Result<CacheState> {
    if cache.len() % B != 0 || home.len() % B != 0 { return Err(HalError::Corrupt); }
    let mut work = vec![0; workspace_len((cache.len() / B) as u64)];
    let mut store = Store::mount(cache, &mut work)?;
    let state = inspect_cache_store(&mut store, target_tag, app)?;
    F::check_home(home)?;
    Ok(state)
}

struct Sectors<'a>(&'a mut WriteAt<'a>);
impl gpt::LbaWrite for Sectors<'_> {
    fn write(&mut self, lba: u64, data: &[u8]) -> Result<()> {
        (self.0)(lba * SECTOR, data)
    }
}

fn partition(disk: [u8; 16], kind: [u8; 16], first: u64, end: u64) -> GptEntry {
    let mut hash = crate::ota::Sha256::new();
    hash.update(&disk);
    hash.update(&kind);
    let mut unique_guid = [0; 16];
    unique_guid.copy_from_slice(&hash.finalize()[..16]);
    unique_guid[7] = 0x80 | (unique_guid[7] & 15);
    unique_guid[8] = 0x80 | (unique_guid[8] & 63);
    GptEntry { type_guid: kind, unique_guid, first_lba: first, last_lba: end - 1, attrs: 0 }
}

/// Write only occupied ranges to a new sparse file. Writes can be out of
/// order. Discard the destination on error. Returns the logical byte length.
pub fn build_mkpos_image<F: ImageVolume>(image: &MkposImage<'_>, mut write: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<u64> {
    if image.disk_guid == [0; 16] || (image.config.active_slot == Slot::B && image.previous.is_none()) {
        return Err(HalError::InvalidArg);
    }
    check_images::<F>(image.cache_store, image.home_mpfs, image.config.target_tag, image.config.default_app)?;
    let config = image.config.toml()?;
    let arch = image.config.arch_name();
    let kernel = format!("/boot/kernel-{arch}");
    let sig = format!("{kernel}.sig");
    let prev = format!("{kernel}.prev");
    let prev_sig = format!("{prev}.sig");
    let jit = format!("/boot/makepad-jit-{arch}.elf.lz4");
    let cache = format!("/images/cache-{}.mkpcache", image.config.target_tag);
    let mut files: Vec<(&str, &[u8])> = vec![
        (CONFIG, config.as_bytes()), (&kernel, image.kernel.bytes), (&jit, image.jit_lz4),
        ("/boot/std.bundle", image.std_bundle), ("/boot/git.pack", image.git_pack),
        (&cache, image.cache_store), (HOME, image.home_mpfs), (RESCUE, README),
    ];
    if let Some(s) = image.kernel.signature { files.push((&sig, s)); }
    if let Some(p) = &image.previous {
        files.push((&prev, p.bytes));
        if let Some(s) = p.signature { files.push((&prev_sig, s)); }
    }
    if let Some(pack) = image.commercial_pack { files.push(("/boot/commercial.pack", pack)); }
    if files.iter().any(|(_, bytes)| bytes.is_empty()) { return Err(HalError::InvalidArg); }
    let volume_bytes = F::volume_size(&files)?;
    if volume_bytes == 0 || volume_bytes % B as u64 != 0 { return Err(HalError::InvalidArg); }
    let start = write_esp(image, &mut write)?;
    let base = start * SECTOR;
    let end = base.checked_add(volume_bytes).ok_or(HalError::InvalidArg)?;
    let len = end.checked_add(40 * SECTOR).ok_or(HalError::InvalidArg)?;
    F::format(&files, start, &mut |at, bytes| {
        if at > volume_bytes || bytes.len() as u64 > volume_bytes - at { return Err(HalError::InvalidArg); }
        write(base + at, bytes)
    })?;
    let entries = [partition(image.disk_guid, ESP_TYPE, ESP_LBA, start),
        partition(image.disk_guid, BASIC_DATA, start, end / SECTOR)];
    let geometry = NsGeometry { lba_count: len / SECTOR, lba_shift: 9 };
    gpt::write_named_table(&mut Sectors(&mut write), &geometry, image.disk_guid, &entries, &["EFI", "MAKEPADOS"])?;
    Ok(len)
}

fn put16(b: &mut [u8], at: usize, n: u16) { b[at..at + 2].copy_from_slice(&n.to_le_bytes()); }
fn put32(b: &mut [u8], at: usize, n: u32) { b[at..at + 4].copy_from_slice(&n.to_le_bytes()); }

fn dirent(entry: &mut [u8], name: &[u8; 11], attr: u8, cluster: u32, len: u32) {
    entry[..11].copy_from_slice(name);
    entry[11] = attr;
    for at in [16, 18, 24] { put16(entry, at, 0x21); } // 1980-01-01
    put16(entry, 20, (cluster >> 16) as u16);
    put16(entry, 26, cluster as u16);
    put32(entry, 28, len);
}

// One sector per cluster. FAT32 requires at least 65525 data clusters even
// when both optional EFI binaries are absent. Unused FAT and data stay holes.
fn write_esp(image: &MkposImage<'_>, write: &mut WriteAt<'_>) -> Result<u64> {
    let files = [(b"BOOTX64 EFI", image.boot_x64), (b"BOOTAA64EFI", image.boot_aa64)];
    let mut used = 3u32; // root, EFI, BOOT
    for (_, data) in files {
        if let Some(data) = data {
            let len = u32::try_from(data.len()).map_err(|_| HalError::InvalidArg)?;
            if len == 0 { return Err(HalError::InvalidArg); }
            used += len.div_ceil(512);
        }
    }
    let clusters = (used + 1).max(65536).next_multiple_of(8);
    let fat_sectors = (clusters + 2).div_ceil(128).next_multiple_of(4);
    let data_start = 32 + fat_sectors * 2;
    let total = data_start + clusters;
    let base = ESP_LBA * SECTOR;
    let mut vbr = [0; 1024];
    vbr[..11].copy_from_slice(b"\xeb\x58\x90MAKEPAD ");
    put16(&mut vbr, 11, 512);
    vbr[13] = 1;
    put16(&mut vbr, 14, 32);
    vbr[16] = 2;
    vbr[21] = 0xf8;
    put16(&mut vbr, 24, 63);
    put16(&mut vbr, 26, 255);
    put32(&mut vbr, 28, ESP_LBA as u32);
    put32(&mut vbr, 32, total);
    put32(&mut vbr, 36, fat_sectors);
    put32(&mut vbr, 44, 2);
    put16(&mut vbr, 48, 1);
    put16(&mut vbr, 50, 6);
    vbr[64] = 0x80;
    vbr[66] = 0x29;
    vbr[67..71].copy_from_slice(&image.disk_guid[..4]);
    vbr[71..90].copy_from_slice(b"EFI        FAT32   ");
    put16(&mut vbr, 510, 0xaa55);
    let info = &mut vbr[512..];
    put32(info, 0, 0x41615252);
    put32(info, 484, 0x61417272);
    put32(info, 488, total - data_start - used);
    put32(info, 492, used + 2);
    put32(info, 508, 0xaa550000);
    write(base, &vbr)?;
    write(base + 6 * SECTOR, &vbr)?;

    let mut fat = vec![0; (used as usize + 2) * 4];
    put32(&mut fat, 0, 0x0fff_fff8);
    for c in 1..=4 { put32(&mut fat, c * 4, 0x0fff_ffff); }
    let mut dirs = [0; 3 * 512];
    dirent(&mut dirs, b"EFI        ", 8, 0, 0);
    dirent(&mut dirs[32..], b"EFI        ", 16, 3, 0);
    for (at, own, parent) in [(512, 3, 0), (1024, 4, 3)] {
        dirent(&mut dirs[at..], b".          ", 16, own, 0);
        dirent(&mut dirs[at+32..], b"..         ", 16, parent, 0);
    }
    dirent(&mut dirs[576..], b"BOOT       ", 16, 4, 0);
    let data_at = base + u64::from(data_start) * SECTOR;
    let mut first = 5u32;
    let mut at = 1024 + 64;
    for (name, data) in files {
        let Some(data) = data else { continue };
        dirent(&mut dirs[at..], name, 32, first, data.len() as u32);
        at += 32;
        let end = first + (data.len() as u32).div_ceil(512);
        for c in first..end {
            put32(&mut fat, c as usize * 4, if c + 1 == end { 0x0fff_ffff } else { c + 1 });
        }
        write(data_at + u64::from(first - 2) * SECTOR, data)?;
        first = end;
    }
    for lba in [32, 32 + fat_sectors] { write(base + u64::from(lba) * SECTOR, &fat)?; }
    write(data_at, &dirs)?;
    Ok(ESP_LBA + u64::from(total))
}

#[derive(Debug)]
pub struct ImageInfo {
    pub arch: BootArch,
    pub active_slot: Slot,
    pub esp: core::ops::Range<usize>,
    pub makepados: core::ops::Range<usize>,
    pub cache: core::ops::Range<usize>,
    pub home: core::ops::Range<usize>,
    pub cache_state: CacheState,
}

fn partitions(disk: &[u8]) -> Result<[GptEntry; 2]> {
    let bad = HalError::Corrupt;
    if disk.len() % B != 0 || disk.len() < 2 * TABLE_BYTES + 3 * 512 { return Err(bad); }
    let last = (disk.len() / 512 - 1) as u64;
    let end = disk.len() - 512;
    let mbr = &disk[gpt::MBR_RECORDS_AT..510];
    if disk[510..512] != [0x55, 0xaa] || mbr[4] != gpt::MBR_TYPE_PROTECTIVE
        || mbr[8..12] != 1u32.to_le_bytes() || mbr[12..16] != (last.min(u32::MAX as u64) as u32).to_le_bytes()
        || mbr[16..].iter().any(|&b| b != 0) { return Err(bad); }
    let primary = GptHeader::decode(&disk[512..1024]).ok_or(bad)?;
    let backup = GptHeader::decode(&disk[end..]).ok_or(bad)?;
    let table = &disk[1024..1024 + TABLE_BYTES];
    let expected = GptHeader {
        my_lba: 1, alternate_lba: last, first_usable: 34, last_usable: last - 33,
        disk_guid: primary.disk_guid, entries_lba: 2, num_entries: GPT_TABLE_ENTRIES,
        entry_size: GPT_ENTRY_LEN as u32, entries_crc: crc32_ieee(table),
    };
    let other = GptHeader { my_lba: last, alternate_lba: 1, entries_lba: last - 32, ..expected };
    if primary != expected || backup != other || table != &disk[end - TABLE_BYTES..end]
        || primary.disk_guid == [0; 16] || table[2 * GPT_ENTRY_LEN..].iter().any(|&b| b != 0) {
        return Err(bad);
    }
    let esp = GptEntry::decode(table);
    let data = GptEntry::decode(&table[GPT_ENTRY_LEN..]);
    if esp.type_guid != ESP_TYPE || data.type_guid != BASIC_DATA || esp.unique_guid == data.unique_guid
        || esp.unique_guid == [0; 16] || data.unique_guid == [0; 16]
        || esp.first_lba != ESP_LBA || esp.last_lba < esp.first_lba || esp.last_lba >= data.first_lba
        || data.first_lba % 8 != 0 || data.last_lba < data.first_lba || data.last_lba > primary.last_usable {
        return Err(bad);
    }
    Ok([esp, data])
}

/// Inspect a freshly built image. Kernel trust is checked separately by the
/// boot picker with the enrolled owner key, never a key from the disk.
pub fn inspect_mkpos_image<F: ImageVolume>(disk: &[u8]) -> Result<ImageInfo> {
    let bad = HalError::Corrupt;
    let [efi, data] = partitions(disk)?;
    let range = |p: GptEntry| p.first_lba as usize * 512..(p.last_lba as usize + 1) * 512;
    let esp = range(efi);
    let makepados = range(data);
    let fat = &disk[esp.clone()];
    let volume = &disk[makepados.clone()];
    if &fat[82..90] != b"FAT32   " || fat[510..512] != [0x55, 0xaa]
        || fat[32..36] != ((fat.len() / 512) as u32).to_le_bytes()
        || volume.len() < 24 * 512 || volume[..12 * 512] != volume[12 * 512..24 * 512]
        || volume[64..72] != data.first_lba.to_le_bytes()
        || volume[72..80] != ((volume.len() / 512) as u64).to_le_bytes() { return Err(bad); }
    let files = F::inspect(volume)?;
    let mut ranges = alloc::collections::BTreeMap::new();
    for file in files {
        let &[(off, len)] = file.runs.as_slice() else { return Err(bad) };
        if len == 0 || off % B as u64 != 0 || off.checked_add(len).is_none_or(|end| end > volume.len() as u64)
            || (file.path.starts_with("/images/") && len % B as u64 != 0)
            || (file.path.ends_with(".sig") && len != 64) { return Err(bad); }
        let start = makepados.start + off as usize;
        if ranges.insert(file.path, start..start + len as usize).is_some() { return Err(bad); }
    }
    let required = |path: &str| ranges.get(path).cloned().ok_or(bad);
    let config = core::str::from_utf8(&disk[required(CONFIG)?]).map_err(|_| bad)?;
    let field = |key: &str| {
        let mut values = config.lines().filter_map(|line| line.split_once(" = "))
            .filter_map(|(name, v)| (key == name).then_some(v));
        let value = values.next().and_then(|v| v.strip_prefix('"')?.strip_suffix('"')).ok_or(bad)?;
        if values.next().is_some() { return Err(bad); }
        Ok(value)
    };
    let arch_name = field("arch")?;
    let arch = match arch_name { "x86_64" => BootArch::X86_64, "aarch64" => BootArch::Aarch64, _ => return Err(bad) };
    let active_slot = match field("active_slot")? { "A" => Slot::A, "B" => Slot::B, _ => return Err(bad) };
    let tag = field("target_tag")?;
    let app = field("default_app")?;
    if !name_ok(tag) || !name_ok(app) { return Err(bad); }
    field("bootargs")?;
    let kernel = format!("/boot/kernel-{arch_name}");
    required(&kernel)?;
    if active_slot == Slot::B || ranges.contains_key(&format!("{kernel}.prev.sig")) {
        required(&format!("{kernel}.prev"))?;
    }
    required(&format!("/boot/makepad-jit-{arch_name}.elf.lz4"))?;
    required("/boot/std.bundle")?;
    required("/boot/git.pack")?;
    required(RESCUE)?;
    let cache = required(&format!("/images/cache-{tag}.mkpcache"))?;
    let home = required(HOME)?;
    let cache_state = check_images::<F>(&disk[cache.clone()], &disk[home.clone()], tag, app)?;
    Ok(ImageInfo { arch, active_slot, esp, makepados, cache, home, cache_state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit_cache_pack::{archive_key, fixture, inspect_archive, stale_slabs, CODEDB_DIR, RELEASE_SELECTOR_KEY, SLABS_DIR};
    use crate::jit_manifest::pool_fixture::{inputs, seal};
    use crate::jit_manifest::{JIT_MANIFEST_MAGIC, JIT_MANIFEST_VERSION};
    use crate::pool_wire::SELECTOR_LEN;

    const BLOCKS: usize = 256;

    fn archive(target: PoolTarget, apps: &[&'static str], revision: u8) -> Vec<u8> {
        let seals: Vec<_> = apps.iter().map(|app| seal(&inputs(app, target))).collect();
        fixture::archive(target.arch(), &seals, revision)
    }

    fn mounted<R>(image: &mut [u8], f: impl FnOnce(&mut Store<'_, &mut [u8]>) -> R) -> R {
        let mut work = vec![0; workspace_len((image.len() / B) as u64)];
        f(&mut Store::mount(image, &mut work).unwrap())
    }

    fn state(image: &mut [u8], tag: &str, app: &str) -> Result<CacheState> {
        mounted(image, |s| inspect_cache_store(s, tag, app))
    }

    fn pool_state(image: &mut [u8], tag: &str, app: &str) -> core::result::Result<PoolState, ArchiveError> {
        mounted(image, |s| inspect_pool_store(s, tag, app))
    }

    fn add(image: &mut [u8], bytes: &[u8], target: PoolTarget) -> SelectorV2 {
        match mounted(image, |s| install(s, bytes, Install::new(target), &mut [0; 2 * B], &NeverCancel)) {
            Ok(InstallOutcome::Committed { selector, .. }) => selector,
            other => panic!("{other:?}"),
        }
    }

    fn v1_manifest(tag: &str) -> [u8; JIT_MANIFEST_BYTES] {
        let mut m = [0; JIT_MANIFEST_BYTES];
        m[..8].copy_from_slice(&JIT_MANIFEST_MAGIC);
        m[8..12].copy_from_slice(&JIT_MANIFEST_VERSION.to_le_bytes());
        m[24..32].copy_from_slice(&hash_target_tag(tag).to_le_bytes());
        let crc = crc32_ieee(&m[..188]);
        m[188..].copy_from_slice(&crc.to_le_bytes());
        m
    }

    #[test]
    fn a_cold_store_has_no_selector_and_inspects_cold() {
        let mut image = vec![0; BLOCKS * B];
        assert_eq!(seed_cold_cache_store(&mut image[..BLOCKS * B - 1]), Err(HalError::InvalidArg));
        seed_cold_cache_store(&mut image).unwrap();
        for (tag, app) in [("x86_64-linux", "wm"), ("aarch64-linux-llsc", "dso"), ("any-target", "any-app")] {
            assert_eq!(state(&mut image, tag, app), Ok(CacheState { legacy: None, pool: PoolState::Cold }));
        }
        // An empty or zeroed selector is damage, never a cold store.
        for bytes in [&[][..], &[0; SELECTOR_LEN][..]] {
            let mut damaged = image.clone();
            mounted(&mut damaged, |s| s.put_kv(RELEASE_SELECTOR_KEY.as_bytes(), bytes)).unwrap();
            assert_eq!(state(&mut damaged, "x86_64-linux", "wm"), Err(HalError::Corrupt));
        }
        let root = format!("{CODEDB_DIR}{}/root", "ab".repeat(32));
        let db = CodeDb::open(CodeDb::encode(&[(root.clone(), b"root".to_vec())]).unwrap()).unwrap();
        seed_codedb_store(&mut image, &db).unwrap();
        assert_eq!(pool_state(&mut image, "x86_64-linux", "wm"), Ok(PoolState::Cold));
        assert!(mounted(&mut image, |s| s.stat_kv(root.as_bytes())).unwrap().is_some());
    }

    #[test]
    fn warm_stores_report_their_archives_and_apps() {
        let x64 = PoolTarget::X86_64Linux;
        let mut image = vec![0; BLOCKS * B];
        let one = seed_pool_cache_store(&mut image, &archive(x64, &["wm"], 1)[..], Install::new(x64)).unwrap();
        assert_eq!((one.current.generation, one.previous), (1, None));
        let app = Some(ArchiveApp { seal: seal(&inputs("wm", x64)), complete_o3: true });
        let first = PoolGeneration { tuple: one.current, apps: 1, app };
        assert_eq!(state(&mut image, "x86_64-linux", "wm"), Ok(CacheState { legacy: None, pool: PoolState::Warm { current: first, previous: None } }));

        // The next archive keeps the first as previous; both are checked and reported.
        let two = add(&mut image, &archive(x64, &["wm", "calculator"], 2), x64);
        assert_eq!((two.current.generation, two.previous), (2, Some(one.current)));
        let warm = PoolState::Warm { current: PoolGeneration { tuple: two.current, apps: 2, app }, previous: Some(first) };
        assert_eq!(pool_state(&mut image, "x86_64-linux", "wm"), Ok(warm));

        // The transitional manifest is read by its own decoder and reported beside the archives.
        mounted(&mut image, |s| s.put_kv(JIT_MANIFEST_PATH.as_bytes(), &v1_manifest("x86_64-linux"))).unwrap();
        let legacy = JitBootManifest::from_bytes(&v1_manifest("x86_64-linux")).ok();
        assert_eq!(state(&mut image, "x86_64-linux", "wm"), Ok(CacheState { legacy, pool: warm }));

        // The image's target must run the archive, and the archive must hold the image's app.
        assert_eq!(pool_state(&mut image, "aarch64-linux-lse", "wm"), Err(ArchiveError::WrongTarget));
        assert_eq!(pool_state(&mut image, "x86_64-macos", "wm"), Err(invalid("pool target")));
        assert_eq!(pool_state(&mut image, "x86_64-linux", "makepad-wm"), Err(invalid("pool app")));
        assert_eq!(pool_state(&mut image, "x86_64-linux", "dso"), Err(invalid("archive without the image's app")));

        // The Rigol boots either of two apps from one archive.
        let llsc = PoolTarget::Aarch64LinuxLlsc;
        let mut image = vec![0; BLOCKS * B];
        seed_pool_cache_store(&mut image, &archive(llsc, &["dso", "wm"], 1)[..], Install::new(llsc)).unwrap();
        for app in ["dso", "wm"] {
            let Ok(PoolState::Warm { current, previous: None }) = pool_state(&mut image, llsc.tag(), app) else { panic!() };
            assert_eq!((current.apps, current.app.unwrap().seal), (2, seal(&inputs(app, llsc))));
        }
    }

    #[test]
    fn slabs_put_before_their_archive_stay_while_a_launch_can_take_them() {
        let x64 = PoolTarget::X86_64Linux;
        let mut image = vec![0; BLOCKS * B];
        seed_cold_cache_store(&mut image).unwrap();
        let made = [1, 2, 3].map(|revision| {
            let bytes = archive(x64, &["wm"], revision);
            let info = inspect_archive(&bytes[..], x64, None, &mut [0; B], &NeverCancel).unwrap();
            (SlabsBundle::open(fixture::slabs(&info)).unwrap(), bytes)
        });
        for (slabs, bytes) in &made {
            mounted(&mut image, |s| put_slabs(s, slabs)).unwrap();
            add(&mut image, bytes, x64);
            mounted(&mut image, |s| {
                for (key, value) in slabs.files() {
                    let mut got = vec![0; value.len()];
                    assert_eq!(s.get_kv(key.as_bytes(), &mut got), Ok(value.len()), "{key}");
                    assert_eq!(got, value, "{key}");
                }
                assert!(stale_slabs(s, || ()).unwrap().is_empty());
            });
        }
        // Without slabs of their own, two more archives leave none of the last one's.
        for revision in [4, 5] { add(&mut image, &archive(x64, &["wm"], revision), x64); }
        let mut left = 0;
        mounted(&mut image, |s| s.for_each_kv(SLABS_DIR.as_bytes(), |rec| {
            left += usize::from(rec.flags & crate::store::KV_FLAG_TOMBSTONE == 0);
        })).unwrap();
        assert_eq!(left, 0);
    }

    /// Applies `edit` to a copy of `image` and returns how the pool inspects, after checking that
    /// the cache store as a whole is refused.
    fn refused(image: &[u8], edit: impl FnOnce(&mut Store<'_, &mut [u8]>)) -> ArchiveError {
        let mut copy = image.to_vec();
        mounted(&mut copy, edit);
        assert_eq!(state(&mut copy, "aarch64-linux-lse", "wm"), Err(HalError::Corrupt), "never cold or warm");
        pool_state(&mut copy, "aarch64-linux-lse", "wm").unwrap_err()
    }

    #[test]
    fn damaged_or_incomplete_archives_fail_closed() {
        let lse = PoolTarget::Aarch64LinuxLse;
        let (old, new) = (archive(lse, &["wm"], 1), archive(lse, &["wm"], 2));
        let mut image = vec![0; BLOCKS * B];
        let one = seed_pool_cache_store(&mut image, &old[..], Install::new(lse)).unwrap();
        let two = add(&mut image, &new, lse);
        let selector = RELEASE_SELECTOR_KEY.as_bytes();
        let encoded = two.encode().unwrap();
        let mut flipped = encoded;
        flipped[SELECTOR_LEN - 1] ^= 1;
        assert!(matches!(refused(&image, |s| s.put_kv(selector, &flipped).unwrap()), ArchiveError::Wire(WireError::BadChecksum { .. })));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &encoded[..SELECTOR_LEN - 1]).unwrap()), ArchiveError::Digest("selector length"));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &v1_manifest("aarch64-linux-lse")).unwrap()),
            ArchiveError::Wire(WireError::BadMagic { found: JIT_MANIFEST_MAGIC }));

        for (tuple, bytes, other) in [(&two.current, &new, &old), (&one.current, &old, &new)] {
            let key = archive_key(tuple);
            assert_eq!(refused(&image, |s| s.delete_kv(key.as_bytes()).unwrap()), ArchiveError::Store(HalError::NotFound));
            assert_eq!(refused(&image, |s| s.put_kv(key.as_bytes(), &bytes[..bytes.len() - 1]).unwrap()), ArchiveError::Digest("stored length"));
            for at in [100, bytes.len() / 2, bytes.len() - 1] {
                let mut bad = bytes.clone();
                bad[at] ^= 1;
                refused(&image, |s| s.put_kv(key.as_bytes(), &bad).unwrap());
            }
            // Another whole archive of the same length has another root.
            assert_eq!(other.len(), bytes.len());
            assert_eq!(refused(&image, |s| s.put_kv(key.as_bytes(), other).unwrap()), ArchiveError::Wire(WireError::CorruptBlock));
        }
    }

    #[test]
    fn seeding_checks_the_archive_and_the_partition_first() {
        let lse = PoolTarget::Aarch64LinuxLse;
        let bytes = archive(lse, &["wm"], 1);
        let mut image = vec![0; BLOCKS * B];
        let seal_of = |app, target| seal(&inputs(app, target));
        let mut seed = |bytes: &[u8], target| seed_pool_cache_store(&mut image, bytes, Install::new(target));
        assert_eq!(seed(&bytes, PoolTarget::X86_64Linux), Err(HalError::Corrupt), "another partition's app");
        assert_eq!(seed(&bytes, PoolTarget::Aarch64MacosLse), Err(HalError::InvalidArg), "a desktop pool");
        assert_eq!(seed(&bytes[..bytes.len() - 1], lse), Err(HalError::Corrupt), "a truncated archive");
        // Too small a store says so, and a larger one takes the same archive.
        let big = fixture::archive_with(lse.arch(), &[seal_of("wm", lse)], 1, 200, true);
        seed(&big, lse).unwrap();
        assert_eq!(seed_pool_cache_store(&mut vec![0; 32 * B], &big[..], Install::new(lse)), Err(HalError::NoSpace));
    }
}
