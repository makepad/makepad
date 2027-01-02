use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
struct Disk {
    blocks: u64,
    pages: BTreeMap<u64, Box<Block>>,
    reads: usize,
    writes: usize,
    flushes: usize,
}

impl Disk {
    fn new(blocks: u64) -> Self { Self { blocks, ..Self::default() } }
}

impl MpfsBlockDevice for Disk {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_block(&mut self, block: u64, out: &mut Block) -> Result<()> {
        assert!(block < self.blocks);
        self.reads += 1;
        if let Some(data) = self.pages.get(&block) { *out = **data } else { out.fill(0) }
        Ok(())
    }

    fn write_block(&mut self, block: u64, data: &Block) -> Result<()> {
        assert!(block < self.blocks);
        self.writes += 1;
        self.pages.insert(block, Box::new(*data));
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn format_and_sparse_io() {
    assert_eq!(format::crc32c(b"123456789"), 0xe3069283);
    let mut fs = Mpfs::format(Disk::new(4096), [7; 16], "test").unwrap();
    let ino = fs.create_file(ROOT, "x", 0o644).unwrap();
    fs.write(ino, 1, b"abc").unwrap();
    fs.write(ino, 8194, b"xyz").unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 2);
    fs.commit_txg().unwrap();
    assert!(fsck::check(&mut fs.dev, true).clean());
    let disk = fs.into_device();
    let before = disk.reads;
    let mut fs = Mpfs::mount(disk).unwrap();
    assert_eq!(fs.dev.reads - before, 4);
    let mut data = vec![0; 8197];
    data[1..4].copy_from_slice(b"abc");
    data[8194..].copy_from_slice(b"xyz");
    let mut buf = vec![1; data.len()];
    assert_eq!(fs.read(ino, 0, &mut buf).unwrap(), data.len());
    assert_eq!(buf, data);
    fs.truncate(ino, 2).unwrap();
    fs.truncate(ino, 4097).unwrap();
    assert_eq!(fs.read(ino, 0, &mut buf).unwrap(), 4097);
    assert_eq!(&buf[..4], b"\0a\0\0");
}

fn clean(disk: &mut Disk) {
    let before = (disk.writes, disk.flushes);
    let r = fsck::check(disk, true);
    assert_eq!(r.errors, 0, "{r:?}");
    assert_eq!(r.double_allocations, 0);
    assert_eq!(r.leaked_blocks, 0);
    assert_eq!((disk.writes, disk.flushes), before);
}

/// Every node kept in memory belongs to a live tree and is what `disk` holds.
fn kept_nodes_are_stored<D: MpfsBlockDevice>(fs: &Mpfs<D>, disk: &mut Disk) {
    let space = fs.space.as_ref().unwrap();
    let used: std::collections::BTreeSet<_> = space.free.occupied(fs.sb.total_blocks).collect();
    for (b, node) in fs.clean.iter() {
        assert!(used.contains(&b), "block {b} is free");
        let stored = btree::Node::read(disk, &fs.sb, node.id(), b).unwrap();
        assert!(stored.sealed(b, 1) == node.sealed(b, 1), "block {b} changed");
    }
}

#[test]
fn tree_blocks_are_read_once_and_kept_as_written() {
    let mut fs = volume();
    let dir = fs.mkdir(ROOT, "dir", 0o755).unwrap();
    for i in 0..200 { fs.create_file(dir, &format!("{i:03}"), 0o600).unwrap(); }
    fs.commit_txg().unwrap();
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    let find_all = |fs: &mut Mpfs<Disk>| {
        let before = fs.dev.reads;
        for i in 0..200 { fs.lookup(dir, &format!("{i:03}")).unwrap(); }
        fs.dev.reads - before
    };
    let blocks = find_all(&mut fs);
    assert!((2..200).contains(&blocks), "{blocks} reads");
    assert_eq!(find_all(&mut fs), 0);
    fs.rename(dir, "000", ROOT, "moved", Rename::Replace).unwrap();
    fs.create_file(dir, "000", 0o600).unwrap();
    fs.commit_txg().unwrap();
    assert_eq!(find_all(&mut fs), 0, "a commit leaves what it wrote in memory");
    kept_nodes_are_stored(&fs, &mut fs.dev.clone());
}

#[test]
fn a_cursor_may_be_longer_than_any_name() {
    let mut fs = volume();
    let long = "a".repeat(255);
    for name in ["a", &long, "b"] { fs.create_file(ROOT, name, 0o600).unwrap(); }
    let after = |fs: &mut Mpfs<Disk>, cursor: &str| -> Vec<String> {
        fs.readdir(ROOT, Some(cursor), usize::MAX).unwrap().into_iter().map(|e| e.name).collect()
    };
    assert_eq!(after(&mut fs, &"a".repeat(254)), [&long, "b"]);
    assert_eq!(after(&mut fs, &"a".repeat(300)), ["b"]);
    assert!(fs.readdir(ROOT, None, 0).unwrap().is_empty());
}

#[test]
fn kept_nodes_are_bounded_and_the_used_ones_stay() {
    let node = btree::Node::new(format::FS, 0, []).unwrap();
    let mut kept = btree::Clean::default();
    for b in 0..10_000 {
        kept.insert(b, node.clone());
        assert!(kept.get(0).is_some(), "block 0 is in use at {b}");
    }
    assert!((1024..=2048).contains(&kept.iter().count()));
    assert!(kept.get(1).is_none() && kept.get(9_999).is_some());
    kept.remove(0);
    assert!(kept.get(0).is_none());
}

fn volume() -> Mpfs<Disk> {
    Mpfs::format(Disk::new(2048), [1; 16], "volume").unwrap()
}

fn flip(d: &mut Disk, b: u64) { d.pages.get_mut(&b).unwrap()[512] ^= 0x80 }

#[test]
fn tree_splits_sorted_cursor_and_merges() {
    let mut fs = volume();
    let dir = fs.mkdir(ROOT, "dir", 0o755).unwrap();
    let mut names = Vec::new();
    for i in (0..116).rev() {
        let name = format!("é{i:03}{}", "w".repeat(240));
        let f = fs.create_file(dir, &name, 0o600).unwrap();
        fs.write(f, 0, &[i; 1500]).unwrap();
        names.push(name);
    }
    names.reverse();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert!(fs.node(format::FS, fs.sb.fs_tree_root).unwrap().level() >= 2);
    let mut got = Vec::<String>::new();
    loop {
        let page = fs.readdir(dir, got.last().map(String::as_str), 7).unwrap();
        if page.is_empty() { break }
        assert!(page.len() <= 7);
        got.extend(page.into_iter().map(|e| e.name));
    }
    assert_eq!(got, names);
    for name in names { fs.unlink(dir, &name).unwrap() }
    fs.rmdir(ROOT, "dir").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert_eq!(fs.node(format::FS, fs.sb.fs_tree_root).unwrap().level(), 0);
    assert_eq!(fs.sb.used_blocks, 8);
}

#[test]
fn metadata_exchange_failure_and_open_unlink() {
    let mut fs = volume();
    let a = fs.mkdir(ROOT, "a", 0o755).unwrap();
    let b = fs.mkdir(a, "b", 0o755).unwrap();
    let f = fs.create_file(ROOT, "f", 0o600).unwrap();
    assert_eq!(fs.rename(ROOT, "a", b, "a", Rename::Replace), Err(Error::Invalid));
    assert_eq!(fs.rename(ROOT, "f", ROOT, "a", Rename::NoReplace), Err(Error::Exists));
    assert_eq!(fs.rename(ROOT, "f", ROOT, "a", Rename::Replace), Err(Error::IsDirectory));
    assert_eq!(fs.rmdir(ROOT, "a"), Err(Error::NotEmpty));
    fs.rename(ROOT, "f", a, "b", Rename::Exchange).unwrap();
    assert_eq!(fs.lookup(ROOT, "f").unwrap().parent_ino, ROOT);
    assert_eq!(fs.lookup(a, "b").unwrap().ino, f);
    fs.chmod(f, 0o640).unwrap();
    fs.utimens(f, -4, 99).unwrap();
    let s = fs.stat(f).unwrap();
    assert_eq!((s.mode, s.atime_ns, s.mtime_ns), (0o640, -4, 99));
    fs.open(f).unwrap();
    fs.unlink(a, "b").unwrap();
    fs.write(f, 0, b"still here").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    let mut other = Mpfs::mount(fs.dev.clone()).unwrap();
    assert_eq!(other.stat(f), Err(Error::NotFound));
    other.commit_txg().unwrap();
    assert_eq!(other.stat(f), Err(Error::NotFound));
    clean(&mut other.dev);
    assert_eq!(fs.stat(f).unwrap().nlink, 0);
    fs.close(f).unwrap();
    assert_eq!(fs.stat(f), Err(Error::NotFound));
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
}

#[test]
fn streaming_clone_snapshot_and_holes() {
    let mut fs = volume();
    let src = fs.create_file(ROOT, "original", 0o600).unwrap();
    let mut data = vec![0x51; 2 * 1024 * 1024 + 19];
    data[8] = 4;
    fs.write(src, 0, &data).unwrap();
    fs.commit_txg().unwrap();
    let before = fs.dev.writes;
    let snap = fs.snapshot_create("before", 11).unwrap();
    let copy = fs.reflink(src, ROOT, "copy").unwrap();
    assert_eq!(fs.dev.writes, before);
    assert_eq!(fs.stat(copy).unwrap().extent_root, fs.stat(src).unwrap().extent_root);
    fs.write(copy, 4094, b"12345").unwrap();
    fs.truncate(copy, 9000).unwrap();
    fs.truncate(copy, 11000).unwrap();
    fs.unlink(ROOT, "original").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    let mut actual = vec![1; 11000];
    assert_eq!(fs.read(copy, 0, &mut actual).unwrap(), 11000);
    assert_eq!(&actual[4093..4100], b"Q12345Q");
    assert_eq!(&actual[9000..], &[0; 2000]);
    fs.snapshot_restore(snap).unwrap();
    assert_eq!(fs.lookup(ROOT, "copy"), Err(Error::NotFound));
    let mut actual = vec![0; data.len()];
    fs.read(src, 0, &mut actual).unwrap();
    assert_eq!(data, actual);
    fs.snapshot_delete(snap).unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
}

#[test]
fn full_disk_aborts_single_operation() {
    let mut fs = Mpfs::format(Disk::new(32), [5; 16], "").unwrap();
    let f = fs.create_file(ROOT, "f", 0o600).unwrap();
    fs.write(f, 0, b"old").unwrap();
    let space = fs.statfs();
    assert_eq!(fs.write(f, 0, &vec![0; 32 * BLOCK_SIZE]), Err(Error::NoSpace));
    assert_eq!(fs.statfs(), space);
    assert_eq!(fs.stat(f).unwrap().inline, b"old");
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
}

#[test]
fn slot_fallback_and_rollback() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "f", 0o600).unwrap();
    fs.write(f, 0, b"before").unwrap();
    let before = fs.commit_txg().unwrap();
    fs.write(f, 0, b"after").unwrap();
    let after = fs.commit_txg().unwrap();
    let mut torn = fs.dev.clone();
    flip(&mut torn, after & 3);
    let mut prev = Mpfs::mount(torn).unwrap();
    assert_eq!(prev.sb.txg, before);
    assert_eq!(prev.stat(f).unwrap().inline, b"before");
    clean(&mut prev.dev);
    flip(&mut fs.dev, fs.sb.fs_tree_root);
    assert!(!fsck::check(&mut fs.dev, true).clean());
    let report = fsck::rollback_to_last_valid(&mut fs.dev).unwrap();
    assert_eq!((report.source_txg, report.txg), (before, after + 1));
    let mut restored = Mpfs::mount(fs.into_device()).unwrap();
    assert_eq!(restored.stat(f).unwrap().inline, b"before");
    clean(&mut restored.dev);
}

