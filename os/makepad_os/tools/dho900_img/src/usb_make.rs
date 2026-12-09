//! A sparse two-partition image for the front USB-A port.
use crate::{image, lz4_pack::sha256_hex, put_le32, store_img, Result};
use makepad_os_core::{
    arm64::parse_ota_key,
    gpt::{self, GptEntry, LbaWrite, NsGeometry},
    hal::HalError,
    ota::Sha256,
    store::{BlockDevice, STORE_BLOCK_SIZE},
};
use makepad_os_rk3399_soc::boot_control::{BASIC_DATA_TYPE_GUID, DHO900_USB_STORE_TYPE_GUID};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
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
}

struct GptFile<'a>(&'a mut File);
impl LbaWrite for GptFile<'_> {
    fn write(&mut self, lba: u64, bytes: &[u8]) -> std::result::Result<(), HalError> {
        self.0.seek(SeekFrom::Start(lba * SECTOR)).and_then(|_| self.0.write_all(bytes)).map_err(|_| HalError::Io)
    }
}

struct Partition<'a> {
    file: &'a mut File,
    blocks: u64,
}
impl Partition<'_> {
    fn seek(&mut self, block: u64, len: usize) -> std::result::Result<(), HalError> {
        let count = (len / STORE_BLOCK_SIZE) as u64;
        if len % STORE_BLOCK_SIZE != 0 || block.checked_add(count).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        self.file
            .seek(SeekFrom::Start(STORE_LBA * SECTOR + block * STORE_BLOCK_SIZE as u64))
            .map(|_| ())
            .map_err(|_| HalError::Io)
    }
}
impl BlockDevice for Partition<'_> {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, block: u64, bytes: &mut [u8]) -> std::result::Result<(), HalError> {
        self.seek(block, bytes.len())?;
        self.file.read_exact(bytes).map_err(|_| HalError::Io)
    }
    fn write_blocks(&mut self, block: u64, bytes: &[u8]) -> std::result::Result<(), HalError> {
        self.seek(block, bytes.len())?;
        self.file.write_all(bytes).map_err(|_| HalError::Io)
    }
    fn flush(&mut self) -> std::result::Result<(), HalError> {
        self.file.flush().map_err(|_| HalError::Io)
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

pub fn build(out: &Path, inputs: UsbInputs) -> Result<()> {
    let UsbInputs { store_mib, jit_elf, std_bundle, git_pack, commercial_pack, kernel, ota_key, compress_jit } = inputs;
    if store_mib < 4 {
        return Err("store must be at least 4 MiB".into());
    }
    let disk_len = store_mib.checked_add(38).and_then(|m| m.checked_mul(MIB)).ok_or("USB image size overflow")?;
    let blocks = store_mib * 256;
    let jit = store_img::maybe_compress_jit(jit_elf, compress_jit)?;
    let mut version = format!(
        "MakepadOS DHO USB image 1\r\nstore_mib={store_mib}\r\n/sys/makepad-jit.elf sha256={}\r\n",
        sha256_hex(&jit)
    );
    let mut kv = vec![("/sys/makepad-jit.elf".into(), jit)];
    if let Some(kernel) = kernel {
        let kernel = image::load_kernel(kernel)?;
        image::verify_image(&kernel)?;
        let digest = sha256_hex(&kernel);
        version.push_str(&format!("/boot/kernel.Image sha256={digest}\r\n"));
        kv.push(("/boot/kernel.Image".into(), kernel));
        kv.push(("/boot/kernel.sha256".into(), digest.into_bytes()));
    }
    // An image that carries the OTA key is readable by its owner only (0600 on Unix).
    let ota_key_set = ota_key.is_some();
    if let Some(key) = ota_key {
        kv.push(("/sys/ota_key".into(), parse_ota_key(&key).ok_or("invalid 64-hex OTA key")?.to_vec()));
    }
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
        fat32(file, &version, crate::le32(&disk_id, 0)).map_err(|e| format!("write FAT32: {e}"))?;
        store_img::populate_store(
            Partition { file, blocks },
            Some(std_bundle),
            &[],
            &kv,
            Some(git_pack),
            commercial_pack,
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{le32, test_kernel};
    use makepad_os_core::{
        gpt::GptHeader,
        lz4_boot,
        store::{
            workspace_len, Bundle, GitPackExtentHeader, Store, STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_STD_BUNDLE,
        },
    };

    #[test]
    fn usb_image_roundtrips_gpt_fat32_and_lz4_store() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("dho-usb-roundtrip-{}.img", std::process::id()));
        let jit = b"\x7fELF\r\n\0\xff".repeat(300);
        let kernel = test_kernel(4096);
        let std = store_img::encode_std_bundle(&[("core/lib.rs".into(), vec![3; 777])]).unwrap();
        let h = GitPackExtentHeader::new([1; 20], [2; 20], 0, 32, 1072, "refs/heads/work").unwrap();
        let mut pack = vec![0; h.total_len().unwrap() as usize];
        h.encode(&mut pack).unwrap();
        build(
            &path,
            UsbInputs {
                store_mib: 16,
                jit_elf: jit.clone(),
                std_bundle: std.clone(),
                git_pack: pack.clone(),
                commercial_pack: None,
                kernel: Some(kernel.clone()),
                ota_key: None,
                compress_jit: true,
            },
        )
        .unwrap();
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
        let manifest = format!("MakepadOS DHO USB image 1\r\nstore_mib=16\r\n/sys/makepad-jit.elf sha256={}\r\n/boot/kernel.Image sha256={}\r\n",
            sha256_hex(&store_img::maybe_compress_jit(jit.clone(),true).unwrap()), sha256_hex(&kernel));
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
        let mut store = Store::mount(Partition { file: &mut file, blocks }, &mut ws).unwrap();
        let mut buf = vec![0; 4096];
        let n = store.get_kv(b"/sys/makepad-jit.elf", &mut buf).unwrap();
        assert_eq!(&buf[..8], b"MKPLZ401");
        let mut decoded = vec![0; jit.len()];
        lz4_boot::decompress_image(&buf[..n], &mut decoded, jit.len() as u64).unwrap();
        assert_eq!(decoded, jit);
        let n = store.get_kv(b"/boot/kernel.Image", &mut buf).unwrap();
        assert_eq!(&buf[..n], kernel);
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
}
