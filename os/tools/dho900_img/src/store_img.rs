//! A `makepad-store` image built in memory: the standard-library sources as one bundle extent
//! (`/std/<path>` to the JIT) and driver sources as keys `/drivers/<path>`. It rides as the
//! boot image's RAM disk; the kernel mounts it from the initrd range the loader reports.
//!
//! Also the warm JIT cache's way in and out of a store: `populate_store` seeds `/cache/*` from
//! a `jit-cache.pack`, and `export_warm_cache` reads one back out of a store image.

use crate::Result;
use dho900_pkg::entries::{PoolArchive, RIGOL_TARGET};
use dho900_pkg::jit_cache::{export_v2, import_v2, is_warm_key, ImportMode, ImportOutcome, JitCache, TableWriter,
    CODEDB_DIR, POOL_DIR, V2_DEFAULT_CHUNK, V2_MAGIC};
use makepad_os_core::jit_manifest::{fits_store_put, PoolApp, PoolKey, ReleaseQualification, POOL_SELECTOR_KEY};
use makepad_os_core::mkpos_img::{inspect_pool_store, PoolState};
use makepad_os_core::pool_wire::{NeverCancel, PoolError, PoolFile, PoolLease, PoolReader, SelectorV2, SELECTOR_LEN};
use std::cell::RefCell;
use makepad_os_core::gpt::{GptEntry, GptHeader};
use makepad_os_core::hal::HalError;
use makepad_os_core::store::{
    bundle_encode, bundle_len, workspace_len, BlockDevice, Bundle, GitPackExtentHeader, Store,
    EXTENT_KIND_GIT_PACK, EXTENT_KIND_STD_BUNDLE, KV_FLAG_TOMBSTONE, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK,
    STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE, STORE_MIN_BLOCKS,
};
use makepad_os_rk3399_soc::boot_control::DHO900_USB_STORE_TYPE_GUID;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub enum CacheSeed {
    Legacy(JitCache),
    Pool(PoolArchive),
}

impl CacheSeed {
    pub fn decode(bytes: Vec<u8>, strict: bool) -> Result<Self> {
        if strict || bytes.starts_with(&V2_MAGIC) {
            return PoolArchive::open(bytes, strict).map(Self::Pool);
        }
        let cache = JitCache::unpack(&bytes)?;
        Self::check_table(&cache)?;
        Ok(Self::Legacy(cache))
    }

    /// An MKPJCP01 table seeds sealed CodeDB generations only: the pool is MKPJCP02, and the
    /// retired boot files and Relax stores are refused.
    pub fn check_table(cache: &JitCache) -> Result<()> {
        for (key, _) in cache.iter() {
            if key.starts_with(POOL_DIR) { return Err("legacy cache cannot seed the v2 pool namespace".into()); }
            if !is_warm_key(key) { return Err(format!("{key} is not a JIT cache key: only {CODEDB_DIR} is")); }
        }
        if cache.is_empty() { return Err(format!("the cache holds no {CODEDB_DIR} generation")); }
        Ok(())
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Legacy(c) => format!("{} /cache keys, {} bytes", c.len(), c.value_bytes()),
            Self::Pool(p) => p.summary(),
        }
    }
}

fn check_put(key: &str, len: u64) -> Result<()> {
    if fits_store_put(key.as_bytes(), len) { Ok(()) } else { Err(format!("{key} ({len} bytes) exceeds one Store put")) }
}

/// Bind a structurally verified archive to the same Merkle identity the
/// receiver measures. A stored leaf table alone cannot establish that the
/// supplied image actually contains all of the named bytes.
pub fn check_pool_inputs(pool: &PoolArchive, jit: &[u8], std: &[u8], base: &[u8], commercial: Option<&[u8]>) -> Result<()> {
    use dho900_pkg::entries::{check_elf_aarch64, unpack_jit};
    use makepad_os_core::{
        jit_manifest::{overlay_hasher, PackIdentity, SourcePacks, PoolSealInputs, POOL_PROFILE},
        lz4_boot::{elf_merkle_sha256, is_mkplz4},
        ota::{pool, Sha256},
        store::GIT_EXTENT_FLAG_THIN_OVERLAY,
    };

    fn source(bytes: &[u8]) -> Result<PackIdentity> {
        let h = GitPackExtentHeader::decode(bytes, bytes.len() as u64).map_err(|e| format!("git pack: {e:?}"))?;
        if h.flags & GIT_EXTENT_FLAG_THIN_OVERLAY != 0 { return Err("pool requires a clean base pack".into()); }
        let pack = &bytes[h.pack_offset as usize..][..h.pack_len as usize];
        let idx = &bytes[h.idx_offset as usize..][..h.idx_len as usize];
        let id = PackIdentity::from_header(&h, |off| bytes.get(off as usize..)?.first_chunk().copied())
            .ok_or("missing git index trailer")?;
        let (body, digest) = pack.split_last_chunk::<20>().ok_or("missing git pack trailer")?;
        if crate::sha1::sha1(body) != *digest || digest[..] != id.idx_trailer[..20]
            || crate::sha1::sha1(&idx[..idx.len() - 20]) != id.idx_trailer[20..] {
            return Err("git pack or index checksum mismatch".into());
        }
        Ok(id)
    }

    let app = pool.primary(commercial.is_some())?;
    check_put("/sys/makepad-jit.elf", jit.len() as u64)?;
    let raw;
    let elf = if is_mkplz4(jit) { raw = unpack_jit(jit)?; &raw[..] } else { jit };
    check_elf_aarch64(elf)?;
    let bundle = Bundle::parse(std).map_err(|e| format!("std bundle: {e:?}"))?;
    let mut hash = Sha256::new();
    hash.update(b"relax-std-tree-v1\0");
    for i in 0..bundle.len() {
        for field in [bundle.path(i), bundle.data(i)] {
            hash.update(&(field.len() as u64).to_le_bytes());
            hash.update(field);
        }
    }
    let inputs = PoolSealInputs {
        app: app.id(), target: RIGOL_TARGET, profile: POOL_PROFILE, cpu_features: 0,
        packs: SourcePacks { base: source(base)?, commercial: commercial.map(source).transpose()?, apps: None },
        overlay_diff_sha256: overlay_hasher().finalize(), std_digest: &dho900_pkg::hex(&hash.finalize()),
        binary: elf_merkle_sha256(elf), cfgs: &[], codegen_id: [0; 16], front_id: [0; 16],
        codegen_opts_hash: 0, host_abi: [0; 32],
    };
    pool::preflight_each(pool.bytes(), &mut vec![0; 64 << 10], |index| Ok(inputs.check_pristine_index(index)?))
        .map(drop).map_err(|e| e.to_string())
}

