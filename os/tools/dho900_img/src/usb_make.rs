//! A sparse two-partition image for the front USB-A port.
use crate::{image, lz4_pack::sha256_hex, put_le32, store_img, wifi_fw::WifiFirmware, Result};
use dho900_pkg::entries;
use store_img::CacheSeed;
use makepad_os_core::{
    self_update::resident_key_for,
    arm64::canonicalize_ota_key_text,
    gpt::{self, GptEntry, LbaWrite, NsGeometry},
    hal::HalError,
    jit_manifest::{auto_cache_budget_bytes, JIT_CACHE_BUDGET_MAX, JIT_CACHE_COW_HEADROOM_LARGE},
    ota::Sha256,
    store::{BlockDevice, STORE_BLOCK_SIZE},
};
use makepad_os_rk3399_soc::boot_control::{BASIC_DATA_TYPE_GUID, DHO900_USB_STORE_TYPE_GUID};
use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::Path,
};

const SECTOR: u64 = 512;
const MIB: u64 = 1 << 20;
const FAT_LBA: u64 = 2048;
const FAT_SIZE: u32 = 73_728;
const STORE_LBA: u64 = FAT_LBA + FAT_SIZE as u64;
const FAT_SECTORS: u32 = 576;
const RESERVED: u32 = 32;
const CLUSTERS: u32 = FAT_SIZE - RESERVED - 2 * FAT_SECTORS;
const LABEL: &[u8; 11] = b"MAKEPAD_USB";
const README: &str = "MakepadOS for Rigol DHO800/DHO900\r\nInsert this stick in the front USB-A port before power-on. It requires the MakepadOS recovery loader. Keep both partitions on the stick.\r\nWith three-strike recovery enabled, power on and switch off before 21.5 seconds three times. On the fourth power-on the loader chirps three times and returns to stock Android.\r\n";

pub struct UsbInputs {
    pub store_mib: u64,
    pub jit_elf: Vec<u8>,
    pub std_bundle: Vec<u8>,
    pub git_pack: Vec<u8>,
    pub commercial_pack: Option<Vec<u8>>,
    pub kernel: Option<Vec<u8>>,
    pub ota_key: Option<String>,
    pub compress_jit: bool,
    /// The warm JIT cache, seeded as the store's `/cache/*`.
    pub jit_cache: Option<CacheSeed>,
    /// The slabs of that cache's archive (`slabs.bundle`), as `/cache/slabs/*`.
    pub slabs: Option<Vec<u8>>,
    /// The apps' web clients (`web-clients.bundle`), as the store's `/cache/wasm/*`.
    pub web_clients: Option<Vec<u8>>,
    /// The RTL8822BU adapter's files, as `/firmware/rtw88/*`.
    pub wifi_fw: Option<WifiFirmware>,
}

impl UsbInputs {
    /// Default sizing includes block rounding and metadata slack. The actual
    /// Store allocation and readback decide whether an explicit size fits.
    pub fn min_store_mib(&self) -> u64 {
        // Store metadata and block rounding; the JIT is counted before compression.
        const SLACK: u64 = 64 * MIB;
        let other = [self.jit_elf.len(), self.std_bundle.len(), self.git_pack.len()]
            .into_iter()
            .chain(self.commercial_pack.as_ref().map(Vec::len))
            .chain(self.kernel.as_ref().map(Vec::len))
            .chain(self.web_clients.as_ref().map(Vec::len))
            .chain(self.slabs.as_ref().map(Vec::len))
            .chain(self.wifi_fw.as_ref().map(WifiFirmware::len))
            .map(|n| n as u64)
            .sum::<u64>();
        match &self.jit_cache {
            Some(CacheSeed::Pool(pool)) => {
                let payload = u128::from(pool.payload_blocks()) * STORE_BLOCK_SIZE as u128;
                ((u128::from(other + SLACK) + payload).div_ceil(256 * MIB as u128) * 256) as u64
            }
            Some(CacheSeed::CodeDb(cache)) => store_mib_for_cache(other + SLACK, cache.value_bytes()),
            None => store_mib_for_cache(other + SLACK, 0),
        }
    }

