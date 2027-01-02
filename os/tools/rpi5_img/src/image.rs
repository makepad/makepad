//! Pi 5 SD layout. The board's SDHCI probe expects a Store superblock
//! directly at the partition boundary. Keep home.mpfs inside that Store.
use crate::{StoreFile, x86_esp_image::{random_guid, write_fat32_root, MIB, SECTOR}, Progress};
use fs_exfat::image::MpfsDevice;
use makepad_os_core::{
    gpt::{MBR_RECORDS_AT, MBR_RECORD_LEN}, hal::HalError,
    jit_manifest::{BOOT_APP_KEY, JIT_CACHE_BUDGET_DEFAULT, JIT_CACHE_COW_HEADROOM},
    store::{self, BlockDevice, GitPackExtentHeader, Store, EXTENT_KIND_GIT_PACK,
        STORE_BLOCK_SIZE as B, STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL},
};
use std::{
    fs::{self, File, OpenOptions}, io::{Read, Seek, SeekFrom, Write}, path::Path,
};

const BOOT: u64 = MIB / SECTOR;
const BOOT_SECTORS: u64 = 256 * MIB / SECTOR;
const STORE: u64 = BOOT + BOOT_SECTORS;
const HOME: &[u8] = b"/images/home.mpfs";
const STAGE: &str = "Build SD image";

fn mbr(store_bytes: u64) -> Result<[u8; 512], String> {
    let count = store_bytes / SECTOR;
    if store_bytes % B as u64 != 0 || count == 0 || STORE + count > u32::MAX as u64 {
        return Err("Invalid Store length for a 512-byte-sector MBR disk".into());
    }
    let mut mbr = [0; 512];
    // FAT32 LBA and non-filesystem data. CHS is unused for both.
    for (i, (kind, first, len)) in [(0x0c, BOOT, BOOT_SECTORS), (0xda, STORE, count)].into_iter().enumerate() {
        let start = MBR_RECORDS_AT + i * MBR_RECORD_LEN;
        let entry = &mut mbr[start..start + MBR_RECORD_LEN];
        entry[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
        entry[4] = kind;
        entry[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
        entry[8..12].copy_from_slice(&(first as u32).to_le_bytes());
        entry[12..].copy_from_slice(&(len as u32).to_le_bytes());
    }
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    Ok(mbr)
}

struct Partition<'a> {
    file: &'a mut File,
    blocks: u64,
}

impl Partition<'_> {
    fn seek(&mut self, block: u64, len: usize) -> Result<(), HalError> {
        if len % B != 0 || block > self.blocks || (len / B) as u64 > self.blocks - block {
            return Err(HalError::InvalidArg);
        }
        self.file.seek(SeekFrom::Start(STORE * SECTOR + block * B as u64)).map(drop).map_err(|_| HalError::Io)
    }
}

impl BlockDevice for Partition<'_> {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.seek(block, buf.len())?;
        self.file.read_exact(buf).map_err(|_| HalError::Io)
    }

    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        self.seek(block, buf.len())?;
        self.file.write_all(buf).map_err(|_| HalError::Io)
    }

    fn flush(&mut self) -> Result<(), HalError> {
        self.file.flush().map_err(|_| HalError::Io)
    }
}

fn install_pack(store: &mut Store<'_, impl BlockDevice>, path: &Path, id: u64) -> Result<u64, String> {
    let data = makepad_shared_bytes::HostBuf::from_file_mmap_or_read(path).map_err(|e| e.to_string())?;
    let header = GitPackExtentHeader::decode(&data, data.len() as u64).map_err(|e| format!("Git pack: {e:?}"))?;
    store.stage_put_extent(id, &data, EXTENT_KIND_GIT_PACK).map_err(store_error)?;
    if id == STORE_EXTENT_ID_GIT_PACK {
        let branch = header.branch_str().ok_or("Invalid Git branch")?;
        let oid = format!("{}\n", dho900_pkg::hex(&header.head_commit_oid));
        store.stage_put_kv(b"/git/HEAD", format!("ref: {branch}\n").as_bytes()).map_err(store_error)?;
        store.stage_put_kv(format!("/git/{branch}").as_bytes(), oid.as_bytes()).map_err(store_error)?;
        store.stage_put_kv(b"/git/shallow", oid.as_bytes()).map_err(store_error)?;
    }
    store.commit().map_err(store_error)?;
    Ok(data.len() as u64)
}

