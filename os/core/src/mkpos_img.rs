#![forbid(unsafe_code)]
//! Sparse .mkpos.img construction and inspection. The host supplies a fresh
//! zero-filled destination and fs_exfat's MakepadVolume (feature mkpos-img).
//! All offsets outside the filesystem adapter are bytes from the start of disk.
//!
//! The cache store carries the JIT's code as a v2 code pool (an `MKPJIT02`
//! selector over immutable index roots and packs) beside its sealed CodeDB
//! generations. A store with neither is a valid cold store. A retired `MKPJIT01`
//! manifest an older install left is still reported, by its own decoder, so an
//! installer can clear it.

use alloc::{format, string::String, vec, vec::Vec};
use crate::abi::{BootArch, crc32_ieee};
use crate::gpt::{self, GptEntry, GptHeader, NsGeometry, GPT_ENTRY_LEN, GPT_TABLE_ENTRIES};
use crate::hal::HalError;
use crate::jit_cache_pack::{import_v2, inspect_stored_image, is_warm_key, POOL_DIR, read_pool_file, read_selected, wire_sha,
    ArchiveError, ArchiveSource, ImportMode, ImportOutcome, JitCache, PackCheck, PackFrames, PackMode, Transfer};
use crate::jit_manifest::{hash_target_tag, pool_app_digest, pool_o3_coverage, warm_pairing_digest, JitBootManifest, O3Coverage, PoolApp,
    PoolKey, PoolTarget, JIT_CODE_SNAP_PATH, JIT_MANIFEST_BYTES, JIT_MANIFEST_PATH};
use crate::ota::Sha256;
use crate::pool_wire::index::{AppEntry, Index, LiveKind, PackEntry, Section};
use crate::pool_wire::page::{index_schema, Catalog, PageKind, PageTables, PAGED_SCHEMA};
use crate::pool_wire::recipe::AppSeal;
use crate::pool_wire::{Digest32, FileId16, GenTuple, NeverCancel, PoolError, PoolFile, PoolFileKind, SelectorV2, WireError,
    WireReader};
use crate::store::{workspace_len, BlockDevice, KvChunk, Store, STORE_BLOCK_SIZE as B};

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

/// Create a fresh MKPSTORE on a zero-filled buffer from a checked table, committing the pool
/// selector last. Refuse non-warm keys before formatting the buffer.
pub fn seed_cache_store(image: &mut [u8], cache: &JitCache) -> Result<()> {
    if image.len() % B != 0 || cache.iter().any(|(path, _)| !is_warm_key(path)) { return Err(HalError::InvalidArg); }
    let mut work = vec![0; workspace_len((image.len() / B) as u64)];
    let mut store = Store::format(image, &mut work)?;
    cache.unpack_selector_last(|path, data| store.put_kv(path.as_bytes(), data))?;
    store.flush()
}

/// Create a fresh, empty MKPSTORE on a zero-filled buffer: a cold store with
/// no selector. The JIT compiles from source and publishes the first generation.
pub fn seed_cold_cache_store(image: &mut [u8]) -> Result<()> {
    if image.len() % B != 0 { return Err(HalError::InvalidArg); }
    let mut work = vec![0; workspace_len((image.len() / B) as u64)];
    Store::format(image, &mut work).map(drop)
}

/// Create a fresh MKPSTORE on a zero-filled buffer holding the generation an
/// `MKPJCP02` archive exports, for a MakepadOS `target`. The common importer
/// checks the whole archive before it commits and derives generation 1 here;
/// the sender's counter never reaches the store. `NoSpace` means a larger
/// buffer may fit. Returns the published selector.
pub fn seed_pool_cache_store<S: ArchiveSource>(image: &mut [u8], archive: S, target: PoolTarget) -> Result<SelectorV2> {
    if image.len() % B != 0 || !target.makepados() { return Err(HalError::InvalidArg); }
    let mut work = vec![0; workspace_len((image.len() / B) as u64)];
    let mut store = Store::format(image, &mut work)?;
    let fresh = ImportMode::Replace { expected: None };
    match import_v2(&mut store, archive, target, fresh, &mut vec![0; BOUNCE], &NeverCancel).map_err(hal_error)? {
        ImportOutcome::Committed { selector, .. } => {
            store.flush()?;
            Ok(selector)
        }
        ImportOutcome::Unknown => Err(HalError::Io),
        ImportOutcome::AlreadySelected { .. } | ImportOutcome::Unchanged { .. } => Err(HalError::Corrupt),
    }
}

