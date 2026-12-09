use fs_common::cache::{BlockCache, MemBlockReader};
use fs_common::path::resolve_path;
use fs_common::{BlockReader, FileKind, FsError, FsKind, ReadOnlyFs};
use fs_ext::ExtFs;
use std::cell::RefCell;
use std::rc::Rc;

fn w16(b: &mut [u8], i: usize, n: u16) {
    b[i..i + 2].copy_from_slice(&n.to_le_bytes());
}
fn w32(b: &mut [u8], i: usize, n: u32) {
    b[i..i + 4].copy_from_slice(&n.to_le_bytes());
}

struct Image {
    bytes: Vec<u8>,
    block: usize,
    inode_size: usize,
}

impl Image {
    fn new(ext4: bool) -> Self {
        let (block, inode_size) = if ext4 { (4096, 256) } else { (1024, 128) };
        let mut bytes = vec![0; 64 * block];
        let sb = &mut bytes[1024..2048];
        w32(sb, 0, 32);
        w32(sb, 4, 64);
        w32(sb, 12, 12);
        w32(sb, 16, 5);
        w32(sb, 20, u32::from(!ext4));
        w32(sb, 24, if ext4 { 2 } else { 0 });
        w32(sb, 32, 32);
        w32(sb, 40, 16);
        w16(sb, 56, 0xef53);
        w32(sb, 76, 1);
        w16(sb, 88, inode_size as u16);
        w32(sb, 96, if ext4 { 0xc2 } else { 2 });
        sb[120..124].copy_from_slice(b"TEST");
        w16(sb, 254, if ext4 { 64 } else { 0 });
        let bgdt = if ext4 { block } else { 2 * block };
        w32(&mut bytes, bgdt + 8, 4);
        w32(&mut bytes, bgdt + if ext4 { 64 } else { 32 } + 8, 36);
        let mut img = Self { bytes, block, inode_size };
        img.inode(2, 0o40755, block as u64);
        w32(img.node(2), 40, 16);
        img
    }

    fn node(&mut self, ino: usize) -> &mut [u8] {
        let group = if ino <= 16 { 4 } else { 36 };
        let off = group * self.block + ((ino - 1) % 16) * self.inode_size;
        &mut self.bytes[off..off + self.inode_size]
    }
    fn inode(&mut self, ino: usize, mode: u16, size: u64) {
        let node = self.node(ino);
        w16(node, 0, mode);
        w16(node, 26, 1);
        w32(node, 4, size as u32);
        w32(node, 108, (size >> 32) as u32);
    }
    fn block(&mut self, n: usize) -> &mut [u8] {
        &mut self.bytes[n * self.block..(n + 1) * self.block]
    }
    fn extent_inode(&mut self, ino: usize, size: usize, depth: u16) -> &mut [u8] {
        self.inode(ino, 0o100644, size as u64);
        let node = self.node(ino);
        w32(node, 32, 0x80000);
        header(&mut node[40..100], depth, 1);
        &mut node[40..100]
    }
    fn mount(self) -> Result<ExtFs<MemBlockReader>, FsError> {
        ExtFs::mount(BlockCache::new(MemBlockReader::new(self.bytes, 512)?, 65536)?)
    }
}

fn header(b: &mut [u8], depth: u16, count: u16) {
    w16(b, 0, 0xf30a);
    w16(b, 2, count);
    w16(b, 4, ((b.len() - 12) / 12) as u16);
    w16(b, 6, depth);
}
fn leaf(b: &mut [u8], i: usize, logical: u32, len: u16, phys: u32) {
    let at = 12 + i * 12;
    w32(b, at, logical);
    w16(b, at + 4, len);
    w32(b, at + 8, phys);
}
fn index(b: &mut [u8], phys: u32) {
    w32(b, 16, phys);
}