#[test]
fn snapshot_survives_broken_active_root() {
    let mut fs = volume();
    let earlier = fs.snapshot_create("first", 1).unwrap();
    fs.create_file(ROOT, "saved", 0o600).unwrap();
    let snap = fs.snapshot_create("ok", 4).unwrap();
    fs.unlink(ROOT, "saved").unwrap();
    fs.commit_txg().unwrap();
    flip(&mut fs.dev, fs.sb.fs_tree_root);
    let report = fsck::rollback_to_last_valid(&mut fs.dev).unwrap();
    assert_eq!(report.snapshot, Some(snap));
    let mut restored = Mpfs::mount(fs.into_device()).unwrap();
    restored.lookup(ROOT, "saved").unwrap();
    assert_eq!(restored.snapshot_list().unwrap().len(), 2);
    restored.snapshot_restore(earlier).unwrap();
    assert_eq!(restored.lookup(ROOT, "saved"), Err(Error::NotFound));
    restored.commit_txg().unwrap();
    clean(&mut restored.dev);
}

#[test]
fn rebuild_indexes_and_recover_missing_dirent() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "rescued", 0o600).unwrap();
    fs.write(f, 0, &[8; 5000]).unwrap();
    fs.reflink(f, ROOT, "twin").unwrap();
    fs.snapshot_create("keep", 1).unwrap();
    fs.atomic(|fs| fs.set(&fs::key(ROOT, fs::DIRENT, b"rescued"), None)).unwrap();
    fs.commit_txg().unwrap();
    flip(&mut fs.dev, fs.sb.alloc_tree_root);
    flip(&mut fs.dev, fs.sb.refcount_tree_root);
    assert!(!fsck::check(&mut fs.dev, true).clean());
    let before = (fs.dev.writes, fs.dev.flushes);
    let plan = fsck::repair(&mut fs.dev, true).unwrap();
    assert_eq!(plan.recovered, [f]);
    assert_eq!((fs.dev.writes, fs.dev.flushes), before);
    let done = fsck::repair(&mut fs.dev, false).unwrap();
    assert_eq!(plan.recovered, done.recovered);
    clean(&mut fs.dev);
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    let dir = fs.lookup(ROOT, "lost+found").unwrap().ino;
    assert_eq!(fs.lookup(dir, &f.to_string()).unwrap().ino, f);
    let mut buf = vec![0; 5000];
    fs.read(f, 0, &mut buf).unwrap();
    assert_eq!(buf, vec![8; 5000]);
}

