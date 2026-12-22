#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

mod bitmap;
mod boot;
mod dir;
pub mod format;
mod fs;
mod upcase;
mod write;

pub use fs::ExFatFs;

/// Optional filesystem bindings for the core image builder and boot loaders.
#[cfg(any(test, feature = "mkpos-img"))]
pub mod image {
    use super::{format, ExFatFs};
    use alloc::{format, vec::Vec};
    use fs_common::{cache::BlockCache, path::resolve_path, BlockReader, FileKind, FsError, ReadOnlyFs};
    use fs_mpfs::{Block, Mpfs, MpfsBlockDevice};
    use makepad_os_core::{
        hal::HalError, mkpos_img::{ImageVolume, VolumeFile, WriteAt}, store::BlockDevice,
    };

    /// Mount home.mpfs through the same confined device used by the store.
    pub struct MpfsDevice<D>(pub D);

    impl<D: BlockDevice> MpfsBlockDevice for MpfsDevice<D> {
        fn block_count(&self) -> u64 { self.0.block_count() }
        fn read_block(&mut self, block: u64, dst: &mut Block) -> fs_mpfs::Result<()> {
            self.0.read_blocks(block, dst).map_err(|_| fs_mpfs::Error::Io)
        }
        fn write_block(&mut self, block: u64, src: &Block) -> fs_mpfs::Result<()> {
            self.0.write_blocks(block, src).map_err(|_| fs_mpfs::Error::Io)
        }
        fn flush(&mut self) -> fs_mpfs::Result<()> {
            self.0.flush().map_err(|_| fs_mpfs::Error::Io)
        }
    }