/// A block device in a `Vec`.
pub struct MemDisk(pub Vec<u8>);

impl MemDisk {
    pub fn new(blocks: u64) -> Self {
        Self(vec![0; blocks as usize * STORE_BLOCK_SIZE])
    }
    fn range(&self, start: u64, len: usize) -> core::result::Result<core::ops::Range<usize>, HalError> {
        let at = usize::try_from(start).ok().and_then(|n| n.checked_mul(STORE_BLOCK_SIZE)).ok_or(HalError::InvalidArg)?;
        if len % STORE_BLOCK_SIZE != 0 || at.checked_add(len).is_none_or(|end| end > self.0.len()) {
            return Err(HalError::InvalidArg);
        }
        Ok(at..at + len)
    }
}

impl BlockDevice for MemDisk {
    fn block_count(&self) -> u64 {
        (self.0.len() / STORE_BLOCK_SIZE) as u64
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        buf.copy_from_slice(&self.0[r]);
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        self.0[r].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> core::result::Result<(), HalError> {
        Ok(())
    }
}

/// A store in a region of a disk image file: `blocks` blocks from byte `base` (a stick's
/// MAKEPAD_STORE partition, or a whole store image from 0).
pub(crate) struct FileDisk<'a> {
    pub file: &'a mut File,
    pub base: u64,
    pub blocks: u64,
}

impl FileDisk<'_> {
    fn seek(&mut self, block: u64, len: usize) -> core::result::Result<(), HalError> {
        let count = (len / STORE_BLOCK_SIZE) as u64;
        if len % STORE_BLOCK_SIZE != 0 || block.checked_add(count).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        let at = block.checked_mul(STORE_BLOCK_SIZE as u64).and_then(|n| self.base.checked_add(n)).ok_or(HalError::InvalidArg)?;
        self.file.seek(SeekFrom::Start(at)).map(|_| ()).map_err(|_| HalError::Io)
    }
}

impl BlockDevice for FileDisk<'_> {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, block: u64, bytes: &mut [u8]) -> core::result::Result<(), HalError> {
        self.seek(block, bytes.len())?;
        self.file.read_exact(bytes).map_err(|_| HalError::Io)
    }
    fn write_blocks(&mut self, block: u64, bytes: &[u8]) -> core::result::Result<(), HalError> {
        self.seek(block, bytes.len())?;
        self.file.write_all(bytes).map_err(|_| HalError::Io)
    }
    fn flush(&mut self) -> core::result::Result<(), HalError> {
        self.file.flush().map_err(|_| HalError::Io)
    }
}

/// Preserve pre-encoded images when the caller requests compression.
pub fn maybe_compress_jit(bytes: Vec<u8>, compress_jit: bool) -> Result<Vec<u8>> {
    if !compress_jit || makepad_os_core::lz4_boot::is_mkplz4(&bytes) {
        Ok(bytes)
    } else if dho900_pkg::entries::check_elf_aarch64(&bytes).is_ok() {
        crate::lz4_pack::compress_arm64_jit_verified(&bytes)
    } else {
        crate::lz4_pack::compress_mkplz4_verified(&bytes)
    }
}

/// Read the same MKPBDL01 representation from a pre-built bundle or a source tree.
pub fn read_std_bundle(path: &Path) -> Result<Vec<u8>> {
    if path.is_dir() {
        encode_std_bundle(&collect_tree(path, &|_| true)?)
    } else {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Bundle::parse(&bytes).map_err(|e| format!("{}: invalid std.bundle: {e:?}", path.display()))?;
        Ok(bytes)
    }
}