fn records(b: &mut [u8], entries: &[(u32, u8, String)]) {
    let mut at = 0;
    for (i, (ino, ty, name)) in entries.iter().enumerate() {
        let len = if i + 1 == entries.len() { b.len() - at } else { (8 + name.len()).next_multiple_of(4) };
        w32(b, at, *ino);
        w16(b, at + 4, len as u16);
        b[at + 6] = name.len() as u8;
        b[at + 7] = *ty;
        b[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
        at += len;
    }
}

#[test]
fn ext2_indirect_double_triple_and_sparse_holes_ok() {
    let mut img = Image::new(false);
    let b = img.block;
    let triple = 12 + 256 + 256 * 256;
    let file_size = (triple + 2) * b + 13;
    img.inode(17, 0o100640, file_size as u64);
    for (i, n) in [(0, 18), (11, 19), (12, 20), (13, 21), (14, 22)] {
        w32(img.node(17), 40 + i * 4, n);
    }
    for (block, slot, n) in
        [(20, 0, 23), (20, 255, 24), (21, 0, 25), (25, 1, 26), (22, 0, 27), (27, 0, 28), (28, 1, 29)]
    {
        w32(img.block(block), slot * 4, n);
    }
    let mapped = [(0, 18), (11, 19), (12, 23), (267, 24), (269, 26), (triple + 1, 29)];
    for (_, n) in mapped {
        img.block(n).fill(n as u8);
    }
    // Old ext2 directories carry a 16-bit name length and no file type.
    w32(&mut img.bytes, 1024 + 96, 0);
    records(img.block(16), &[(2, 0, ".".into()), (2, 0, "..".into()), (17, 0, "sparse".into())]);
    let mut journaled = Image::new(false);
    w32(&mut journaled.bytes, 1024 + 92, 4);
    assert_eq!(journaled.mount().unwrap().kind(), FsKind::Ext3);
    let mut fs = img.mount().unwrap();
    let stat = fs.lookup(2, "sparse").unwrap();
    assert_eq!((stat.ino, stat.mode, stat.size), (17, 0o100640, file_size as u64));
    let st = fs.statfs().unwrap();
    assert_eq!((st.kind, st.block_size, st.total_blocks, st.free_blocks), (FsKind::Ext2, 1024, 64, 12));
    assert!(st.read_only);
    assert_eq!(st.label, "TEST");
    let mut names = Vec::new();
    assert_eq!(fs.read_dir(2, 0, 1, &mut names), Ok(u64::MAX));
    assert_eq!((names[0].name.as_str(), names[0].kind), ("sparse", FileKind::Regular));
    let h = fs.open_file(17).unwrap();
    for logical in
        [0, 1, 10, 11, 12, 13, 266, 267, 268, 269, 270, 268 + 256, triple - 1, triple, triple + 1, triple + 2]
    {
        let mut got = [255; 17];
        let off = logical * b;
        let n = fs.read_file(h, off as u64, &mut got).unwrap();
        assert_eq!(n, 17.min(file_size - off));
        let expect = mapped.iter().find(|(l, _)| *l == logical).map_or(0, |(_, n)| *n as u8);
        assert!(got[..n].iter().all(|&x| x == expect), "logical block {logical}");
    }
    let mut seam = [0; 8];
    fs.read_file(h, (12 * b - 4) as u64, &mut seam).unwrap();
    assert_eq!(seam, [19, 19, 19, 19, 23, 23, 23, 23]);
    fs.close_file(h);
    assert_eq!(fs.read_file(h, 0, &mut seam), Err(FsError::InvalidArg));
}

fn extent_image() -> Image {
    let mut img = Image::new(true);
    let size = img.block;
    for (ino, depth) in [(3, 0), (4, 1), (17, 2)] {
        let root = img.extent_inode(ino, 6 * size, depth);
        let node = match depth {
            0 => root,
            1 => {
                index(root, 24);
                img.block(24)
            }
            _ => {
                index(root, 25);
                header(img.block(25), 1, 1);
                index(img.block(25), 26);
                img.block(26)
            }
        };
        header(node, 0, 3);
        leaf(node, 0, 0, 1, 30);
        leaf(node, 1, 2, 0x8002, 31);
        leaf(node, 2, 5, 1, 33);
        let inode = img.node(ino);
        w16(inode, 128, 32);
        w32(inode, 136, 1);
        w32(inode, 16, 0x80000010);
    }
    img.block(30).fill(0xa5);
    img.block(31).fill(0xee);
    img.block(32).fill(0xee);
    img.block(33).fill(0x5a);
    records(img.block(16), &[(3, 1, "inline".into()), (4, 1, "one".into()), (17, 1, "two".into())]);
    img
}

#[test]
fn ext4_64bit_bgdt_extent_tree_depth_0_1_2_and_unwritten_ok() {
    let mut fs = extent_image().mount().unwrap();
    assert_eq!(fs.kind(), FsKind::Ext4);
    for (name, ino) in [("inline", 3), ("one", 4), ("two", 17)] {
        let stat = fs.lookup(2, name).unwrap();
        assert_eq!(stat.ino, ino);
        assert_eq!(stat.mtime_sec, 2147483664);
        let h = fs.open_file(ino).unwrap();
        let mut got = vec![255; 6 * 4096];
        assert_eq!(fs.read_file(h, 0, &mut got), Ok(got.len()));
        for (page, expected) in got.chunks_exact(4096).zip([0xa5, 0, 0, 0, 0, 0x5a]) {
            assert!(page.iter().all(|&b| b == expected), "{name} extent data");
        }
        let mut tail = [0; 5];
        assert_eq!(fs.read_file(h, stat.size - 2, &mut tail), Ok(2));
        assert_eq!(tail, [0x5a, 0x5a, 0, 0, 0]);
        fs.close_file(h);
    }

    // Exercise nonzero upper words in the superblock, descriptor and extent
    // using a sparse device whose last group begins at filesystem block 2^32.
    let mut img = extent_image();
    const HIGH: u64 = 1 << 32;
    const GROUP: usize = 131072;
    w32(&mut img.bytes, 1024 + 336, 1);
    w32(&mut img.bytes, 1024 + 32, 32768);
    w32(&mut img.bytes, 1024, ((GROUP + 1) * 16) as u32);
    let far = (GROUP * 16 + 1) as u64;
    let mut desc = vec![0; 4096];
    w32(&mut desc, 8, 4);
    w32(&mut desc, 40, 1);
    let mut table = vec![0; 4096];
    table[..256].copy_from_slice(img.node(3));
    w16(&mut table, 40 + 12 + 6, 1);
    let backing = Sparse {
        low: img.bytes,
        regions: vec![
            (4096 + GROUP as u64 * 64, desc),
            ((HIGH + 4) * 4096, table),
            ((HIGH + 30) * 4096, vec![0xab; 4096]),
        ],
    };
    let mut fs = ExtFs::mount(BlockCache::new(backing, 65536).unwrap()).unwrap();
    assert_eq!(fs.statfs().unwrap().total_blocks, HIGH + 64);
    let h = fs.open_file(far).unwrap();
    let mut byte = [0];
    assert_eq!(fs.read_file(h, 0, &mut byte), Ok(1));
    assert_eq!(byte, [0xab]);
}

struct Sparse {
    low: Vec<u8>,
    regions: Vec<(u64, Vec<u8>)>,
}
impl BlockReader for Sparse {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        ((1u64 << 32) + 64) * 8
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        buf.fill(0);
        let at = lba * 512;
        for (base, data) in std::iter::once((0, &self.low)).chain(self.regions.iter().map(|(n, b)| (*n, b))) {
            let from = base.max(at);
            let end = (base + data.len() as u64).min(at + buf.len() as u64);
            if from < end {
                buf[(from - at) as usize..(end - at) as usize]
                    .copy_from_slice(&data[(from - base) as usize..(end - base) as usize]);
            }
        }
        Ok(())
    }
}