fn store_error(e: HalError) -> String { format!("MakepadOS Store: {e:?}") }

pub(crate) fn write(out: &Path, dir: &Path, names: &[&str], files: &[StoreFile], home_mib: u64, progress: &mut dyn FnMut(Progress))
    -> Result<(), String>
{
    let boot: Vec<_> = names.iter().map(|&name| (name, dir.join(name))).collect();
    let mut packs = vec![(dir.join("git.pack"), STORE_EXTENT_ID_GIT_PACK)];
    let apps = dir.join("apps.pack");
    if apps.is_file() { packs.push((apps, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL)); }
    let assets = boot.iter().map(|(_, p)| p).chain(packs.iter().map(|(p, _)| p)).chain(files.iter().map(|s| &s.path));
    let home_bytes = home_mib.checked_mul(MIB).filter(|n| *n > 0 && *n <= u32::MAX as u64)
        .ok_or("home.mpfs must fit the Store's 32-bit value length")?;
    let total = assets.map(|p| fs::metadata(p).map(|m| m.len()).map_err(|e| e.to_string()))
        .try_fold(home_bytes, |n, len| n.checked_add(len?).ok_or_else(|| "Image size overflow".to_string()))?;
    // Include directory metadata, 20% growth and the normal COW reserve.
    let reserve = (total / 5).max(JIT_CACHE_BUDGET_DEFAULT) + JIT_CACHE_COW_HEADROOM;
    let size = total.checked_add(reserve).and_then(|n| n.checked_next_multiple_of(MIB)).ok_or("Image too large")?;
    let header = mbr(size)?;
    let blocks = size / B as u64;
    let len = STORE * SECTOR + size;
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.read(true).write(true).create_new(true).open(out)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    let result = (|| {
        let mut report = |done| progress(Progress { stage: STAGE, done, total, bytes: done });
        report(0);
        file.set_len(len).map_err(|e| e.to_string())?;
        let mut done = 0;
        write_fat32_root(&mut file, BOOT, BOOT_SECTORS, &boot, &mut |n, _| {
            done = n;
            report(done);
        })?;
        let mut work = vec![0; store::workspace_len(blocks)];
        let dev = Partition { file: &mut file, blocks };
        let mut store = Store::format(dev, &mut work).map_err(store_error)?;
        store.enable_index();
        store.put_kv(BOOT_APP_KEY.as_bytes(), b"wm").map_err(store_error)?;
        for (path, id) in packs {
            done += install_pack(&mut store, &path, id)?;
            report(done);
        }
        let mut home = Vec::new();
        home.try_reserve_exact(home_bytes as usize).map_err(|e| e.to_string())?;
        home.resize(home_bytes as usize, 0);
        fs_mpfs::Mpfs::format(MpfsDevice(&mut home[..]), random_guid(), "home")
            .map_err(|e| format!("MPFS: {e:?}"))?;
        store.put_kv(HOME, &home).map_err(store_error)?;
        drop(home);
        done += home_bytes;
        report(done);
        let mut bounce = vec![0; MIB as usize];
        for entry in files {
            let mut input = File::open(&entry.path).map_err(|e| e.to_string())?;
            let n = usize::try_from(input.metadata().map_err(|e| e.to_string())?.len()).map_err(|_| "Store file too large")?;
            store.put_kv_stream(entry.key.as_bytes(), n, &mut bounce, |_, buf| {
                input.read_exact(buf).map_err(|_| HalError::Io)?;
                done += buf.len() as u64;
                report(done);
                Ok(())
            }).map_err(store_error)?;
        }
        store.flush().map_err(store_error)?;
        drop(store);
        file.rewind().and_then(|_| file.write_all(&header)).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
        check_file(&mut file)?;
        Ok(())
    })();
    drop(file);
    if result.is_err() { let _ = fs::remove_file(out); }
    result
}