#[test]
fn scrub_quarantine_and_read_only_salvage() {
    let mut fs = volume();
    let d = fs.mkdir(ROOT, "nested", 0o755).unwrap();
    let f = fs.create_file(d, "bad", 0o600).unwrap();
    fs.write(f, 0, &[42; 8192]).unwrap();
    let ok = fs.create_file(d, "ok", 0o644).unwrap();
    fs.write(ok, 0, b"recover").unwrap();
    fs.commit_txg().unwrap();
    let root = fs.stat(f).unwrap().extent_root;
    let node = fs.node(format::FS, root).unwrap();
    let b = fs::Extent::decode(node.rec(0)).unwrap().phys;
    flip(&mut fs.dev, b);
    assert!(fsck::check(&mut fs.dev, false).clean());
    assert_eq!(fsck::check(&mut fs.dev, true).corrupt_paths, ["/nested/bad"]);
    let mut found = BTreeMap::new();
    let before = (fs.dev.writes, fs.dev.flushes);
    let report = fsck::salvage(&mut fs.dev, &mut |path, bytes| {
        found.insert(path.to_owned(), bytes.to_vec());
    });
    assert_eq!((fs.dev.writes, fs.dev.flushes), before);
    assert_eq!(report.files, 1);
    assert_eq!(found["/nested/ok"], b"recover");
    let r = fsck::repair(&mut fs.dev, false).unwrap();
    assert_eq!(r.corrupt_paths, ["/nested/bad"]);
    clean(&mut fs.dev);
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    let inode = fs.stat(f).unwrap();
    assert_eq!(inode.flags & fsck::DATA_LOSS, fsck::DATA_LOSS);
    let mut buf = [0; 8192];
    fs.read(f, 0, &mut buf).unwrap();
    assert_eq!(&buf[..4096], &[0; 4096]);
    assert_eq!(&buf[4096..], &[42; 4096]);
}