/// The web clients in `dir`, one folder an app (`<app>/<app>.meta.json` and the files it names).
pub fn read_web_clients(dir: &Path) -> Result<Vec<u8>> {
    let bytes = encode_std_bundle(&collect_tree(dir, &|path| !path.ends_with(".cache"))?)?;
    dho900_pkg::entries::web_client_files(&bytes).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(bytes)
}

pub fn encode_std_bundle(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let refs: Vec<_> = files.iter().map(|(p, d)| (p.as_bytes(), d.as_slice())).collect();
    let mut bytes = vec![0; bundle_len(refs.iter().map(|(p, d)| (p.len(), d.len())))];
    bundle_encode(&refs, &mut bytes).map_err(|e| format!("bundle encode: {e:?}"))?;
    Ok(bytes)
}

/// Every regular file under `dir`, as (path relative to it with `/` separators, bytes), sorted.
pub fn collect_tree(dir: &Path, keep: &dyn Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    fn walk(root: &Path, dir: &Path, keep: &dyn Fn(&str) -> bool, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
            let rel = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| format!("{}: not a UTF-8 path", path.display()))?.replace('\\', "/");
            if kind.is_dir() {
                if rel != "target" && !rel.ends_with("/target") {
                    walk(root, &path, keep, out)?;
                }
            } else if kind.is_file() && keep(&rel) {
                out.push((rel, std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, keep, &mut out)?;
    out.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    Ok(out)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreSummary {
    pub blocks: u64,
    pub std_files: usize,
    pub std_bytes: usize,
    pub driver_keys: usize,
    pub cache_keys: usize,
    pub kv_count: u32,
    pub free_bytes: u64,
}

/// Formats a store of `blocks` blocks and fills it. `std` is (path, bytes) of the bundle;
/// `drivers` is (path under `/drivers/`, bytes), each stored as one key.
pub fn build(blocks: u64, std: &[(String, Vec<u8>)], drivers: &[(String, Vec<u8>)]) -> Result<(Vec<u8>, StoreSummary)> {
    build_with_kv(blocks, std, drivers, &[])
}

/// Formats a store of `blocks` blocks and fills it with `/std` bundle, `/drivers/*`, and arbitrary
/// `(key, data)` KV entries (e.g. `/sys/makepad-jit.elf`, `/apps/dso/...`).
pub fn build_with_kv(
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
) -> Result<(Vec<u8>, StoreSummary)> {
    build_with_git_packs(blocks, std, drivers, extra_kv, None, None)
}

/// Installs the raw source packs in the extent table. Only the base repository owns `/git/*`.
pub fn build_with_git_packs(
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
) -> Result<(Vec<u8>, StoreSummary)> {
    build_seeded(blocks, std, drivers, extra_kv, git_pack, commercial_git_pack, None)
}

/// Publish only after the new Store has been flushed and remounted. Keep the
/// unallocated part of a large image sparse, as for the USB store partition.
pub fn write_seeded(
    path: &Path,
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
    cache: &CacheSeed,
) -> Result<StoreSummary> {
    let len = blocks.checked_mul(STORE_BLOCK_SIZE as u64).ok_or("store size overflow")?;
    let private = extra_kv.iter().any(|(key, _)| key == "/sys/ota_key");
    let bundle = (!std.is_empty()).then(|| encode_std_bundle(std)).transpose()?;
    crate::write_image(path, len, private, |file| {
        let disk = FileDisk { file, base: 0, blocks };
        let (_, summary) = populate_store(disk, bundle, drivers, extra_kv, git_pack, commercial_git_pack, Some(cache))?;
        Ok(summary)
    })
}

pub fn build_seeded(
    blocks: u64,
    std: &[(String, Vec<u8>)],
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
    cache: Option<&CacheSeed>,
) -> Result<(Vec<u8>, StoreSummary)> {
    if blocks < STORE_MIN_BLOCKS {
        return Err(format!("{blocks} blocks: a store takes at least {STORE_MIN_BLOCKS}"));
    }
    let bytes = blocks.checked_mul(STORE_BLOCK_SIZE as u64)
        .and_then(|n| usize::try_from(n).ok()).ok_or("store size overflows address space")?;
    if bytes > isize::MAX as usize { return Err("store size overflows address space".into()) }
    let image = vec![0; bytes];
    let bundle = (!std.is_empty()).then(|| encode_std_bundle(std)).transpose()?;
    let (disk, summary) = populate_store(MemDisk(image), bundle, drivers, extra_kv, git_pack, commercial_git_pack, cache)?;
    Ok((disk.0, summary))
}

fn store_workspace(blocks: u64) -> Result<Vec<u8>> {
    // The superblock records the bitmap block count in a u32.
    let bitmap = blocks.div_ceil(8 * STORE_BLOCK_SIZE as u64);
    if bitmap > u32::MAX as u64 || (bitmap * 2 + 1) > (isize::MAX as u64 / STORE_BLOCK_SIZE as u64) {
        return Err("store bitmap size overflow".into());
    }
    Ok(vec![0; workspace_len(blocks)])
}

/// Formats `device` and fills it. The warm JIT cache goes in last, after the source packs have
/// their extents: its keys are the `/cache/*` files the JIT reads on its first boot.
pub(crate) fn populate_store<D: BlockDevice>(
    device: D,
    std_bundle_raw: Option<Vec<u8>>,
    drivers: &[(String, Vec<u8>)],
    extra_kv: &[(String, Vec<u8>)],
    git_pack: Option<Vec<u8>>,
    commercial_git_pack: Option<Vec<u8>>,
    jit_cache: Option<&CacheSeed>,
) -> Result<(D, StoreSummary)> {
    let blocks = device.block_count();
    let pool_app = if let Some(CacheSeed::Pool(pool)) = jit_cache {
        if pool.payload_blocks() > blocks { return Err("pool exceeds store capacity".into()); }
        check_put(POOL_SELECTOR_KEY, SELECTOR_LEN as u64)?;
        for (key, data) in extra_kv {
            if key.starts_with("/cache/code/") { return Err(format!("{key} conflicts with the pool seed")); }
            check_put(key, data.len() as u64)?;
        }
        for (path, data) in drivers { check_put(&format!("/drivers/{path}"), data.len() as u64)?; }
        Some(if pool.has_app(PoolApp::Dso) { PoolApp::Dso } else { PoolApp::Wm })
    } else { None };
    let mut ws = store_workspace(blocks)?;
    let mut store = Store::format(device, &mut ws).map_err(|e| format!("format: {e:?}"))?;
    let mut summary = StoreSummary { blocks, driver_keys: drivers.len() + extra_kv.len(), ..Default::default() };
    if let Some(mut bytes) = std_bundle_raw {
        let bundle = Bundle::parse(&bytes).map_err(|e| format!("invalid std.bundle: {e:?}"))?;
        let len = Bundle::total_len(&bytes).map_err(|e| format!("bundle length: {e:?}"))?;
        (summary.std_files, summary.std_bytes) = (bundle.len(), len);
        bytes.truncate(len);
        bytes.resize(len.next_multiple_of(STORE_BLOCK_SIZE), 0);
        let ext = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).map_err(|e| format!("no extent of {len} bytes: {e:?}"))?;
        store.write_extent(&ext, 0, &bytes).map_err(|e| format!("the bundle was not written: {e:?}"))?;
    }
    for (path, data) in drivers {
        let key = format!("/drivers/{path}");
        store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key}: {e:?}"))?;
    }
    for (key, data) in extra_kv {
        store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key}: {e:?}"))?;
    }
    for (id, pack) in [(STORE_EXTENT_ID_GIT_PACK, git_pack), (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, commercial_git_pack)] {
        let Some(mut bytes) = pack else { continue };
        let header = GitPackExtentHeader::decode(&bytes, bytes.len() as u64)
            .map_err(|e| format!("git pack {id:#x} header: {e:?}"))?;
        let len = header.total_len().map_err(|e| format!("git pack length: {e:?}"))?;
        let ext = store.stage_alloc_extent(id, len, false, EXTENT_KIND_GIT_PACK)
            .map_err(|e| format!("alloc git pack {id:#x} ({len} bytes): {e:?}"))?;
        bytes.resize(ext.block_count as usize * STORE_BLOCK_SIZE, 0);
        store.write_extent(&ext, 0, &bytes).map_err(|e| format!("write git pack {id:#x}: {e:?}"))?;

        if id == STORE_EXTENT_ID_GIT_PACK {
            let branch = header.branch_str().ok_or("invalid git pack branch")?;
            let sym = format!("ref: {branch}\n");
            let oid = format!("{}\n", crate::sha1::hex(&header.head_commit_oid));
            let branch_key = format!("/git/{branch}");
            for (key, value) in [("/git/HEAD", &sym), (&branch_key, &oid), ("/git/shallow", &oid)] {
                store.stage_put_kv(key.as_bytes(), value.as_bytes()).map_err(|e| format!("put {key}: {e:?}"))?;
            }
        }
        store.commit().map_err(|e| format!("commit git pack {id:#x}: {e:?}"))?;
    }
    if let Some(CacheSeed::Legacy(cache)) = jit_cache {
        cache.unpack_selector_last(|key, data| {
            summary.cache_keys += 1;
            store.put_kv(key.as_bytes(), data).map_err(|e| format!("{key} ({} bytes): {e:?}", data.len()))
        })?;
    }
    let mut published = None;
    if let Some(CacheSeed::Pool(pool)) = jit_cache {
        let before = store.kv_count();
        // The fresh Store already holds the boot inputs. Formatting it again
        // with seed_pool_cache_store would discard them.
        let outcome = import_v2(&mut store, pool.bytes(), RIGOL_TARGET, ImportMode::Replace { expected: None },
            &mut vec![0; 64 << 10], &NeverCancel).map_err(|e| format!("seed MKPJCP02: {e}"))?;
        let ImportOutcome::Committed { selector, .. } = outcome else {
            return Err("pool selector commit was not confirmed".into());
        };
        published = Some(selector.current);
        summary.cache_keys = (store.kv_count() - before) as usize;
    }
    store.flush().map_err(|e| format!("flush: {e:?}"))?;
    summary.kv_count = store.kv_count();
    summary.free_bytes = store.free_blocks() * STORE_BLOCK_SIZE as u64;
    let mut store = Store::mount(store.into_device(), &mut ws).map_err(|e| format!("remount store: {e:?}"))?;
    if let Some(app) = pool_app {
        store.enable_index();
        let state = inspect_pool_store(&mut store, RIGOL_TARGET.tag(), app.id()).map_err(|e| format!("pool readback: {e}"))?;
        if !matches!(state, PoolState::Warm { current, previous: None } if Some(current.tuple) == published) {
            return Err("seeded generation missing after remount".into());
        }
    }
    Ok((store.into_device(), summary))
}