/// The JIT code a cache store holds for an image's target and default app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheState {
    /// The transitional `MKPJIT01` manifest, read by its own decoder only.
    pub legacy: Option<JitBootManifest>,
    pub pool: PoolState,
}

/// A cache store's v2 code pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolState {
    /// No `MKPJIT02` selector: a valid cold store.
    Cold,
    /// The selected generation, and the previous one the selector advertises,
    /// both checked in full. A one-file root holds the image's app.
    Warm { current: PoolGeneration, previous: Option<PoolGeneration> },
}

/// A generation whose root, pages, packs (length, digest, frames and records) and
/// locators checked out, with every sealed app a warm pairing of the image's target
/// and sealed for its CPU partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolGeneration {
    pub tuple: GenTuple,
    pub apps: u64,
    /// The image's app as an installer sealed it (its first profile in key order).
    pub app: Option<PoolAppState>,
    /// The builds its apps keep by their own keys, whatever source each is of. Whether one is
    /// for this image only its JIT can tell.
    pub builds: u64,
    pub packs: u64,
    /// The index root's bytes plus those of every page and pack it names.
    pub bytes: u64,
}

/// An app's seal in a generation and the O3 coverage of its bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolAppState {
    pub seal: AppSeal,
    pub o3: O3Coverage,
}

/// Store reads stream through this many bytes, a whole number of blocks.
const BOUNCE: usize = 16 * B;

/// Keeps what a caller can act on (I/O, space, memory). Any other refusal is damage.
fn hal_error(e: ArchiveError) -> HalError {
    match e {
        ArchiveError::Store(e @ (HalError::Io | HalError::NoSpace | HalError::OutOfMemory)) => e,
        ArchiveError::Pool(PoolError::NoSpace) => HalError::NoSpace,
        ArchiveError::Pool(PoolError::Io) | ArchiveError::Io => HalError::Io,
        ArchiveError::Wire(WireError::NoRoom { .. }) => HalError::OutOfMemory,
        _ => HalError::Corrupt,
    }
}

fn invalid(field: &'static str) -> ArchiveError {
    ArchiveError::Wire(WireError::Invalid { field })
}

/// The JIT code `store` holds for an image built for `target_tag` and `app`.
/// The `MKPJIT01` manifest and the v2 pool are reported side by side, each
/// read by its own decoder ([`inspect_pool_store`] for the pool).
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

/// What the code pool files of a cache table carry for one app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePoolApp {
    /// The table holds no pool files.
    NoPool,
    /// A pool with no canonical record of the app: the resident boots it cold.
    NoApp,
    /// The pool holds the app's canonical record. The resident checks the seal against its own
    /// sources, compiler and host ABI before any of it runs.
    Canonical(AppSeal),
}

/// Reads the code pool files of `cache` as a store would hold them and says what they carry for
/// `app`. A pool that does not decode is an error: the caller decides whether that refuses the
/// image.
pub fn verify_cache_pool(cache: &JitCache, target: PoolTarget, app: PoolApp) -> core::result::Result<CachePoolApp, String> {
    let files: Vec<_> = cache.iter().filter(|(key, _)| key.starts_with(POOL_DIR)).collect();
    if files.is_empty() { return Ok(CachePoolApp::NoPool); }
    let bytes: u64 = files.iter().map(|(_, value)| value.len() as u64).sum();
    let blocks = bytes.div_ceil(B as u64) + 2 * files.len() as u64 + 256;
    let (mut disk, mut work) = (vec![0; blocks as usize * B], vec![0; workspace_len(blocks)]);
    let mut store = Store::format(disk.as_mut_slice(), &mut work).map_err(|e| format!("pool check store: {e:?}"))?;
    for (key, value) in files { store.put_kv(key.as_bytes(), value).map_err(|e| format!("{key}: {e:?}"))?; }
    match inspect_pool_store(&mut store, target.tag(), app.id()).map_err(|e| format!("code pool: {e}"))? {
        PoolState::Warm { current: PoolGeneration { app: Some(state), .. }, .. } => Ok(CachePoolApp::Canonical(state.seal)),
        PoolState::Warm { .. } | PoolState::Cold => Ok(CachePoolApp::NoApp),
    }
}

