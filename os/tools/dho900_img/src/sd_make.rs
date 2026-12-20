//! Assemble a replacement **image file** from the owner's stock card backups.
use crate::{bootimg, le32, Result};
use makepad_os_core::store::{StoreSuperblock, STORE_BLOCK_SIZE};
use makepad_os_rk3399_soc::{
    boot_control::{self, BootStrikeRecord, DEFAULT_MAX_STRIKES, KRNL_MAGIC, MKPB_MAGIC},
    dwmmc::{dho900_card::*, ParmTable, SECTOR},
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const IDB_LBA: u64 = 64;
const IDB_END: u64 = 7168;
const SECTOR_BYTES: u64 = SECTOR as u64;
const STOCK_USER_REL: u64 = USERDATA_LBA - PARM_LBA;

pub fn rockchip_rkcrc(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc >> 31 == 1 { (crc << 1) ^ 0x04c1_0db7 } else { crc << 1 };
        }
    }
    crc
}

pub fn encode_parm_block(text: &str) -> Result<Vec<u8>> {
    if text.len() > PARM_READ_BYTES - 12 {
        return Err("PARM exceeds the 8 KiB parameter window".into());
    }
    let mut bytes = Vec::from(*b"PARM");
    bytes.extend((text.len() as u32).to_le_bytes());
    bytes.extend(text.as_bytes());
    bytes.extend(rockchip_rkcrc(text.as_bytes()).to_le_bytes());
    bytes.resize(bytes.len().next_multiple_of(SECTOR), 0);
    Ok(bytes)
}

fn verified_parm(block: &[u8]) -> Result<ParmTable> {
    let table = ParmTable::parse(block, PARM_LBA).map_err(|e| format!("invalid PARM: {e:?}"))?;
    table.verify_dho900().map_err(|e| format!("DHO900 layout: {e:?}"))?;
    boot_control::verify_dho900_for_boot_control(&table).map_err(|e| format!("boot control layout: {e:?}"))?;
    let mut names = std::collections::BTreeSet::new();
    if table.parts.iter().any(|p| !names.insert(&p.name)) {
        return Err("duplicate PARM partition names".into());
    }
    Ok(table)
}

pub fn rewrite_parm_with_makepad(stock: &[u8], makepad_mib: u64) -> Result<Vec<u8>> {
    let table = verified_parm(stock)?;
    if makepad_mib < 2048 {
        return Err("makepad partition requires at least 2048 MiB".into());
    }
    let sectors = makepad_mib.checked_mul(2048).ok_or("makepad size overflow")?;
    let user = USERDATA_LBA
        .checked_add(sectors)
        .filter(|l| *l < u64::from(u32::MAX))
        .ok_or("userdata exceeds SDHC addressing")?;
    if table.find("makepad").is_some()
        || !table.find("userdata").is_some_and(|p| p.lba == USERDATA_LBA && p.sectors.is_none())
    {
        return Err("expected stock growing userdata at 0x00600000".into());
    }
    let text = std::str::from_utf8(&stock[8..8 + le32(stock, 4) as usize]).map_err(|_| "PARM text is not UTF-8")?;
    let (prefix, rest) = text.split_once("mtdparts=").ok_or("missing mtdparts")?;
    let (device, rest) = rest.split_once(':').ok_or("missing mtdparts device")?;
    let stop = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let mut entries = Vec::new();
    for entry in rest[..stop].split(',') {
        if entry.ends_with("(userdata)") || entry.ends_with("(userdata:grow)") {
            entries.push(format!(
                "0x{sectors:08X}@0x{STOCK_USER_REL:08X}(makepad),-@0x{:08X}(userdata:grow)",
                user - PARM_LBA
            ));
        } else {
            entries.push(entry.to_owned());
        }
    }
    let edited = encode_parm_block(&format!("{prefix}mtdparts={device}:{}{}", entries.join(","), &rest[stop..]))?;
    let check = verified_parm(&edited)?;
    for p in table.parts.iter().filter(|p| p.name != "userdata") {
        if check.find(&p.name) != Some(p) {
            return Err(format!("changed stock partition {}", p.name));
        }
    }
    if !check.find("makepad").is_some_and(|p| p.lba == USERDATA_LBA && p.sectors == Some(sectors))
        || !check.find("userdata").is_some_and(|p| p.lba == user && p.sectors.is_none())
    {
        return Err("replacement PARM failed geometry check".into());
    }
    Ok(edited)
}