/// Where the store of a disk image file starts and how many blocks it has: the MAKEPAD_STORE
/// partition when the file has a GPT (a stick from `usb-make`), else the whole file (a store image).
fn store_region(file: &mut File) -> Result<(u64, u64)> {
    const SECTOR: u64 = 512;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let mut lba1 = [0u8; SECTOR as usize];
    let header = match file.seek(SeekFrom::Start(SECTOR)).and_then(|_| file.read_exact(&mut lba1)) {
        Ok(()) => GptHeader::decode(&lba1),
        Err(_) => None,
    };
    let Some(header) = header else {
        return Ok((0, len / STORE_BLOCK_SIZE as u64));
    };
    let table_len = u64::from(header.entry_size).checked_mul(u64::from(header.num_entries))
        .filter(|&n| n <= 1 << 20 && header.entry_size >= 128)
        .ok_or("the GPT partition table has an invalid size")?;
    let mut table = vec![0u8; table_len as usize];
    let at = header.entries_lba.checked_mul(SECTOR).ok_or("the GPT partition table lies outside the image")?;
    file.seek(SeekFrom::Start(at)).and_then(|_| file.read_exact(&mut table)).map_err(|e| format!("GPT partition table: {e}"))?;
    let part = table.chunks_exact(header.entry_size as usize).map(GptEntry::decode)
        .find(|e| e.type_guid == DHO900_USB_STORE_TYPE_GUID)
        .ok_or("the GPT has no MAKEPAD_STORE partition")?;
    let base = part.first_lba.checked_mul(SECTOR);
    let end = part.last_lba.checked_add(1).and_then(|end| end.checked_mul(SECTOR));
    match (base, end) {
        (Some(base), Some(end)) if base < end && end <= len => Ok((base, (end - base) / STORE_BLOCK_SIZE as u64)),
        _ => Err("the MAKEPAD_STORE partition lies outside the image".into()),
    }
}

