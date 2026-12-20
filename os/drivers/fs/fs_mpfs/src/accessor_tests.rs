use crate::{accessor::*, format, fs, Error, Mpfs, MpfsBlockDevice, ROOT};
use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};

/// A fresh host directory, removed when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("mpfs-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf { self.0.join(name) }
    fn str(&self, name: &str) -> String { self.path(name).to_str().unwrap().into() }
}

impl Drop for Dir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

const RO: OpenOpts = OpenOpts { rw: false, offset: None, size: None, part: None };
const RW: OpenOpts = OpenOpts { rw: true, offset: None, size: None, part: None };

fn host(path: &Path) -> File { OpenOptions::new().read(true).write(true).open(path).unwrap() }

fn container(dir: &Dir) -> PathBuf {
    let path = dir.path("home.mpfs");
    format_container(&path, 4, "home").unwrap();
    path
}

fn raw(s: &mut MpfsSession, words: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    let outcome = s.exec(words, &mut out).unwrap_or_else(|e| panic!("{words:?}: {e}"));
    assert_eq!(outcome, ExecOutcome::Continue, "{words:?}: {}", String::from_utf8_lossy(&out));
    out
}

fn run(s: &mut MpfsSession, words: &[&str]) -> String { String::from_utf8(raw(s, words)).unwrap() }

fn fail(s: &mut MpfsSession, words: &[&str]) -> String {
    s.exec(words, &mut Vec::new()).expect_err(&format!("{words:?} should fail"))
}

fn cli(args: &[&str]) -> (i32, String, String) {
    let args: Vec<_> = args.iter().map(|&a| a.into()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::accessor::run(&args, &mut &b""[..], &mut out, &mut err);
    (code, String::from_utf8_lossy(&out).into(), String::from_utf8_lossy(&err).into())
}

#[test]
fn window_refuses_writes_and_out_of_bounds() {
    let dir = Dir::new("window");
    let path = dir.path("disk");
    std::fs::write(&path, vec![0xa5; 6 * 4096]).unwrap();
    let block = [1; 4096];
    let mut read = [0; 4096];
    let mut ro = WindowBlockDevice::new(host(&path), 4096, 3 * 4096 + 100, true).unwrap();
    assert_eq!(ro.block_count(), 3);
    assert_eq!(ro.write_block(0, &block), Err(Error::Invalid));
    assert_eq!(ro.flush(), Err(Error::Invalid));
    assert_eq!(ro.read_block(3, &mut read), Err(Error::Invalid));
    let mut rw = WindowBlockDevice::new(host(&path), 4096, 3 * 4096 + 100, false).unwrap();
    for b in [3, 4, u64::MAX / 4096, u64::MAX] {
        assert_eq!(rw.write_block(b, &block), Err(Error::Invalid));
        assert_eq!(rw.read_block(b, &mut read), Err(Error::Invalid));
    }
    for b in 0..3 { rw.write_block(b, &block).unwrap() }
    rw.flush().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 6 * 4096);
    assert!(bytes[..4096].iter().all(|&b| b == 0xa5));
    assert!(bytes[4096..4 * 4096].iter().all(|&b| b == 1));
    assert!(bytes[4 * 4096..].iter().all(|&b| b == 0xa5));
    assert!(WindowBlockDevice::new(host(&path), u64::MAX, 4096, true).is_err());
}

