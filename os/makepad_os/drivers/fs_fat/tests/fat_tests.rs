use fs_common::cache::{BlockCache, MemBlockReader};
use fs_common::{BlockReader, FileKind, FsError, FsKind, ReadOnlyFs};
use fs_fat::FatFs;
use std::{cell::Cell, collections::BTreeMap, rc::Rc};

const SECTOR: usize = 512;

fn put16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn boot(spc: u8, reserved: u16, copies: u8, entries: u16, total: u32, fat_len: u16) -> [u8; 512] {
    let mut b = [0; 512];
    b[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    b[3..11].copy_from_slice(b"MSDOS5.0");
    put16(&mut b, 11, 512);
    b[13] = spc;
    put16(&mut b, 14, reserved);
    b[16] = copies;
    put16(&mut b, 17, entries);
    if total < 65536 {
        put16(&mut b, 19, total as u16);
    } else {
        put32(&mut b, 32, total);
    }
    b[21] = 0xf8;
    put16(&mut b, 22, fat_len);
    b[510..].copy_from_slice(&[0x55, 0xaa]);
    b
}
fn short(name: &[u8; 11], attr: u8, first: u32, size: u32) -> [u8; 32] {
    let mut b = [0; 32];
    b[..11].copy_from_slice(name);
    b[11] = attr;
    put16(&mut b, 26, first as u16);
    put16(&mut b, 20, (first >> 16) as u16);
    put32(&mut b, 28, size);
    put16(&mut b, 24, (46 << 9) | 33);
    b
}
fn store(b: &mut [u8], at: usize, slot: &[u8]) {
    b[at..at + slot.len()].copy_from_slice(slot);
}
fn set12(b: &mut [u8], cluster: usize, value: u16) {
    let off = cluster * 3 / 2;
    let word = u16::from_le_bytes([b[off], b[off + 1]]);
    put16(
        b,
        off,
        if cluster % 2 == 0 {
            (word & 0xf000) | value
        } else {
            (word & 15) | (value << 4)
        },
    );
}
fn mount(b: Vec<u8>) -> Result<FatFs<MemBlockReader>, FsError> {
    FatFs::mount(BlockCache::new(MemBlockReader::new(b, 512)?, 65536)?)
}

#[test]
fn fat12_split_sector_chain_and_root_dir_ok() {
    let mut img = vec![0; 2880 * SECTOR];
    let mut b = boot(1, 1, 2, 224, 2880, 9);
    b[21] = 0xf0;
    put16(&mut b, 24, 18);
    put16(&mut b, 26, 2);
    store(&mut img, 0, &b);
    let mut fat = [0; 9 * SECTOR];
    fat[..3].copy_from_slice(&[0xf0, 0xff, 0xff]);
    set12(&mut fat, 341, 42);
    set12(&mut fat, 42, 0xfff);
    set12(&mut fat, 2, 0xfff);
    store(&mut img, SECTOR, &fat);
    store(&mut img, 10 * SECTOR, &fat);
    let root = 19 * SECTOR;
    store(&mut img, root, &short(b"PHOTOS     ", 0x10, 2, 0));
    let dir = 33 * SECTOR;
    let mut file = short(b"FRAME   BIN", 0x20, 341, 700);
    file[12] = 0x18;
    put16(&mut file, 20, 0xabcd); // FAT12 ignores the OS/2 EA index.
    store(&mut img, dir, &short(b".          ", 0x10, 2, 0));
    store(&mut img, dir + 32, &file);
    let expected: Vec<_> = (0..700).map(|i| (i % 251) as u8).collect();
    store(&mut img, (33 + 339) * SECTOR, &expected[..512]);
    store(&mut img, (33 + 40) * SECTOR, &expected[512..]);
    let mut fs = mount(img).unwrap();
    assert_eq!(fs.kind(), FsKind::Fat12);
    let photos = fs.lookup(fs.root_ino(), "Photos").unwrap();
    let mut entries = Vec::new();
    assert_eq!(
        fs.read_dir(photos.ino, 0, 8, &mut entries).unwrap(),
        u64::MAX
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "frame.bin");
    let file = fs.stat(entries[0].ino).unwrap();
    assert_eq!((file.size, file.mtime_sec), (700, 1_767_225_600));
    let handle = fs.open_file(file.ino).unwrap();
    let mut out = vec![0; 710];
    assert_eq!(fs.read_file(handle, 0, &mut out).unwrap(), 700);
    assert_eq!(&out[..700], expected);
    assert_eq!(fs.read_file(handle, 508, &mut out[..8]).unwrap(), 8);
    assert_eq!(&out[..8], &expected[508..516]);
    fs.close_file(handle);
    assert_eq!(fs.read_file(handle, 0, &mut out), Err(FsError::InvalidArg));
}

fn lfn(name: &str, alias: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut units: Vec<_> = name.encode_utf16().collect();
    if units.len() % 13 != 0 {
        units.push(0);
        units.resize(units.len().div_ceil(13) * 13, 0xffff);
    }
    let checksum = alias
        .iter()
        .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b));
    let mut slots: Vec<_> = units
        .chunks_exact(13)
        .enumerate()
        .map(|(i, part)| {
            let mut s = [0; 32];
            s[0] = i as u8 + 1;
            s[11] = 15;
            s[13] = checksum;
            for (off, &u) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .into_iter()
                .zip(part)
            {
                put16(&mut s, off, u);
            }
            s
        })
        .collect();
    slots.last_mut().unwrap()[0] |= 0x40;
    slots.reverse();
    slots
}