/// The CodeDB generations of the store in `image` (a raw store image such as an internal
/// `makepad_store.img`, or a stick image from `usb-make`), as a `jit-cache.pack` table. The pool
/// leaves as MKPJCP02 (`export_pool`). Reads only.
pub fn export_warm_cache(image: &Path) -> Result<Vec<u8>> {
    export_cache(image, |_| Ok(()))
}

/// Read the CodeDB generations of a trusted reference boot of this release. Compare the actual
/// inputs, including sparse packs at the same commit, in bounded chunks.
pub fn release_cache(image: &Path, inputs: &[dho900_pkg::pkg::Input]) -> Result<JitCache> {
    let data = |name: &str| inputs.iter().find(|i| i.name == name).map(|i| i.data.as_slice());
    JitCache::decode(export_cache(image, |store| check_reference(store, data))?)
}

fn check_reference<'a>(store: &mut Store<'_, FileDisk<'_>>, data: impl Fn(&str) -> Option<&'a [u8]>) -> Result<()> {
    use dho900_pkg::pkg::names;
    use makepad_os_core::store::KvChunk;
    let mut buf = vec![0; 64 * STORE_BLOCK_SIZE];
    let jit = data(names::JIT_ELF).ok_or("missing JIT")?;
    let mut cur = store.open_kv_read(b"/sys/makepad-jit.elf").map_err(|e| format!("open JIT: {e:?}"))?;
    if cur.len() != jit.len() { return Err("different JIT image".into()); }
    loop {
        match store.read_kv_chunk(&mut cur, &mut buf).map_err(|e| format!("read JIT: {e:?}"))? {
            KvChunk::Done => break,
            KvChunk::Data { off, n } if buf[..n] == jit[off..off + n] => {}
            _ => return Err("different JIT image".into()),
        }
    }
    for (id, name) in [
        (STORE_EXTENT_ID_STD_BUNDLE, names::STD_BUNDLE),
        (STORE_EXTENT_ID_GIT_PACK, names::GIT_PACK),
        (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, names::COMMERCIAL_PACK),
    ] {
        let ext = store.find_extent(id).map_err(|e| format!("find {name}: {e:?}"))?;
        let bytes = data(name);
        if ext.is_none() && bytes.is_none() { continue; }
        let mismatch = || format!("different {name} in warm store");
        let (ext, bytes) = ext.zip(bytes).ok_or_else(mismatch)?;
        if ext.byte_len != bytes.len() as u64 { return Err(mismatch()); }
        let mut off = 0;
        for part in bytes.chunks(buf.len()) {
            let n = part.len().next_multiple_of(STORE_BLOCK_SIZE);
            store.read_extent(&ext, off, &mut buf[..n]).map_err(|e| format!("read {name}: {e:?}"))?;
            if part != &buf[..part.len()] { return Err(mismatch()); }
            off += (n / STORE_BLOCK_SIZE) as u64;
        }
    }
    Ok(())
}

