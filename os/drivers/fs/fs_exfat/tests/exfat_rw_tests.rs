//! Read-write round trips, checked by remounting and by an independent volume audit.
use fs_common::{
    cache::BlockCache, path::resolve_path, BlockReader, BlockWriter, FileKind, FsDirEntry,
    FsError, ReadOnlyFs, ReadWriteFs, Rename,
};
use fs_exfat::{format, ExFatFs};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

const CLUSTER: usize = 4096;

#[derive(Clone)]
struct VecBlockDevice(Rc<RefCell<Vec<u8>>>);

impl BlockReader for VecBlockDevice {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        self.0.borrow().len() as u64 / 512
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let at = lba as usize * 512;
        buf.copy_from_slice(&self.0.borrow()[at..at + buf.len()]);
        Ok(())
    }
}

impl BlockWriter for VecBlockDevice {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        assert_eq!(buf.len() % 512, 0);
        let at = lba as usize * 512;
        self.0.borrow_mut()[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), FsError> {
        Ok(())
    }
}

type Fs = ExFatFs<VecBlockDevice>;

/// A fresh volume with `free` MiB of extra space, left by deleting a sparse file.
fn volume(free: usize) -> VecBlockDevice {
    let ballast = vec![0; free << 20];
    let files: &[(&str, &[u8])] = &[("/images/ballast", &ballast)];
    let mut bytes = vec![0; format::volume_size(files).unwrap() as usize];
    format::format(files, 0, |at, data| {
        bytes[at as usize..at as usize + data.len()].copy_from_slice(data);
        Ok(())
    })
    .unwrap();
    let disk = VecBlockDevice(Rc::new(RefCell::new(bytes)));
    let mut fs = mount(&disk);
    let images = fs.lookup(1, "images").unwrap().ino;
    fs.unlink(images, "ballast").unwrap();
    fs.sync().unwrap();
    disk
}

fn mount(disk: &VecBlockDevice) -> Fs {
    ExFatFs::mount(BlockCache::new(disk.clone(), 65536).unwrap()).unwrap()
}

fn free(fs: &mut Fs) -> u64 {
    fs.statfs().unwrap().free_blocks
}

fn read(fs: &mut Fs, ino: u64) -> Vec<u8> {
    let size = fs.stat(ino).unwrap().size as usize;
    let handle = fs.open_file(ino).unwrap();
    let mut out = vec![0xee; size];
    assert_eq!(fs.read_file(handle, 0, &mut out), Ok(size));
    fs.try_close_file(handle).unwrap();
    out
}

fn names(fs: &mut Fs, dir: u64) -> BTreeSet<String> {
    let mut entries: Vec<FsDirEntry> = Vec::new();
    let mut cursor = 0;
    while cursor != u64::MAX {
        cursor = fs.read_dir(dir, cursor, 7, &mut entries).unwrap();
    }
    entries.into_iter().map(|e| e.name).collect()
}

fn path_ino(fs: &mut Fs, path: &str) -> u64 {
    resolve_path(fs, path, true).unwrap().ino
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

/// Walks the raw image without the driver: entry set checksums and name hashes,
/// exact chain lengths, no cross-links, and a bitmap equal to what is reachable.
/// Returns every path with its contents (`None` for directories).
struct Audit<'a> {
    disk: &'a [u8],
    fat: usize,
    heap: usize,
    owned: BTreeSet<u32>,
    tree: BTreeMap<String, Option<Vec<u8>>>,
    fragmented: BTreeSet<String>,
}

fn le(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b))
}