#[test]
fn damaged_leaf_keeps_sibling_files_salvageable() {
    let mut fs = volume();
    for i in 0..10u8 {
        let ino = fs.create_file(ROOT, &format!("file{i}"), 0o644).unwrap();
        fs.write(ino, 0, &[i; 1800]).unwrap();
    }
    fs.commit_txg().unwrap();
    let root = fs.node(format::FS, fs.sb.fs_tree_root).unwrap();
    let leaf = root.recs().last().unwrap().ptr().unwrap();
    flip(&mut fs.dev, leaf);
    let before = fs.dev.writes;
    let mut found = Vec::new();
    let r = fsck::salvage(&mut fs.dev, &mut |name, bytes| {
        assert_eq!(name, format!("/file{}", bytes[0]));
        found.push(bytes[0]);
    });
    assert_eq!(fs.dev.writes, before);
    assert_eq!(r.damaged_nodes, 1);
    assert!(found.contains(&0) && !found.contains(&9));
}

struct PowerCutBlockDevice {
    stable: Disk,
    cache: BTreeMap<u64, Box<Block>>,
    events: usize,
    cut: usize,
    sectors: u8,
    barriers: Vec<usize>,
    super_write: usize,
}

impl PowerCutBlockDevice {
    fn new(stable: Disk, cut: usize, sectors: u8) -> Self {
        Self { stable, cache: BTreeMap::new(), events: 0, cut, sectors,
            barriers: Vec::new(), super_write: 0 }
    }

    fn step(&mut self) -> Result<()> {
        self.events += 1;
        if self.events != self.cut { return Ok(()) }
        // Some volatile writes may reach stable media out of order.
        // On the ring write, tear at 512-byte sector granularity.
        for (i, (b, page)) in core::mem::take(&mut self.cache).into_iter().rev().enumerate() {
            if i % 2 == 1 { continue }
            let mut torn = [0; BLOCK_SIZE];
            self.stable.read_block(b, &mut torn)?;
            for sector in 0..8 {
                let r = sector * 512..(sector + 1) * 512;
                if self.sectors & (1 << sector) != 0 { torn[r.clone()].copy_from_slice(&page[r]) }
            }
            self.stable.write_block(b, &torn)?;
        }
        Err(Error::Io)
    }
}

impl MpfsBlockDevice for PowerCutBlockDevice {
    fn block_count(&self) -> u64 { self.stable.blocks }

    fn read_block(&mut self, b: u64, out: &mut Block) -> Result<()> {
        if let Some(data) = self.cache.get(&b) { *out = **data; Ok(()) }
        else { self.stable.read_block(b, out) }
    }

    fn write_block(&mut self, b: u64, data: &Block) -> Result<()> {
        if b < 4 { self.super_write = self.events + 1 }
        self.cache.insert(b, Box::new(*data));
        self.step()
    }

    fn flush(&mut self) -> Result<()> {
        self.barriers.push(self.events + 1);
        self.step()?;
        for (b, data) in core::mem::take(&mut self.cache).into_iter().rev() {
            self.stable.write_block(b, &data)?;
        }
        self.step()
    }
}

fn change(fs: &mut Mpfs<PowerCutBlockDevice>, ino: u64) -> Result<()> {
    fs.write(ino, 3999, &[3; 5500])?;
    fs.rename(ROOT, "old", ROOT, "new", Rename::Replace)?;
    fs.setxattr(ino, "user.tag", b"saved")?;
    fs.snapshot_create("post", 44)?;
    fs.commit_txg()?;
    Ok(())
}