fn name(i: usize) -> String {
    if i < 116 {
        format!("entry{i:03}")
    } else {
        ["fast", "long", "loop1", "loop2"][i - 116].into()
    }
}

// Entry indices in on-disk hash order for the default ext directory seed.
// The fixture and its split keys are independent of the driver's hash code.
const HALF_MD4_ORDER: [usize; 120] = [
    25, 74, 63, 92, 98, 3, 42, 12, 57, 37, 113, 44, 106, 49, 55, 31, 58, 112, 19, 89, 46, 104, 100, 64, 101,
    88, 0, 20, 54, 39, 109, 102, 118, 79, 80, 9, 108, 33, 53, 93, 27, 47, 111, 117, 38, 6, 51, 10, 76, 105,
    14, 41, 48, 40, 4, 82, 26, 71, 97, 68, 7, 16, 110, 11, 43, 61, 62, 69, 73, 45, 8, 24, 23, 21, 18, 103,
    95, 83, 96, 72, 119, 114, 115, 50, 1, 94, 30, 2, 29, 32, 28, 65, 5, 99, 77, 34, 107, 81, 87, 86, 59, 78,
    70, 85, 13, 116, 66, 84, 17, 15, 91, 22, 67, 90, 52, 36, 60, 75, 35, 56,
];
const TEA_ORDER: [usize; 120] = [
    33, 110, 84, 31, 54, 17, 27, 46, 24, 95, 96, 113, 0, 106, 66, 34, 75, 57, 109, 102, 44, 74, 78, 72, 10,
    83, 47, 52, 59, 30, 25, 90, 45, 111, 92, 15, 88, 81, 71, 43, 105, 70, 7, 26, 1, 49, 56, 77, 63, 108, 42,
    82, 67, 40, 37, 117, 38, 93, 101, 107, 2, 50, 16, 8, 51, 85, 53, 91, 97, 99, 60, 89, 6, 41, 20, 9, 55,
    98, 114, 39, 28, 118, 29, 4, 13, 87, 119, 65, 116, 104, 64, 3, 19, 68, 35, 14, 32, 112, 115, 80, 11, 76,
    18, 21, 62, 58, 5, 22, 23, 79, 100, 73, 94, 48, 103, 61, 12, 69, 36, 86,
];