/// An open input with a bounded byte count, so even a growing input cannot cross its partition.
struct Blob {
    file: File,
    path: PathBuf,
    len: u64,
    lba: u64,
}

impl Blob {
    fn open(paths: &[PathBuf], lba: u64, sectors: u64, required: bool) -> Result<Option<Self>> {
        for path in paths {
            let file = match File::open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            let info = file.metadata().map_err(|e| e.to_string())?;
            if !info.is_file() || info.len() == 0 || info.len().div_ceil(SECTOR_BYTES) > sectors {
                return Err(format!("{}: expected a nonempty regular file fitting {sectors} sectors", path.display()));
            }
            return Ok(Some(Self { file, path: path.clone(), len: info.len(), lba }));
        }
        if required {
            return Err(format!(
                "missing required boot input {}",
                paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" or ")
            ));
        }
        Ok(None)
    }
    fn copy(&mut self, out: &mut File) -> io::Result<()> {
        self.file.rewind()?;
        out.seek(SeekFrom::Start(self.lba * SECTOR_BYTES))?;
        let mut buf = vec![0; 1024 * 1024];
        let mut remaining = self.len;
        while remaining != 0 {
            let count = remaining.min(buf.len() as u64) as usize;
            self.file
                .read_exact(&mut buf[..count])
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())))?;
            if buf[..count].iter().all(|&b| b == 0) {
                out.seek(SeekFrom::Current(count as i64))?;
            } else {
                out.write_all(&buf[..count])?;
            }
            remaining -= count as u64;
        }
        Ok(())
    }
}

fn write_at(file: &mut File, lba: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(lba * SECTOR_BYTES))?;
    file.write_all(data)
}