impl Audit<'_> {
    fn run(disk: &VecBlockDevice) -> (BTreeMap<String, Option<Vec<u8>>>, BTreeSet<String>) {
        let disk = disk.0.borrow();
        assert_eq!(disk[106] & 2, 0, "volume left dirty");
        let at = |off: usize| le(&disk[off..off + 4]) as usize;
        let mut audit = Audit {
            fat: at(80) * 512,
            heap: at(88) * 512,
            disk: &disk,
            owned: BTreeSet::new(),
            tree: BTreeMap::new(),
            fragmented: BTreeSet::new(),
        };
        let root = audit.stream(at(96) as u32, None, false);
        let mut bitmap = Vec::new();
        for slot in root.chunks(32) {
            if slot[0] == 0x81 || slot[0] == 0x82 {
                let data = audit.stream(le(&slot[20..24]) as u32, Some(le(&slot[24..32])), false);
                if slot[0] == 0x81 {
                    bitmap = data;
                }
            }
        }
        audit.dir("", &root);
        for cluster in 2..at(92) as u32 + 2 {
            let bit = (cluster - 2) as usize;
            assert_eq!(
                bitmap[bit / 8] & 1 << (bit % 8) != 0,
                audit.owned.contains(&cluster),
                "bitmap disagrees about cluster {cluster}"
            );
        }
        (audit.tree, audit.fragmented)
    }

    fn stream(&mut self, mut cluster: u32, length: Option<u64>, contiguous: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let count = length.map(|n| n.div_ceil(CLUSTER as u64));
        if count == Some(0) {
            assert_eq!(cluster, 0);
            return out;
        }
        let mut seen = 0;
        loop {
            assert!(self.owned.insert(cluster), "cluster {cluster} cross-linked");
            let at = self.heap + (cluster as usize - 2) * CLUSTER;
            out.extend_from_slice(&self.disk[at..at + CLUSTER]);
            seen += 1;
            if contiguous {
                if Some(seen) == count {
                    break;
                }
                cluster += 1;
                continue;
            }
            let link = self.fat + cluster as usize * 4;
            cluster = le(&self.disk[link..link + 4]) as u32;
            if cluster == u32::MAX {
                assert!(count.map_or(true, |n| n == seen), "chain length");
                break;
            }
            assert!(count.map_or(true, |n| seen < n), "chain too long");
        }
        if let Some(n) = length {
            out.truncate(n as usize);
        }
        out
    }

    fn dir(&mut self, path: &str, slots: &[u8]) {
        let mut i = 0;
        while i < slots.len() && slots[i] != 0 {
            if slots[i] != 0x85 {
                assert!(slots[i] < 0x80 || path.is_empty(), "stray entry {:#x}", slots[i]);
                i += 32;
                continue;
            }
            let count = usize::from(slots[i + 1]);
            let set = &slots[i..i + 32 * (count + 1)];
            let sum = set.iter().enumerate().fold(0u16, |s, (j, &b)| match j {
                2 | 3 => s,
                _ => s.rotate_right(1).wrapping_add(u16::from(b)),
            });
            assert_eq!(u64::from(sum), le(&set[2..4]), "set checksum");
            let stream = &set[32..64];
            assert_eq!(stream[0], 0xc0);
            let units: Vec<u16> = set[64..]
                .chunks(32)
                .flat_map(|slot| {
                    assert_eq!(slot[0], 0xc1);
                    slot[2..].chunks(2).map(|p| le(p) as u16)
                })
                .collect();
            let len = usize::from(stream[3]);
            assert_eq!(count, 1 + len.div_ceil(15));
            assert!(units[len..].iter().all(|&u| u == 0));
            let hash = units[..len].iter().fold(0u16, |mut s, &u| {
                let mut upper = char::from_u32(u.into()).map(|c| c.to_uppercase());
                let u = match upper.as_mut().map(|i| (i.next(), i.next())) {
                    Some((Some(c), None)) if c.len_utf16() == 1 => c as u16,
                    _ => u,
                };
                for b in u.to_le_bytes() {
                    s = s.rotate_right(1).wrapping_add(u16::from(b));
                }
                s
            });
            assert_eq!(u64::from(hash), le(&stream[4..6]), "name hash");
            let name = format!("{path}/{}", String::from_utf16(&units[..len]).unwrap());
            let (valid, length) = (le(&stream[8..16]), le(&stream[24..32]));
            assert!(valid <= length);
            let contiguous = stream[1] & 2 != 0;
            if !contiguous && length > CLUSTER as u64 {
                self.fragmented.insert(name.clone());
            }
            let mut data = self.stream(le(&stream[20..24]) as u32, Some(length), contiguous);
            data[valid as usize..].fill(0);
            if set[4] & 0x10 != 0 {
                self.tree.insert(name.clone(), None);
                self.dir(&name, &data);
            } else {
                assert!(self.tree.insert(name, Some(data)).is_none());
            }
            i += 32 * (count + 1);
        }
    }
}