#[test]
fn power_loss_at_every_write_and_barrier() {
    let mut fs = volume();
    let ino = fs.create_file(ROOT, "old", 0o600).unwrap();
    let old = vec![6; 9000];
    fs.write(ino, 0, &old).unwrap();
    for _ in 0..4 { fs.commit_txg().unwrap(); }
    let before = fs.sb.txg;
    let stable = fs.into_device();
    let mut normal = Mpfs::mount(PowerCutBlockDevice::new(stable.clone(), 0, 0)).unwrap();
    change(&mut normal, ino).unwrap();
    kept_nodes_are_stored(&normal, &mut normal.dev.stable.clone());
    assert_eq!(normal.dev.barriers.len(), 2);
    assert_eq!(normal.dev.barriers[0] + 2, normal.dev.super_write);
    assert_eq!(normal.dev.super_write + 1, normal.dev.barriers[1]);
    let mut new = old.clone();
    new.resize(9499, 0);
    new[3999..].fill(3);
    for cut in 1..=normal.dev.events {
        for mask in [0x00, 0x01, 0x03, 0x07, 0x0f, 0x1f, 0x3f, 0x7f, 0x80, 0x55, 0xff] {
            let mut fs = Mpfs::mount(PowerCutBlockDevice::new(stable.clone(), cut, mask)).unwrap();
            assert_eq!(change(&mut fs, ino), Err(Error::Io));
            kept_nodes_are_stored(&fs, &mut fs.dev.stable.clone());
            if cut >= normal.dev.super_write {
                assert_eq!(fs.commit_txg(), Err(Error::NeedsRemount));
            }
            let mut fs = Mpfs::mount(fs.into_device().stable).unwrap();
            let post = fs.sb.txg == before + 1;
            assert!(post || fs.sb.txg == before);
            if cut < normal.dev.super_write { assert!(!post) }
            if cut == normal.dev.events { assert!(post) }
            let name = if post { "new" } else { "old" };
            let missing = if post { "old" } else { "new" };
            assert_eq!(fs.lookup(ROOT, name).unwrap().ino, ino);
            assert_eq!(fs.lookup(ROOT, missing), Err(Error::NotFound));
            let expected = if post { &new } else { &old };
            let mut actual = vec![0; expected.len()];
            assert_eq!(fs.read(ino, 0, &mut actual).unwrap(), expected.len());
            assert_eq!(&actual, expected);
            assert_eq!(fs.stat(ino).unwrap().size, expected.len() as u64);
            assert_eq!(fs.snapshot_list().unwrap().len(), post as usize);
            assert_eq!(fs.getxattr(ino, "user.tag").is_ok(), post);
            clean(&mut fs.dev);
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[test]
fn random_page_write_amplification_on_one_tib() {
    let mut fs = Mpfs::format(Disk::new(1 << 28), [9; 16], "sparse").unwrap();
    let ino = fs.create_file(ROOT, "db", 0o600).unwrap();
    fs.truncate(ino, 1 << 36).unwrap();
    fs.commit_txg().unwrap();
    let mut rng = Rng(0xa41f0c27);
    let mut max = 0;
    for i in 0..256 {
        let start = fs.dev.writes;
        let flushes = fs.dev.flushes;
        let page = rng.next(1 << 24) as u64;
        fs.write(ino, page * 4096, &[i as u8; BLOCK_SIZE]).unwrap();
        fs.commit_txg().unwrap();
        let physical = (fs.dev.writes - start) * BLOCK_SIZE;
        max = max.max(physical);
        assert_eq!(fs.dev.flushes - flushes, 2);
        assert!(physical <= 40 * 1024, "{physical} bytes at commit {i}");
    }
    eprintln!("maximum bytes written per 4 KiB transaction: {max}");
    clean(&mut fs.dev);
}

// The model stores whole byte strings and directory slots. It shares no
// tree, extent, link-count or snapshot bookkeeping with the filesystem.
#[derive(Clone, Debug)]
struct ModelFile {
    bytes: Vec<u8>,
    symlink: bool,
    tag: Option<Vec<u8>>,
}

#[derive(Clone)]
struct Model {
    dirs: [u64; 3],
    parent: usize,
    entries: BTreeMap<usize, u64>,
    files: BTreeMap<u64, ModelFile>,
}

impl Model {
    fn slot(&self, n: usize) -> (u64, String) { (self.dirs[n % 3], format!("f{n}")) }

    fn remove(&mut self, n: usize) {
        if let Some(id) = self.entries.remove(&n) {
            if !self.entries.values().any(|&v| v == id) { self.files.remove(&id); }
        }
    }

    fn verify(&self, fs: &mut Mpfs<Disk>) {
        for (i, &dir) in self.dirs.iter().enumerate() {
            let mut expected = BTreeMap::new();
            if i == self.parent { expected.insert("sub".to_owned(), self.dirs[2]); }
            for (&n, &id) in &self.entries {
                let (d, name) = self.slot(n);
                if d == dir { expected.insert(name, id); }
            }
            let actual: Vec<_> = fs.readdir(dir, None, 100).unwrap().into_iter()
                .map(|e| (e.name, e.ino)).collect();
            assert_eq!(actual, expected.into_iter().collect::<Vec<_>>());
        }
        assert_eq!(fs.stat(self.dirs[2]).unwrap().parent_ino, self.dirs[self.parent]);
        for (&id, file) in &self.files {
            let inode = fs.stat(id).unwrap();
            assert_eq!(inode.size, file.bytes.len() as u64);
            assert_eq!(inode.nlink as usize, self.entries.values().filter(|&&v| v == id).count());
            if file.symlink {
                assert_eq!(fs.readlink(id).unwrap().as_bytes(), file.bytes);
            } else {
                let mut bytes = vec![0x77; file.bytes.len() + 1];
                assert_eq!(fs.read(id, 0, &mut bytes).unwrap(), file.bytes.len());
                assert_eq!(&bytes[..file.bytes.len()], file.bytes);
                assert_eq!(bytes[file.bytes.len()], 0x77);
            }
            assert_eq!(fs.listxattr(id).unwrap().len(), file.tag.is_some() as usize);
            assert_eq!(fs.getxattr(id, "user.tag"), file.tag.clone().ok_or(Error::NotFound));
        }
    }
}

fn differential(seed: u64) {
    let mut rng = Rng(0xbeef41a8525 ^ seed);
    let mut fs = volume();
    let a = fs.mkdir(ROOT, "a", 0o755).unwrap();
    let b = fs.mkdir(ROOT, "b", 0o755).unwrap();
    let sub = fs.mkdir(a, "sub", 0o755).unwrap();
    let mut model = Model { dirs: [a, b, sub], parent: 0, entries: BTreeMap::new(), files: BTreeMap::new() };
    let mut snap: Option<(u64, Model)> = None;
    for step in 0..1600 {
        let n = rng.next(12);
        let m = (n + 1 + rng.next(11)) % 12;
        let (dir, name) = model.slot(n);
        let (other, dest) = model.slot(m);
        let op = rng.next(32);
        if step == 1599 || op == 31 {
            fs.commit_txg().unwrap();
            clean(&mut fs.dev);
            kept_nodes_are_stored(&fs, &mut fs.dev.clone());
            if step % 2 == 1 { fs = Mpfs::mount(fs.into_device()).unwrap() }
            model.verify(&mut fs);
            assert_eq!(fs.snapshot_list().unwrap().len(), snap.is_some() as usize);
        } else if op == 30 {
            if let Some((id, _)) = snap.take() { fs.snapshot_delete(id).unwrap() }
            let id = fs.snapshot_create("checkpoint", step).unwrap();
            snap = Some((id, model.clone()));
        } else if op == 29 && snap.is_some() {
            let (id, saved) = snap.as_ref().unwrap();
            fs.snapshot_restore(*id).unwrap();
            model = saved.clone();
        } else if op == 28 {
            let p = model.parent;
            fs.rename(model.dirs[p], "sub", model.dirs[1 - p], "sub", Rename::NoReplace).unwrap();
            model.parent = 1 - p;
        } else if let Some(&id) = model.entries.get(&n) {
            let file = &model.files[&id];
            match op {
                0..=8 if !file.symlink => {
                    let pos = rng.next(9500);
                    let data = vec![rng.next(256) as u8; 1 + rng.next(750)];
                    assert_eq!(fs.write(id, pos as u64, &data).unwrap(), data.len());
                    let v = &mut model.files.get_mut(&id).unwrap().bytes;
                    v.resize(v.len().max(pos + data.len()), 0);
                    v[pos..pos + data.len()].copy_from_slice(&data);
                }
                9..=12 if !file.symlink => {
                    let len = [0, 2048, 2049, 4095, 8193, rng.next(9800)][rng.next(6)];
                    fs.truncate(id, len as u64).unwrap();
                    model.files.get_mut(&id).unwrap().bytes.resize(len, 0);
                }
                13..=14 => {
                    let tag = vec![op as u8, rng.next(256) as u8];
                    fs.setxattr(id, "user.tag", &tag).unwrap();
                    model.files.get_mut(&id).unwrap().tag = Some(tag);
                }
                15..=16 if !model.entries.contains_key(&m) => {
                    fs.hard_link(id, other, &dest).unwrap();
                    model.entries.insert(m, id);
                }
                17..=18 if !file.symlink && !model.entries.contains_key(&m) => {
                    let mut copy = file.clone();
                    copy.tag = None;
                    let clone = fs.reflink(id, other, &dest).unwrap();
                    model.entries.insert(m, clone);
                    model.files.insert(clone, copy);
                }
                19..=20 => {
                    let old = model.entries.get(&m).copied();
                    fs.rename(dir, &name, other, &dest, Rename::Replace).unwrap();
                    if old != Some(id) {
                        model.remove(m);
                        model.entries.remove(&n);
                        model.entries.insert(m, id);
                    }
                }
                21 if model.entries.contains_key(&m) => {
                    fs.rename(dir, &name, other, &dest, Rename::Exchange).unwrap();
                    let prev = model.entries.insert(m, id).unwrap();
                    model.entries.insert(n, prev);
                }
                22..=25 => {
                    if op == 22 { fs.open(id).unwrap() }
                    fs.unlink(dir, &name).unwrap();
                    if op == 22 {
                        let mut v = vec![0; file.bytes.len()];
                        assert_eq!(fs.read(id, 0, &mut v).unwrap(), v.len());
                        assert_eq!(v, file.bytes);
                        fs.close(id).unwrap();
                    }
                    model.remove(n);
                }
                _ => {
                    assert_eq!(fs.lookup(dir, &name).unwrap().ino, id);
                    let mut v = [0; 257];
                    let pos = rng.next(file.bytes.len() + 2);
                    let expected = file.bytes.get(pos..).unwrap_or_default();
                    let len = fs.read(id, pos as u64, &mut v).unwrap();
                    assert_eq!(len, expected.len().min(v.len()));
                    assert_eq!(&v[..len], &expected[..len]);
                }
            }
        } else {
            let symlink = op < 4;
            let (id, bytes) = if symlink {
                let target = format!("../f{m}");
                (fs.symlink(dir, &name, &target).unwrap(), target.into_bytes())
            } else {
                (fs.create_file(dir, &name, 0o600).unwrap(), Vec::new())
            };
            model.entries.insert(n, id);
            model.files.insert(id, ModelFile { bytes, symlink, tag: None });
        }
    }
}

// Independent seeds keep failures reproducible and each unit short.
macro_rules! seeds {
    ($($test:ident = $seed:literal),*) => {
        $(#[test] fn $test() { differential($seed) })*
    }
}

seeds!(
    model_00 = 0, model_01 = 1, model_02 = 2, model_03 = 3,
    model_04 = 4, model_05 = 5, model_06 = 6, model_07 = 7,
    model_08 = 8, model_09 = 9, model_10 = 10, model_11 = 11,
    model_12 = 12, model_13 = 13, model_14 = 14, model_15 = 15,
    model_16 = 16, model_17 = 17, model_18 = 18, model_19 = 19,
    model_20 = 20, model_21 = 21, model_22 = 22, model_23 = 23,
    model_24 = 24, model_25 = 25, model_26 = 26, model_27 = 27,
    model_28 = 28, model_29 = 29, model_30 = 30, model_31 = 31
);

#[test]
fn mount_reads_only_the_ring() {
    // The operation count is deterministic, independent of capacity or
    // volume occupancy. The elapsed time is for native release runs.
    let mut disk = Mpfs::format(Disk::new(1 << 28), [2; 16], "large").unwrap().into_device();
    let before = disk.reads;
    let start = std::time::Instant::now();
    for _ in 0..256 {
        let fs = Mpfs::mount(&mut disk).unwrap();
        assert_eq!(fs.statfs().total_blocks, 1 << 28);
    }
    let mean = start.elapsed() / 256;
    assert_eq!(disk.reads - before, 256 * 4);
    eprintln!("mean in-memory ring mount {mean:?}");
}

#[test]
fn extent_splits_clone_mutation_and_fragmented_free_tree() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "large", 0o600).unwrap();
    let original = vec![3; 400 * BLOCK_SIZE];
    fs.write(f, 0, &original).unwrap();
    let clone = fs.reflink(f, ROOT, "copy").unwrap();
    fs.commit_txg().unwrap();
    for n in 0..200 {
        fs.write(clone, n * 8192, &[5; BLOCK_SIZE]).unwrap();
    }
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert!(fs.node(format::REFS, fs.sb.refcount_tree_root).unwrap().level() > 0);
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    let mut data = vec![0; original.len()];
    fs.read(f, 0, &mut data).unwrap();
    assert_eq!(data, original);
    fs.unlink(ROOT, "large").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert!(fs.node(format::FREE, fs.sb.alloc_tree_root).unwrap().level() > 0);
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    fs.read(clone, 0, &mut data).unwrap();
    for (i, chunk) in data.chunks_exact(BLOCK_SIZE).enumerate() {
        assert_eq!(chunk, &[if i % 2 == 0 { 5 } else { 3 }; BLOCK_SIZE]);
    }
    fs.unlink(ROOT, "copy").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert_eq!(fs.sb.used_blocks, 8);
}

#[test]
fn fsck_detects_valid_crc_overlaps_leaks_and_bad_links() {
    let mut fs = volume();
    let b = fs.sb.alloc_tree_root;
    let free = fs.node(format::FREE, b).unwrap();
    assert_eq!(free.len(), 1);
    let start = format::int(free.rec(0).key, 0).unwrap();
    let len = free.rec(0).ptr().unwrap();
    let index = |start: u64, len: u64| {
        let row = btree::Rec { key: &start.to_le_bytes(), value: &len.to_le_bytes() };
        btree::Node::new(format::FREE, 0, [row]).unwrap()
    };
    fs.dev.write_block(b, &index(start + 1, len - 1).sealed(b, fs.sb.txg)).unwrap();
    assert_eq!(fsck::check(&mut fs.dev, false).leaked_blocks, 1);
    fs.dev.write_block(b, &index(start - 1, len + 1).sealed(b, fs.sb.txg)).unwrap();
    assert_eq!(fsck::check(&mut fs.dev, false).double_allocations, 1);
    fsck::repair(&mut fs.dev, false).unwrap();
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    fs.atomic(|fs| {
        let mut r = fs.stat(ROOT)?;
        r.nlink = 200;
        fs.save(&r)
    }).unwrap();
    fs.commit_txg().unwrap();
    assert!(!fsck::check(&mut fs.dev, true).clean());
    fsck::repair(&mut fs.dev, false).unwrap();
    clean(&mut fs.dev);
}

#[test]
fn emergency_leaf_scan_without_ring() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "saved", 0o600).unwrap();
    let data = [0x5a; 6500];
    fs.write(f, 0, &data).unwrap();
    fs.commit_txg().unwrap();
    for b in 0..4 { fs.dev.pages.get_mut(&b).unwrap().fill(0) }
    assert!(matches!(Mpfs::mount(&mut fs.dev), Err(Error::Corrupt)));
    let before = fs.dev.writes;
    let report = fsck::salvage(&mut fs.dev, &mut |name, bytes| {
        assert_eq!(name, "/saved");
        assert_eq!(bytes, data);
    });
    assert_eq!(report.files, 1);
    assert_eq!(fs.dev.writes, before);
}