    /// Check the payload floor even for a dry run. The real layout also
    /// accounts for Store metadata and copy-on-write allocations.
    pub(crate) fn disk_len(&self) -> Result<u64> {
        if self.store_mib < 4 { return Err("store must be at least 4 MiB".into()); }
        let len = self.store_mib.checked_add(38).and_then(|m| m.checked_mul(MIB)).ok_or("USB image size overflow")?;
        if let Some(CacheSeed::Pool(pool)) = &self.jit_cache {
            let mut blocks = pool.payload_blocks();
            // Signed inputs already have their final encoding. For direct USB
            // builds, let the allocator count the JIT or kernel after conversion.
            let jit = (!self.compress_jit || makepad_os_core::lz4_boot::is_mkplz4(&self.jit_elf)).then_some(&self.jit_elf);
            let kernel = self.kernel.as_ref().filter(|k| !k.starts_with(b"\x7fELF"));
            for data in [Some(&self.std_bundle), Some(&self.git_pack), self.commercial_pack.as_ref(), jit, kernel, self.web_clients.as_ref(), self.slabs.as_ref()].into_iter().flatten() {
                blocks = blocks.checked_add(data.len().div_ceil(STORE_BLOCK_SIZE) as u64).ok_or("store size overflow")?;
            }
            if let Some(wifi) = &self.wifi_fw {
                for (_, data) in wifi.clone().files() {
                    blocks = blocks.checked_add(data.len().div_ceil(STORE_BLOCK_SIZE) as u64).ok_or("store size overflow")?;
                }
            }
            if blocks > self.store_mib * 256 { return Err("pool and boot inputs exceed store capacity".into()); }
        }
        Ok(len)
    }
}

/// The store size, in MiB rounded up to 256, at which `auto_cache_budget_bytes` covers a warm
/// cache of `cache` bytes next to `other` bytes of other contents. The JIT prunes `/cache` to that
/// budget when it commits a rebuild: a smaller store would lose part of a seeded cache.
pub fn store_mib_for_cache(other: u64, cache: u64) -> u64 {
    let total = (other + 2 * cache + JIT_CACHE_COW_HEADROOM_LARGE).max(2 * cache);
    total.div_ceil(256 * MIB) * 256
}

/// Whether the JIT's cache budget on a store with `free` of `total` bytes left after seeding
/// keeps the whole warm cache of `cache` bytes.
fn check_cache_budget(cache: u64, free: u64, total: u64) -> Result<()> {
    if cache > JIT_CACHE_BUDGET_MAX {
        return Err(format!("the warm JIT cache ({} MiB) exceeds the JIT's {} MiB cache budget on any store",
            cache.div_ceil(MIB), JIT_CACHE_BUDGET_MAX / MIB));
    }
    let budget = auto_cache_budget_bytes(Some((free, total)));
    if cache <= budget {
        return Ok(());
    }
    let other = total.saturating_sub(free).saturating_sub(cache);
    Err(format!(
        "a {} MiB store gives the JIT a {} MiB cache budget, less than the {} MiB warm JIT cache; use a store of at least {} MiB",
        total / MIB, budget / MIB, cache.div_ceil(MIB), store_mib_for_cache(other, cache)
    ))
}

struct GptFile<'a>(&'a mut File);
impl LbaWrite for GptFile<'_> {
    fn write(&mut self, lba: u64, bytes: &[u8]) -> std::result::Result<(), HalError> {
        self.0.seek(SeekFrom::Start(lba * SECTOR)).and_then(|_| self.0.write_all(bytes)).map_err(|_| HalError::Io)
    }
}