#[test]
fn trash_workflow_long_names_and_fragmentation_survive_remount() {
    let disk = volume(2);
    let mut fs = mount(&disk);
    assert!(fs.statfs().unwrap().read_only);
    let mut fs = ExFatFs::mount_rw(BlockCache::new(disk.clone(), 65536).unwrap()).unwrap();
    assert!(!fs.statfs().unwrap().read_only);
    fs.set_clock(1_800_000_001_250_000_000);
    let trash = fs.mkdir(1, ".Trashes", 0o700).unwrap();
    let user = fs.mkdir(trash, "501", 0o700).unwrap();
    let files = fs.mkdir(user, "files", 0o700).unwrap();
    let info = fs.mkdir(user, "info", 0o700).unwrap();
    assert_eq!(fs.stat(files).unwrap().mode, 0o40755);

    let long = "Zürich Ünïcode 波形 🚀 report with a name well past thirty units.txt";
    let doc = fs.create(1, long, 0o644).unwrap();
    assert_eq!(fs.create(1, &long.to_uppercase(), 0o644), Err(FsError::Exists));
    assert_eq!(fs.mkdir(1, ".trashes", 0o755), Err(FsError::Exists));
    let st = fs.stat(doc).unwrap();
    assert_eq!((st.size, st.mode, st.mtime_sec), (0, 0o100644, 1_800_000_001));
    assert_eq!(fs.write_at(doc, 0, &pattern(5000, 1)), Ok(5000));
    // Another allocation right behind forces the first file to fragment.
    let wall = fs.create(files, "wall", 0o644).unwrap();
    fs.write_at(wall, 0, &pattern(100, 2)).unwrap();
    let handle = fs.open_file(doc).unwrap();
    let mut head = [0; 16];
    fs.read_file(handle, 0, &mut head).unwrap();
    let body = pattern(30_000, 1);
    fs.write_at(doc, 5000, &body[5000..]).unwrap();
    // The handle opened while the file was contiguous follows the new chain.
    let mut tail = [0; 100];
    assert_eq!(fs.read_file(handle, 29_900, &mut tail), Ok(100));
    assert_eq!(tail, body[29_900..]);
    fs.close_file(handle);

    fs.rename(1, long, files, long, Rename::NoReplace).unwrap();
    let note = fs.create(info, "report.trashinfo", 0o600).unwrap();
    fs.write_at(note, 0, b"Path=/report").unwrap();
    let longest = "x".repeat(255);
    fs.create(info, &longest, 0o644).unwrap();
    assert_eq!(read(&mut fs, doc), body);
    fs.sync().unwrap();

    let (tree, fragmented) = Audit::run(&disk);
    let moved = format!("/.Trashes/501/files/{long}");
    assert_eq!(tree[&moved].as_ref().unwrap(), &body);
    assert!(fragmented.contains(&moved));
    assert_eq!(tree[&format!("/.Trashes/501/info/{longest}")], Some(Vec::new()));

    let mut fs = mount(&disk);
    let st = resolve_path(&mut fs, &moved.to_uppercase(), true).unwrap();
    assert_eq!((st.size, st.mtime_sec), (30_000, 1_800_000_001));
    assert_eq!(read(&mut fs, st.ino), body);
    let note = path_ino(&mut fs, ".Trashes/501/info/report.trashinfo");
    assert_eq!(read(&mut fs, note), b"Path=/report");
    // Cross-checks every allocation inside the driver too.
    assert!(fs.file_extents(&moved).unwrap().len() > 1);
    // A write through a plain mount prepares the volume on demand.
    fs.write_at(st.ino, 1, b"later").unwrap();
    fs.sync().unwrap();
    assert_eq!(&Audit::run(&disk).0[&moved].as_ref().unwrap()[..7], &[1, b'l', b'a', b't', b'e', b'r', 7]);
}

