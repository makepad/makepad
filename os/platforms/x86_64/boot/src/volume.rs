//! Shared loader and guest view of a MAKEPADOS disk. The exFAT namespace
//! stays read-only. Only the two exclusive, aligned files become block devices.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::{format, string::String, vec, vec::Vec};
use fs_common::{cache::{BlockCache, PartitionSlice}, BlockReader, FsError, ReadOnlyFs};
use fs_exfat::ExFatFs;
use makepad_os_core::{
    abi::BootArch, boot_picker::Image, extent_blk::ExtentBlockDevice,
    gpt::{self, LbaRead, NsGeometry}, hal::HalError,
    jit_manifest::BOOT_APP_KEY, store::{self, BlockDevice, Store, STORE_BLOCK_SIZE as B},
};

type Result<T> = core::result::Result<T, HalError>;

fn fs_error(e: FsError) -> HalError {
    match e {
        FsError::Io | FsError::DeviceGone => HalError::Io,
        FsError::NotFound => HalError::NotFound,
        _ => HalError::Corrupt,
    }
}

fn buffer(len: u64) -> Result<Vec<u8>> {
    let n = usize::try_from(len).map_err(|_| HalError::OutOfMemory)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(n).map_err(|_| HalError::OutOfMemory)?;
    bytes.resize(n, 0);
    Ok(bytes)
}

// Only partial head and tail blocks need a bounce buffer.
fn read_at(dev: &mut impl BlockDevice, mut off: u64, mut dst: &mut [u8]) -> Result<()> {
    while !dst.is_empty() {
        let block = off / B as u64;
        let skip = off as usize % B;
        let n = if skip == 0 && dst.len() >= B {
            let n = dst.len() / B * B;
            dev.read_blocks(block, &mut dst[..n])?;
            n
        } else {
            let mut page = [0; B];
            dev.read_blocks(block, &mut page)?;
            let n = dst.len().min(B - skip);
            dst[..n].copy_from_slice(&page[skip..skip+n]);
            n
        };
        dst = &mut dst[n..];
        off = off.checked_add(n as u64).ok_or(HalError::Corrupt)?;
    }
    Ok(())
}

pub struct Sectors<'a, D>(&'a mut D, NsGeometry);

impl<'a, D: BlockDevice> Sectors<'a, D> {
    pub fn new(dev: &'a mut D) -> Result<Self> {
        let len = dev.block_count().checked_mul(B as u64).ok_or(HalError::Corrupt)?;
        if len < 2 * B as u64 { return Err(HalError::NotFound); }
        let mut header = [0; B];
        dev.read_blocks(0, &mut header)?;
        let lba_shift = if header[512..520] == gpt::GPT_SIGNATURE { 9 } else { 12 };
        Ok(Self(dev, NsGeometry { lba_count: len >> lba_shift, lba_shift }))
    }

    pub fn legacy(&mut self) -> Result<gpt::DiskWindows> {
        let ns = NsGeometry { lba_count: self.sector_count(), lba_shift: self.1.lba_shift };
        gpt::examine_namespace_windows(self, gpt::NSID_NONE, &ns, &mut vec![0; 2*B])
            .map_err(|why| match why {
                gpt::GptRefusal::NoStorePartition => HalError::NotFound,
                _ => HalError::Corrupt,
            })
    }
}

impl<D: BlockDevice> LbaRead for Sectors<'_, D> {
    fn read(&mut self, lba: u64, dst: &mut [u8]) -> Result<()> {
        let sector = 1 << self.1.lba_shift;
        if dst.len() % sector != 0 || lba > self.1.lba_count
            || (dst.len() / sector) as u64 > self.1.lba_count - lba {
            return Err(HalError::InvalidArg);
        }
        read_at(self.0, lba << self.1.lba_shift, dst)
    }
}

impl<D: BlockDevice> BlockReader for Sectors<'_, D> {
    fn sector_size(&self) -> u32 { 1 << self.1.lba_shift }
    fn sector_count(&self) -> u64 { self.1.lba_count }
    fn read_sectors(&mut self, lba: u64, dst: &mut [u8]) -> core::result::Result<(), FsError> {
        self.read(lba, dst).map_err(|_| FsError::Io)
    }
}