#[test]
fn fat16_vfat_lfn_unicode_and_checksum_ok() {
    let mut img = vec![0; 8192 * 512];
    store(&mut img, 0, &boot(1, 1, 1, 64, 8192, 32));
    for (c, v) in [(0, 0xfff8), (1, 0xffff), (2, 0xffff), (3, 0xffff)] {
        put16(&mut img, 512 + c * 2, v);
    }
    let root = 33 * 512;
    let data = 37 * 512;
    let name = "波形資料 from a long acquisition 🚀 0123456789 ABCDEF.bin";
    let alias = b"CAPTUR~1BIN";
    store(&mut img, root, &short(b"SCOPE      ", 8, 0, 0));
    store(&mut img, root + 32, &short(b"RECORDS    ", 0x10, 2, 0));
    let mut deleted = short(b"DELETED BIN", 32, 0, 0);
    deleted[0] = 0xe5;
    let mut slots = vec![deleted];
    slots.extend(lfn(name, alias));
    slots.push(short(alias, 32, 3, 11));
    let mut bad = lfn("Should not be exposed.txt", b"FALLBACKTXT");
    for s in &mut bad {
        s[13] ^= 0x80;
    }
    slots.extend(bad);
    slots.push(short(b"FALLBACKTXT", 32, 0, 0));
    for (i, s) in slots.iter().enumerate() {
        store(&mut img, data + i * 32, s);
    }
    store(&mut img, data + 512, b"acquisition");
    let mut fs = mount(img).unwrap();
    assert_eq!(fs.kind(), FsKind::Fat16);
    let mut out = Vec::new();
    fs.read_dir(1, 0, 10, &mut out).unwrap();
    assert_eq!(out.len(), 1);
    let dir = out[0].ino;
    assert_eq!(fs.statfs().unwrap().label, "SCOPE");
    out.clear();
    let cursor = fs.read_dir(dir, 0, 1, &mut out).unwrap();
    assert_eq!(fs.read_dir(dir, cursor, 10, &mut out).unwrap(), u64::MAX);
    assert_eq!(
        out.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        [name, "FALLBACK.TXT"]
    );
    assert_eq!(
        fs.lookup(dir, "Should not be exposed.txt"),
        Err(FsError::NotFound)
    );
    let file = fs.lookup(dir, name).unwrap();
    assert_eq!(fs.lookup(dir, "captur~1.bin").unwrap(), file);
    let h = fs.open_file(file.ino).unwrap();
    let mut bytes = [0; 11];
    assert_eq!(fs.read_file(h, 0, &mut bytes).unwrap(), 11);
    assert_eq!(&bytes, b"acquisition");
}