#[test]
fn sparse_writes_and_truncation_leak_nothing() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let file = fs.create(1, "sparse", 0o644).unwrap();
    let initial = free(&mut fs);
    let mut model = Vec::new();
    let mut seed = 7u32;
    for step in 0..60u8 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let at = (seed >> 8) as usize % 40_000;
        if step % 7 == 6 {
            fs.truncate(file, at as u64).unwrap();
            model.resize(at, 0);
        } else {
            let data = pattern((seed % 9000) as usize + 1, step);
            fs.write_at(file, at as u64, &data).unwrap();
            model.resize(model.len().max(at + data.len()), 0);
            model[at..at + data.len()].copy_from_slice(&data);
        }
        assert_eq!(read(&mut fs, file), model, "step {step}");
        assert_eq!(free(&mut fs), initial - model.len().div_ceil(CLUSTER) as u64);
    }
    fs.truncate(file, 100_000).unwrap();
    model.resize(100_000, 0);
    fs.sync().unwrap();
    assert_eq!(Audit::run(&disk).0["/sparse"].as_ref().unwrap(), &model);
    fs.truncate(file, 4097).unwrap();
    fs.sync().unwrap();
    assert_eq!(Audit::run(&disk).0["/sparse"].as_ref().unwrap(), &model[..4097]);
    fs.truncate(file, 0).unwrap();
    assert_eq!(free(&mut fs), initial);
    assert_eq!(fs.write_at(file, u64::MAX - 1, b"ab"), Err(FsError::TooLarge));
    assert_eq!(fs.write_at(file, 1 << 40, b"ab"), Err(FsError::NoSpace));
    assert_eq!(fs.truncate(file, 1 << 40), Err(FsError::NoSpace));
    fs.sync().unwrap();
    assert_eq!(Audit::run(&disk).0["/sparse"], Some(Vec::new()));
    let mut fs = mount(&disk);
    assert_eq!(free(&mut fs), initial);
}

#[test]
fn unlink_rmdir_and_open_unlinked_files() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let dir = fs.mkdir(1, "dir", 0o755).unwrap();
    let initial = free(&mut fs);
    let file = fs.create(dir, "open", 0o644).unwrap();
    fs.write_at(file, 0, &pattern(9000, 3)).unwrap();
    assert_eq!(fs.rmdir(1, "dir"), Err(FsError::NotEmpty));
    assert_eq!(fs.rmdir(dir, "open"), Err(FsError::NotADir));
    assert_eq!(fs.unlink(1, "dir"), Err(FsError::IsADir));
    assert_eq!(fs.rmdir(1, "."), Err(FsError::InvalidArg));
    let first = fs.open_file(file).unwrap();
    let second = fs.open_file(file).unwrap();
    fs.unlink(dir, "OPEN").unwrap();
    assert_eq!(fs.lookup(dir, "open"), Err(FsError::NotFound));
    // A new file may take over the directory slot but not the inode number.
    let reuse = fs.create(dir, "open", 0o644).unwrap();
    assert_ne!(reuse, file);
    fs.write_at(file, 9000, b"still writable").unwrap();
    let mut out = [0; 14];
    assert_eq!(fs.read_file(first, 9000, &mut out), Ok(14));
    assert_eq!(&out, b"still writable");
    assert_eq!(fs.stat(reuse).unwrap().size, 0);
    fs.try_close_file(first).unwrap();
    fs.sync().unwrap();
    assert_eq!(free(&mut fs), initial - 3, "freed while still open");
    assert_eq!(disk.0.borrow()[106] & 2, 2, "orphan clusters leave the volume dirty");
    fs.close_file(second);
    assert_eq!(free(&mut fs), initial);
    assert_eq!(fs.stat(file), Err(FsError::NotFound));
    assert_eq!(fs.try_close_file(second), Err(FsError::InvalidArg));
    fs.unlink(dir, "open").unwrap();
    fs.rmdir(1, "dir").unwrap();
    assert_eq!(fs.stat(dir), Err(FsError::NotFound));
    fs.sync().unwrap();
    assert!(!Audit::run(&disk).0.contains_key("/dir"));
}

