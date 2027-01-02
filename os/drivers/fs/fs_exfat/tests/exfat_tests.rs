use fs_common::{
    cache::BlockCache, BlockReader, BlockWriter, FsError, FsKind, ReadOnlyFs, ReadWriteFs, Rename,
};
use fs_exfat::ExFatFs;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

type Slot = [u8; 32];
const LONG: &str = "Äcquisition 波形 🚀 with a long Unicode name.bin";
const FOUR_GIB: u64 = 1 << 32;
const FIVE_GIB: u64 = 5 << 30;
const VALID: u64 = FOUR_GIB + 8192;

fn put16(b: &mut [u8], at: usize, n: u16) {
    b[at..at + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, n: u32) {
    b[at..at + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}

#[derive(Clone)]
struct Image {
    pages: BTreeMap<u64, [u8; 512]>,
    clusters: u32,
    spc: u64,
    heap: u64,
    reads: Rc<RefCell<Vec<(u64, u64)>>>,
    pattern_start: Option<u64>,
}

fn pattern(pos: u64) -> u8 {
    ((pos % 251) ^ (pos >> 32) ^ 0xbd) as u8
}

impl BlockReader for Image {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        self.heap + u64::from(self.clusters) * self.spc
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let end = lba + buf.len() as u64 / 512;
        if buf.len() % 512 != 0 || end > self.sector_count() {
            return Err(FsError::InvalidArg);
        }
        self.reads.borrow_mut().push((lba, end));
        for (i, p) in buf.chunks_exact_mut(512).enumerate() {
            let at = lba + i as u64;
            if let Some(page) = self.pages.get(&at) {
                p.copy_from_slice(page);
            } else if let Some(start) = self.pattern_start.filter(|&s| at >= s) {
                for (j, b) in p.iter_mut().enumerate() {
                    *b = pattern((at - start) * 512 + j as u64);
                }
            } else {
                p.fill(0);
            }
        }
        Ok(())
    }
}

impl BlockWriter for Image {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        if buf.len() % 512 != 0 || lba + buf.len() as u64 / 512 > self.sector_count() {
            return Err(FsError::InvalidArg);
        }
        self.write(lba * 512, buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), FsError> {
        Ok(())
    }
}

impl Image {
    fn new(clusters: u32, spc: u64) -> Self {
        let fat_len = ((u64::from(clusters) + 2) * 4).div_ceil(512);
        let heap = (24 + fat_len).div_ceil(8) * 8;
        let mut disk = Self {
            pages: BTreeMap::new(),
            clusters,
            spc,
            heap,
            reads: Rc::new(RefCell::new(Vec::new())),
            pattern_start: None,
        };
        let mut boot = vec![0; 12 * 512];
        boot[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        boot[3..11].copy_from_slice(b"EXFAT   ");
        put64(&mut boot, 72, disk.sector_count());
        put32(&mut boot, 80, 24);
        put32(&mut boot, 84, fat_len as u32);
        put32(&mut boot, 88, heap as u32);
        put32(&mut boot, 92, clusters);
        put32(&mut boot, 96, 2);
        put32(&mut boot, 100, 0x12456789);
        put16(&mut boot, 104, 0x100);
        boot[108] = 9;
        boot[109] = spc.trailing_zeros() as u8;
        boot[110] = 1;
        boot[111] = 0x80;
        boot[112] = 0xff;
        boot[510..512].copy_from_slice(&[0x55, 0xaa]);
        for sector in 1..=8 {
            put32(&mut boot, sector * 512 + 508, 0xaa55_0000);
        }
        let mut sum = 0u32;
        for (i, &b) in boot[..11 * 512].iter().enumerate() {
            if i != 106 && i != 107 && i != 112 {
                sum = sum.rotate_right(1).wrapping_add(u32::from(b));
            }
        }
        for word in boot[11 * 512..].chunks_exact_mut(4) {
            word.copy_from_slice(&sum.to_le_bytes());
        }
        disk.write(0, &boot);
        disk.write(12 * 512, &boot);
        disk.fat(0, 0xffff_fff8);
        disk.fat(1, u32::MAX);
        disk.fat(2, u32::MAX);
        let table = upcase_table();
        let mut up = system(0x82, 3, table.len() as u64);
        put32(
            &mut up,
            4,
            table
                .iter()
                .fold(0u32, |s, b| s.rotate_right(1).wrapping_add(u32::from(*b))),
        );
        let bitmap_len = u64::from(clusters).div_ceil(8);
        let bitmap_clusters = bitmap_len.div_ceil(spc * 512) as u32;
        disk.slot(2, 0, &up);
        disk.slot(2, 1, &system(0x81, 4, bitmap_len));
        let mut label = [0; 32];
        label[0] = 0x83;
        label[1] = 5;
        for (i, u) in "Scope".encode_utf16().enumerate() {
            put16(&mut label, 2 + i * 2, u);
        }
        disk.slot(2, 2, &label);
        disk.fat(3, u32::MAX);
        disk.write(disk.addr(3), &table);
        let mut bitmap = vec![0; bitmap_len as usize];
        for c in 2..4 + bitmap_clusters {
            bitmap[(c as usize - 2) / 8] |= 1 << ((c - 2) % 8);
        }
        for i in 0..bitmap_clusters {
            disk.fat(
                4 + i,
                if i + 1 == bitmap_clusters {
                    u32::MAX
                } else {
                    5 + i
                },
            );
        }
        disk.write(disk.addr(4), &bitmap);
        disk
    }
    fn addr(&self, cluster: u32) -> u64 {
        (self.heap + u64::from(cluster - 2) * self.spc) * 512
    }
    fn fat(&mut self, c: u32, value: u32) {
        self.write(24 * 512 + u64::from(c) * 4, &value.to_le_bytes());
    }
    fn slot(&mut self, c: u32, i: usize, s: &Slot) {
        self.write(self.addr(c) + i as u64 * 32, s);
    }
    fn write(&mut self, mut at: u64, mut src: &[u8]) {
        while !src.is_empty() {
            let off = at as usize % 512;
            let n = src.len().min(512 - off);
            self.pages.entry(at / 512).or_insert([0; 512])[off..off + n].copy_from_slice(&src[..n]);
            src = &src[n..];
            at += n as u64;
        }
    }
    fn mark(&mut self, first: u32, last: u32) {
        let bitmap = self.addr(4);
        for c in first..=last {
            let bit = c - 2;
            let at = bitmap + u64::from(bit / 8);
            self.pages.entry(at / 512).or_insert([0; 512])[at as usize % 512] |= 1 << (bit % 8);
        }
    }
    fn mount(self) -> Result<ExFatFs<Self>, FsError> {
        ExFatFs::mount(BlockCache::new(self, 65536)?)
    }
}

fn upcase_table() -> Vec<u8> {
    let mut words = vec![0xffff, 97];
    words.extend(65..=90);
    words.extend([0xffff, 228 - 123, 196, 0xffff, u16::MAX - 228]);
    words.into_iter().flat_map(u16::to_le_bytes).collect()
}

fn system(kind: u8, first: u32, len: u64) -> Slot {
    let mut slot = [0; 32];
    slot[0] = kind;
    put32(&mut slot, 20, first);
    put64(&mut slot, 24, len);
    slot
}
fn sign_set(slots: &mut [Slot]) {
    let mut sum = 0u16;
    for (i, &b) in slots.iter().flatten().enumerate() {
        if i != 2 && i != 3 {
            sum = sum.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    put16(&mut slots[0], 2, sum);
}
fn file(name: &str, first: u32, size: u64, valid: u64, contiguous: bool, dir: bool) -> Vec<Slot> {
    let units: Vec<_> = name.encode_utf16().collect();
    let mut slots = vec![[0; 32]; 2 + units.len().div_ceil(15)];
    slots[0][0] = 0x85;
    slots[0][1] = (slots.len() - 1) as u8;
    slots[0][4] = if dir { 0x10 } else { 0x20 };
    // Local midnight one hour behind UTC. Both odd-second increments are present.
    for off in [10, 14, 18] {
        put16(&mut slots[0], off, (46 << 9) | 33);
    }
    slots[0][20..25].copy_from_slice(&[100, 100, 0xfc, 0xfc, 0xfc]);
    let stream = &mut slots[1];
    stream[0] = 0xc0;
    stream[1] = 1 | if contiguous { 2 } else { 0 };
    stream[3] = units.len() as u8;
    let mut hash = 0u16;
    for u in &units {
        let upper = match *u {
            97..=122 => *u - 32,
            228 => 196,
            _ => *u,
        };
        for b in upper.to_le_bytes() {
            hash = hash.rotate_right(1).wrapping_add(u16::from(b));
        }
    }
    put16(stream, 4, hash);
    put64(stream, 8, valid);
    put32(stream, 20, first);
    put64(stream, 24, size);
    for (dest, part) in slots[2..].iter_mut().zip(units.chunks(15)) {
        dest[0] = 0xc1;
        for (i, &u) in part.iter().enumerate() {
            put16(dest, 2 + i * 2, u);
        }
    }
    sign_set(&mut slots);
    slots
}

fn small() -> Image {
    let mut disk = Image::new(2048, 1);
    // Primary in the last slot of cluster 2, stream and names in cluster 17.
    disk.fat(2, 17);
    disk.fat(17, u32::MAX);
    for i in 3..15 {
        let mut s = [0; 32];
        s[0] = 0x05;
        disk.slot(2, i, &s);
    }
    let long = file(LONG, 7, 700, 700, true, false);
    disk.slot(2, 15, &long[0]);
    let mut slots = long[1..].to_vec();
    slots.extend(file("Records", 12, 512, 512, true, true));
    for (i, s) in slots.iter().enumerate() {
        disk.slot(17, i, s);
    }
    for (i, s) in file("fragment.bin", 11, 900, 900, false, false)
        .iter()
        .enumerate()
    {
        disk.slot(12, i, s);
    }
    disk.fat(11, 9);
    disk.fat(9, u32::MAX);
    disk.write(disk.addr(7), &[0x6a; 700]);
    disk.write(disk.addr(11), &[0x11; 512]);
    disk.write(disk.addr(9), &[0x99; 388]);
    for c in [7, 8, 9, 11, 12, 17] {
        disk.mark(c, c);
    }
    disk
}

#[test]
fn exfat_nofatchain_and_fatchain_and_upcase_ok() {
    let disk = small();
    let mut fs = disk.clone().mount().unwrap();
    assert_eq!(fs.kind(), FsKind::ExFat);
    let st = fs.lookup(1, &LONG.to_lowercase()).unwrap();
    assert_eq!(st.ino, disk.addr(2) + 480);
    assert_eq!(st.size, 700);
    assert_eq!(st.mtime_sec, 1_767_225_600 + 3601);
    // Simulate a cold inode-cache lookup of the straddling set.
    assert_eq!(disk.clone().mount().unwrap().stat(st.ino).unwrap(), st);
    let h = fs.open_file(st.ino).unwrap();
    let mut out = [0; 900];
    assert_eq!(fs.read_file(h, 0, &mut out).unwrap(), 700);
    assert!(out[..700].iter().all(|&b| b == 0x6a));
    fs.close_file(h);
    let mut entries = vec![];
    let next = fs.read_dir(1, 0, 1, &mut entries).unwrap();
    assert_eq!(fs.read_dir(1, next, 8, &mut entries).unwrap(), u64::MAX);
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        [LONG, "Records"]
    );
    let dir = fs.lookup(1, "records").unwrap();
    let frag = fs.lookup(dir.ino, "FRAGMENT.BIN").unwrap();
    let h = fs.open_file(frag.ino).unwrap();
    assert_eq!(fs.read_file(h, 0, &mut out).unwrap(), 900);
    assert!(out[..512].iter().all(|&b| b == 0x11));
    assert!(out[512..].iter().all(|&b| b == 0x99));
    assert_eq!(fs.read_file(h, 510, &mut out[..4]).unwrap(), 4);
    assert_eq!(&out[..4], &[0x11, 0x11, 0x99, 0x99]);
    let sv = fs.statfs().unwrap();
    assert_eq!(sv.label, "Scope");
    assert_eq!((sv.total_blocks, sv.free_blocks), (2048, 2048 - 9));
    let mut broken = disk;
    let at = broken.addr(3);
    broken.write(at, &[0x00]);
    assert!(matches!(broken.mount(), Err(FsError::Corrupt)));
}

#[test]
fn exfat_large_64bit_file_and_valid_data_length_ok() {
    let mut disk = Image::new(1_310_800, 8);
    let first = 64;
    let data_start = disk.addr(first) / 512;
    disk.pattern_start = Some(data_start);
    for (i, s) in file("Large.bin", first, FIVE_GIB, VALID, true, false)
        .iter()
        .enumerate()
    {
        disk.slot(2, 3 + i, s);
    }
    let tail_cluster = first + (FIVE_GIB / 4096) as u32;
    let tail_start = disk.addr(tail_cluster) / 512;
    for (i, s) in file("tail", tail_cluster, 4096, 525, true, false)
        .iter()
        .enumerate()
    {
        disk.slot(2, 6 + i, s);
    }
    disk.mark(first, tail_cluster);
    let reads = disk.reads.clone();
    let mut fs = disk.mount().unwrap();
    let st = fs.lookup(1, "large.bin").unwrap();
    assert_eq!(st.size, FIVE_GIB);
    let h = fs.open_file(st.ino).unwrap();
    let mut b = [0xcd; 128];
    let offset = FOUR_GIB - 57;
    assert_eq!(fs.read_file(h, offset, &mut b).unwrap(), 128);
    for (i, &byte) in b.iter().enumerate() {
        assert_eq!(byte, pattern(offset + i as u64));
    }
    reads.borrow_mut().clear();
    assert_eq!(fs.read_file(h, VALID - 13, &mut b).unwrap(), 128);
    for (i, &byte) in b[..13].iter().enumerate() {
        assert_eq!(byte, pattern(VALID - 13 + i as u64));
    }
    assert!(b[13..].iter().all(|&v| v == 0));
    assert!(reads
        .borrow()
        .iter()
        .all(|&(_, end)| end <= data_start + VALID / 512));
    reads.borrow_mut().clear();
    b.fill(0xcd);
    assert_eq!(fs.read_file(h, FIVE_GIB - 17, &mut b).unwrap(), 17);
    assert_eq!(&b[..17], &[0; 17]);
    assert!(b[17..].iter().all(|&v| v == 0xcd));
    assert_eq!(fs.read_file(h, u64::MAX, &mut b).unwrap(), 0);
    assert!(
        reads.borrow().is_empty(),
        "uninitialized tail issued device I/O"
    );
    let tail = fs.lookup(1, "tail").unwrap();
    let tail_handle = fs.open_file(tail.ino).unwrap();
    reads.borrow_mut().clear();
    b.fill(0xcd);
    assert_eq!(fs.read_file(tail_handle, 512, &mut b).unwrap(), b.len());
    for (i, &byte) in b[..13].iter().enumerate() {
        assert_eq!(byte, pattern(FIVE_GIB + 512 + i as u64));
    }
    assert!(b[13..].iter().all(|&v| v == 0));
    assert_eq!(
        reads.borrow().as_slice(),
        &[(tail_start + 1, tail_start + 2)]
    );
}

#[test]
fn exfat_backup_boot_and_hostile_corrupt_fuzz_regressions() {
    let mut disk = small();
    disk.write(11 * 512 + 504, &[0, 0, 0, 0]);
    assert!(disk.clone().mount().unwrap().lookup(1, LONG).is_ok());
    disk.write(23 * 512 + 508, &[0, 0, 0, 0]);
    assert!(matches!(disk.mount(), Err(FsError::Corrupt)));
    for (offset, value) in [(108, 30), (109, 255)] {
        let mut disk = small();
        disk.write(offset, &[value]);
        assert!(disk.clone().mount().is_ok());
        disk.write(12 * 512 + offset, &[value]);
        assert!(matches!(disk.mount(), Err(FsError::Corrupt)));
    }
    for change in 0..5 {
        let mut disk = small();
        let mut set = file("bad", 7, 1, 1, true, false);
        match change {
            0 => set[0][2] ^= 1,
            1 => set[0][1] = 255,
            2 => set[1][3] = 255,
            // Well formed, but its data lies outside the volume.
            3 => put32(&mut set[1], 20, 1 << 20),
            // A directory that does not fill its cluster.
            _ => set[0][4] = 0x10,
        }
        if change >= 2 {
            sign_set(&mut set);
        }
        set.extend(file("good", 7, 1, 1, true, false));
        for (i, s) in set.iter().enumerate() {
            disk.slot(12, i, s);
        }
        let mut fs = disk.mount().unwrap();
        let dir = fs.lookup(1, "Records").unwrap();
        let mut out = vec![];
        fs.read_dir(dir.ino, 0, 20, &mut out).unwrap();
        assert_eq!(
            out.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["good"]
        );
    }
    let mut disk = small();
    disk.fat(11, 9);
    disk.fat(9, 11);
    for (i, s) in file("cycle", 11, 2048, 2048, false, false)
        .iter()
        .enumerate()
    {
        disk.slot(12, i, s);
    }
    let mut fs = disk.mount().unwrap();
    let dir = fs.lookup(1, "Records").unwrap();
    let st = fs.lookup(dir.ino, "cycle").unwrap();
    let h = fs.open_file(st.ino).unwrap();
    assert_eq!(fs.read_file(h, 0, &mut [0; 2048]), Err(FsError::Corrupt));

    let template = small();
    let mut state = 0x5167_faabu32;
    let mut mounted = 0;
    for seed in 0..256 {
        let mut disk = template.clone();
        // Keep boot, system metadata or file records intact in different
        // cohorts so valid boot checksums do not screen out the entire corpus.
        let pages = match seed % 4 {
            0 => [0, 12, 24],
            1 => [24, disk.addr(2) / 512, disk.addr(3) / 512],
            2 => [disk.addr(17) / 512, disk.addr(2) / 512, disk.addr(12) / 512],
            _ => [disk.addr(12) / 512, disk.addr(17) / 512, 24],
        };
        for i in 0..12 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let page = pages[(seed + i) % pages.len()];
            let pos = (state >> 8) as usize % 512;
            disk.pages.get_mut(&page).unwrap()[pos] ^= state as u8;
        }
        if let Ok(mut fs) = disk.mount() {
            mounted += 1;
            let mut out = vec![];
            let _ = fs.read_dir(1, 0, 32, &mut out);
            for e in out {
                if let Ok(h) = fs.open_file(e.ino) {
                    let _ = fs.read_file(h, 487, &mut [0; 1024]);
                } else {
                    let _ = fs.read_dir(e.ino, 0, 16, &mut vec![]);
                }
            }
            let _ = fs.statfs();
        }
        template.reads.borrow_mut().clear();
    }
    assert!(
        mounted >= 64,
        "too few mutated images reached directory and file operations"
    );
}

#[test]
fn exfat_reads_a_large_bitmap_in_windows() {
    const CLUSTERS: u32 = 8 << 20;
    let mut disk = Image::new(CLUSTERS, 1);
    // The first window of 4096 bytes ends at cluster 32769.
    let gap = 32_760..32_780;
    disk.mark(3000, gap.start - 1);
    disk.mark(gap.end, 100_000);
    let system = 2 + (CLUSTERS / 8).div_ceil(512);
    let expected = u64::from(CLUSTERS - system - (100_001 - 3000) + gap.len() as u32);
    let reads = disk.reads.clone();
    let first = disk.addr(gap.start);
    let next = disk.addr(100_001);

    let mut fs = disk.mount().unwrap();
    let sectors: u64 = reads.borrow().iter().map(|(from, to)| to - from).sum();
    assert!(sectors * 512 < u64::from(CLUSTERS / 8) / 2, "mount read {sectors} sectors");
    assert_eq!(fs.statfs().unwrap().free_blocks, expected);

    // Fill the free clusters before the marked ones, so the gap comes next.
    let low = u64::from(3000 - 2 - system) * 512;
    let ino = fs.create(1, "low", 0o644).unwrap();
    fs.write_at(ino, 0, &vec![1; low as usize]).unwrap();
    let data: Vec<u8> = (0..gap.len() * 512).map(|n| pattern(n as u64)).collect();
    for (name, at) in [("gap", first), ("next", next)] {
        let ino = fs.create(1, name, 0o644).unwrap();
        fs.write_at(ino, 0, &data).unwrap();
        assert_eq!(fs.file_extents(&format!("/{name}")).unwrap(), [(at, data.len() as u64)]);
    }
    let used = low / 512 + 2 * gap.len() as u64;
    assert_eq!(fs.statfs().unwrap().free_blocks, expected - used);
    fs.sync().unwrap();

    let mut fs = fs.into_device().mount().unwrap();
    assert_eq!(fs.statfs().unwrap().free_blocks, expected - used);
    let ino = fs.lookup(1, "gap").unwrap().ino;
    let handle = fs.open_file(ino).unwrap();
    let mut out = vec![0; data.len()];
    assert_eq!(fs.read_file(handle, 0, &mut out), Ok(data.len()));
    assert_eq!(out, data);
    fs.close_file(handle);
    for name in ["low", "gap", "next"] {
        fs.unlink(1, name).unwrap();
    }
    assert_eq!(fs.statfs().unwrap().free_blocks, expected);
}

#[test]
fn exfat_writes_entry_sets_spanning_many_small_clusters() {
    // 16 slots per cluster: the longest sets cover three clusters, and both the
    // growing root and subdirectory become fragmented.
    let mut fs = small().mount().unwrap();
    let records = fs.lookup(1, "records").unwrap().ino;
    let dir = fs.mkdir(1, "spanning", 0o755).unwrap();
    let name = |i: usize| format!("{i:02}-{}", "n".repeat(20 + i * 37 % 220));
    let mut inos = Vec::new();
    for i in 0..24 {
        for parent in [dir, records, 1] {
            let ino = fs.create(parent, &name(i), 0o644).unwrap();
            fs.write_at(ino, 0, &[i as u8; 700]).unwrap();
            inos.push((parent, i, ino));
        }
    }
    for &(parent, i, ino) in &inos {
        assert_eq!(fs.stat(ino).unwrap().size, 700);
        if i % 3 == 0 {
            fs.unlink(parent, &name(i)).unwrap();
        } else if i % 3 == 1 {
            fs.rename(parent, &name(i), parent, &format!("renamed {}", name(i)), Rename::NoReplace)
                .unwrap();
            assert_eq!(fs.stat(ino).unwrap().ino, ino);
        }
    }
    fs.sync().unwrap();

    let mut fs = fs.into_device().mount().unwrap();
    let dir = fs.lookup(1, "Spanning").unwrap().ino;
    let records = fs.lookup(1, "records").unwrap().ino;
    for parent in [dir, records, 1] {
        for i in 0..24 {
            let found = match i % 3 {
                0 => {
                    assert_eq!(fs.lookup(parent, &name(i)), Err(FsError::NotFound));
                    continue;
                }
                1 => fs.lookup(parent, &format!("renamed {}", name(i))),
                _ => fs.lookup(parent, &name(i)),
            };
            let handle = fs.open_file(found.unwrap().ino).unwrap();
            let mut out = [0; 800];
            assert_eq!(fs.read_file(handle, 0, &mut out), Ok(700));
            assert_eq!(out[..700], [i as u8; 700]);
            fs.close_file(handle);
        }
    }
    // Walks every allocation and rejects cross-links and unmarked clusters.
    assert!(fs.file_extents("/records/fragment.bin").is_ok());
}

#[test]
fn sandbox_source_scan_clean() {
    use makepad_os_core::driver::{
        parse_driver_manifest, verify_driver_safety, DriverExecutionMode, SandboxPolicy,
    };
    let manifest =
        parse_driver_manifest(include_str!("../driver.toml"), "/drivers/fs_exfat").unwrap();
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