pub struct File {
    runs: Vec<(u64, u64)>,
    bytes: u64,
}

impl File {
    pub fn len(&self) -> u64 { self.bytes }

    pub fn read(&self, dev: &mut impl BlockDevice, mut dst: &mut [u8]) -> Result<()> {
        if dst.len() as u64 != self.bytes { return Err(HalError::InvalidArg); }
        for &(off, len) in &self.runs {
            let (run, rest) = dst.split_at_mut(len as usize);
            read_at(dev, off, run)?;
            dst = rest;
        }
        Ok(())
    }

    pub fn load(&self, dev: &mut impl BlockDevice) -> Result<Vec<u8>> {
        let mut bytes = buffer(self.bytes)?;
        self.read(dev, &mut bytes)?;
        Ok(bytes)
    }

    pub fn device<D: BlockDevice>(&self, dev: D) -> Result<ExtentBlockDevice<D>> {
        ExtentBlockDevice::new(dev, &self.runs)
    }
}

pub struct Layout {
    pub disk_guid: [u8; 16],
    pub cache: File,
    pub home: File,
    pub jit: File,
    pub assets: [Option<File>; 3],
    pub app: String,
    config: Vec<u8>,
    slots: [(Option<File>, Option<File>); 2],
}

pub struct Kernels {
    config: Vec<u8>,
    images: [(Option<Vec<u8>>, Option<Vec<u8>>); 2],
}

impl Kernels {
    pub fn config(&self) -> &[u8] { &self.config }

    pub fn slots(&self) -> [Option<Image<'_>>; 2] {
        self.images.each_ref().map(|(kernel, signature)| Some(Image {
            kernel: kernel.as_deref()?, config: &self.config, signature: signature.as_deref(),
        }))
    }

    pub fn next_picker(&self) -> bool {
        field(&self.config, "boot_next") == Ok(Some("picker"))
    }
}

fn field<'a>(config: &'a [u8], name: &str) -> Result<Option<&'a str>> {
    let text = core::str::from_utf8(config).map_err(|_| HalError::Corrupt)?;
    let mut values = text.lines().filter_map(|s| s.split_once('='))
        .filter_map(|(k, v)| (k.trim() == name).then_some(v.trim()));
    let Some(value) = values.next() else { return Ok(None) };
    if values.next().is_some() { return Err(HalError::Corrupt); }
    Ok(Some(value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value)))
}

impl Layout {
    pub fn kernels(&self, dev: &mut impl BlockDevice) -> Result<Kernels> {
        let mut images = [(None, None), (None, None)];
        for ((kernel, sig), out) in self.slots.iter().zip(&mut images) {
            let Some(kernel) = kernel else { continue };
            // Validate lengths before allocating from the firmware heap. A
            // malformed signature must never turn into an unsigned USB entry.
            if kernel.len() > makepad_os_core::kernel_verify::KEXEC_MAX_BYTES as u64 { continue; }
            let signature = match sig {
                Some(s) if s.len() == 64 => Some(s.load(dev)?),
                Some(_) => Some(Vec::new()),
                None => None,
            };
            *out = (Some(kernel.load(dev)?), signature);
        }
        Ok(Kernels { config: self.config.clone(), images })
    }

    pub fn home_image(&self, dev: &mut impl BlockDevice) -> Result<Vec<u8>> {
        let mut bytes = buffer(self.home.len())?;
        self.home.device(dev)?.read_blocks(0, &mut bytes)?;
        Ok(bytes)
    }

    pub fn cache_image(&self, dev: &mut impl BlockDevice) -> Result<Vec<u8>> {
        let mut bytes = buffer(self.cache.len())?;
        self.cache.device(&mut *dev)?.read_blocks(0, &mut bytes)?;
        let mut assets = [None, None, None];
        for (src, dst) in self.assets.iter().zip(&mut assets) {
            *dst = src.as_ref().map(|f| f.load(dev)).transpose()?;
        }
        let jit = self.jit.load(dev)?;
        prepare_ram_store(&mut bytes, assets.each_ref().map(|v| v.as_deref()), self.app.as_bytes(), Some(&jit))?;
        Ok(bytes)
    }
}