fn with_image<T>(image: &Path, pool: bool, read: impl FnOnce(&mut Store<'_, FileDisk<'_>>) -> Result<T>) -> Result<T> {
    let what = |e: String| format!("{}: {e}", image.display());
    let mut file = File::open(image).map_err(|e| what(e.to_string()))?;
    if !file.metadata().map_err(|e| what(e.to_string()))?.is_file() {
        return Err(what("not a regular file".into()));
    }
    if pool {
        file.try_lock_shared().map_err(|e| what(format!("lock pool image: {e}")))?;
    }
    let (base, blocks) = store_region(&mut file).map_err(what)?;
    let mut ws = store_workspace(blocks)?;
    let mut store = Store::mount(FileDisk { file: &mut file, base, blocks }, &mut ws).map_err(|e| what(format!("mount store: {e:?}")))?;
    if pool { store.enable_index(); }
    read(&mut store).map_err(what)
}

/// The offline image stays locked and mounted read-only for the entire lease.
/// No writer or collector can run on this mount, even for unopened cold packs.
struct ImagePool<'a, 'b, 'c>(RefCell<&'a mut Store<'b, FileDisk<'c>>>);
struct ImageLease(SelectorV2);

impl PoolLease for ImageLease {
    fn selector(&self) -> &SelectorV2 { &self.0 }
}

impl PoolReader for ImagePool<'_, '_, '_> {
    type Lease = ImageLease;

    fn pin_generation(&self) -> std::result::Result<Option<ImageLease>, PoolError> {
        let mut bytes = [0; SELECTOR_LEN];
        match self.0.borrow_mut().get_kv(POOL_SELECTOR_KEY.as_bytes(), &mut bytes) {
            Err(HalError::NotFound) => Ok(None),
            Ok(SELECTOR_LEN) => Ok(Some(ImageLease(SelectorV2::decode(&bytes)?))),
            _ => Err(PoolError::Io),
        }
    }

    fn file_len(&self, _: &ImageLease, file: PoolFile) -> std::result::Result<u64, PoolError> {
        self.0.borrow_mut().snapshot_kv(PoolKey::of(file).as_bytes())
            .map(|s| u64::from(s.byte_len)).map_err(|_| PoolError::Io)
    }

    fn read_at(&self, _: &ImageLease, file: PoolFile, off: u64, out: &mut [u8]) -> std::result::Result<(), PoolError> {
        let mut store = self.0.borrow_mut();
        let snapshot = store.snapshot_kv(PoolKey::of(file).as_bytes()).map_err(|_| PoolError::Io)?;
        match store.read_snapshot(&snapshot, off, out) {
            Ok(n) if n == out.len() => Ok(()),
            _ => Err(PoolError::Io),
        }
    }
}

/// Export the selected closure only. Launch receipts come from the trusted
/// reference boot, never from a guessed Store key or an inferred cache hit.
pub fn export_pool(image: &Path, receipts: &[ReleaseQualification], release: Option<&[dho900_pkg::pkg::Input]>) -> Result<PoolArchive> {
    with_image(image, true, |store| {
        if let Some(inputs) = release {
            check_reference(store, |name| inputs.iter().find(|i| i.name == name).map(|i| i.data.as_slice()))?;
            for prefix in ["/src/", "/overlay/src/", "/overlay/deleted/", "/git/packs/manifest.bin"] {
                let mut dirty = false;
                store.for_each_kv(prefix.as_bytes(), |r| dirty |= r.flags & KV_FLAG_TOMBSTONE == 0)
                    .map_err(|e| format!("check {prefix}: {e:?}"))?;
                if dirty { return Err(format!("local edits or source deltas at {prefix}")); }
            }
        }
        let reader = ImagePool(RefCell::new(store));
        let lease = reader.pin_generation().map_err(|e| e.to_string())?.ok_or("no MKPJIT02 selector")?;
        let bytes = export_v2(&reader, &lease, lease.selector().current, receipts, V2_DEFAULT_CHUNK, Vec::new(), &NeverCancel)
            .map_err(|e| format!("export MKPJCP02: {e}"))?;
        PoolArchive::open(bytes, release.is_some())
    })
}

const STARTUP_DIR: &str = "/cache/startup/";

/// The startup cohorts a reference boot recorded (`/cache/startup/<app>.order`:
/// its boot order, then its interactive demand), by file name, for
/// jit-prewarm to seal into Pack 0. Reads only.
pub fn export_cohorts(image: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    // The device names each file by a hex digest of its app key: no other key leaves.
    let cohort = |key: &str| key.strip_prefix(STARTUP_DIR).and_then(|name| name.strip_suffix(".order"))
        .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|c| c.is_ascii_hexdigit()));
    with_image(image, false, |store| {
        let mut keys = Vec::new();
        store.for_each_kv(STARTUP_DIR.as_bytes(), |rec| {
            let key = std::str::from_utf8(rec.key()).unwrap_or_default();
            if rec.flags & KV_FLAG_TOMBSTONE == 0 && cohort(key) { keys.push((key.to_string(), rec.byte_len as usize)); }
        }).map_err(|e| format!("list {STARTUP_DIR}: {e:?}"))?;
        keys.sort_unstable();
        keys.into_iter().map(|(key, len)| {
            let mut bytes = vec![0; len];
            match store.get_kv(key.as_bytes(), &mut bytes) {
                Ok(n) if n == len && bytes.starts_with(b"RLXCOHO") => Ok((key[STARTUP_DIR.len()..].to_string(), bytes)),
                Ok(_) => Err(format!("{key}: not a startup cohort")),
                Err(e) => Err(format!("{key}: {e:?}")),
            }
        }).collect()
    })
}