/// The v2 code pool of `store` for an image built for `target_tag` and `app`.
/// A missing selector is a cold pool. A selector is warm only when it decodes,
/// its current generation and the previous one it advertises check out in full
/// for a MakepadOS target, and a current one of one file holds `app`. Anything less
/// is refused, never reported cold or warm.
pub fn inspect_pool_store<D: BlockDevice>(store: &mut Store<'_, D>, target_tag: &str, app: &str)
    -> core::result::Result<PoolState, ArchiveError> {
    let receiver = read_selected(store)?;
    let Some(selector) = receiver.selector else { return Ok(PoolState::Cold) };
    let target = PoolTarget::parse(target_tag).filter(|t| t.makepados()).ok_or(invalid("pool target"))?;
    let app = pool_app_digest(PoolApp::parse(app).ok_or(invalid("pool app"))?.id());
    let mut bounce = vec![0; BOUNCE];
    let current = check_generation(store, selector.current, &receiver.root, target, app, &mut bounce)?;
    if current.app.is_none() && index_schema(&receiver.root) != Some(PAGED_SCHEMA) {
        return Err(invalid("generation without the image's app"));
    }
    let previous = match selector.previous {
        Some(tuple) => {
            let root = read_root(store, tuple)?;
            Some(check_generation(store, tuple, &root, target, app, &mut bounce)?)
        }
        None => None,
    };
    Ok(PoolState::Warm { current, previous })
}

fn read_root<D: BlockDevice>(store: &mut Store<'_, D>, tuple: GenTuple) -> core::result::Result<Vec<u8>, ArchiveError> {
    let key = PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: tuple.index_id });
    let rec = store.stat_kv(key.as_bytes())?.ok_or(invalid("missing index root"))?;
    if u64::from(rec.byte_len) != tuple.root_len { return Err(invalid("index root length")); }
    let mut root = Vec::new();
    root.try_reserve_exact(rec.byte_len as usize).map_err(|_| HalError::OutOfMemory)?;
    root.resize(rec.byte_len as usize, 0);
    store.get_kv(key.as_bytes(), &mut root)?;
    Ok(root)
}