#[test]
fn rename_modes_keep_inodes_and_refuse_cycles() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let a = fs.mkdir(1, "a", 0o755).unwrap();
    let b = fs.mkdir(a, "b", 0o755).unwrap();
    let report = fs.create(a, "report.txt", 0o644).unwrap();
    fs.write_at(report, 0, b"report").unwrap();
    let other = fs.create(b, "other", 0o644).unwrap();
    fs.write_at(other, 0, &pattern(8192, 4)).unwrap();

    fs.rename(a, "report.txt", a, "Report.txt", Rename::NoReplace).unwrap();
    assert!(names(&mut fs, a).contains("Report.txt"));
    assert_eq!(fs.lookup(a, "report.TXT").unwrap().ino, report);
    assert_eq!(
        fs.rename(a, "Report.txt", a, "Report.txt", Rename::NoReplace),
        Err(FsError::Exists)
    );
    fs.rename(a, "report.txt", a, "Report.txt", Rename::Replace).unwrap();
    assert_eq!(
        fs.rename(a, "Report.txt", b, "OTHER", Rename::NoReplace),
        Err(FsError::Exists)
    );
    assert_eq!(fs.rename(a, "b", a, "Report.txt", Rename::Replace), Err(FsError::NotADir));
    assert_eq!(fs.rename(a, "Report.txt", a, "b", Rename::Replace), Err(FsError::IsADir));
    for (into, mode) in [(a, Rename::Replace), (b, Rename::NoReplace)] {
        assert_eq!(fs.rename(1, "a", into, "self", mode), Err(FsError::InvalidArg));
    }
    assert_eq!(fs.rename(1, "a", a, "b", Rename::Exchange), Err(FsError::InvalidArg));
    assert_eq!(fs.rename(a, "nothing", a, "x", Rename::Replace), Err(FsError::NotFound));
    assert_eq!(fs.rename(a, "b", a, "x", Rename::Exchange), Err(FsError::NotFound));

    // Exchange a file with a directory across directories.
    let keep = fs.create(1, "keep", 0o644).unwrap();
    fs.rename(1, "keep", a, "b", Rename::Exchange).unwrap();
    assert_eq!(fs.lookup(1, "keep").unwrap().ino, b);
    assert_eq!(fs.lookup(a, "b").unwrap().ino, keep);
    assert_eq!(fs.lookup(b, "other").unwrap().ino, other);
    assert_eq!(fs.stat(b).unwrap().kind, FileKind::Dir);
    fs.rename(1, "keep", a, "b", Rename::Exchange).unwrap();
    assert_eq!(fs.lookup(a, "b").unwrap().ino, b);

    // Replacing a file frees it, unless a handle keeps it.
    let before = free(&mut fs);
    fs.rename(a, "Report.txt", b, "other", Rename::Replace).unwrap();
    assert_eq!(free(&mut fs), before + 2);
    assert_eq!(fs.lookup(b, "other").unwrap().ino, report);
    assert_eq!(fs.stat(other), Err(FsError::NotFound));
    assert_eq!(read(&mut fs, report), b"report");

    // Cross-directory moves to longer and shorter names, then onto an empty directory.
    let longer = "a much longer name that needs several more name entries than before";
    fs.rename(b, "other", 1, longer, Rename::Replace).unwrap();
    assert_eq!(fs.lookup(1, longer).unwrap().ino, report);
    fs.rename(1, longer, 1, "s", Rename::NoReplace).unwrap();
    fs.mkdir(1, "empty", 0o755).unwrap();
    fs.rename(a, "b", 1, "empty", Rename::Replace).unwrap();
    assert_eq!(fs.lookup(1, "empty").unwrap().ino, b);
    fs.create(b, "child", 0o644).unwrap();
    assert_eq!(fs.rename(1, "a", 1, "empty", Rename::Replace), Err(FsError::NotEmpty));
    fs.write_at(report, 6, b"!").unwrap();
    fs.sync().unwrap();

    let tree = Audit::run(&disk).0;
    assert_eq!(tree["/s"].as_deref(), Some(&b"report!"[..]));
    assert_eq!(tree["/empty/child"], Some(Vec::new()));
    assert_eq!(tree["/a"], None);
    assert_eq!(tree["/keep"], Some(Vec::new()));
    let mut fs = mount(&disk);
    assert_eq!(names(&mut fs, 1), ["a", "boot", "empty", "images", "keep", "rescue", "s"].map(String::from).into());
}