pub fn build(dir: &Path, recovery: &Path, store: &Path, makepad_mib: u64, out: &Path) -> Result<()> {
    let parameter = dir.join("parameter.bin");
    let stock = std::fs::read(&parameter).map_err(|e| format!("{}: {e}", parameter.display()))?;
    let parm = rewrite_parm_with_makepad(&stock, makepad_mib)?;
    let table = verified_parm(&parm)?;
    let mut blobs = Vec::new();
    let mut boot_sector = [0; SECTOR];
    let idb = Blob::open(&[dir.join("idb.bin"), dir.join("loader1.bin")], IDB_LBA, IDB_END - IDB_LBA, true)?;
    blobs.extend(idb);
    for (name, required, expected_lba) in [
        ("uboot", true, Some(16384)),
        ("trust", true, Some(24576)),
        ("boot", true, Some(BOOT_LBA)),
        ("backup", true, Some(BACKUP_LBA)),
        ("misc", false, Some(MISC_LBA)),
        ("resource", false, Some(40960)),
        ("kernel", false, Some(73728)),
        ("rigol", false, Some(RIGOL_LBA)),
        ("cache", false, None),
        ("system", false, None),
        ("metadata", false, None),
        ("verity_mode", false, None),
        ("baseparamer", false, None),
        ("frp", false, None),
    ] {
        let Some(p) = table.find(name) else {
            if required {
                return Err(format!("missing {name} partition in PARM"));
            }
            continue;
        };
        if expected_lba.is_some_and(|lba| lba != p.lba) {
            return Err(format!("unexpected stock {name} LBA"));
        }
        let mut paths = vec![dir.join(format!("{name}.bin"))];
        if name == "backup" {
            paths.insert(0, dir.join("backup_boot.bin"));
        }
        let sectors = p.sectors.ok_or_else(|| format!("{name} has no fixed size"))?;
        if let Some(mut blob) = Blob::open(&paths, p.lba, sectors, required)? {
            if name == "backup" || name == "boot" {
                let mut sector = [0; SECTOR];
                blob.file.read_exact(&mut sector).map_err(|e| format!("{name} first sector: {e}"))?;
                if name == "backup" && sector[..4] != KRNL_MAGIC {
                    return Err("stock backup lacks KRNL magic".into());
                }
                if name == "boot" {
                    if sector[..4] != KRNL_MAGIC && sector[..4] != MKPB_MAGIC {
                        return Err("unrecognized boot selector".into());
                    }
                    boot_sector = boot_control::make_boot_sector_with_magic(&sector, MKPB_MAGIC);
                }
            }
            blobs.push(blob);
        }
    }
    let rec = std::fs::read(recovery).map_err(|e| format!("{}: {e}", recovery.display()))?;
    let verified = bootimg::verify(&rec)?;
    if rec.len() != verified.total_len {
        return Err("expected the exact page-aligned recovery.img from build-recovery".into());
    }
    let makepad_sectors = makepad_mib * 2048;
    let mut store_blob = Blob::open(&[store.to_owned()], USERDATA_LBA, makepad_sectors, true)?.unwrap();
    let blocks = store_blob.len / STORE_BLOCK_SIZE as u64;
    let mut headers = [0; 2 * STORE_BLOCK_SIZE];
    store_blob.file.read_exact(&mut headers).map_err(|e| format!("read store superblocks: {e}"))?;
    if store_blob.len % STORE_BLOCK_SIZE as u64 != 0
        || !headers
            .chunks_exact(STORE_BLOCK_SIZE)
            .enumerate()
            .any(|(slot, b)| StoreSuperblock::decode(b, slot as u64, blocks).is_some())
    {
        return Err("invalid MKPSTR01 store image".into());
    }
    blobs.push(store_blob);
    if let Ok(destination) = out.canonicalize() {
        for input in blobs.iter().map(|b| b.path.as_path()).chain([parameter.as_path(), recovery]) {
            if input.canonicalize().map_err(|e| format!("{}: {e}", input.display()))? == destination {
                return Err(format!("output would overwrite input {}", input.display()));
            }
        }
    }
    let len = (USERDATA_LBA + makepad_sectors + 2048) * SECTOR_BYTES;
    let record = BootStrikeRecord::initial(DEFAULT_MAX_STRIKES).encode_sector();
    crate::write_image(out, len, false, |file| {
        let mut write = || -> io::Result<()> {
            for b in &mut blobs {
                b.copy(file)?;
            }
            write_at(file, PARM_LBA, &parm)?;
            write_at(file, RECOVERY_LBA, &rec)?;
            write_at(file, MISC_LBA + boot_control::MISC_STRIKE_SLOT_A_REL_SECTOR, &record)?;
            write_at(file, MISC_LBA + boot_control::MISC_STRIKE_SLOT_B_REL_SECTOR, &record)?;
            write_at(file, BOOT_LBA, &boot_sector)
        };
        write().map_err(|e| format!("write replacement image: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rsce, store_img, test_kernel};
    use makepad_os_core::store::{workspace_len, Store};
    use makepad_os_rk3399_soc::{
        dwmmc::{self as mmc, CardInfo, DwMmc, SdBlockDevice},
        mmio::{MockDevice, MockMmio, MockRegs},
    };

    #[test]
    fn rkcrc_matches_known_rockchip_vectors() {
        assert_eq!(rockchip_rkcrc(b""), 0);
        assert_eq!(rockchip_rkcrc(&[1]), 0x04c1_0db7); // polynomial for the last input bit
        assert_eq!(rockchip_rkcrc(b"123456789"), 0x889a_9615);
    }

    /// The read side of the DesignWare FIFO, backed directly by the sparse output file.
    struct ImageCard {
        file: File,
        remaining: u32,
    }
    impl MockDevice for ImageCard {
        fn read(&mut self, r: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr {
                mmc::STATUS => Some(self.remaining.min(128) << 17),
                mmc::DATA => {
                    let mut word = [0; 4];
                    self.file.read_exact(&mut word).unwrap();
                    self.remaining -= 1;
                    Some(u32::from_le_bytes(word))
                }
                mmc::RINTSTS => Some(r.get(addr) | if self.remaining != 0 { mmc::INT_RXDR } else { mmc::INT_DTO }),
                _ => None,
            }
        }
        fn write(&mut self, r: &mut MockRegs, addr: u64, v: u32) -> bool {
            match addr {
                mmc::CTRL => r.set(addr, v & !mmc::CTRL_FIFO_RESET),
                mmc::RINTSTS => r.set(addr, r.get(addr) & !v),
                mmc::CMD => {
                    assert!(matches!(v & 63, 17 | 18));
                    self.file.seek(SeekFrom::Start(u64::from(r.get(mmc::CMDARG)) * 512)).unwrap();
                    self.remaining = r.get(mmc::BYTCNT) / 4;
                    r.set(addr, v & !mmc::CMD_START);
                    r.set(mmc::RINTSTS, mmc::INT_CMD_DONE);
                }
                _ => return false,
            }
            true
        }
    }

    #[test]
    fn replacement_sd_image_passes_verify_dho900_and_mounts_makepad_partition() {
        let dir = std::env::temp_dir().join(format!(
            "dho-sd-roundtrip-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let stock = concat!(
            "CMDLINE: mtdparts=sd:",
            "0x2000@0(parameter),0x2000@0x2000(uboot),0x2000@0x4000(trust),0x2000@0x6000(misc),",
            "0x8000@0x8000(resource),0xc000@0x10000(kernel),0x10000@0x1c000(boot),0x20000@0x2c000(recovery),",
            "0x38000@0x4c000(backup),0xfa000@0x4ce440(rigol),-@0x00600000(userdata)\r\n"
        );
        let mut sector = [0x6a; 512];
        sector[..4].copy_from_slice(b"KRNL");
        let put = |name: &str, data: &[u8]| std::fs::write(dir.join(name), data).unwrap();
        put("parameter.bin", &encode_parm_block(stock).unwrap());
        put("boot.bin", &sector);
        put("backup.bin", &sector);
        put("uboot.bin", &[0x33; 512]);
        put("trust.bin", &[0x44; 512]);
        put("rigol.bin", &[0x55; 512]);
        let recovery = bootimg::build(&bootimg::BootParts {
            kernel: test_kernel(128),
            second: rsce::build_dtb(&[0xd0, 0x0d, 0xfe, 0xed]).unwrap(),
            ..Default::default()
        })
        .unwrap();
        put("recovery.img", &recovery);
        let (store, _) = store_img::build_with_kv(64, &[], &[], &[("hello".into(), b"world".to_vec())]).unwrap();
        put("store.img", &store);
        let out = dir.join("replacement.img");
        let build_image = || build(&dir, &dir.join("recovery.img"), &dir.join("store.img"), 2048, &out);
        assert!(build_image().unwrap_err().contains("idb.bin"));
        assert!(!out.exists());
        put("loader1.bin", &[0x22; 512]);
        build_image().unwrap();
        let mut file = File::open(&out).unwrap();
        let mut read = |lba: u64, len: usize| {
            let mut buf = vec![0; len];
            file.seek(SeekFrom::Start(lba * 512)).unwrap();
            file.read_exact(&mut buf).unwrap();
            buf
        };
        let parm = read(PARM_LBA, PARM_READ_BYTES);
        let n = le32(&parm, 4) as usize;
        assert_eq!(le32(&parm, 8 + n), rockchip_rkcrc(&parm[8..8 + n]));
        assert_eq!(verified_parm(&parm).unwrap().find("userdata").unwrap().lba, USERDATA_LBA + 2048 * 2048);
        for (lba, marker) in [(64, 0x22), (16384, 0x33), (24576, 0x44), (RIGOL_LBA, 0x55)] {
            assert_eq!(read(lba, 512), [marker; 512]);
        }
        assert_eq!(read(BOOT_LBA, 512), boot_control::make_boot_sector_with_magic(&sector, MKPB_MAGIC));
        assert_eq!(read(BACKUP_LBA, 512), sector);
        assert_eq!(read(RECOVERY_LBA, recovery.len()), recovery);
        let initial = BootStrikeRecord::initial(3);
        for rel in [128, 136] {
            assert_eq!(
                BootStrikeRecord::decode_sector(&read(MISC_LBA + rel, 512)).unwrap().encode_sector(),
                initial.encode_sector()
            );
        }
        let sectors = file.metadata().unwrap().len() / 512;
        let mut host = DwMmc::new(MockMmio::with_device(ImageCard { file, remaining: 0 }), 0, 50_000_000);
        host.card = Some(CardInfo { high_capacity: true, sectors, ..Default::default() });
        let table = host.read_parm_table().unwrap();
        table.verify_dho900().unwrap();
        boot_control::verify_dho900_for_boot_control(&table).unwrap();
        let disk = SdBlockDevice::open(host, &table, "makepad", true).unwrap();
        assert!(disk.is_writable());
        let mut workspace = vec![0; workspace_len(64)];
        let mut mounted = Store::mount(disk, &mut workspace).unwrap();
        let mut buf = [0; 5];
        assert_eq!(mounted.get_kv(b"hello", &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"world");
        drop(mounted);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