#[test]
fn format_edit_snapshot_reopen() {
    let dir = Dir::new("session");
    let image = container(&dir);
    assert!(format_container(&image, 4, "again").is_err());
    let data: Vec<u8> = (0..150_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(dir.path("in"), &data).unwrap();
    let mut sparse = vec![0; 3 << 20];
    sparse[(2 << 20) + 5] = 9;
    std::fs::write(dir.path("sparse"), &sparse).unwrap();

    let mut s = MpfsSession::open(&image, RW).unwrap();
    run(&mut s, &["mkdir", "-p", "/a/b"]);
    run(&mut s, &["mkdir", "-p", "/a/b"]);
    fail(&mut s, &["mkdir", "/a/b"]);
    run(&mut s, &["put", &dir.str("in"), "/a/b"]);
    run(&mut s, &["cp", &dir.str("sparse"), ":/sparse"]);
    assert!(run(&mut s, &["stat", "/sparse"]).contains("size: 3145728\nblocks: 256\n"));
    assert!(run(&mut s, &["ls", "-l", "/a/b"]).contains("150000"));
    assert!(run(&mut s, &["stat", "/a/b/in"]).contains("type: file"));
    run(&mut s, &["ln", "-s", "a/b/in", "/link"]);
    let mut out = Vec::new();
    s.exec_line("cat '/link'", &mut out).unwrap();
    assert_eq!(out, data);

    run(&mut s, &["cp", "--reflink", "/a/b/in", "/clone"]);
    run(&mut s, &["cp", "/a/b/in", "/copy"]);
    run(&mut s, &["truncate", "/clone", "10"]);
    assert_eq!(raw(&mut s, &["cat", "/a/b/in"]), data);
    run(&mut s, &["mv", "/copy", "/a"]);
    run(&mut s, &["touch", "/a/empty"]);
    run(&mut s, &["rm", "/clone"]);
    fail(&mut s, &["rmdir", "/a"]);
    fail(&mut s, &["rm", "/a/b/.."]);
    fail(&mut s, &["cp", "/a/copy", "/a/copy"]);
    run(&mut s, &["snap", "create", "before"]);

    run(&mut s, &["rm", "/a/b/in"]);
    run(&mut s, &["mv", "/a/copy", "/gone"]);
    run(&mut s, &["mkdir", "/later"]);
    // A file that does not fit leaves the old one and no temporary behind.
    std::fs::write(dir.path("huge"), vec![1; 8 << 20]).unwrap();
    assert!(fail(&mut s, &["put", &dir.str("huge"), "/gone"]).contains("no space"));
    assert_eq!(raw(&mut s, &["cat", "/gone"]), data);
    assert!(!run(&mut s, &["ls", "/"]).contains("mpfs-tmp"));
    run(&mut s, &["snap", "restore", "before"]);
    run(&mut s, &["sync"]);
    drop(s);

    let mut s = MpfsSession::open(&image, RO).unwrap();
    for write in [&["rm", "/sparse"][..], &["mkdir", "/x"], &["sync"], &["rollback"], &["repair"],
        &["snap", "delete", "1"], &["put", "nowhere", "/x"]] {
        assert!(fail(&mut s, write).contains("read-only"), "{write:?}");
    }
    assert!(run(&mut s, &["snap", "list"]).contains("before"));
    assert!(!run(&mut s, &["ls"]).contains("later"));
    for (from, to) in [("/a/b/in", "out-in"), ("/a/copy", "out-copy"), ("/sparse", "out-sparse")] {
        run(&mut s, &["get", from, &dir.str(to)]);
    }
    assert_eq!(std::fs::read(dir.path("out-in")).unwrap(), data);
    assert_eq!(std::fs::read(dir.path("out-copy")).unwrap(), data);
    assert_eq!(std::fs::read(dir.path("out-sparse")).unwrap(), sparse);
    assert!(fail(&mut s, &["get", "/sparse", image.to_str().unwrap()]).contains("image"));
    assert!(run(&mut s, &["check", "--scrub"]).ends_with("clean\n"));
    assert!(run(&mut s, &["repair", "--dry-run"]).contains("would commit"));
}

#[test]
fn one_shot_command_line() {
    let dir = Dir::new("cli");
    let image = dir.str("v.mpfs");
    assert_eq!(cli(&["format", &image, "--size", "1", "--label", "cli"]).0, 0);
    assert_eq!(cli(&["--rw", &image, "mkdir", "/d"]).0, 0);
    let (code, out, _) = cli(&[&image, "ls"]);
    assert_eq!((code, out.as_str()), (0, "d/\n"));
    let (code, _, err) = cli(&[&image, "rmdir", "/d"]);
    assert!(code == 1 && err.contains("read-only"), "{err}");
    assert!(cli(&[&image, "df"]).1.contains("label: cli"));
    assert_eq!(cli(&["--bogus", &image]).0, 2);
    assert_eq!(cli(&[]).0, 2);
    assert!(cli(&["--help"]).1.contains("usage: mpfs"));
}

/// A 512-byte-sector GPT disk filled with 0xA5 outside its tables.
fn gpt_disk(path: &Path, parts: &[([u8; 16], u64, u64)]) {
    let mut disk = vec![0xa5; 3 << 20];
    disk[..34 * 512].fill(0);
    for (i, &(kind, first, last)) in parts.iter().enumerate() {
        let e = &mut disk[1024 + i * 128..][..128];
        e[..16].copy_from_slice(&kind);
        e[16..32].fill(i as u8 + 1);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
    }
    let table = crc32_ieee(&disk[1024..1024 + 128 * 128]);
    let h = &mut disk[512..604];
    h[..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x1_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    for (at, v) in [(24, 1u64), (40, 34), (48, 6000), (72, 2)] { h[at..at + 8].copy_from_slice(&v.to_le_bytes()) }
    h[80..84].copy_from_slice(&128u32.to_le_bytes());
    h[84..88].copy_from_slice(&128u32.to_le_bytes());
    h[88..92].copy_from_slice(&table.to_le_bytes());
    let crc = crc32_ieee(h);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    std::fs::write(path, disk).unwrap();
}

#[test]
fn gpt_home_partition_stays_in_its_window() {
    assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);
    let dir = Dir::new("gpt");
    let path = dir.path("disk");
    let other = [7; 16];
    gpt_disk(&path, &[(other, 34, 2047), (HOME_TYPE_GUID, 2048, 4095), (other, 4096, 5000)]);
    let before = std::fs::read(&path).unwrap();
    let dev = open_target(&path, RW).unwrap();
    assert_eq!((dev.offset(), dev.block_count(), dev.read_only()), (2048 * 512, 256, false));
    Mpfs::format(dev, [3; 16], "part").unwrap();
    let mut s = MpfsSession::open(&path, RW).unwrap();
    run(&mut s, &["mkdir", "/d"]);
    std::fs::write(dir.path("f"), [5; 9000]).unwrap();
    run(&mut s, &["put", &dir.str("f"), "/d"]);
    s.finish().unwrap();
    drop(s);
    let after = std::fs::read(&path).unwrap();
    let window = 2048 * 512..4096 * 512;
    assert_eq!(after.len(), before.len());
    assert_eq!(after[..window.start], before[..window.start]);
    assert_eq!(after[window.end..], before[window.end..]);
    assert_ne!(after[window.clone()], before[window]);

    gpt_disk(&path, &[(HOME_TYPE_GUID, 2048, 3071), (HOME_TYPE_GUID, 3072, 4095)]);
    assert!(open_target(&path, RO).err().unwrap().contains("several home partitions (1, 2)"));
    assert_eq!(open_target(&path, OpenOpts { part: Some(2), ..RO }).unwrap().offset(), 3072 * 512);
    assert!(open_target(&path, OpenOpts { part: Some(3), ..RO }).is_err());
    let manual = open_target(&path, OpenOpts { offset: Some(8192), size: Some(65536), ..RO }).unwrap();
    assert_eq!((manual.offset(), manual.block_count()), (8192, 16));
    // It holds a shared lock, which would refuse the writers below.
    drop(manual);
    assert!(open_target(&path, OpenOpts { offset: Some(8192), size: Some(1 << 30), ..RO }).is_err());
    for (parts, why) in [
        (&[(HOME_TYPE_GUID, 2048, 4095), (other, 4000, 4500)][..], "overlaps"),
        (&[(HOME_TYPE_GUID, 2048, 7000)][..], "outside the usable"),
        (&[(other, 2048, 4095)][..], "no MakepadOS home"),
    ] {
        gpt_disk(&path, parts);
        let error = open_target(&path, RW).err().unwrap();
        assert!(error.contains(why), "{error}");
    }
    gpt_disk(&path, &[(HOME_TYPE_GUID, 2048, 4095)]);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[1024 + 33] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert!(open_target(&path, RW).err().unwrap().contains("CRC"));
}

#[test]
fn damaged_superblock_and_root_roll_back() {
    let dir = Dir::new("rollback");
    let image = container(&dir);
    let mut s = MpfsSession::open(&image, RW).unwrap();
    run(&mut s, &["touch", "/first"]);
    run(&mut s, &["sync"]);
    run(&mut s, &["touch", "/second"]);
    run(&mut s, &["sync"]);
    drop(s);
    // Formatting is generation 1, so the two syncs are 2 and 3.
    let flip = |block: u64| {
        let mut bytes = std::fs::read(&image).unwrap();
        bytes[block as usize * 4096 + 512] ^= 0x80;
        std::fs::write(&image, bytes).unwrap();
    };
    // A torn slot is an ordinary power cut: the previous generation serves.
    flip(3);
    let mut s = MpfsSession::open(&image, RW).unwrap();
    let report = run(&mut s, &["check"]);
    assert!(report.contains("generation 2") && report.contains("slot 3 is damaged"), "{report}");
    assert!(!run(&mut s, &["ls"]).contains("second"));
    assert!(run(&mut s, &["rollback"]).contains("nothing changed"));
    run(&mut s, &["touch", "/third"]);
    s.finish().unwrap();
    drop(s);
    // An intact superblock whose tree is damaged.
    let mut dev = open_target(&image, RO).unwrap();
    let root = Mpfs::mount(&mut dev).unwrap().superblock().fs_tree_root;
    drop(dev);
    flip(root);
    let mut s = MpfsSession::open(&image, RW).unwrap();
    let mut out = Vec::new();
    assert_eq!(s.exec(&["check"], &mut out).unwrap(), ExecOutcome::Issues);
    assert!(String::from_utf8_lossy(&out).contains("NOT CLEAN"));
    assert!(run(&mut s, &["rollback"]).contains("restored generation 2"));
    assert!(run(&mut s, &["check", "--scrub"]).ends_with("clean\n"));
    assert_eq!(run(&mut s, &["ls"]), "first\n");
}

#[test]
fn salvage_is_read_only_and_contained() {
    let dir = Dir::new("salvage");
    let image = container(&dir);
    let dev = open_target(&image, RW).unwrap();
    let mut volume = Mpfs::mount(dev).unwrap();
    let sub = volume.mkdir(ROOT, "nested", 0o755).unwrap();
    let ok = volume.create_file(sub, "ok", 0o644).unwrap();
    volume.write(ok, 0, b"recover").unwrap();
    let bad = volume.create_file(sub, "bad", 0o644).unwrap();
    volume.write(bad, 0, &[42; 8192]).unwrap();
    // A directory entry no filesystem call would accept.
    let evil = volume.create_file(ROOT, "evil", 0o644).unwrap();
    volume.write(evil, 0, b"escape").unwrap();
    let mut entry = evil.to_le_bytes().to_vec();
    entry.push(1);
    volume.atomic(|v| v.set(fs::key(ROOT, fs::DIRENT, b"../escaped"), Some(entry))).unwrap();
    volume.commit_txg().unwrap();
    let extents = volume.stat(bad).unwrap().extent_root;
    let node = volume.node(format::FS, extents).unwrap();
    let data = fs::Extent::decode(&node.rows[0]).unwrap().phys;
    let meta = volume.superblock().alloc_tree_root;
    drop(volume);
    let mut bytes = std::fs::read(&image).unwrap();
    for b in [data, meta] { bytes[b as usize * 4096 + 512] ^= 0x80 }
    std::fs::write(&image, &bytes).unwrap();

    let mut s = MpfsSession::open(&image, RO).unwrap();
    let mut out = Vec::new();
    assert_eq!(s.exec(&["salvage", &dir.str("out")], &mut out).unwrap(), ExecOutcome::Issues);
    assert_eq!(std::fs::read(dir.path("out/nested/ok")).unwrap(), b"recover");
    assert!(!dir.path("out/nested/bad").exists());
    assert!(!dir.path("escaped").exists());
    assert_eq!(std::fs::read(&image).unwrap(), bytes);
    assert!(fail(&mut s, &["salvage", &dir.str("out")]).contains("empty"));

    let root = dir.path("safe");
    std::fs::create_dir(&root).unwrap();
    for path in ["/../escaped", "/a/../../escaped", "/a//b", "/.", ""] {
        assert!(salvage_file(&root, path, b"x").is_err(), "{path}");
    }
    assert!(!dir.path("escaped").exists());
    // Collisions never replace what is there.
    salvage_file(&root, "/x", b"1").unwrap();
    salvage_file(&root, "/x", b"2").unwrap();
    salvage_file(&root, "/x/y", b"3").unwrap();
    assert_eq!(std::fs::read(root.join("x")).unwrap(), b"1");
    assert_eq!(std::fs::read(root.join("x.~1")).unwrap(), b"2");
    assert_eq!(std::fs::read(root.join("x.~2/y")).unwrap(), b"3");
    assert_eq!(host_component(".."), None);
    assert_eq!(host_component("a/b"), None);
}

#[test]
fn interactive_shell_session() {
    let dir = Dir::new("repl");
    let image = container(&dir);
    let mut s = MpfsSession::open(&image, RW).unwrap();
    let input = "mkdir -p docs/sub\ncd docs\npwd\ntouch 'two words'\nls\ncd sub\ncd ..\ntree /\ndf\n\
        nonsense\ncat \"open\nquit\nmkdir /never\n";
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(repl(&mut s, &mut input.as_bytes(), &mut out, &mut err), 0);
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with("mpfs:/> mpfs:/> mpfs:/docs> /docs\n"), "{out}");
    assert!(out.contains("sub/\ntwo words\n"), "{out}");
    assert!(out.contains("/\n  docs/\n    sub/\n    two words\n"), "{out}");
    assert!(out.contains("label: home\n"), "{out}");
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("unknown command") && err.contains("unterminated quote"), "{err}");
    drop(s);
    // Leaving the shell committed, and nothing after `quit` ran.
    let mut s = MpfsSession::open(&image, RO).unwrap();
    assert_eq!(run(&mut s, &["ls"]), "docs/\n");
}