fn export_cache(image: &Path, check: impl FnOnce(&mut Store<'_, FileDisk<'_>>) -> Result<()>) -> Result<Vec<u8>> {
    with_image(image, false, |store| {
        check(store)?;
        export_legacy(store)
    })
}

fn export_legacy(store: &mut Store<'_, FileDisk<'_>>) -> Result<Vec<u8>> {
    let mut keys = Vec::new();
    store.for_each_kv(CODEDB_DIR.as_bytes(), |rec| {
        let key = std::str::from_utf8(rec.key()).unwrap_or_default();
        if rec.flags & KV_FLAG_TOMBSTONE == 0 && is_warm_key(key) {
            keys.push((key.to_string(), rec.byte_len as usize));
        }
    }).map_err(|e| format!("list {CODEDB_DIR}: {e:?}"))?;
    keys.sort_unstable();
    if keys.is_empty() {
        return Err(format!("the store holds no warm JIT cache (no {CODEDB_DIR} generation)"));
    }
    let mut table = TableWriter::default();
    for (key, len) in &keys {
        table.push_with(key, *len, |out| match store.get_kv(key.as_bytes(), out) {
            Ok(n) if n == *len => Ok(()),
            Ok(n) => Err(format!("read {n} of {len} bytes")),
            Err(e) => Err(format!("{e:?}")),
        })?;
    }
    table.finish()
}

/// Keep the store's flat driver namespace when packing the OS source tree.
pub fn collect_drivers(dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    if !dir.join("api/makepados_driver_api/src/lib.rs").is_file() {
        return collect_tree(dir, &is_driver_source);
    }
    let mut files = Vec::new();
    for group in ["api", "fs", "usb", "net", "audio", "../platforms/apple/drivers", "../platforms/rk3399/drivers"] {
        files.extend(collect_tree(&dir.join(group), &is_driver_source)?);
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if let Some(pair) = files.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(format!("duplicate driver store path /drivers/{}", pair[0].0));
    }
    Ok(files)
}