fn fat32(file: &mut File, version: &str, serial: u32) -> std::io::Result<()> {
    let mut write = |sector: u32, bytes: &[u8]| {
        file.seek(SeekFrom::Start((FAT_LBA + u64::from(sector)) * SECTOR))?;
        file.write_all(bytes)
    };
    let mut boot = [0; 512];
    boot[..11].copy_from_slice(b"\xeb\x58\x90MAKEPAD ");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = 1;
    boot[14..16].copy_from_slice(&(RESERVED as u16).to_le_bytes());
    boot[16] = 2;
    boot[21] = 0xf8;
    boot[24..26].copy_from_slice(&63u16.to_le_bytes());
    boot[26..28].copy_from_slice(&255u16.to_le_bytes());
    for (offset, val) in [(28, FAT_LBA as u32), (32, FAT_SIZE), (36, FAT_SECTORS), (44, 2), (67, serial)] {
        put_le32(&mut boot, offset, val);
    }
    boot[48..50].copy_from_slice(&1u16.to_le_bytes());
    boot[50..52].copy_from_slice(&6u16.to_le_bytes());
    boot[64] = 0x80;
    boot[66] = 0x29;
    boot[71..82].copy_from_slice(LABEL);
    boot[82..90].copy_from_slice(b"FAT32   ");
    boot[510..].copy_from_slice(&[0x55, 0xaa]);
    write(0, &boot)?;
    write(6, &boot)?;

    let mut fat = vec![0; FAT_SECTORS as usize * 512];
    for (i, value) in [0x0fff_fff8, 0x0fff_ffff, 0x0fff_ffff].into_iter().enumerate() {
        put_le32(&mut fat, 4 * i, value);
    }
    let mut root = [0; 512];
    root[..11].copy_from_slice(LABEL);
    root[11] = 8;
    let data_start = RESERVED + 2 * FAT_SECTORS;
    let mut next = 3u32;
    for (index, (name, data)) in [(b"README  TXT", README), (b"VERSION TXT", version)].into_iter().enumerate() {
        let entry = &mut root[(index + 1) * 32..][..32];
        entry[..11].copy_from_slice(name);
        entry[11] = 0x20;
        entry[12] = 0x10; // lowercase extension, uppercase basename
        for offset in [16, 18, 24] {
            entry[offset..offset + 2].copy_from_slice(&0x5c21u16.to_le_bytes());
        }
        entry[26..28].copy_from_slice(&(next as u16).to_le_bytes());
        put_le32(entry, 28, data.len() as u32);
        let end = next + data.len().div_ceil(512) as u32;
        write(data_start + next - 2, data.as_bytes())?;
        for cluster in next..end {
            put_le32(&mut fat, cluster as usize * 4, if cluster + 1 == end { 0x0fff_ffff } else { cluster + 1 });
        }
        next = end;
    }
    write(data_start, &root)?;
    write(RESERVED, &fat)?;
    write(RESERVED + FAT_SECTORS, &fat)?;
    let mut fsinfo = [0; 512];
    for (at, value) in
        [(0, 0x4161_5252), (484, 0x6141_7272), (488, CLUSTERS - (next - 2)), (492, next), (508, 0xaa55_0000)]
    {
        put_le32(&mut fsinfo, at, value);
    }
    write(1, &fsinfo)?;
    write(7, &fsinfo)
}