/// Reject a device, foreign image or truncated file before starting a write.
pub fn check_file(file: &mut File) -> Result<u64, String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let size = meta.len().checked_sub(STORE * SECTOR).ok_or("Image too short")?;
    if !meta.is_file() { return Err("Expected an SD image file".into()); }
    let mut sector = [0; 512];
    file.rewind().and_then(|_| file.read_exact(&mut sector)).map_err(|e| e.to_string())?;
    if sector[MBR_RECORDS_AT..] != mbr(size)?[MBR_RECORDS_AT..] { return Err("Unexpected Pi SD partition table".into()); }
    file.seek(SeekFrom::Start(BOOT * SECTOR)).and_then(|_| file.read_exact(&mut sector)).map_err(|e| e.to_string())?;
    if &sector[82..90] != b"FAT32   " || sector[510..] != [0x55, 0xaa]
        || sector[32..36] != (BOOT_SECTORS as u32).to_le_bytes() || sector[28..32] != (BOOT as u32).to_le_bytes()
    {
        return Err("Unexpected Pi SD FAT32 header".into());
    }
    let blocks = size / B as u64;
    let mut work = vec![0; store::workspace_len(blocks)];
    let mut store = Store::mount(Partition { file, blocks }, &mut work).map_err(store_error)?;
    if store.find_extent(STORE_EXTENT_ID_GIT_PACK).map_err(store_error)?.is_none()
        || store.stat_kv(HOME).map_err(store_error)?.is_none() {
        return Err("Missing source or home image".into());
    }
    Ok(meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config, Build};
    use fs_common::{cache::BlockCache, path::resolve_path, BlockReader, FsError, FsKind, ReadOnlyFs};
    use fs_fat::FatFs;
    use makepad_git::test_support::{commit_files, init_repo, tempdir};
    use makepad_os_core::{
        arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE},
        jit_manifest::{baseline_seed, JIT_BASELINE_SEED_PATH},
    };

    struct BootPartition(File);

    impl BlockReader for BootPartition {
        fn sector_size(&self) -> u32 { 512 }
        fn sector_count(&self) -> u64 { BOOT_SECTORS }
        fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
            assert!(lba + buf.len() as u64 / SECTOR <= BOOT_SECTORS);
            self.0.seek(SeekFrom::Start((BOOT + lba) * SECTOR)).and_then(|_| self.0.read_exact(buf)).map_err(|_| FsError::Io)
        }
    }

    fn get(fs: &mut FatFs<BootPartition>, path: &str) -> Vec<u8> {
        let stat = resolve_path(fs, path, true).unwrap();
        let handle = fs.open_file(stat.ino).unwrap();
        let mut bytes = vec![0; stat.size as usize];
        assert_eq!(fs.read_file(handle, 0, &mut bytes).unwrap(), bytes.len());
        fs.close_file(handle);
        bytes
    }

    fn fixture(root: &Path) -> Build {
        let mut repo = init_repo(root);
        commit_files(&mut repo, "base", &[("src/lib.rs", Some("source"))]);
        let mut build = Build::new(root.into());
        let mut image = ImageHeader {
            code0: branch_to(64), text_offset: 0, image_size: 4096, flags: IMAGE_FLAGS_4K_ANYWHERE,
        }.encode().to_vec();
        image.extend_from_slice(&[0; 4]);
        let path = root.join("Image");
        fs::write(&path, image).unwrap();
        build.kernel = Some(path);
        build.home_mib = 1;
        build.prewarm = false;
        build
    }

    #[test]
    fn sd_image_mounts_as_fat32_then_store_with_git_and_mpfs() {
        let root = tempdir().unwrap();
        let out = root.path().join("pi5.img");
        let mut build = fixture(root.path());
        build.stage1 = build.kernel.clone();
        build.recovery = true;
        let mut stages = Vec::new();
        build.build_sd_image(&out, &mut |p| {
            assert!(p.done <= p.total);
            if stages.last() != Some(&p.stage) { stages.push(p.stage); }
        }).unwrap();
        assert_eq!(stages, ["Build kernel", "Pack repo", "Build SD image"]);
        assert!(build.build_sd_image(&out, &mut |_| panic!()).is_err());
        let mut file = File::open(&out).unwrap();
        let len = check_file(&mut file).unwrap();
        let mut header = [0; 512];
        file.rewind().unwrap();
        file.read_exact(&mut header).unwrap();
        assert_eq!(&header[510..], &[0x55, 0xaa]);
        let field = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()) as u64;
        assert_eq!((header[450], field(454), field(458)), (0x0c, 2048, 256 * 2048));
        assert_eq!(field(470), field(454) + field(458));
        assert_eq!(field(470) % 2048, 0);
        assert_eq!(len, (field(470) + field(474)) * 512);

        let cache = BlockCache::with_default_size(BootPartition(File::open(&out).unwrap())).unwrap();
        let mut fat = FatFs::mount(cache).unwrap();
        assert_eq!(fat.statfs().unwrap().kind, FsKind::Fat32);
        assert_eq!(get(&mut fat, "config.txt"), config::boot_config(true, false).as_bytes());
        assert_eq!(get(&mut fat, "tryboot.txt"), config::boot_config(false, false).as_bytes());
        let kernel = fs::read(build.kernel.unwrap()).unwrap();
        assert_eq!(get(&mut fat, "makepados.img"), kernel);
        assert_eq!(get(&mut fat, "stage1.img"), kernel);
        assert!(resolve_path(&mut fat, config::DTB, true).is_err());

        let blocks = field(474) / 8;
        let mut work = vec![0; store::workspace_len(blocks)];
        let mut store = Store::mount(Partition { file: &mut file, blocks }, &mut work).unwrap();
        let ext = store.find_extent(STORE_EXTENT_ID_GIT_PACK).unwrap().unwrap();
        let mut buf = [0; B];
        store.read_extent(&ext, 0, &mut buf).unwrap();
        assert!(GitPackExtentHeader::decode(&buf, ext.byte_len).is_ok());
        assert!(store.stat_kv(b"/git/HEAD").unwrap().is_some());
        assert!(store.stat_kv(JIT_BASELINE_SEED_PATH.as_bytes()).unwrap().is_none());
        let mut home = vec![0; MIB as usize];
        assert_eq!(store.get_kv(HOME, &mut home).unwrap(), home.len());
        assert!(fs_mpfs::Mpfs::mount(MpfsDevice(&home[..])).is_ok());
    }

    #[test]
    fn supplied_tree_and_resident_reach_the_boot_partition_and_store() {
        use makepad_os_core::{abi::VA_JIT_HOST_BASE, elf::{EM_AARCH64, ET_EXEC, PF_R, PF_X, PT_LOAD}, self_update::LEGACY_RESIDENT_KEY};
        let root = tempdir().unwrap();
        let mut build = fixture(root.path());
        let out = root.path().join("normal.img");
        // A synthetic FDT with only a root "compatible" string.
        let mut dtb = Vec::new();
        for word in [0xd00dfeedu32, 111, 56, 100, 40, 17, 16, 0, 11, 44, 0, 0, 0, 0, 1, 0, 3, 13, 0] {
            dtb.extend_from_slice(&word.to_be_bytes());
        }
        dtb.extend_from_slice(b"brcm,bcm2712\0\0\0\0");
        dtb.extend_from_slice(&2u32.to_be_bytes());
        dtb.extend_from_slice(&9u32.to_be_bytes());
        dtb.extend_from_slice(b"compatible\0");
        let input = root.path().join("tree");
        fs::write(&input, &dtb).unwrap();
        build.dtb = Some(input);
        build.jit_elf = build.kernel.clone();
        assert!(build.build_sd_image(&out, &mut |_| {}).unwrap_err().contains("resident"));
        // A single executable load segment at the PAL's resident base.
        let mut elf = [0u8; 128];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        for (at, word) in [(16, ET_EXEC), (18, EM_AARCH64), (52, 64), (54, 56), (56, 1)] {
            elf[at..at + 2].copy_from_slice(&word.to_le_bytes());
        }
        for (at, word) in [(24, VA_JIT_HOST_BASE + 120), (32, 64), (80, VA_JIT_HOST_BASE), (96, 128), (104, 128), (112, 4096)] {
            elf[at..at + 8].copy_from_slice(&word.to_le_bytes());
        }
        elf[64..68].copy_from_slice(&PT_LOAD.to_le_bytes());
        elf[68..72].copy_from_slice(&(PF_R | PF_X).to_le_bytes());
        let input = root.path().join("resident");
        fs::write(&input, elf).unwrap();
        build.jit_elf = Some(input);
        build.build_sd_image(&out, &mut |_| {}).unwrap();
        let cache = BlockCache::with_default_size(BootPartition(File::open(&out).unwrap())).unwrap();
        let mut fat = FatFs::mount(cache).unwrap();
        assert_eq!(get(&mut fat, config::DTB), dtb);
        assert_eq!(get(&mut fat, "config.txt"), config::boot_config(false, true).as_bytes());
        let mut file = File::open(out).unwrap();
        let blocks = (check_file(&mut file).unwrap() - STORE * SECTOR) / B as u64;
        let mut work = vec![0; store::workspace_len(blocks)];
        let mut store = Store::mount(Partition { file: &mut file, blocks }, &mut work).unwrap();
        let mut buf = [0; 128];
        assert_eq!(store.get_kv(LEGACY_RESIDENT_KEY, &mut buf), Ok(128), "this kernel does not hold the newer name");
        assert_eq!(buf, elf);
        assert_eq!(store.get_kv(BOOT_APP_KEY.as_bytes(), &mut buf), Ok(2));
        assert_eq!(&buf[..2], b"wm");
    }

    #[test]
    fn trial_exports_only_own_files_and_store_preserves_cache_bytes() {
        let root = tempdir().unwrap();
        let dir = root.path().join("kit");
        let mut build = fixture(root.path());
        build.stage_tryboot(&dir, &mut |_| {}).unwrap();
        for name in ["makepados.img", "tryboot.txt", "git.pack", "deploy-tryboot.sh"] {
            assert!(dir.join(name).is_file());
        }
        assert!(!dir.join("config.txt").exists() && !dir.join(config::DTB).exists());
        assert!(build.stage_tryboot(&dir, &mut |_| panic!()).is_err());
        let path = dir.join("seed");
        let seed = baseline_seed("makepad-wm", "aarch64-linux-lse", ([1; 20], [2; 20]), "test", &[vec![3, 4]]).unwrap();
        fs::write(&path, &seed).unwrap();
        let out = root.path().join("warm.img");
        let inputs = [StoreFile { path, key: JIT_BASELINE_SEED_PATH.into() }];
        write(&out, &dir, &["tryboot.txt", "makepados.img"], &inputs, 1, &mut |_| {}).unwrap();
        let mut file = File::open(out).unwrap();
        let blocks = (check_file(&mut file).unwrap() - STORE * SECTOR) / B as u64;
        let mut work = vec![0; store::workspace_len(blocks)];
        let mut store = Store::mount(Partition { file: &mut file, blocks }, &mut work).unwrap();
        let mut buf = vec![0; seed.len()];
        assert_eq!(store.get_kv(JIT_BASELINE_SEED_PATH.as_bytes(), &mut buf).unwrap(), seed.len());
        assert_eq!(buf, seed);
        build.dtb = build.kernel.clone();
        let bad = root.path().join("bad.img");
        assert!(build.build_sd_image(&bad, &mut |_| {}).unwrap_err().contains("device tree"));
        assert!(!bad.exists());
        build.dtb = None;
        build.kernel = Some(dir.join("tryboot.txt"));
        assert!(build.stage_tryboot(&bad, &mut |_| {}).is_err());
        assert!(!bad.exists());
    }
}