struct SparseFat32 {
    pages: BTreeMap<u64, [u8; 512]>,
    calls: Rc<Cell<usize>>,
}
const HEAP: u64 = 552;
const SECTORS: u64 = HEAP + 65_536 * 8;
impl BlockReader for SparseFat32 {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        SECTORS
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.len() % 512 != 0 || lba + buf.len() as u64 / 512 > SECTORS {
            return Err(FsError::InvalidArg);
        }
        if (32..HEAP).contains(&lba) {
            self.calls.set(self.calls.get() + 1);
        }
        for (i, b) in buf.chunks_exact_mut(512).enumerate() {
            if let Some(page) = self.pages.get(&(lba + i as u64)) {
                b.copy_from_slice(page);
            } else {
                b.fill(0);
            }
        }
        Ok(())
    }
}
#[test]
fn fat32_multi_cluster_seek_and_fsinfo_ok() {
    let calls = Rc::new(Cell::new(0));
    let mut disk = SparseFat32 {
        pages: BTreeMap::new(),
        calls: calls.clone(),
    };
    let mut b = boot(8, 32, 1, 0, SECTORS as u32, 0);
    put32(&mut b, 36, 520);
    put32(&mut b, 44, 2);
    put16(&mut b, 48, 1);
    disk.pages.insert(0, b);
    let info = disk.pages.entry(1).or_insert([0; 512]);
    put32(info, 0, 0x4161_5252);
    put32(info, 484, 0x6141_7272);
    put32(info, 488, 65536 - 66);
    put32(info, 508, 0xaa55_0000);
    let mut links = vec![(0, 0x0fff_fff8), (1, 0x0fff_ffff), (2, 4), (4, 0x0fff_ffff)];
    let file_cluster = |i: u32| 3 + i * 1024;
    for i in 0..64 {
        let c = file_cluster(i);
        links.push((
            c,
            if i == 63 {
                0x0fff_ffff
            } else {
                0xa000_0000 | file_cluster(i + 1)
            },
        ));
        for n in 0..8 {
            disk.pages
                .insert(HEAP + u64::from(c - 2) * 8 + n, [i as u8; 512]);
        }
    }
    for (c, v) in links {
        let offset = c as usize * 4;
        put32(
            disk.pages
                .entry(32 + offset as u64 / 512)
                .or_insert([0; 512]),
            offset % 512,
            v,
        );
    }
    for n in 0..8 {
        disk.pages.insert(HEAP + n, [0xe5; 512]);
    }
    store(
        disk.pages.entry(HEAP + 16).or_insert([0; 512]),
        0,
        &short(b"TRACE   DAT", 32, file_cluster(0), 64 * 4096),
    );
    let mut fs = FatFs::mount(BlockCache::new(disk, 65536).unwrap()).unwrap();
    assert_eq!(fs.kind(), FsKind::Fat32);
    let st = fs.lookup(1, "tRaCe.Dat").unwrap();
    assert_eq!(st.size, 262144);
    let before_statfs = calls.get();
    assert_eq!(fs.statfs().unwrap().free_blocks, 65536 - 66);
    assert!(
        calls.get() - before_statfs <= 1,
        "FSInfo should avoid a free-space FAT scan"
    );
    let h = fs.open_file(st.ino).unwrap();
    calls.set(0);
    let mut out = [0; 4096];
    for i in 0..64 {
        assert_eq!(fs.read_file(h, i * 4096, &mut out).unwrap(), 4096);
        assert!(out.iter().all(|&b| b == i as u8));
    }
    // Each FAT link lands in a different cache page. Rewalking the prefix for
    // every read would thrash this 16-page cache and exceed the linear bound.
    assert!(
        (48..=3 * 64).contains(&calls.get()),
        "{} FAT page reads",
        calls.get()
    );
    for off in [121_134, 4090, 258_044, 0, 163_837] {
        assert_eq!(fs.read_file(h, off, &mut out[..20]).unwrap(), 20);
        for (n, &b) in out[..20].iter().enumerate() {
            assert_eq!(b, ((off + n as u64) / 4096) as u8);
        }
    }
}