    struct Sectors<'a>(&'a [u8]);
    impl BlockReader for Sectors<'_> {
        fn sector_size(&self) -> u32 { 512 }
        fn sector_count(&self) -> u64 { (self.0.len() / 512) as u64 }
        fn read_sectors(&mut self, lba: u64, dst: &mut [u8]) -> Result<(), FsError> {
            if dst.len() % 512 != 0 || dst.len() > self.0.len() || lba > ((self.0.len() - dst.len()) / 512) as u64 {
                return Err(FsError::Io);
            }
            let at = lba as usize * 512;
            dst.copy_from_slice(&self.0[at..at + dst.len()]);
            Ok(())
        }
    }

    fn inspect_files(volume: &[u8]) -> Result<Vec<VolumeFile>, FsError> {
        let mut fs = ExFatFs::mount(BlockCache::with_default_size(Sectors(volume))?)?;
        if fs.statfs()?.label != "MAKEPADOS" { return Err(FsError::Corrupt); }
        let mut files = Vec::new();
        let mut buf = [0; 4096];
        for dir in ["/boot", "/images", "/rescue"] {
            let ino = resolve_path(&mut fs, dir, true)?.ino;
            let mut cursor = 0;
            while cursor != u64::MAX {
                let mut entries = Vec::new();
                cursor = fs.read_dir(ino, cursor, 32, &mut entries)?;
                for entry in entries {
                    if entry.kind != FileKind::Regular { return Err(FsError::Corrupt); }
                    let path = format!("{dir}/{}", entry.name);
                    let runs = fs.file_extents(&path)?;
                    if dir != "/images" {
                        let stat = fs.stat(entry.ino)?;
                        let handle = fs.open_file(entry.ino)?;
                        let mut pos = 0;
                        while pos < stat.size {
                            let n = fs.read_file(handle, pos, &mut buf)?;
                            if n == 0 { return Err(FsError::Corrupt); }
                            pos += n as u64;
                        }
                        fs.close_file(handle);
                    }
                    files.push(VolumeFile { path, runs });
                }
            }
        }
        Ok(files)
    }

    pub struct MakepadVolume;
    impl ImageVolume for MakepadVolume {
        fn check_home(image: &[u8]) -> Result<(), HalError> {
            let fs = Mpfs::mount(MpfsDevice(image)).map_err(|_| HalError::Corrupt)?;
            if fs.superblock().total_blocks != image.block_count() { return Err(HalError::Corrupt); }
            Ok(())
        }

        fn volume_size(files: &[(&str, &[u8])]) -> Result<u64, HalError> {
            format::volume_size(files).map_err(|e| match e {
                FsError::NoSpace => HalError::NoSpace,
                _ => HalError::InvalidArg,
            })
        }

        fn format(files: &[(&str, &[u8])], lba: u64, write: &mut WriteAt<'_>) -> Result<(), HalError> {
            let mut failure = HalError::InvalidArg;
            format::format(files, lba, |at, bytes| write(at, bytes).map_err(|e| {
                failure = e;
                FsError::Io
            })).map_err(|_| failure)
        }

        fn inspect(volume: &[u8]) -> Result<Vec<VolumeFile>, HalError> {
            inspect_files(volume).map_err(|_| HalError::Corrupt)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use fs_fat::FatFs;
        use makepad_os_core::{
            abi::BootArch, ed25519::{boot_message, SigningKey, verify_boot_signature},
            extent_blk::ExtentBlockDevice, jit_cache_pack::{V2Entry, V2Kind, V2Writer, V2_MIN_CHUNK},
            jit_manifest::{overlay_hasher, pool_app_seal, pristine_pool_source_seal, PackIdentity, SourcePacks,
                PoolKey, PoolSealInputs, PoolTarget, POOL_SELECTOR_KEY},
            mkpos_img::{BootConfig, CacheState, Kernel, MkposImage, PoolState, Slot, build_mkpos_image, inspect_mkpos_image,
                seed_cold_cache_store, seed_pool_cache_store},
            ota::Sha256,
            pool_wire::{frame::PackBuilder, index::{encode_index, AppEntry, Binding, DataEntry, DataKind, FunctionEntry, Identity, PackEntry,
                Page, Section}, recipe::{AppRecipe, AppSeal, Ordinals}, record::{self, DataRecord, DiagTail, Record, Table, ABI_A64_LSE},
                Digest32, FileId16, FrameLocator, GenTuple, LoweringMode, NeverCancel, PoolFeatureFlags, PoolFile, PoolFileKind, TierRank,
                TierVerdict, WireWriter},
            store::{workspace_len, Store, STORE_BLOCK_SIZE},
        };

        /// A one-generation `MKPJCP02` archive of `app` on `target`: one pack holding one record,
        /// which the app's startup root (an O3 body) and its data object both name.
        fn pool_archive(target: PoolTarget, app: &str) -> (Vec<u8>, AppSeal) {
            let sha = |bytes: &[u8]| Digest32(Sha256::digest(bytes));
            let inputs = PoolSealInputs {
                app, target, profile: "release", cpu_features: if target == PoolTarget::Aarch64LinuxLse { ABI_A64_LSE } else { 0 },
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
            let mut disk = Vec::new();
            let len = build_mkpos_image::<MakepadVolume>(image, |off, bytes| {
                let (start, end) = (off as usize, off as usize + bytes.len());
                if end > disk.len() { disk.resize(end, 0); }
                disk[start..end].copy_from_slice(bytes);
                Ok(())
            }).unwrap();
            assert_eq!(len, disk.len() as u64);
            disk
        }

        fn read<B: BlockReader>(fs: &mut impl ReadOnlyFs<B>, name: &str) -> Vec<u8> {
            let stat = resolve_path(fs, name, true).unwrap();
            let handle = fs.open_file(stat.ino).unwrap();
            let mut out = vec![0; stat.size as usize];
            assert_eq!(fs.read_file(handle, 0, &mut out).unwrap(), out.len());
            fs.close_file(handle);
            out
        }

        #[test]
        fn unified_sparse_image_mounts_both_partitions_and_confines_nested_volumes() {
            let mut home = vec![0; 4 << 20];
            Mpfs::format(MpfsDevice(&mut home[..]), [2; 16], "home").unwrap();
            let mut cache = vec![0; 1 << 20];
            let tag = "aarch64-linux-lse";
            let (archive, _) = pool_archive(PoolTarget::Aarch64LinuxLse, "wm");
            seed_pool_cache_store(&mut cache, &archive[..], PoolTarget::Aarch64LinuxLse).unwrap();
            let config = BootConfig { arch: BootArch::Aarch64, active_slot: Slot::B,
                default_app: "wm", target_tag: tag, bootargs: "test=\"ok\"", next_picker: true };
            let text = config.toml().unwrap();
            let key = SigningKey::from_seed(&[4; 32]);
            let sig = key.sign(&boot_message(b"kernel", text.as_bytes()));
            let prev_sig = key.sign(&boot_message(b"previous", text.as_bytes()));
            let mut image = MkposImage {
                disk_guid: [1; 16], config, kernel: Kernel { bytes: b"kernel", signature: Some(&sig) },
                previous: Some(Kernel { bytes: b"previous", signature: Some(&prev_sig) }),
                jit_lz4: b"jit", std_bundle: b"std", git_pack: b"git", commercial_pack: Some(b"commercial"),
                boot_x64: Some(&[5; 1100]), boot_aa64: Some(&[6; 900]),
                cache_store: &cache, home_mpfs: &home,
            };
            image.config.target_tag = "wrong-target";
            assert_eq!(build_mkpos_image::<MakepadVolume>(&image, |_, _| panic!("wrote before validation")), Err(HalError::Corrupt));
            image.config.target_tag = tag;
            let mut disk = Vec::new();
            let mut touched = alloc::collections::BTreeSet::new();
            let len = build_mkpos_image::<MakepadVolume>(&image, |off, bytes| {
                let start = off as usize;
                let end = start + bytes.len();
                touched.extend(start / 4096..end.div_ceil(4096));
                if end > disk.len() { disk.resize(end, 0); }
                disk[start..end].copy_from_slice(bytes);
                Ok(())
            }).unwrap();
            assert_eq!(len, disk.len() as u64);
            assert!(touched.len() * 4096 < 2 << 20);
            let info = inspect_mkpos_image::<MakepadVolume>(&disk).unwrap();
            assert_eq!((info.arch, info.active_slot), (BootArch::Aarch64, Slot::B));
            assert!(info.cache_state.legacy.is_none() && matches!(info.cache_state.pool, PoolState::Warm { .. }), "{:?}", info.cache_state);
            let mut esp = FatFs::mount(BlockCache::with_default_size(Sectors(&disk[info.esp])).unwrap()).unwrap();
            assert_eq!(esp.kind(), fs_common::FsKind::Fat32);
            assert_eq!(read(&mut esp, "/EFI/BOOT/BOOTX64.EFI"), [5; 1100]);
            assert_eq!(read(&mut esp, "/EFI/BOOT/BOOTAA64.EFI"), [6; 900]);
            let mut fs = ExFatFs::mount(BlockCache::with_default_size(Sectors(&disk[info.makepados.clone()])).unwrap()).unwrap();
            assert_eq!(read(&mut fs, "/boot/makepados.toml"), text.as_bytes());
            assert_eq!(read(&mut fs, "/boot/kernel-aarch64"), b"kernel");
            let previous = read(&mut fs, "/boot/kernel-aarch64.prev");
            let signature = read(&mut fs, "/boot/kernel-aarch64.prev.sig");
            assert!(verify_boot_signature(&key.public_key(), &previous, text.as_bytes(), signature.as_slice().try_into().unwrap()));
            assert_eq!(read(&mut fs, "/boot/commercial.pack"), b"commercial");
            for (path, range) in [("/images/home.mpfs", &info.home), ("/images/cache-aarch64-linux-lse.mkpcache", &info.cache)] {
                assert_eq!((range.start % 4096, range.len() % 4096), (0, 0));
                assert_eq!(fs.file_extents(path).unwrap(), [((range.start - info.makepados.start) as u64, range.len() as u64)]);
            }
            let runs = |range: &core::ops::Range<usize>| [(range.start as u64, range.len() as u64)];
            let mut dev = MpfsDevice(ExtentBlockDevice::new(&mut disk[..], &runs(&info.home)).unwrap());
            assert!(fs_mpfs::fsck::check(&mut dev, true).clean());
            let mut fs = Mpfs::mount(&mut dev).unwrap();
            fs.mkdir(fs_mpfs::ROOT, "documents", 0o755).unwrap();
            fs.commit_txg().unwrap();
            assert!(fs_mpfs::fsck::check(&mut dev, true).clean());
            let dev = ExtentBlockDevice::new(&mut disk[..], &runs(&info.cache)).unwrap();
            let mut work = vec![0; workspace_len(dev.block_count())];
            let mut store = Store::mount(dev, &mut work).unwrap();
            let pack = PoolKey::of(PoolFile { kind: PoolFileKind::Pack, id: FileId16([10; 16] ) });
            for key in [pack.as_bytes(), POOL_SELECTOR_KEY.as_bytes()] {
                assert!(store.stat_kv(key).unwrap().is_some());
            }
            let end = disk.len();
            for at in [510, 512 + 16, 1024, end - 1024, end - 512 + 16, info.makepados.start + 9] {
                disk[at] ^= 1;
                assert!(inspect_mkpos_image::<MakepadVolume>(&disk).is_err());
                disk[at] ^= 1;
            }
            inspect_mkpos_image::<MakepadVolume>(&disk).unwrap();
        }

        fn image<'a>(app: &'a str, cache: &'a [u8], home: &'a [u8]) -> MkposImage<'a> {
            MkposImage {
                disk_guid: [1; 16],
                config: BootConfig { arch: BootArch::Aarch64, active_slot: Slot::A, default_app: app,
                    target_tag: "aarch64-linux-lse", bootargs: "", next_picker: false },
                kernel: Kernel { bytes: b"kernel", signature: None }, previous: None,
                jit_lz4: b"jit", std_bundle: b"std", git_pack: b"git", commercial_pack: None,
                boot_x64: None, boot_aa64: Some(&[6; 900]), cache_store: cache, home_mpfs: home,
            }
        }

        #[test]
        fn cold_and_warm_pool_images_build_inspect_and_fail_closed() {
            let mut home = vec![0; 4 << 20];
            Mpfs::format(MpfsDevice(&mut home[..]), [2; 16], "home").unwrap();
            let lse = PoolTarget::Aarch64LinuxLse;
            let mut cold = vec![0; 1 << 20];
            seed_cold_cache_store(&mut cold).unwrap();
            let (archive, seal) = pool_archive(lse, "wm");
            let mut warm = vec![0; 1 << 20];
            let selector = seed_pool_cache_store(&mut warm, &archive[..], lse).unwrap();

            // A cold store needs no selector, manifest or particular app.
            for app in ["wm", "makepad-wm"] {
                let info = inspect_mkpos_image::<MakepadVolume>(&build(&image(app, &cold, &home))).unwrap();
                assert_eq!(info.cache_state, CacheState { legacy: None, pool: PoolState::Cold });
            }

            // A warm store reports its generation, its app's seal and coverage, and its exact extents.
            let mut disk = build(&image("wm", &warm, &home));
            let info = inspect_mkpos_image::<MakepadVolume>(&disk).unwrap();
            assert_eq!(&disk[info.cache.clone()], &warm[..], "the image carries the seeded store as it is");
            let PoolState::Warm { current, previous: None } = info.cache_state.pool else { panic!("{:?}", info.cache_state) };
            assert_eq!(info.cache_state.legacy, None);
            let pack = PoolKey::of(PoolFile { kind: PoolFileKind::Pack, id: FileId16([10; 16]) });
            let mut work = vec![0; workspace_len((info.cache.len() / STORE_BLOCK_SIZE) as u64)];
            let mut store = Store::mount(&disk[info.cache.clone()], &mut work).unwrap();
            let at = |store: &mut Store<'_, &[u8]>, key: &[u8]| {
                let rec = store.stat_kv(key).unwrap().unwrap();
                (info.cache.start + rec.start_block as usize * STORE_BLOCK_SIZE, rec.byte_len as u64)
            };
            let (pack_at, pack_len) = at(&mut store, pack.as_bytes());
            let (selector_at, _) = at(&mut store, POOL_SELECTOR_KEY.as_bytes());
            drop(store);
            assert_eq!((current.tuple, current.apps, current.packs, current.bytes), (selector.current, 1, 1, selector.current.root_len + pack_len));
            let app = current.app.unwrap();
            assert_eq!(app.seal, seal);
            assert!(app.o3.complete());

            // Damage to the pack or the selector inside the image is refused, never cold or warm.
            for at in [pack_at, pack_at + pack_len as usize - 1, selector_at, selector_at + 12] {
                disk[at] ^= 1;
                assert_eq!(inspect_mkpos_image::<MakepadVolume>(&disk).err(), Some(HalError::Corrupt));
                disk[at] ^= 1;
            }
            inspect_mkpos_image::<MakepadVolume>(&disk).unwrap();

            // A warm store for another target or for an app the host does not boot never builds.
            let (other, _) = pool_archive(PoolTarget::X86_64Linux, "wm");
            let mut x64 = vec![0; 1 << 20];
            seed_pool_cache_store(&mut x64, &other[..], PoolTarget::X86_64Linux).unwrap();
            for (app, cache) in [("wm", &x64), ("makepad-wm", &warm), ("dso", &warm)] {
                let result = build_mkpos_image::<MakepadVolume>(&image(app, cache, &home), |_, _| panic!("wrote before validation"));
                assert_eq!(result, Err(HalError::Corrupt), "{app}");
            }
        }
    }
}