/// The driver sources of a `drivers` folder: `.rs` files and each driver's `driver.toml`.
pub fn is_driver_source(rel: &str) -> bool {
    rel.ends_with(".rs") || rel.ends_with("/driver.toml") || rel.ends_with("/Cargo.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jit_branch_filter_only_for_arm64_elf() {
        use makepad_os_core::lz4_boot::{decompress_image, MKPLZ4_FLAG_ARM64_BRANCHES, MKPLZ4_FLAG_BLOCK_SHA256};
        // All calls target the same address, so the filtered block compresses.
        let mut elf = dho900_pkg::entries::test_elf(&[]);
        for offset in (1..=256u32).rev() {
            elf.extend_from_slice(&(0x9400_0000 | offset).to_le_bytes());
        }
        assert_eq!(maybe_compress_jit(elf.clone(), false).unwrap(), elf);
        for arm64 in [true, false] {
            if !arm64 {
                elf[18..20].copy_from_slice(&makepad_os_core::elf::EM_X86_64.to_le_bytes());
            }
            let packed = maybe_compress_jit(elf.clone(), true).unwrap();
            if arm64 { assert!(packed.len() < elf.len()); }
            assert_eq!(maybe_compress_jit(packed.clone(), true).unwrap(), packed);
            let mut decoded = vec![0; elf.len()];
            let (header, len) = decompress_image(&packed, &mut decoded, elf.len() as u64).unwrap();
            assert_eq!(header.flags & MKPLZ4_FLAG_ARM64_BRANCHES != 0, arm64);
            assert_eq!(header.flags & MKPLZ4_FLAG_BLOCK_SHA256 != 0, arm64);
            assert_eq!(&decoded[..len], elf);
        }
    }

    #[test]
    fn a_reference_store_exports_only_its_device_startup_cohorts() {
        let cohort = |n: u8| [&b"RLXCOHO2"[..], &[n]].concat();
        let image = |kv: &[(&str, Vec<u8>)]| {
            let kv: Vec<_> = kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
            let path = std::env::temp_dir().join(format!("dho900-cohort-{}-{}", std::process::id(), kv.len()));
            std::fs::write(&path, build_with_kv(64, &[], &[], &kv).unwrap().0).unwrap();
            path
        };
        let path = image(&[("/cache/startup/fedcba9876543210.order", cohort(2)), ("/cache/startup/0123456789abcdef.order", cohort(1)),
            ("/cache/startup/notes.order", cohort(3)), ("/cache/codedb/root", b"db".to_vec())]);
        assert_eq!(export_cohorts(&path).unwrap(),
            [("0123456789abcdef.order".to_string(), cohort(1)), ("fedcba9876543210.order".to_string(), cohort(2))]);
        std::fs::remove_file(path).unwrap();
        let path = image(&[("/cache/startup/0123456789abcdef.order", b"junk".to_vec())]);
        assert!(export_cohorts(&path).unwrap_err().contains("not a startup cohort"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pool_put_counts_framing_and_key_bytes_without_wrapping() {
        let key = "/cache/code/packs/11111111111111111111111111111111.pack";
        let limit = (128 << 20) - 4 - key.len() as u64;
        check_put(key, limit).unwrap();
        assert!(check_put(key, limit + 1).is_err());
        assert!(check_put(key, u64::MAX).is_err());
        assert!(store_workspace(u64::MAX).is_err());
    }

    #[test]
    fn os_driver_layout_preserves_flat_store_paths() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers");
        let files = collect_drivers(&root).unwrap();
        for path in ["makepados_driver_api/src/lib.rs", "fs_common/src/lib.rs", "usb_hid/driver.toml",
            "intel_hda/src/lib.rs", "wireless/driver.toml", "apple_agx/src/lib.rs", "rk3399_soc/src/lib.rs"] {
            assert!(files.iter().any(|(key, _)| key == path), "missing /drivers/{path}");
        }
    }

    #[test]
    fn both_git_extents_mount_with_only_base_refs() {
        fn pack(branch: &str, marker: u8) -> Vec<u8> {
            let header = GitPackExtentHeader::new([marker; 20], [marker + 1; 20], 0, 3601, 1100, branch).unwrap();
            let mut raw = vec![marker; header.total_len().unwrap() as usize];
            header.encode(&mut raw).unwrap();
            raw
        }
        let base = pack("refs/heads/work", 0x19);
        let commercial = pack("refs/heads/product", 0xa2);
        let build = |base, commercial| build_with_git_packs(64, &[], &[], &[], base, commercial);
        let (bytes, summary) = build(Some(base.clone()), Some(commercial.clone())).unwrap();
        let mut ws = vec![0; workspace_len(64)];
        let mut store = Store::mount(MemDisk(bytes), &mut ws).unwrap();
        assert_eq!(store.extent_count(), 2);
        for (id, expected) in [(STORE_EXTENT_ID_GIT_PACK, &base), (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, &commercial)] {
            let extent = store.find_extent(id).unwrap().expect("installed source extent");
            assert_eq!(extent.kind, EXTENT_KIND_GIT_PACK);
            assert_eq!(extent.byte_len, expected.len() as u64);
            let mut raw = vec![0; extent.block_count as usize * STORE_BLOCK_SIZE];
            store.read_extent(&extent, 0, &mut raw).unwrap();
            GitPackExtentHeader::decode(&raw, extent.byte_len).unwrap();
            assert_eq!(&raw[..expected.len()], expected, "source extent {id:#x}");
        }
        assert_eq!(store.kv_count(), 3, "only the base pack seeds refs");
        let oid = format!("{}\n", "19".repeat(20));
        for (key, value) in [("/git/HEAD", "ref: refs/heads/work\n"), ("/git/refs/heads/work", &oid), ("/git/shallow", &oid)] {
            let mut buf = [0; 64];
            let n = store.get_kv(key.as_bytes(), &mut buf).unwrap();
            assert_eq!(&buf[..n], value.as_bytes(), "{key}");
        }
        assert_eq!(summary.free_bytes, store.free_blocks() * STORE_BLOCK_SIZE as u64);
        assert!(summary.free_bytes > 0 && summary.free_bytes < 64 * STORE_BLOCK_SIZE as u64);
        let mut corrupt = commercial;
        corrupt[0] ^= 1;
        assert!(build(Some(corrupt.clone()), None).is_err(), "invalid base header");
        assert!(build(Some(base), Some(corrupt)).is_err(), "invalid commercial header");
    }

    #[test]
    fn store_image_mounts_with_bundle_and_driver_keys() {
        let std = vec![("alloc/src/lib.rs".to_string(), b"// alloc".to_vec()), ("core/src/lib.rs".to_string(), vec![b'c'; 5000])];
        let drivers = vec![("rk3399_soc/src/lib.rs".to_string(), b"// soc".to_vec())];
        let (bytes, summary) = build(64, &std, &drivers).unwrap();
        assert_eq!((bytes.len(), summary.std_files, summary.driver_keys), (64 * STORE_BLOCK_SIZE, 2, 1), "size and counts");

        let mut ws = vec![0u8; workspace_len(64)];
        let mut store = Store::mount(MemDisk(bytes), &mut ws).expect("the image mounts");
        let mut out = [0u8; 16];
        let n = store.get_kv(b"/drivers/rk3399_soc/src/lib.rs", &mut out).unwrap();
        assert_eq!(&out[..n], b"// soc", "driver key");
        let ext = store.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().expect("bundle extent");
        let mut raw = vec![0u8; ext.block_count as usize * STORE_BLOCK_SIZE];
        store.read_extent(&ext, 0, &mut raw).unwrap();
        let bundle = Bundle::parse(&raw).unwrap();
        let i = bundle.find(b"core/src/lib.rs").expect("bundle path");
        assert_eq!(bundle.data(i).len(), 5000, "bundle data");

        assert!(build(8, &[], &[]).is_err(), "too small");
        assert!(is_driver_source("x/src/a.rs") && is_driver_source("x/driver.toml") && !is_driver_source("x/notes.md"), "driver filter");
    }
}