/// Publish all changed assets in a single store generation. On a subsequent
/// mount of the same disk avoid writing the source packs back into the cache.
pub fn install_assets<D: BlockDevice>(store: &mut Store<'_, D>, assets: [Option<&[u8]>; 3], app: &[u8]) -> Result<()> {
    use store::{EXTENT_KIND_GIT_PACK, EXTENT_KIND_STD_BUNDLE, STORE_EXTENT_ID_GIT_PACK,
        STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE};
    let mut digest = makepad_os_core::ota::Sha256::new();
    for data in assets {
        let data = data.unwrap_or_default();
        digest.update(&(data.len() as u64).to_le_bytes());
        digest.update(data);
    }
    let hash = digest.finalize();
    let mut previous = [0; 32];
    let key = b"/sys/boot/asset-sha256";
    let same = store.get_kv(key, &mut previous) == Ok(32) && previous == hash;
    let ids = [(STORE_EXTENT_ID_STD_BUNDLE, EXTENT_KIND_STD_BUNDLE),
        (STORE_EXTENT_ID_GIT_PACK, EXTENT_KIND_GIT_PACK),
        (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, EXTENT_KIND_GIT_PACK)];
    for ((id, kind), data) in ids.into_iter().zip(assets) {
        let old = store.find_extent(id)?;
        if let Some(data) = data {
            if !same || !old.is_some_and(|e| e.byte_len == data.len() as u64 && e.kind == kind) {
                store.stage_put_extent(id, data, kind)?;
            }
        } else if old.is_some() {
            store.stage_free_extent(id)?;
        }
    }
    if !same { store.stage_put_kv(key, &hash)?; }
    let mut old = vec![0; app.len()];
    let key = BOOT_APP_KEY.as_bytes();
    if store.get_kv(key, &mut old) != Ok(app.len()) || old != app {
        store.stage_put_kv(key, app)?;
    }
    if store.in_transaction() { store.commit()?; }
    Ok(())
}

/// Firmware hands the kernel independent RAM copies. Only this volatile
/// copy can grow. Never expand an extent beyond its exFAT allocation.
pub fn prepare_ram_store(cache: &mut Vec<u8>, assets: [Option<&[u8]>; 3], app: &[u8], jit: Option<&[u8]>) -> Result<()> {
    let mut blocks = cache.block_count();
    loop {
        let mut ws = buffer(store::workspace_len(blocks) as u64)?;
        let (mut store, _) = Store::mount_growing(cache.as_mut_slice(), &mut ws, blocks)?;
        let publish = install_assets(&mut store, assets, app).and_then(|()| match jit {
            Some(data) => store.put_kv(b"/sys/makepad-jit.elf", data),
            None => Ok(()),
        });
        match publish {
            Err(HalError::NoSpace) => {
                let more = cache.len();
                cache.try_reserve_exact(more).map_err(|_| HalError::OutOfMemory)?;
                cache.resize(more * 2, 0);
                blocks = cache.block_count();
            }
            result => return result,
        }
    }
}

pub fn check_home(bytes: &mut [u8]) -> bool {
    fs_mpfs::fsck::check(&mut fs_exfat::image::MpfsDevice(bytes), true).clean()
}