fn indexed(tea: bool) -> Image {
    let mut img = Image::new(true);
    let b = img.block;
    w32(&mut img.bytes, 1024 + 92, 0x20);
    img.inode(2, 0o40755, (4 * b) as u64);
    w32(img.node(2), 32, 0x1000);
    for i in 1..4 {
        w32(img.node(2), 40 + i * 4, (16 + i) as u32);
    }
    img.inode(3, 0o100644, 0);
    w16(img.node(3), 26, 116);
    let long = "./".repeat(96) + "entry005";
    for (ino, target) in [(4, "entry005"), (5, long.as_str()), (6, "loop2"), (7, "loop1")] {
        img.inode(ino, 0o120777, target.len() as u64);
        if target.len() <= 60 {
            img.node(ino)[40..40 + target.len()].copy_from_slice(target.as_bytes());
        } else {
            w32(img.node(ino), 28, 8);
            w32(img.node(ino), 40, 23);
            img.block(23)[..target.len()].copy_from_slice(target.as_bytes());
        }
    }
    let root = img.block(16);
    records(root, &[(2, 2, ".".into()), (2, 2, "..".into())]);
    root[28] = if tea { 2 } else { 1 };
    root[29] = 8;
    w16(root, 32, ((b - 32) / 8) as u16);
    w16(root, 34, 3);
    w32(root, 36, 1);
    let (order, h2, h3) =
        if tea { (&TEA_ORDER, 0x4e0d8220, 0xb13d6c94) } else { (&HALF_MD4_ORDER, 0x4a627064, 0xa37a0916) };
    w32(root, 40, h2);
    w32(root, 44, 2);
    w32(root, 48, h3);
    w32(root, 52, 3);
    if tea {
        // Add an interior dx_node between the root and these three leaves.
        let entries = root[32..56].to_vec();
        root[30] = 1;
        w16(root, 34, 1);
        w32(root, 36, 4);
        img.inode(2, 0o40755, (5 * b) as u64);
        w32(img.node(2), 40 + 4 * 4, 20);
        let interior = img.block(20);
        w16(interior, 4, b as u16);
        interior[8..32].copy_from_slice(&entries);
        w16(interior, 8, ((b - 8) / 8) as u16);
    }
    for (i, chunk) in order.chunks_exact(40).enumerate() {
        let entries = chunk
            .iter()
            .map(|&j| {
                let (ino, kind) = if j < 116 { (3, 1) } else { ((j - 116 + 4) as u32, 7) };
                (ino, kind, name(j))
            })
            .collect::<Vec<_>>();
        records(img.block(17 + i), &entries);
    }
    img
}

struct Observed {
    inner: MemBlockReader,
    reads: Rc<RefCell<Vec<u64>>>,
}
impl BlockReader for Observed {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        self.inner.sector_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.reads.borrow_mut().push(lba / 8);
        self.inner.read_sectors(lba, buf)
    }
}
#[test]
fn ext4_htree_dir_lookup_and_symlinks_ok() {
    for tea in [false, true] {
        let img = indexed(tea);
        let reads = Rc::new(RefCell::new(Vec::new()));
        let dev = Observed { inner: MemBlockReader::new(img.bytes, 512).unwrap(), reads: Rc::clone(&reads) };
        let mut fs = ExtFs::mount(BlockCache::new(dev, 65536).unwrap()).unwrap();
        let target = if tea { "entry086" } else { "entry056" };
        assert_eq!(fs.lookup(2, target).unwrap().ino, 3);
        assert!(reads.borrow().contains(&19));
        assert!(!reads.borrow().iter().any(|b| [17, 18].contains(b)), "DX must skip earlier leaves");
        let mut entries = Vec::new();
        let mut cursor = 0;
        while cursor != u64::MAX {
            cursor = fs.read_dir(2, cursor, 13, &mut entries).unwrap();
        }
        let mut actual = entries.into_iter().map(|e| e.name).collect::<Vec<_>>();
        let mut expected = (0..120).map(name).collect::<Vec<_>>();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
        for n in expected {
            fs.lookup(2, &n).unwrap();
        }
        for symlink in ["fast", "long"] {
            assert_eq!(resolve_path(&mut fs, symlink, true).unwrap().ino, 3);
        }
        assert_eq!(resolve_path(&mut fs, "loop1", true), Err(FsError::SymlinkLoop));
        assert_eq!(resolve_path(&mut fs, "fast", false).unwrap().kind, FileKind::Symlink);
        let mut buf = Vec::new();
        fs.read_link(5, &mut buf).unwrap();
        assert_eq!(buf.len(), 200);
        assert!(buf.ends_with(b"entry005"));
    }
}