#[test]
fn directory_growth_slot_reuse_and_full_volume() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let dir = fs.mkdir(1, "many", 0o755).unwrap();
    let name = |i: usize| format!("a long file name that needs several entry slots {i:03}");
    let inos: Vec<u64> = (0..100)
        .map(|i| {
            let ino = fs.create(dir, &name(i), 0o644).unwrap();
            fs.write_at(ino, 0, name(i).as_bytes()).unwrap();
            ino
        })
        .collect();
    assert!(fs.stat(dir).unwrap().size > 4 * CLUSTER as u64);
    fs.sync().unwrap();
    let (tree, fragmented) = Audit::run(&disk);
    assert!(fragmented.contains("/many"));
    assert_eq!(tree.keys().filter(|p| p.starts_with("/many/")).count(), 100);

    let mut fs = mount(&disk);
    for (i, &ino) in inos.iter().enumerate() {
        // Cold inode numbers resolve, also for sets crossing a cluster boundary.
        assert_eq!(read(&mut fs, ino), name(i).as_bytes());
    }
    let dir = path_ino(&mut fs, "many");
    assert_eq!(names(&mut fs, dir), (0..100).map(name).collect());
    for i in (0..100).step_by(2) {
        fs.unlink(dir, &name(i)).unwrap();
    }
    let size = fs.stat(dir).unwrap().size;
    for i in (0..100).step_by(2) {
        fs.create(dir, &name(i), 0o644).unwrap();
    }
    assert_eq!(fs.stat(dir).unwrap().size, size, "deleted slots are reused");

    let big = fs.create(1, "big", 0o644).unwrap();
    let room = free(&mut fs) * CLUSTER as u64;
    assert_eq!(fs.write_at(big, 0, &vec![1; room as usize + 1]), Err(FsError::NoSpace));
    fs.truncate(big, room).unwrap();
    assert_eq!(free(&mut fs), 0);
    assert_eq!(fs.mkdir(1, "no room", 0o755), Err(FsError::NoSpace));
    let small = fs.create(1, "small", 0o644).unwrap();
    assert_eq!(fs.write_at(small, 0, b"x"), Err(FsError::NoSpace));
    // Replacing and shortening names need no space.
    fs.rename(1, "small", 1, "big", Rename::Replace).unwrap();
    assert_eq!(free(&mut fs), room / CLUSTER as u64);
    fs.rename(dir, &name(1), dir, "short", Rename::NoReplace).unwrap();
    fs.sync().unwrap();
    let tree = Audit::run(&disk).0;
    assert_eq!(tree["/big"], Some(Vec::new()));
    assert_eq!(tree.keys().filter(|p| p.starts_with("/many/")).count(), 100);
}

#[test]
fn metadata_names_and_unsupported_operations() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let file = fs.create(1, "file", 0o444).unwrap();
    assert_eq!(fs.stat(file).unwrap().mode, 0o100444);
    fs.chmod(file, 0o600).unwrap();
    assert_eq!(fs.stat(file).unwrap().mode, 0o100644);
    fs.utimens(file, 1_700_000_000_000_000_000, 1_700_000_003_000_000_000).unwrap();
    fs.chmod(file, 0o400).unwrap();
    for bad in ["", ".", "..", "a/b", "a\0b", "a:b", "a*b", "q?", "tab\t"] {
        assert_eq!(fs.create(1, bad, 0o644), Err(FsError::InvalidArg), "{bad:?}");
    }
    assert_eq!(fs.create(1, &"x".repeat(256), 0o644), Err(FsError::NameTooLong));
    assert_eq!(fs.create(file, "child", 0o644), Err(FsError::NotADir));
    assert_eq!(fs.write_at(1, 0, b"x"), Err(FsError::IsADir));
    assert_eq!(fs.link(file, 1, "hard"), Err(FsError::Unsupported));
    assert_eq!(fs.symlink(1, "soft", "file"), Err(FsError::Unsupported));
    assert_eq!(fs.setxattr(file, "user.a", b"v"), Err(FsError::Unsupported));
    assert_eq!(fs.getxattr(file, "user.a"), Err(FsError::NoData));
    assert_eq!(fs.removexattr(file, "user.a"), Err(FsError::NoData));
    assert_eq!(fs.listxattr(file), Ok(Vec::new()));
    fs.sync().unwrap();
    Audit::run(&disk);
    let mut fs = mount(&disk);
    let st = fs.lookup(1, "file").unwrap();
    assert_eq!((st.mode, st.atime_sec, st.mtime_sec), (0o100444, 1_700_000_000, 1_700_000_003));
}

/// A volume of 512-byte sectors behind a device that moves whole 4 KiB blocks only, as the
/// kernel serves a Home partition.
struct Blocks4k(VecBlockDevice);