/// A missing MAKEPADOS partition leaves the verified legacy GPT path available.
/// Once found, any table disagreement, overlap or malformed file is fatal.
pub fn probe(dev: &mut impl BlockDevice, arch: BootArch) -> Result<Option<Layout>> {
    let mut sectors = Sectors::new(dev)?;
    let ns = NsGeometry { lba_count: sectors.sector_count(), lba_shift: sectors.1.lba_shift };
    let mut header = vec![0; 1 << ns.lba_shift];
    sectors.read(1, &mut header)?;
    if header[..8] != gpt::GPT_SIGNATURE { return Ok(None); }
    let disk_guid = gpt::GptHeader::decode(&header).ok_or(HalError::Corrupt)?.disk_guid;
    let disk = fs_part::scan_disk(&mut sectors).map_err(fs_error)?;
    if disk.table_kind != fs_part::PartitionTableKind::Gpt { return Err(HalError::Corrupt); }
    let mut parts = disk.partitions.iter().filter(|p| p.name == "MAKEPADOS" && p.gpt_type_guid != gpt::MAKEPADOS_STORE_TYPE_GUID);
    let Some(p) = parts.next() else { return Ok(None) };
    if parts.next().is_some() { return Err(HalError::Corrupt); }
    gpt::verify_basic_data(&mut sectors, &ns, &mut vec![0; 2*B], p.start_lba, p.sector_count)
        .map_err(|_| HalError::Corrupt)?;
    let base = p.start_lba << ns.lba_shift;
    let size = p.sector_count << ns.lba_shift;
    let partition = PartitionSlice::new(sectors, p.start_lba, p.sector_count).map_err(fs_error)?;
    let mut fs = ExFatFs::mount(BlockCache::with_default_size(partition).map_err(fs_error)?).map_err(fs_error)?;
    if fs.statfs().map_err(fs_error)?.label != "MAKEPADOS" { return Err(HalError::Corrupt); }
    let stat = fs_common::path::resolve_path(&mut fs, "/boot/makepados.toml", true).map_err(fs_error)?;
    if stat.size == 0 || stat.size > size { return Err(HalError::Corrupt); }
    let mut config = buffer(stat.size)?;
    let handle = fs.open_file(stat.ino).map_err(fs_error)?;
    let mut pos = 0;
    while pos < config.len() {
        let n = fs.read_file(handle, pos as u64, &mut config[pos..]).map_err(fs_error)?;
        if n == 0 { return Err(HalError::Corrupt); }
        pos += n;
    }
    fs.close_file(handle);
    let mut file = |path: &str| -> Result<Option<File>> {
        let mut runs = match fs.file_extents(path) {
            Ok(runs) => runs,
            Err(FsError::NotFound) => return Ok(None),
            Err(e) => return Err(fs_error(e)),
        };
        let mut bytes = 0u64;
        for (off, len) in &mut runs {
            if *off >= size || *len == 0 || *len > size - *off { return Err(HalError::Corrupt); }
            *off += base;
            bytes = bytes.checked_add(*len).ok_or(HalError::Corrupt)?;
        }
        if bytes == 0 { return Err(HalError::Corrupt); }
        Ok(Some(File { runs, bytes }))
    };
    let arch = match arch { BootArch::X86_64 => "x86_64", BootArch::Aarch64 => "aarch64" };
    let kernel = format!("/boot/kernel-{arch}");
    let slots = [
        (file(&kernel)?, file(&format!("{kernel}.sig"))?),
        (file(&format!("{kernel}.prev"))?, file(&format!("{kernel}.prev.sig"))?),
    ];
    let jit = file(&format!("/boot/makepad-jit-{arch}.elf.lz4"))?.ok_or(HalError::Corrupt)?;
    let home = file("/images/home.mpfs")?.ok_or(HalError::Corrupt)?;
    let assets = [Some(file("/boot/std.bundle")?.ok_or(HalError::Corrupt)?),
        Some(file("/boot/git.pack")?.ok_or(HalError::Corrupt)?), file("/boot/commercial.pack")?];
    let tag = field(&config, "target_tag")?.ok_or(HalError::Corrupt)?;
    if field(&config, "arch")? != Some(arch) || !matches!((arch, tag),
        ("x86_64", "x86_64-linux") | ("aarch64", "aarch64-linux-lse" | "aarch64-linux-llsc")) {
        return Err(HalError::Unsupported);
    }
    let app = String::from(field(&config, "default_app")?.ok_or(HalError::Corrupt)?);
    let cache = file(&format!("/images/cache-{tag}.mkpcache"))?.ok_or(HalError::Corrupt)?;
    drop(fs);
    home.device(&mut *dev)?;
    cache.device(&mut *dev)?;
    Ok(Some(Layout { disk_guid, cache, home, jit, assets, app, config, slots }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_exfat::image::{MakepadVolume, MpfsDevice};
    use makepad_os_core::{
        abi::crc32_ieee, jit_cache_pack::{JitCache, TableWriter, V2Entry, V2Kind, V2Writer, V2_MIN_CHUNK},
        jit_manifest::{hash_target_tag, overlay_hasher, pool_app_seal, pristine_pool_source_seal, JitBootManifest, PackIdentity, SourcePacks,
            PoolSealInputs, PoolTarget, JIT_MANIFEST_BYTES, JIT_MANIFEST_MAGIC, JIT_MANIFEST_PATH, JIT_MANIFEST_VERSION},
        mkpos_img::{build_mkpos_image, inspect_cache_store, seed_cache_store, seed_cold_cache_store, seed_pool_cache_store, BootConfig,
            CacheState, Kernel, MkposImage, PoolState, Slot},
        ota::Sha256,
        pool_wire::{frame::PackBuilder, index::{encode_index, AppEntry, Binding, DataEntry, DataKind, FunctionEntry, Identity, PackEntry,
            Page, Section}, recipe::{AppRecipe, AppSeal, Ordinals}, record::{self, DataRecord, DiagTail, Record, Table},
            Digest32, FileId16, FrameLocator, GenTuple, LoweringMode, NeverCancel, PoolFeatureFlags, TierRank, TierVerdict, WireWriter},
    };

    /// A one-generation `MKPJCP02` archive of `app` on x86-64: one pack holding one record, which
    /// the app's startup root (an O3 body) and its data object both name.
    fn pool_archive(app: &str) -> (Vec<u8>, AppSeal) {
        let sha = |bytes: &[u8]| Digest32(Sha256::digest(bytes));
        let inputs = PoolSealInputs {
            app, target: PoolTarget::X86_64Linux, profile: "release", cpu_features: 0,
            packs: SourcePacks { base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] }, commercial: None, apps: None }, std_digest: "std",
            cfgs: &[], binary: [4; 32], codegen_id: [5; 16], front_id: [6; 16], codegen_opts_hash: 1, host_abi: [7; 32],
            overlay_diff_sha256: overlay_hasher().finalize(),
        };
        let seal = pool_app_seal(&inputs, &pristine_pool_source_seal(&inputs).unwrap()).unwrap();
        let (data_id, init) = (Digest32([8; 32]), [9; 64]);
        let mut builder = PackBuilder::new(64 << 10).unwrap();
        let entry = builder.push(&Record::Data(DataRecord { data_id, kind: record::DataKind::Rodata, align: 8, size: 64, init: &init,
            syms: Table::new(&[]), relocs: Table::new(&[]), diag: DiagTail::EMPTY })).unwrap();
        let pack = builder.finish(&sha).unwrap();
        let pack_id = FileId16([10; 16]);
        let locator = FrameLocator { pack_id, frame_id: 0, raw_offset: entry.stream_off, raw_len: entry.len };
        let verdict = TierVerdict { rank: TierRank::O3Baseline, mode: LoweringMode::Normal, verified: true, provisional: false,
            counting_eligible: true, capped: false, profile_present: false, profile_gen: 0 };
        let function = FunctionEntry { fn_code_key: Digest32([11; 32]), cert_digest: Digest32([12; 32]), object_id: data_id, verdict,
            locator, cert_locator: None, dep_summary_digest: Digest32([13; 32]) };
        let mut rows: [Vec<u8>; 8] = Default::default();
        PackEntry { pack_id, file_len: pack.len() as u64, sha256: sha(&pack), pack_flags: 0 }.encode(&mut rows[0]).unwrap();
        function.encode(&mut rows[1]).unwrap();
        DataEntry { data_id, locator, size: 64, align: 8, kind: DataKind::Immutable }.encode(&mut rows[2]).unwrap();
        Identity { namespace: Digest32([14; 32]), tag: 1, payload: b"main" }.encode(&mut rows[5]).unwrap();
        Binding { symbol: sha(&rows[5]), identity_off: 0, identity_len: rows[5].len() as u64, fn_code_key: function.fn_code_key,
            mode: LoweringMode::Normal, selected: Some(function.selection()) }.encode(&mut rows[3]).unwrap();
        rows[4].put_u64(0).unwrap();
        let none = Ordinals::new(&[]);
        AppRecipe { seal, entry: 0, main: 0, lang_item: None, startup: Ordinals::new(&[0]), cold: none, data: Ordinals::new(&[0]),
            statics: none, vtables: none, ctors: none, order: none }.encode(&mut rows[7]).unwrap();
        AppEntry { key: seal.key, first_binding: 0, binding_count: 1, recipe_off: 0, recipe_len: rows[7].len() as u64 }
            .encode(&mut rows[6]).unwrap();
        let sections = [Section::Packs, Section::Functions, Section::Data, Section::Bindings, Section::Symbols, Section::Identities,
            Section::Apps, Section::Recipes];
        let pages: Vec<Page<'_>> = sections.iter().zip(&rows).map(|(&section, bytes)| Page { section, bytes }).collect();
        let mut root = Vec::new();
        encode_index(1, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut root, &NeverCancel).unwrap();
        let tuple = GenTuple { generation: 1, index_id: FileId16([15; 16]), root_len: root.len() as u64, root_sha256: sha(&root) };
        let mut w = V2Writer::new(Vec::new(), V2_MIN_CHUNK, tuple, vec![
            V2Entry { kind: V2Kind::Index, id: tuple.index_id, len: tuple.root_len, sha256: tuple.root_sha256 },
            V2Entry { kind: V2Kind::Pack, id: pack_id, len: pack.len() as u64, sha256: sha(&pack) },
        ]).unwrap();
        for bytes in [&root, &pack] {
            w.write(bytes).unwrap();
            w.end_entry().unwrap();
        }
        (w.finish().unwrap(), seal)
    }

    fn build(image: &MkposImage<'_>) -> Vec<u8> {
        let mut bytes = Vec::new();
        build_mkpos_image::<MakepadVolume>(image, |off, data| {
            let at = off as usize;
            if at + data.len() > bytes.len() { bytes.resize(at + data.len(), 0); }
            bytes[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }).unwrap();
        bytes
    }

    fn cache_state<D: BlockDevice>(store: &mut Store<'_, D>) -> CacheState {
        inspect_cache_store(store, "x86_64-linux", "wm").unwrap()
    }

    #[test]
    fn guest_mount_confines_the_two_writable_files_and_publishes_boot_assets() {
        let mut home = vec![0; 4 << 20];
        fs_mpfs::Mpfs::format(MpfsDevice(&mut home[..]), [2; 16], "home").unwrap();
        let tag = "x86_64-linux";
        let mut manifest = [0; JIT_MANIFEST_BYTES];
        manifest[..8].copy_from_slice(&JIT_MANIFEST_MAGIC);
        manifest[8..12].copy_from_slice(&JIT_MANIFEST_VERSION.to_le_bytes());
        manifest[24..32].copy_from_slice(&hash_target_tag(tag).to_le_bytes());
        let crc = crc32_ieee(&manifest[..JIT_MANIFEST_BYTES-4]);
        manifest[JIT_MANIFEST_BYTES-4..].copy_from_slice(&crc.to_le_bytes());
        let mut files = TableWriter::default();
        files.push(JIT_MANIFEST_PATH, &manifest).unwrap();
        let mut cache = vec![0; 64 * B];
        // The current installer rejects legacy manifests. An existing Store
        // can still contain one and must keep it when boot assets are installed.
        let legacy = JitCache::decode(files.finish().unwrap()).unwrap();
        assert_eq!(seed_cache_store(&mut cache, &legacy), Err(HalError::InvalidArg));
        {
            let mut work = vec![0; store::workspace_len(64)];
            let mut store = Store::format(&mut cache[..], &mut work).unwrap();
            store.put_kv(JIT_MANIFEST_PATH.as_bytes(), &manifest).unwrap();
            store.flush().unwrap();
        }
        let image = MkposImage {
            disk_guid: [1; 16],
            config: BootConfig { arch: BootArch::X86_64, active_slot: Slot::A, default_app: "wm",
                target_tag: tag, bootargs: "", next_picker: true },
            kernel: Kernel { bytes: b"kernel", signature: Some(&[1; 64]) },
            previous: Some(Kernel { bytes: b"prior", signature: None }),
            jit_lz4: b"jit", std_bundle: b"std", git_pack: b"git", commercial_pack: None,
            boot_x64: None, boot_aa64: None, cache_store: &cache, home_mpfs: &home,
        };
        let mut bytes = Vec::new();
        build_mkpos_image::<MakepadVolume>(&image, |off, data| {
            let at = off as usize;
            if at + data.len() > bytes.len() { bytes.resize(at + data.len(), 0); }
            bytes[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }).unwrap();
        let mut disk = bytes.as_mut_slice();
        let mut layout = probe(&mut disk, BootArch::X86_64).unwrap().unwrap();
        let kernels = layout.kernels(&mut disk).unwrap();
        assert_eq!(kernels.slots()[0].unwrap().signature.unwrap(), &[1; 64]);
        assert_eq!(kernels.slots()[1].unwrap().kernel, b"prior");
        assert!(kernels.next_picker());
        layout.slots[0].1.as_mut().unwrap().bytes = u64::MAX;
        let malformed = layout.kernels(&mut disk).unwrap();
        assert_eq!(malformed.slots()[0].unwrap().signature, Some(&[][..]));
        layout.slots[0].0.as_mut().unwrap().bytes = u64::MAX;
        let oversized = layout.kernels(&mut disk).unwrap();
        assert!(oversized.slots()[0].is_none());
        assert_eq!(oversized.slots()[1].unwrap().kernel, b"prior");
        let mut work = vec![0; store::workspace_len(64)];
        let dev = layout.cache.device(&mut disk).unwrap();
        let mut s = Store::mount(dev, &mut work).unwrap();
        assert!(s.device().write_blocks(63, &[0; B*2]).is_err());
        let assets = [Some(&b"std"[..]), Some(&b"git"[..]), None];
        install_assets(&mut s, assets, b"wm").unwrap();
        let generation = s.superblock().generation;
        install_assets(&mut s, assets, b"wm").unwrap();
        assert_eq!(s.superblock().generation, generation);
        drop(s);
        let mut home = layout.home.device(&mut disk).unwrap();
        assert_eq!(home.block_count(), 1024);
        assert!(home.write_blocks(1024, &[0; B]).is_err());
        assert!(fs_mpfs::fsck::check(&mut MpfsDevice(home), true).clean());
        let layout = probe(&mut disk, BootArch::X86_64).unwrap().unwrap();
        assert_eq!(layout.jit.load(&mut disk).unwrap(), b"jit");
        let s = layout.cache_image(&mut disk).unwrap();
        let mut store = Store::mount(&s[..], &mut work).unwrap();
        let mut actual = [0; JIT_MANIFEST_BYTES];
        store.get_kv(JIT_MANIFEST_PATH.as_bytes(), &mut actual).unwrap();
        assert_eq!(actual, manifest);
        assert_eq!(cache_state(&mut store), CacheState { legacy: JitBootManifest::from_bytes(&manifest).ok(), pool: PoolState::Cold });
        assert_eq!(store.find_extent(store::STORE_EXTENT_ID_GIT_PACK).unwrap().unwrap().byte_len, 3);
        assert_eq!(store.get_kv(b"/sys/makepad-jit.elf", &mut actual).unwrap(), 3);
        assert_eq!(&actual[..3], b"jit");
        let backup = disk.len() - 512;
        disk[backup] ^= 1;
        assert!(matches!(probe(&mut disk, BootArch::X86_64), Err(HalError::Corrupt)));
    }

    #[test]
    fn guest_mount_publishes_boot_assets_beside_cold_and_warm_pools() {
        let mut home = vec![0; 4 << 20];
        fs_mpfs::Mpfs::format(MpfsDevice(&mut home[..]), [2; 16], "home").unwrap();
        let mut cold = vec![0; 64 * B];
        seed_cold_cache_store(&mut cold).unwrap();
        let (archive, seal) = pool_archive("wm");
        let mut warm = vec![0; 64 * B];
        seed_pool_cache_store(&mut warm, &archive[..], PoolTarget::X86_64Linux).unwrap();
        // More than either store holds: the RAM copy has to grow to take the JIT.
        let jit = vec![0x5a; 512 << 10];
        for cache in [&cold, &warm] {
            let mut ws = vec![0; store::workspace_len(64)];
            let seeded = cache_state(&mut Store::mount(&cache[..], &mut ws).unwrap());
            match seeded.pool {
                PoolState::Cold => assert!(cache == &cold),
                PoolState::Warm { current, previous: None } => assert_eq!(current.app.map(|a| a.seal), Some(seal)),
                other => panic!("{other:?}"),
            }
            let image = MkposImage {
                disk_guid: [1; 16],
                config: BootConfig { arch: BootArch::X86_64, active_slot: Slot::A, default_app: "wm",
                    target_tag: "x86_64-linux", bootargs: "", next_picker: false },
                kernel: Kernel { bytes: b"kernel", signature: None }, previous: None,
                jit_lz4: &jit, std_bundle: b"std", git_pack: b"git", commercial_pack: None,
                boot_x64: None, boot_aa64: None, cache_store: cache, home_mpfs: &home,
            };
            let mut bytes = build(&image);
            let mut disk = bytes.as_mut_slice();
            let layout = probe(&mut disk, BootArch::X86_64).unwrap().unwrap();
            let ram = layout.cache_image(&mut disk).unwrap();
            assert!(ram.len() > cache.len());
            let mut ram_ws = vec![0; store::workspace_len(ram.block_count())];
            let mut s = Store::mount(&ram[..], &mut ram_ws).unwrap();
            assert_eq!(s.stat_kv(b"/sys/makepad-jit.elf").unwrap().unwrap().byte_len as usize, jit.len());
            assert_eq!(cache_state(&mut s), seeded, "the RAM copy keeps the pool as it was");
            let mut s = Store::mount(layout.cache.device(&mut disk).unwrap(), &mut ws).unwrap();
            install_assets(&mut s, [Some(&b"std"[..]), Some(&b"git"[..]), None], b"wm").unwrap();
            assert_eq!(cache_state(&mut s), seeded, "publishing assets in place keeps the pool as it was");
        }
    }

    #[test]
    fn a_legacy_store_named_makepados_keeps_its_verified_window() {
        struct Writer<'a>(&'a mut [u8]);
        impl gpt::LbaWrite for Writer<'_> {
            fn write(&mut self, lba: u64, buf: &[u8]) -> Result<()> {
                self.0[lba as usize * 512..][..buf.len()].copy_from_slice(buf);
                Ok(())
            }
        }
        let mut bytes = vec![0; 128 * B];
        let mut disk = bytes.as_mut_slice();
        let ns = NsGeometry { lba_count: 1024, lba_shift: 9 };
        let store = gpt::GptEntry { type_guid: gpt::MAKEPADOS_STORE_TYPE_GUID, unique_guid: [2; 16],
            first_lba: 64, last_lba: 575, attrs: 0 };
        gpt::write_named_table(&mut Writer(disk), &ns, [1; 16], &[store], &["MAKEPADOS"]).unwrap();
        assert!(probe(&mut disk, BootArch::X86_64).unwrap().is_none());
        let windows = Sectors::new(&mut disk).unwrap().legacy().unwrap();
        assert_eq!(windows.store.first_lba(), 64);
        assert_eq!(windows.store.blocks_4k(), 64);
        assert!(windows.home.is_none());
    }
}