/// Streams one pack the root names through the same checks an import runs.
fn check_pack<D: BlockDevice>(store: &mut Store<'_, D>, row: &PackEntry, mode: PackMode, bounce: &mut [u8])
    -> core::result::Result<PackFrames, ArchiveError> {
    let key = PoolKey::of(PoolFile { kind: PoolFileKind::Pack, id: row.pack_id });
    let rec = store.stat_kv(key.as_bytes())?.ok_or(ArchiveError::MissingPack(row.pack_id))?;
    if u64::from(rec.byte_len) != row.file_len { return Err(invalid("pack length")); }
    let mut check = PackCheck::new_with_mode(row.file_len, mode)?;
    let mut sha = Sha256::new();
    let mut cursor = store.open_kv_read(key.as_bytes())?;
    loop {
        match store.read_kv_chunk(&mut cursor, bounce)? {
            KvChunk::Data { n, .. } => {
                sha.update(&bounce[..n]);
                check.feed(&bounce[..n])?;
            }
            KvChunk::Done => break,
            KvChunk::Changed => return Err(ArchiveError::Store(HalError::Corrupt)),
        }
    }
    if Digest32(sha.finalize()) != row.sha256 { return Err(ArchiveError::Digest("pack")); }
    Ok(check.finish()?)
}

/// A generation's packs, each read through, and whether a locator names it.
struct Packs {
    frames: Vec<(FileId16, PackFrames)>,
    used: Vec<bool>,
}

impl Packs {
    /// Reads the packs in the order of their ids. With them, their bytes.
    fn read<D: BlockDevice>(store: &mut Store<'_, D>, transfer: Transfer<'_>, bounce: &mut [u8])
        -> core::result::Result<(Packs, u64), ArchiveError> {
        let count = usize::try_from(transfer.pack_count()).map_err(|_| WireError::Overflow { field: "pack count" })?;
        let mut frames = Vec::new();
        let mut used = Vec::new();
        frames.try_reserve_exact(count).map_err(|_| HalError::OutOfMemory)?;
        used.try_reserve_exact(count).map_err(|_| HalError::OutOfMemory)?;
        used.resize(count, false);
        let mut bytes = 0u64;
        for i in 0..count {
            let row = transfer.pack(i as u64)?;
            frames.push((row.pack_id, check_pack(store, &row, transfer.pack_mode(row.pack_id)?, bounce)?));
            bytes = bytes.checked_add(row.file_len).ok_or(WireError::Overflow { field: "pool bytes" })?;
        }
        Ok((Packs { frames, used }, bytes))
    }

    /// Validate every reference and mark its pack in the shared catalog.
    fn locate(&mut self, index: &Index<'_>) -> core::result::Result<(), ArchiveError> {
        crate::jit_cache_pack::for_each_locator(index, |loc, target| {
            let i = self.frames.binary_search_by_key(&loc.pack_id, |p| p.0).map_err(|_| ArchiveError::MissingPack(loc.pack_id))?;
            if self.frames[i].1.startup.is_some() { return Err(invalid("ordinary index pack")); }
            self.frames[i].1.check_target(&loc, target)?;
            self.used[i] = true;
            Ok(())
        })
    }

    /// Every pack is named by a locator.
    fn finish(self) -> core::result::Result<u64, ArchiveError> {
        if self.used.contains(&false) { return Err(ArchiveError::Extra("unreferenced pack")); }
        Ok(self.frames.len() as u64)
    }
}

/// Every app of `index` suits `target`. With them, the first that is `app`.
fn check_apps(index: &Index<'_>, target: PoolTarget, app: Digest32) -> core::result::Result<Option<PoolAppState>, ArchiveError> {
    let mut image_app = None;
    for row in index.bytes(Section::Apps).chunks_exact(AppEntry::LEN) {
        let entry = AppEntry::decode(&mut WireReader::new(row))?;
        if !warm_pairing_digest(target, &entry.key) { return Err(ArchiveError::AppRefused(entry.key)); }
        let seal = index.recipe(&entry)?.seal;
        let cpu = u32::try_from(seal.feature_flags).map_err(|_| invalid("app CPU features"))?;
        target.check_cpu_features(cpu).map_err(|_| invalid("app CPU features"))?;
        if image_app.is_none() && entry.key.app_id_digest == app {
            image_app = Some(PoolAppState { seal, o3: pool_o3_coverage(index, &seal, &NeverCancel)? });
        }
    }
    Ok(image_app)
}

fn check_generation<D: BlockDevice>(
    store: &mut Store<'_, D>, tuple: GenTuple, root: &[u8], target: PoolTarget, app: Digest32, bounce: &mut [u8],
) -> core::result::Result<PoolGeneration, ArchiveError> {
    if index_schema(root) == Some(PAGED_SCHEMA) { return check_paged(store, tuple, root, target, app, bounce); }
    let index = Index::decode(root, tuple, &NeverCancel)?;
    let apps = index.count(Section::Apps);
    if apps == 0 { return Err(invalid("no app")); }
    let app = check_apps(&index, target, app)?;
    let (mut packs, bytes) = Packs::read(store, Transfer::Flat(index), bounce)?;
    packs.locate(&index)?;
    let bytes = bytes.checked_add(tuple.root_len).ok_or(WireError::Overflow { field: "pool bytes" })?;
    Ok(PoolGeneration { tuple, apps, app, builds: 0, packs: packs.finish()?, bytes })
}

/// A root in two levels: its catalog, then each page.
fn check_paged<D: BlockDevice>(
    store: &mut Store<'_, D>, tuple: GenTuple, root: &[u8], target: PoolTarget, app: Digest32, bounce: &mut [u8],
) -> core::result::Result<PoolGeneration, ArchiveError> {
    let catalog = Catalog::decode(root, tuple, &wire_sha)?;
    let (mut packs, mut bytes) = Packs::read(store, Transfer::Paged(catalog), bounce)?;
    let (mut apps, mut last, mut image_app, mut builds) = (0, None, None, 0);
    for page in catalog.pages() {
        let page = page?;
        apps += u64::from(last.replace(page.key) != Some(page.key));
        bytes = bytes.checked_add(page.file_len).ok_or(WireError::Overflow { field: "pool bytes" })?;
        if page.kind == PageKind::Image {
            if let Some(report) = inspect_stored_image(store, &catalog, &page, &packs.frames, &mut packs.used, bounce)? {
                if !warm_pairing_digest(target, &page.key) { return Err(ArchiveError::AppRefused(page.key)); }
                if image_app.is_none() && page.key.app_id_digest == app {
                    let o3 = O3Coverage { slots: report.total_syms.into(), selected: report.physical.into(),
                        o3: u64::from(report.launch.mapped_o3_baseline) + u64::from(report.launch.mapped_o3_pgo),
                        compile_only_cold: report.unselected.into(), compile_only_required: 0 };
                    image_app = Some(PoolAppState { seal: report.launch.seal, o3 });
                }
                continue;
            }
        }
        let file = read_pool_file(store, PoolFile { kind: PoolFileKind::Index, id: page.file }, page.file_len)?;
        let tables = PageTables::open(&file, &page, &wire_sha)?;
        let mut decoded = Vec::new();
        decoded.try_reserve_exact(tables.decoded_len()?).map_err(|_| HalError::OutOfMemory)?;
        decoded.resize(tables.decoded_len()?, 0);
        tables.load(&file, &mut decoded, &wire_sha, &NeverCancel)?;
        let index = tables.index(&file, &decoded)?;
        index.check(&wire_sha, &NeverCancel)?;
        packs.locate(&index)?;
        match page.kind {
            PageKind::Image => {
                crate::jit_cache_pack::check_catalog_image(&catalog, &page, &index)?;
                image_app = image_app.or(check_apps(&index, target, app)?);
            }
            PageKind::Store => for i in 0..index.count(Section::Live) { builds += u64::from(index.live(i)?.kind == LiveKind::Code); },
        }
    }
    let bytes = bytes.checked_add(tuple.root_len).ok_or(WireError::Overflow { field: "pool bytes" })?;
    Ok(PoolGeneration { tuple, apps, app: image_app, builds, packs: packs.finish()?, bytes })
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
    use crate::jit_cache_pack::{export_v2, TableWriter, V2_MIN_CHUNK};
    use crate::jit_manifest::pool_fixture::{inputs, pool, seal, AppSpec, MemPool, TestPool};
    use crate::jit_manifest::{JIT_FLAG_SNAPSHOT_RECORDED, JIT_MANIFEST_MAGIC, JIT_MANIFEST_VERSION, POOL_SELECTOR_KEY};
    use crate::pool_wire::record::ABI_A64_LSE;
    use crate::pool_wire::{PoolReader, SELECTOR_LEN};

    const BLOCKS: usize = 256;

    fn archive(p: &TestPool) -> Vec<u8> {
        let mem = MemPool::new(p);
        let lease = mem.pin_generation().unwrap().unwrap();
        export_v2(&mem, &lease, p.tuple, &[], V2_MIN_CHUNK, Vec::new(), &NeverCancel).unwrap()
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

    fn import(image: &mut [u8], p: &TestPool, target: PoolTarget, mode: ImportMode) -> SelectorV2 {
        match mounted(image, |s| import_v2(s, &archive(p)[..], target, mode, &mut [0; 2 * B], &NeverCancel)) {
            Ok(ImportOutcome::Committed { selector, .. }) => selector,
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

    fn generation(tuple: GenTuple, p: &TestPool, app: Option<PoolAppState>) -> PoolGeneration {
        let packs: u64 = p.packs.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        PoolGeneration { tuple, apps: 1, app, builds: 0, packs: p.packs.len() as u64, bytes: tuple.root_len + packs }
    }

    fn o3(slots: u64) -> O3Coverage {
        O3Coverage { slots, selected: slots, o3: slots, compile_only_required: 0, compile_only_cold: 0 }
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
            mounted(&mut damaged, |s| s.put_kv(POOL_SELECTOR_KEY.as_bytes(), bytes)).unwrap();
            assert_eq!(state(&mut damaged, "x86_64-linux", "wm"), Err(HalError::Corrupt));
        }
    }

    #[test]
    fn warm_stores_report_their_generations_apps_and_extents() {
        let x64 = PoolTarget::X86_64Linux;
        let wm = AppSpec::new(seal(&inputs("wm", x64)), &[1, 2, 3], &[1, 2]);
        let first = pool(7, &[wm.clone()], &[11, 12], 2);
        let mut image = vec![0; BLOCKS * B];
        let one = seed_pool_cache_store(&mut image, &archive(&first)[..], x64).unwrap();
        assert_eq!((one.current.generation, one.previous), (1, None), "the store derives its own generation");
        let wm_first = Some(PoolAppState { seal: wm.seal, o3: o3(3) });
        let warm = PoolState::Warm { current: generation(one.current, &first, wm_first), previous: None };
        assert_eq!(state(&mut image, "x86_64-linux", "wm"), Ok(CacheState { legacy: None, pool: warm }));

        // The next generation advertises the first as previous; both are checked and reported.
        let next = pool(9, &[AppSpec::new(wm.seal, &[4, 5], &[3])], &[13], 4);
        let two = import(&mut image, &next, x64, ImportMode::Replace { expected: Some(one) });
        assert_eq!((two.current.generation, two.previous), (2, Some(one.current)));
        let wm_next = Some(PoolAppState { seal: wm.seal, o3: o3(2) });
        let warm = PoolState::Warm { current: generation(two.current, &next, wm_next), previous: Some(generation(one.current, &first, wm_first)) };
        assert_eq!(pool_state(&mut image, "x86_64-linux", "wm"), Ok(warm));

        // The transitional manifest is read by its own decoder and reported beside the pool.
        mounted(&mut image, |s| s.put_kv(JIT_MANIFEST_PATH.as_bytes(), &v1_manifest("x86_64-linux"))).unwrap();
        let legacy = JitBootManifest::from_bytes(&v1_manifest("x86_64-linux")).ok();
        assert_eq!(state(&mut image, "x86_64-linux", "wm"), Ok(CacheState { legacy, pool: warm }));

        // Every app must suit the image's target and the current generation must hold its app.
        assert_eq!(pool_state(&mut image, "aarch64-linux-lse", "wm"), Err(ArchiveError::AppRefused(wm.seal.key)));
        assert_eq!(pool_state(&mut image, "x86_64-macos", "wm"), Err(invalid("pool target")));
        assert_eq!(pool_state(&mut image, "x86_64-linux", "makepad-wm"), Err(invalid("pool app")));
        assert_eq!(pool_state(&mut image, "x86_64-linux", "dso"), Err(invalid("generation without the image's app")));

        // The Rigol boots either of two apps from one generation.
        let llsc = PoolTarget::Aarch64LinuxLlsc;
        let dso = AppSpec::new(seal(&inputs("dso", llsc)), &[1, 2], &[1]);
        let scope_wm = AppSpec::new(seal(&inputs("wm", llsc)), &[3, 4, 5], &[]);
        let both = pool(3, &[dso.clone(), scope_wm.clone()], &[21], 3);
        let mut image = vec![0; BLOCKS * B];
        let selector = seed_pool_cache_store(&mut image, &archive(&both)[..], llsc).unwrap();
        for (app, spec, slots) in [("dso", &dso, 2), ("wm", &scope_wm, 3)] {
            let current = PoolGeneration { apps: 2, app: Some(PoolAppState { seal: spec.seal, o3: o3(slots) }), ..generation(selector.current, &both, None) };
            assert_eq!(pool_state(&mut image, "aarch64-linux-llsc", app), Ok(PoolState::Warm { current, previous: None }));
        }

        // An LSE body sealed under the LL/SC partition faults on an ARMv8.0 board.
        let mut lse_body = seal(&inputs("wm", llsc));
        lse_body.feature_flags = u64::from(ABI_A64_LSE);
        let mut image = vec![0; BLOCKS * B];
        seed_pool_cache_store(&mut image, &archive(&pool(1, &[AppSpec::new(lse_body, &[1], &[])], &[31], 1))[..], llsc).unwrap();
        assert_eq!(pool_state(&mut image, "aarch64-linux-llsc", "wm"), Err(invalid("app CPU features")));
    }

    /// Applies `edit` to a copy of `image` and returns how the pool inspects, after checking that
    /// the cache store as a whole is refused.
    fn refused(image: &[u8], edit: impl FnOnce(&mut Store<'_, &mut [u8]>)) -> core::result::Result<PoolState, ArchiveError> {
        let mut copy = image.to_vec();
        mounted(&mut copy, edit);
        assert_eq!(state(&mut copy, "aarch64-linux-lse", "wm"), Err(HalError::Corrupt), "never cold or warm");
        pool_state(&mut copy, "aarch64-linux-lse", "wm")
    }

    #[test]
    fn damaged_incomplete_or_confused_pools_fail_closed() {
        let lse = PoolTarget::Aarch64LinuxLse;
        let wm = AppSpec::new(seal(&inputs("wm", lse)), &[1, 2, 3], &[1]);
        let first = pool(1, &[wm.clone()], &[11, 12], 2);
        let next = pool(2, &[AppSpec::new(wm.seal, &[4, 5], &[2])], &[13], 2);
        let mut image = vec![0; BLOCKS * B];
        let one = seed_pool_cache_store(&mut image, &archive(&first)[..], lse).unwrap();
        let two = import(&mut image, &next, lse, ImportMode::Replace { expected: Some(one) });
        assert!(matches!(pool_state(&mut image, "aarch64-linux-lse", "wm"), Ok(PoolState::Warm { previous: Some(_), .. })));

        let selector = POOL_SELECTOR_KEY.as_bytes();
        let file = |kind, id| PoolKey::of(PoolFile { kind, id });
        let root = file(PoolFileKind::Index, two.current.index_id);
        let previous_root = file(PoolFileKind::Index, one.current.index_id);
        let pack = |n: u8| file(PoolFileKind::Pack, FileId16([n; 16]));
        let value = |key: &PoolKey| {
            let mut copy = image.clone();
            mounted(&mut copy, |s| {
                let mut out = vec![0; s.stat_kv(key.as_bytes()).unwrap().unwrap().byte_len as usize];
                s.get_kv(key.as_bytes(), &mut out).unwrap();
                out
            })
        };
        let encoded = two.encode().unwrap();
        let selector_with = |at: usize, bytes: &[u8]| {
            let mut s = encoded;
            s[at..at + bytes.len()].copy_from_slice(bytes);
            s
        };
        let crc_flip = selector_with(SELECTOR_LEN - 1, &[encoded[SELECTOR_LEN - 1] ^ 1]);

        // The selector: damage, length, and MKPJIT01 bytes, magic, version or flags in its place.
        assert!(matches!(refused(&image, |s| s.put_kv(selector, &crc_flip).unwrap()), Err(ArchiveError::Wire(WireError::BadChecksum { .. }))));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &encoded[..SELECTOR_LEN - 1]).unwrap()), Err(invalid("selector length")));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &v1_manifest("aarch64-linux-lse")).unwrap()),
            Err(ArchiveError::Wire(WireError::BadMagic { found: JIT_MANIFEST_MAGIC })));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &selector_with(0, &JIT_MANIFEST_MAGIC)).unwrap()),
            Err(ArchiveError::Wire(WireError::BadMagic { found: JIT_MANIFEST_MAGIC })));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &selector_with(8, &JIT_MANIFEST_VERSION.to_le_bytes())).unwrap()),
            Err(ArchiveError::Wire(WireError::BadVersion { found: JIT_MANIFEST_VERSION })));
        assert_eq!(refused(&image, |s| s.put_kv(selector, &selector_with(12, &JIT_FLAG_SNAPSHOT_RECORDED.to_le_bytes())).unwrap()),
            Err(ArchiveError::Wire(WireError::Reserved { field: "selector flags" })));

        // The current root: missing, truncated, or other bytes.
        let root_bytes = value(&root);
        assert_eq!(refused(&image, |s| s.delete_kv(root.as_bytes()).unwrap()), Err(ArchiveError::Store(HalError::NotFound)));
        assert_eq!(refused(&image, |s| s.put_kv(root.as_bytes(), &root_bytes[..root_bytes.len() - 1]).unwrap()), Err(invalid("pool file length")));
        let mut other = root_bytes.clone();
        *other.last_mut().unwrap() ^= 1;
        assert_eq!(refused(&image, |s| s.put_kv(root.as_bytes(), &other).unwrap()), Err(invalid("root sha256")));

        // A current pack: missing, truncated, or other bytes of the same length.
        let pack_bytes = value(&pack(13));
        assert_eq!(refused(&image, |s| s.delete_kv(pack(13).as_bytes()).unwrap()), Err(ArchiveError::MissingPack(FileId16([13; 16]))));
        assert_eq!(refused(&image, |s| s.put_kv(pack(13).as_bytes(), &pack_bytes[..pack_bytes.len() - 1]).unwrap()), Err(invalid("pack length")));
        let mut other = pack_bytes.clone();
        *other.last_mut().unwrap() ^= 1;
        assert!(refused(&image, |s| s.put_kv(pack(13).as_bytes(), &other).unwrap()).is_err());

        // The advertised previous generation is retained, so its damage is the store's.
        assert_eq!(refused(&image, |s| s.delete_kv(previous_root.as_bytes()).unwrap()), Err(invalid("missing index root")));
        assert_eq!(refused(&image, |s| s.delete_kv(pack(11).as_bytes()).unwrap()), Err(ArchiveError::MissingPack(FileId16([11; 16]))));

        // MKPJCP02 bytes in the MKPJIT01 manifest's place: the legacy decoder refuses them.
        let mut confused = image.clone();
        mounted(&mut confused, |s| s.put_kv(JIT_MANIFEST_PATH.as_bytes(), &encoded)).unwrap();
        assert_eq!(state(&mut confused, "aarch64-linux-lse", "wm"), Err(HalError::Corrupt));
        assert!(matches!(pool_state(&mut confused, "aarch64-linux-lse", "wm"), Ok(PoolState::Warm { .. })));
    }

    #[test]
    fn seeding_checks_the_archive_and_the_partition_first() {
        let lse = PoolTarget::Aarch64LinuxLse;
        let wm = AppSpec::new(seal(&inputs("wm", lse)), &[1, 2, 3], &[1]);
        let p = pool(1, &[wm], &[11], 2);
        let bytes = archive(&p);
        let mut image = vec![0; BLOCKS * B];
        assert_eq!(seed_pool_cache_store(&mut image, &bytes[..], PoolTarget::X86_64Linux), Err(HalError::Corrupt), "another partition's app");
        assert_eq!(seed_pool_cache_store(&mut image, &bytes[..], PoolTarget::Aarch64MacosLse), Err(HalError::InvalidArg), "a desktop pool");
        assert_eq!(seed_pool_cache_store(&mut image, &bytes[..bytes.len() - 1], lse), Err(HalError::Corrupt), "a truncated archive");

        // MKPJCP01 and MKPJCP02 never stand in for each other.
        let mut v1 = TableWriter::default();
        v1.push(JIT_MANIFEST_PATH, &v1_manifest("aarch64-linux-lse")).unwrap();
        let v1 = v1.finish().unwrap();
        assert_eq!(seed_pool_cache_store(&mut image, &v1[..], lse), Err(HalError::Corrupt));
        assert!(JitCache::decode(bytes).is_err());
        let before = image.clone();
        assert_eq!(seed_cache_store(&mut image, &JitCache::decode(v1).unwrap()), Err(HalError::InvalidArg));
        assert_eq!(image, before);
        let mut db = TableWriter::default();
        db.push(&format!("/cache/codedb/{}/root", "ab".repeat(32)), b"root").unwrap();
        seed_cache_store(&mut image, &JitCache::decode(db.finish().unwrap()).unwrap()).unwrap();
        assert_eq!(pool_state(&mut image, lse.tag(), "wm"), Ok(PoolState::Cold));

        // Too small a store says so, and a larger one takes the same archive.
        let data: Vec<u8> = (1..=60).collect();
        let packs: Vec<u8> = (1..=30).collect();
        let big = archive(&pool(1, &[AppSpec::new(seal(&inputs("wm", lse)), &[1, 2, 3], &data)], &packs, 1));
        let mut tight = vec![0; 16 * B];
        assert_eq!(seed_pool_cache_store(&mut tight, &big[..], lse), Err(HalError::NoSpace));
        seed_pool_cache_store(&mut image, &big[..], lse).unwrap();
        assert!(matches!(pool_state(&mut image, "aarch64-linux-lse", "wm"), Ok(PoolState::Warm { current: PoolGeneration { packs: 21, .. }, .. })));
    }

    #[test]
    fn replace_sixty_mib_in_a_tight_store() {
        let mut disk = vec![0; 128 << 20];
        let mut work = vec![0; workspace_len((disk.len() / B) as u64)];
        let mut store = Store::format(&mut disk[..], &mut work).unwrap();
        store.put_kv(b"/keep", &vec![7; 9 << 20]).unwrap();
        let mut writer = TableWriter::default();
        writer.push(JIT_MANIFEST_PATH, b"new").unwrap();
        writer.push_with(JIT_CODE_SNAP_PATH, 60 << 20, |v| { v.fill(3); Ok(()) }).unwrap();
        let cache = JitCache::decode(writer.finish().unwrap()).unwrap();
        let payload = cache.get(JIT_CODE_SNAP_PATH).unwrap();
        store.put_kv(b"/cache/old", payload).unwrap();
        store.put_kv(JIT_MANIFEST_PATH.as_bytes(), b"old").unwrap();
        assert!(store.free_blocks() * (B as u64) < payload.len() as u64);
        store.delete_kv(JIT_MANIFEST_PATH.as_bytes()).unwrap();
        store.flush().unwrap();
        assert_eq!(store.delete_prefix_with(b"/cache/", || {}).unwrap(), 1);
        store.flush().unwrap();
        cache.unpack_selector_last(|path, data| store.put_kv(path.as_bytes(), data)).unwrap();
        let mut store = Store::mount(store.into_device(), &mut work).unwrap();
        assert!(store.stat_kv(b"/keep").unwrap().is_some());
        assert!(store.stat_kv(b"/cache/old").unwrap().is_none());
        assert_eq!(store.stat_kv(JIT_CODE_SNAP_PATH.as_bytes()).unwrap().unwrap().byte_len, 60 << 20);
        let mut out = [0; 3];
        store.get_kv(JIT_MANIFEST_PATH.as_bytes(), &mut out).unwrap();
        assert_eq!(&out, b"new");
    }
}