#[test]
fn rollback_preserves_the_only_intact_ring_slot() {
    let mut fs = volume();
    let mut bad = fs.sb.clone();
    let source = fs.dev.pages[&1].clone();
    bad.used_blocks += 1;
    for txg in 2..=4 {
        bad.txg = txg;
        fs.dev.write_block(txg & 3, &bad.encode()).unwrap();
    }
    let report = fsck::rollback_to_last_valid(&mut fs.dev).unwrap();
    assert_eq!(report.source_txg, 1);
    assert!(report.txg > 4);
    assert_eq!(fs.dev.pages[&1], source);
    clean(&mut fs.dev);
}

/// Fills the volume through `f`, one block at a time, until a write is refused.
fn fill(fs: &mut Mpfs<Disk>, f: u64) -> u64 {
    let mut page = 0;
    loop {
        match fs.write(f, page * 4096, &[7; BLOCK_SIZE]) {
            Ok(_) => page += 1,
            Err(e) => {
                assert_eq!(e, Error::NoSpace);
                return page
            }
        }
    }
}

#[test]
fn a_full_volume_still_deletes_commits_and_gets_its_space_back() {
    for blocks in [64, 512, 4096] {
        let mut fs = Mpfs::format(Disk::new(blocks), [6; 16], "full").unwrap();
        let keep = fs.create_file(ROOT, "keep", 0o600).unwrap();
        fs.write(keep, 0, b"keep").unwrap();
        let big = fs.create_file(ROOT, "big", 0o600).unwrap();
        fs.commit_txg().unwrap();
        let empty = fs.statfs().free_blocks;
        let pages = fill(&mut fs, big);
        assert!(pages > empty * 3 / 4, "{pages} of {empty} blocks were writable");
        // The full state is durable, and so is the way out of it.
        for _ in 0..8 {
            fs.commit_txg().unwrap();
            assert_eq!(fs.write(big, pages * 4096, &[1; 64 * BLOCK_SIZE]), Err(Error::NoSpace));
        }
        clean(&mut fs.dev);
        let mut fs = Mpfs::mount(fs.into_device()).unwrap();
        fs.truncate(big, (pages / 2) * 4096 + 5).unwrap();
        fs.commit_txg().unwrap();
        assert!(fill(&mut fs, big) > pages / 3, "the first half is written anew into the freed one");
        fs.commit_txg().unwrap();
        fs.open(big).unwrap();
        fs.unlink(ROOT, "big").unwrap();
        fs.commit_txg().unwrap();
        // The machine stops with the deleted file open: the next mount reaps it, still full.
        let mut fs = Mpfs::mount(fs.into_device()).unwrap();
        fs.commit_txg().unwrap();
        fs.commit_txg().unwrap();
        clean(&mut fs.dev);
        assert!(fs.statfs().free_blocks + 2 >= empty, "{} of {empty}", fs.statfs().free_blocks);
        let again = fs.create_file(ROOT, "again", 0o600).unwrap();
        fs.write(again, 0, &vec![9; pages as usize / 2 * BLOCK_SIZE]).unwrap();
        fs.commit_txg().unwrap();
        clean(&mut fs.dev);
        let mut buf = [0; 4];
        fs.read(keep, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"keep");
    }
}