impl BlockReader for Blocks4k {
    fn sector_size(&self) -> u32 {
        4096
    }
    fn sector_count(&self) -> u64 {
        self.0.sector_count() / 8
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        assert_eq!(buf.len() % 4096, 0);
        self.0.read_sectors(lba * 8, buf)
    }
}

impl BlockWriter for Blocks4k {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        assert_eq!(buf.len() % 4096, 0);
        self.0.write_sectors(lba * 8, buf)
    }
    fn flush(&mut self) -> Result<(), FsError> {
        self.0.flush()
    }
}

#[test]
fn small_sector_volumes_write_through_4k_blocks() {
    let disk = volume(1);
    assert_eq!(disk.0.borrow().len() % 4096, 0);
    let open = || ExFatFs::mount_rw(BlockCache::new(Blocks4k(disk.clone()), 65536).unwrap()).unwrap();
    let mut fs = open();
    let dir = fs.mkdir(1, "models", 0o755).unwrap();
    let file = fs.create(dir, "weights", 0o644).unwrap();
    assert_eq!(fs.write_at(file, 0, &pattern(70_001, 3)), Ok(70_001));
    assert_eq!(fs.write_at(file, 4097, &pattern(513, 9)), Ok(513));
    fs.sync().unwrap();
    drop(fs);
    let mut want = pattern(70_001, 3);
    want[4097..4097 + 513].copy_from_slice(&pattern(513, 9));
    assert_eq!(Audit::run(&disk).0["/models/weights"], Some(want.clone()));
    let mut fs = open();
    let file = fs.lookup(1, "models").and_then(|d| fs.lookup(d.ino, "weights")).unwrap().ino;
    let handle = fs.open_file(file).unwrap();
    let mut got = vec![0; want.len()];
    assert_eq!(fs.read_file(handle, 0, &mut got), Ok(want.len()));
    assert!(got == want);
}

/// Records what reaches the medium: sector writes, and the flushes between them.
struct Journal {
    disk: VecBlockDevice,
    log: Rc<RefCell<Vec<Option<(usize, Vec<u8>)>>>>,
}

impl BlockReader for Journal {
    fn sector_size(&self) -> u32 {
        512
    }
    fn sector_count(&self) -> u64 {
        self.disk.sector_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.disk.read_sectors(lba, buf)
    }
}

impl BlockWriter for Journal {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        self.log.borrow_mut().push(Some((lba as usize * 512, buf.to_vec())));
        self.disk.write_sectors(lba, buf)
    }
    fn flush(&mut self) -> Result<(), FsError> {
        self.log.borrow_mut().push(None);
        Ok(())
    }
}

#[test]
fn a_reset_at_any_write_leaves_the_old_or_the_new_entry_set() {
    let disk = volume(1);
    let mut fs = mount(&disk);
    let old = pattern(CLUSTER, 1);
    let ino = fs.create(1, "f", 0o644).unwrap();
    fs.write_at(ino, 0, &old).unwrap();
    fs.sync().unwrap();
    drop(fs);
    let before = disk.0.borrow().clone();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut fs = ExFatFs::mount(BlockCache::new(Journal { disk: disk.clone(), log: log.clone() }, 65536).unwrap()).unwrap();
    let ino = fs.lookup(1, "f").unwrap().ino;
    let new = pattern(3 * CLUSTER, 2);
    fs.write_at(ino, CLUSTER as u64, &new).unwrap();
    drop(fs);
    let log = log.borrow();
    let sector = ino as usize / 512 * 512;
    let set = |write: &Option<(usize, Vec<u8>)>| write.as_ref().is_some_and(|w| w.0 == sector);
    assert_eq!(log.iter().filter(|write| set(write)).count(), 1, "stream and primary change in one sector write");
    let published = log.iter().position(set).unwrap();
    assert!(published > 1 && log[published - 1].is_none(), "data, bitmap and FAT are flushed first");
    let crashed = VecBlockDevice(Rc::new(RefCell::new(before)));
    for (i, write) in log.iter().enumerate() {
        if let Some((at, bytes)) = write {
            crashed.0.borrow_mut()[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        let mut fs = mount(&crashed);
        let ino = fs.lookup(1, "f").expect("the set stays valid").ino;
        let expected = if i < published { old.clone() } else { [&old[..], &new].concat() };
        assert_eq!(read(&mut fs, ino), expected, "after write {i}");
    }
}