fn tiny() -> Vec<u8> {
    let mut img = vec![0; 65536];
    store(&mut img, 0, &boot(1, 1, 1, 16, 128, 1));
    store(&mut img, 512, &[0xf8, 0xff, 0xff]);
    set12(&mut img[512..], 2, 0xfff);
    store(&mut img, 1024, &short(b"FILE    BIN", 32, 2, 512));
    img
}

#[test]
fn fat_hostile_corrupt_fuzz_regressions() {
    for chain in [&[(2, 2)][..], &[(2, 3), (3, 4), (4, 2)], &[(2, 0xfff)]] {
        let mut img = tiny();
        for &(c, v) in chain {
            set12(&mut img[512..], c, v);
        }
        put32(&mut img, 1024 + 28, 4096);
        let mut fs = mount(img).unwrap();
        let st = fs.lookup(1, "file.bin").unwrap();
        let h = fs.open_file(st.ino).unwrap();
        assert_eq!(fs.read_file(h, 0, &mut [0; 4096]), Err(FsError::Corrupt));
    }
    let mut img = tiny();
    set12(&mut img[512..], 2, 2);
    store(&mut img, 1024, &short(b"SUBDIR     ", 0x10, 2, 0));
    img[1536..2048].fill(0xe5);
    let mut fs = mount(img).unwrap();
    let sub = fs.lookup(1, "subdir").unwrap();
    assert_eq!(
        fs.read_dir(sub.ino, 0, 20, &mut vec![]),
        Err(FsError::Corrupt)
    );
    for (bps, spc) in [(0, 1), (333, 1), (512, 0), (512, 3)] {
        let mut img = tiny();
        put16(&mut img, 11, bps);
        img[13] = spc;
        assert!(matches!(mount(img), Err(FsError::Corrupt)));
    }
    for seq in [0xff, 3] {
        let mut img = tiny();
        let mut slots = lfn("orphan long name.txt", b"SHORT   TXT");
        slots[1][0] = seq;
        slots.push(short(b"SHORT   TXT", 32, 2, 512));
        for (i, s) in slots.iter().enumerate() {
            store(&mut img, 1024 + i * 32, s);
        }
        let mut fs = mount(img).unwrap();
        let mut out = vec![];
        fs.read_dir(1, 0, 20, &mut out).unwrap();
        assert_eq!(out[0].name, "SHORT.TXT");
    }
    let mut state = 0x6327_d13bu32;
    for seed in 0..256 {
        let mut img = tiny();
        for i in 0..16 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let area = [0, 512, 1024, 1536][(seed + i) % 4];
            img[area + (state as usize % 512)] ^= (state >> 24) as u8;
        }
        if let Ok(mut fs) = mount(img) {
            let mut out = vec![];
            let _ = fs.read_dir(1, 0, 32, &mut out);
            for e in out {
                if e.kind == FileKind::Regular {
                    if let Ok(h) = fs.open_file(e.ino) {
                        let _ = fs.read_file(h, 511, &mut [0; 1024]);
                    }
                }
            }
            let _ = fs.statfs();
        }
    }
}

#[test]
fn sandbox_source_scan_clean() {
    use makepad_os_core::driver::{
        parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy,
    };
    let manifest =
        parse_driver_manifest(include_str!("../driver.toml"), "/drivers/fs_fat").unwrap();
    assert!(manifest.is_fs_driver());
    let mut pending = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut sources = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                sources.push((
                    path.to_string_lossy().into_owned(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
    }
    assert!(sources
        .iter()
        .any(|(path, _)| path.ends_with("driver_entry.rs")));
    let files: Vec<_> = sources
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    assert_eq!(
        verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &files),
        Ok(DriverExecutionMode::SandboxedSafe)
    );
}