#[test]
fn a_full_volume_deletes_a_file_with_many_attributes() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "tagged", 0o600).unwrap();
    for i in 0..200 { fs.setxattr(f, &format!("user.{i:03}"), &[i as u8; 1300]).unwrap() }
    let big = fs.create_file(ROOT, "big", 0o600).unwrap();
    fill(&mut fs, big);
    fs.commit_txg().unwrap();
    fs.unlink(ROOT, "tagged").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
    assert_eq!(fs.stat(f), Err(Error::NotFound));
}

#[test]
fn deferred_blocks_are_kept_as_ranges() {
    let mut fs = Mpfs::format(Disk::new(1 << 16), [3; 16], "ranges").unwrap();
    let f = fs.create_file(ROOT, "f", 0o600).unwrap();
    fs.write(f, 0, &vec![1; 20_000 * BLOCK_SIZE]).unwrap();
    fs.commit_txg().unwrap();
    fs.unlink(ROOT, "f").unwrap();
    let deferred = &fs.space.as_ref().unwrap().deferred_free;
    assert!(deferred.count > 20_000);
    assert!(deferred.ranges() < 40, "{} ranges", deferred.ranges());
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
}

#[test]
fn contradictory_free_space_asks_for_a_remount() {
    let mut fs = volume();
    let f = fs.create_file(ROOT, "f", 0o600).unwrap();
    fs.write(f, 0, &[4; 9000]).unwrap();
    fs.commit_txg().unwrap();
    // A block of the committed tree listed as free: deleting its owner frees it twice.
    let root = fs.stat(f).unwrap().extent_root;
    fs.space.as_mut().unwrap().free.insert(root, 1).unwrap();
    fs.unlink(ROOT, "f").unwrap();
    assert_eq!(fs.commit_txg(), Err(Error::NeedsRemount));
    assert_eq!(fs.create_file(ROOT, "g", 0o600), Err(Error::NeedsRemount));
    let mut fs = Mpfs::mount(fs.into_device()).unwrap();
    assert_eq!(fs.lookup(ROOT, "f").unwrap().ino, f);
    fs.unlink(ROOT, "f").unwrap();
    fs.commit_txg().unwrap();
    clean(&mut fs.dev);
}