/// Formats `device` as a MakepadOS boot store of `inputs.store_mib` and fills it: the resident at
/// the name `kernel` reads (`resident_key_for`), the kernel, the OTA key, the source packs and the warm JIT cache, which
/// must fit in full. Only CodeDB generations are subject to the JIT's pruning budget. Returns the device and the
/// manifest of what it holds (a stick's VERSION.TXT).
pub fn populate_boot_store<D: BlockDevice>(device: D, inputs: UsbInputs) -> Result<(D, String)> {
    let UsbInputs { store_mib, jit_elf, std_bundle, git_pack, commercial_pack, kernel, ota_key, compress_jit, jit_cache, slabs, web_clients, wifi_fw } = inputs;
    let total = store_mib.checked_mul(MIB).ok_or("store size overflow")?;
    if device.block_count() != total / STORE_BLOCK_SIZE as u64 {
        return Err(format!("a {store_mib} MiB store does not fill a device of {} blocks", device.block_count()));
    }
    let jit = store_img::maybe_compress_jit(jit_elf, compress_jit)?;
    let kernel = kernel.map(image::load_kernel).transpose()?;
    let resident_key = String::from_utf8_lossy(resident_key_for(kernel.as_deref().unwrap_or_default())).into_owned();
    let mut version = format!(
        "MakepadOS DHO USB image 1\r\nstore_mib={store_mib}\r\n{resident_key} sha256={}\r\n",
        sha256_hex(&jit)
    );
    let mut kv = vec![(resident_key, jit)];
    if let Some(kernel) = kernel {
        image::verify_image(&kernel)?;
        let digest = sha256_hex(&kernel);
        version.push_str(&format!("/boot/kernel.Image sha256={digest}\r\n"));
        kv.push(("/boot/kernel.Image".into(), kernel));
        kv.push(("/boot/kernel.sha256".into(), digest.into_bytes()));
    }
    match &jit_cache {
        Some(CacheSeed::CodeDb(cache)) =>
            version.push_str(&format!("/cache keys={} bytes={}\r\n", cache.len(), cache.value_bytes())),
        Some(CacheSeed::Pool(pool)) => {
            let primary = pool.primary(commercial_pack.is_some())?;
            version.push_str(&format!("/cache/release MKPPOOL3 primary={} root={}\r\n", primary.id(), dho900_pkg::hex(&pool.root().0)));
        }
        None => {}
    }
    if let Some(slabs) = slabs {
        let files = store_img::slab_entries(slabs, jit_cache.as_ref())?;
        version.push_str(&format!("/cache/slabs keys={} bytes={}\r\n", files.len(), files.iter().map(|(_, data)| data.len()).sum::<usize>()));
        kv.extend(files);
    }
    if let Some(clients) = &web_clients {
        let files = entries::web_client_files(clients)?;
        version.push_str(&format!("/cache/wasm keys={} bytes={}\r\n", files.len(), files.iter().map(|(_, data)| data.len()).sum::<usize>()));
        kv.extend(files.into_iter().map(|(key, data)| (key, data.to_vec())));
    }
    for (key, data) in wifi_fw.into_iter().flat_map(WifiFirmware::files) {
        version.push_str(&format!("{key} sha256={}\r\n", sha256_hex(&data)));
        kv.push((key.into(), data));
    }
    if let Some(key) = ota_key {
        let key = canonicalize_ota_key_text(&key).ok_or_else(|| format!("the OTA key must be {}", crate::ota_key::EXPECTED))?;
        kv.push(("/etc/ota.key".into(), key.as_str().into()));
    }
    let (device, summary) =
        store_img::populate_store(device, Some(std_bundle), &[], &kv, Some(git_pack), commercial_pack, jit_cache.as_ref())
            .map_err(|e| match &jit_cache {
                Some(_) => format!("{e} (a {store_mib} MiB store with the warm JIT cache)"),
                None => e,
            })?;
    if let Some(CacheSeed::CodeDb(cache)) = &jit_cache {
        check_cache_budget(cache.value_bytes(), summary.free_bytes, total)?;
    }
    Ok((device, version))
}