#[test]
fn ext_hostile_corrupt_fuzz_regressions() {
    for case in 0..3 {
        let mut img = extent_image();
        match case {
            0 => w16(img.node(3), 46, 99),
            1 => w16(img.block(24), 6, 1),
            _ => w16(img.node(3), 56, 0),
        }
        let mut fs = img.mount().unwrap();
        let h = fs.open_file(if case == 1 { 4 } else { 3 }).unwrap();
        assert_eq!(fs.read_file(h, 0, &mut [0]), Err(FsError::Corrupt));
    }
    for n in [0, 3, 4097, 4100] {
        let mut img = extent_image();
        w16(img.block(16), 4, n);
        assert_eq!(img.mount().unwrap().read_dir(2, 0, 8, &mut Vec::new()), Err(FsError::Corrupt));
    }
    for (at, value) in [(24, 50), (88, 0), (32, 0)] {
        let mut img = extent_image();
        w32(&mut img.bytes, 1024 + at, value);
        assert!(matches!(img.mount(), Err(FsError::Corrupt)));
    }
    for flag in [0x800, 0x10000000] {
        let mut img = extent_image();
        w32(img.node(3), 32, flag);
        let mut fs = img.mount().unwrap();
        assert_eq!(fs.lookup(2, "inline").unwrap().ino, 3);
        assert_eq!(fs.open_file(3), Err(FsError::Unsupported));
    }
    let seed = extent_image();
    let mut state = 0x9ea3265au32;
    for i in 0..256 {
        let mut bytes = seed.bytes.clone();
        let (start, len) = [
            (1024, 384),
            (4096, 128),
            (4 * 4096, 4 * 256),
            (16 * 4096, 96),
            (24 * 4096, 48),
            (25 * 4096, 24),
            (26 * 4096, 48),
            (36 * 4096, 256),
        ][i % 8];
        for _ in 0..8 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes[start + (state as usize >> 8) % len] ^= (state >> 24) as u8 | 1;
        }
        let dev = BlockCache::new(MemBlockReader::new(bytes, 512).unwrap(), 65536).unwrap();
        if let Ok(mut fs) = ExtFs::mount(dev) {
            let _ = fs.read_dir(2, 0, 32, &mut Vec::new());
            let _ = fs.lookup(2, "two");
            for ino in [3, 4, 17] {
                if let Ok(h) = fs.open_file(ino) {
                    let _ = fs.read_file(h, (i % 6 * 4096) as u64, &mut [0; 127]);
                    fs.close_file(h);
                }
            }
        }
    }
}

#[test]
fn sandbox_source_scan_clean() {
    use makepad_os_core::driver::{
        parse_driver_manifest, verify_driver_safety, DriverExecutionMode, HardwareMatch, SandboxPolicy,
    };
    let manifest = parse_driver_manifest(include_str!("../driver.toml"), "/drivers/fs_ext").unwrap();
    assert_eq!(manifest.name, "fs_ext");
    assert!(!manifest.allow_unsafe);
    assert!(manifest.load_stage.on_hotplug());
    for kind in ["ext2", "ext3", "ext4"] {
        assert!(manifest.matches_device(&HardwareMatch::FsKind(kind.into())));
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|item| {
            let path = item.unwrap().path();
            (path.file_name().unwrap().to_str().unwrap().to_owned(), std::fs::read(path).unwrap())
        })
        .collect();
    let sources: Vec<_> = files.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())).collect();
    assert_eq!(
        verify_driver_safety(SandboxPolicy::EnforceSafe, &manifest, &sources),
        Ok(DriverExecutionMode::SandboxedSafe)
    );
}