pub fn build(out: &Path, inputs: UsbInputs) -> Result<()> {
    let store_mib = inputs.store_mib;
    let disk_len = inputs.disk_len()?;
    // An image that carries the OTA key is readable by its owner only (0600 on Unix).
    let ota_key_set = inputs.ota_key.is_some();
    crate::write_image(out, disk_len, ota_key_set, |file| {
        let ns = NsGeometry { lba_count: disk_len / SECTOR, lba_shift: 9 };
        let seed = format!("{}-{out:?}-{:?}", std::process::id(), std::time::SystemTime::now());
        let guid = |id| {
            let hash = Sha256::digest(format!("{seed}-{id}").as_bytes());
            let mut guid: [u8; 16] = hash[..16].try_into().unwrap();
            guid[7] = (guid[7] & 15) | 0x80;
            guid[8] = (guid[8] & 63) | 0x80;
            guid
        };
        let disk_id = guid(0);
        let entries = [
            GptEntry {
                type_guid: BASIC_DATA_TYPE_GUID,
                unique_guid: guid(1),
                first_lba: FAT_LBA,
                last_lba: STORE_LBA - 1,
                attrs: 0,
            },
            GptEntry {
                type_guid: DHO900_USB_STORE_TYPE_GUID,
                unique_guid: guid(2),
                first_lba: STORE_LBA,
                last_lba: STORE_LBA + store_mib * 2048 - 1,
                attrs: 0,
            },
        ];
        gpt::write_named_table(&mut GptFile(file), &ns, disk_id, &entries, &["MAKEPAD_USB", "MAKEPAD_STORE"])
            .map_err(|e| format!("write GPT: {e:?}"))?;
        let (_, version) =
            populate_boot_store(store_img::FileDisk { file: &mut *file, base: STORE_LBA * SECTOR, blocks: store_mib * 256 }, inputs)?;
        fat32(file, &version, crate::le32(&disk_id, 0)).map_err(|e| format!("write FAT32: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{le32, test_kernel};
    use dho900_pkg::jit_cache::CodeDb;
    use makepad_os_core::{
        self_update::RESIDENT_KEY_MARKER,
        gpt::GptHeader,
        lz4_boot,
        store::{
            workspace_len, Bundle, GitPackExtentHeader, Store, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK,
            STORE_EXTENT_ID_STD_BUNDLE,
        },
    };
    use std::io::Read;

    #[test]
    fn usb_image_roundtrips_gpt_fat32_lz4_store_and_warm_jit_cache() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("dho-usb-roundtrip-{}.img", std::process::id()));
        let jit = b"\x7fELF\r\n\0\xff".repeat(300);
        let (seal, other) = ("ab".repeat(32), "cd".repeat(32));
        let (meta, root) = (format!("/cache/codedb/{seal}/{seal}.meta"), format!("/cache/codedb/{seal}/root"));
        let cache = CodeDb::encode(&[(meta.clone(), vec![8; 70_000]), (format!("/cache/codedb/{seal}/{other}.meta"), vec![9; 9000]),
            (root, vec![7; 192])]).unwrap();
        let mut kernel = test_kernel(4096);
        // A kernel that updates the newer name.
        kernel[2048..][..RESIDENT_KEY_MARKER.len()].copy_from_slice(&RESIDENT_KEY_MARKER);
        let std = store_img::encode_std_bundle(&[("core/lib.rs".into(), vec![3; 777])]).unwrap();
        let h = GitPackExtentHeader::new([1; 20], [2; 20], 0, 32, 1072, "refs/heads/work").unwrap();
        let mut pack = vec![0; h.total_len().unwrap() as usize];
        h.encode(&mut pack).unwrap();
        let clients = store_img::encode_std_bundle(&[("app/app.meta.json".into(), b"{}".to_vec()), ("app/app.mtwb.br".into(), vec![6; 9000])]).unwrap();
        build(
            &path,
            UsbInputs {
                store_mib: 16,
                jit_elf: jit.clone(),
                std_bundle: std.clone(),
                git_pack: pack.clone(),
                commercial_pack: None,
                kernel: Some(kernel.clone()),
                ota_key: Some("Abacus ability above absorb zoology zucchini".into()),
                compress_jit: true,
                web_clients: Some(clients.clone()),
                wifi_fw: Some(crate::wifi_fw::tests::test_firmware()),
                jit_cache: Some(CacheSeed::CodeDb(CodeDb::open(cache.clone()).unwrap())),
                slabs: None,
            },
        )
        .unwrap();
        assert_eq!(store_img::export_codedb(&path, None).unwrap().bytes(), cache, "the stick's /cache exports as the bundle it was seeded from");
        let mut file = File::open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        assert_eq!(len, 54 * MIB);
        let mut read = |lba: u64, len: usize| {
            let mut buf = vec![0; len];
            file.seek(SeekFrom::Start(lba * 512)).unwrap();
            file.read_exact(&mut buf).unwrap();
            buf
        };
        let mbr = read(0, 512);
        assert_eq!((mbr[450], &mbr[510..]), (0xee, &[0x55, 0xaa][..]));
        let last = len / 512 - 1;
        for (lba, other) in [(1, last), (last, 1)] {
            let header = GptHeader::decode(&read(lba, 512)).expect("header CRC");
            assert_eq!((header.my_lba, header.alternate_lba), (lba, other));
            let table = read(header.entries_lba, (header.entry_size * header.num_entries) as usize);
            assert_eq!(header.entries_crc, lz4_boot::crc32_ieee(&table));
            let fat = GptEntry::decode(&table[..128]);
            let store = GptEntry::decode(&table[128..256]);
            assert_eq!((fat.type_guid, fat.first_lba, fat.last_lba), (BASIC_DATA_TYPE_GUID, 2048, 75775));
            assert_eq!(
                (store.type_guid, store.first_lba, store.last_lba),
                (DHO900_USB_STORE_TYPE_GUID, 75776, 75776 + 16 * 2048 - 1)
            );
        }
        let boot = read(FAT_LBA, 512);
        assert_eq!(boot, read(FAT_LBA + 6, 512));
        assert_eq!(&boot[71..82], LABEL);
        assert_eq!((boot[13], boot[14], boot[16]), (1, 32, 2));
        let sectors = le32(&boot, 36);
        let data = FAT_LBA + 32 + 2 * u64::from(sectors);
        assert_eq!(le32(&boot, 32) - (data - FAT_LBA) as u32, 72_544);
        let fat = read(FAT_LBA + 32, sectors as usize * 512);
        assert_eq!(fat, read(FAT_LBA + 32 + u64::from(sectors), fat.len()));
        let info = read(FAT_LBA + 1, 512);
        assert_eq!((le32(&info, 0), le32(&info, 484), le32(&info, 508)), (0x41615252, 0x61417272, 0xaa550000));
        let root = read(data, 512);
        assert_eq!((&root[..11], root[11]), (&LABEL[..], 8));
        let wifi = crate::wifi_fw::tests::test_firmware().files();
        let manifest = format!("MakepadOS DHO USB image 1\r\nstore_mib=16\r\n/sys/makepad-relax.elf sha256={}\r\n/boot/kernel.Image sha256={}\r\n/cache keys=3 bytes=79192\r\n/cache/wasm keys=2 bytes=9002\r\n{}",
            sha256_hex(&store_img::maybe_compress_jit(jit.clone(),true).unwrap()), sha256_hex(&kernel),
            wifi.iter().map(|(key, data)| format!("{key} sha256={}\r\n", sha256_hex(data))).collect::<String>());
        for (i, (name, expected)) in
            [(b"README  TXT", README), (b"VERSION TXT", manifest.as_str())].into_iter().enumerate()
        {
            let ent = &root[32 * (i + 1)..];
            assert_eq!(&ent[..11], name);
            let mut cluster = u16::from_le_bytes(ent[26..28].try_into().unwrap()) as u32;
            let mut bytes = Vec::new();
            while cluster < 0x0fff_fff8 {
                bytes.extend(read(data + u64::from(cluster) - 2, 512));
                cluster = le32(&fat, cluster as usize * 4);
            }
            bytes.truncate(le32(ent, 28) as usize);
            assert_eq!(bytes, expected.as_bytes());
        }
        let blocks = 16 * 256;
        let mut ws = vec![0; workspace_len(blocks)];
        let mut store = Store::mount(store_img::FileDisk { file: &mut file, base: STORE_LBA * SECTOR, blocks }, &mut ws).unwrap();
        let mut buf = vec![0; 70_000];
        assert_eq!(store.get_kv(meta.as_bytes(), &mut buf), Ok(70_000));
        assert_eq!(buf, [8; 70_000]);
        let n = store.get_kv(b"/etc/ota.key", &mut buf).unwrap();
        assert_eq!(&buf[..n], b"abacus-ability-above-absorb-zoology-zucchini");
        let n = store.get_kv(b"/sys/makepad-relax.elf", &mut buf).unwrap();
        assert_eq!(&buf[..8], b"MKPLZ401");
        let mut decoded = vec![0; jit.len()];
        lz4_boot::decompress_image(&buf[..n], &mut decoded, jit.len() as u64).unwrap();
        assert_eq!(decoded, jit);
        let n = store.get_kv(b"/boot/kernel.Image", &mut buf).unwrap();
        assert_eq!(&buf[..n], kernel);
        for (key, data) in wifi {
            let n = store.get_kv(key.as_bytes(), &mut buf).unwrap();
            assert_eq!(&buf[..n], data, "{key}");
        }
        for (id, expected) in [(STORE_EXTENT_ID_STD_BUNDLE, std), (STORE_EXTENT_ID_GIT_PACK, pack)] {
            let ext = store.find_extent(id).unwrap().unwrap();
            let mut bytes = vec![0; ext.block_count as usize * STORE_BLOCK_SIZE];
            store.read_extent(&ext, 0, &mut bytes).unwrap();
            bytes.truncate(ext.byte_len as usize);
            assert_eq!(bytes, expected);
            if id == STORE_EXTENT_ID_STD_BUNDLE {
                assert_eq!(Bundle::parse(&bytes).unwrap().len(), 1);
            }
        }
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stores_too_small_for_the_jit_cache_budget_are_refused_with_a_size_that_fits() {
        // 1 GiB with 200 MiB of other contents: the budget is free - 128 MiB = 296 MiB.
        let err = check_cache_budget(400 * MIB, 424 * MIB, 1024 * MIB).unwrap_err();
        assert!(err.contains("296 MiB cache budget") && err.ends_with("at least 1280 MiB"), "{err}");
        assert_eq!(store_mib_for_cache(200 * MIB, 400 * MIB), 1280);
        check_cache_budget(400 * MIB, 680 * MIB, 1280 * MIB).unwrap();
        assert!(check_cache_budget(JIT_CACHE_BUDGET_MAX + 1, 8 << 30, 16 << 30).unwrap_err().contains("on any store"));
        let inputs = |cache: Option<CodeDb>| UsbInputs {
            store_mib: 0,
            jit_elf: vec![0; 1 << 20],
            std_bundle: Vec::new(),
            git_pack: Vec::new(),
            commercial_pack: None,
            kernel: None,
            ota_key: None,
            compress_jit: false,
            web_clients: None,
            wifi_fw: None,
            jit_cache: cache.map(CacheSeed::CodeDb),
            slabs: None,
        };
        assert_eq!(inputs(None).min_store_mib(), 256);
        let db = CodeDb::encode(&[(format!("/cache/codedb/{0}/root", "ab".repeat(32)), vec![1; 192])]).unwrap();
        assert_eq!(inputs(Some(CodeDb::open(db).unwrap())).min_store_mib(), 256);
        // 1 + 64 MiB of slack + 2 * 300 MiB + 128 MiB of headroom, in 256 MiB steps.
        assert_eq!(store_mib_for_cache(65 * MIB, 300 * MIB), 1024);
    }
}
