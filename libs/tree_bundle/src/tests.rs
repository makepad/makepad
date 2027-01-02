use super::*;
use std::path::PathBuf;

/// A folder of the test's own, gone with it.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("tree-bundle-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Half text, half noise, over several blocks.
fn big() -> Vec<u8> {
    let mut x = 0x1234_5678u32;
    (0..3 * BLOCK + 77)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            if i % BLOCK < BLOCK / 2 { b"some source text\n"[i % 17] } else { x as u8 }
        })
        .collect()
}

fn write(root: &Path, name: &str, data: &[u8]) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// The bundle `entries` writes, with no check of what it says: a reader's hostile input.
fn raw(entries: &[(u8, &str, &[u8])]) -> Vec<u8> {
    let mut frame = FrameEncoder::new(MAGIC.to_vec());
    for (kind, path, body) in entries {
        frame.write_all(&[*kind]).unwrap();
        frame.write_all(&0o755u32.to_le_bytes()).unwrap();
        frame.write_all(&(path.len() as u16).to_le_bytes()).unwrap();
        frame.write_all(path.as_bytes()).unwrap();
        frame.write_all(body).unwrap();
    }
    frame.write_all(&[END]).unwrap();
    frame.finish().unwrap()
}

const EMPTY: &[u8] = &[0; 8];

#[test]
fn a_tree_comes_back_as_it_was() {
    let dir = Dir::new("tree");
    let (from, to) = (dir.0.join("from"), dir.0.join("to"));
    let big = big();
    write(&from, "a/deep/er/big.bin", &big);
    write(&from, "a-b", b"between a and a/deep in byte order");
    write(&from, "a/zero", b"");
    write(&from, "tool", b"#!/bin/sh\n");
    write(&from, "na\u{ef}ve name.txt", b"text");
    fs::create_dir_all(from.join("empty/inner")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        fs::set_permissions(from.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(from.join("a/zero"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(from.join("empty"), fs::Permissions::from_mode(0o500)).unwrap();
        symlink("deep/er", from.join("a/link")).unwrap();
        symlink("nowhere", from.join("dangling")).unwrap();
    }
    let bundle = pack(&from, Vec::new()).unwrap();
    assert!(bundle.starts_with(MAGIC));
    unpack(&bundle[..], &to).unwrap();
    assert!(fs::read(to.join("a/deep/er/big.bin")).unwrap() == big);
    assert_eq!(fs::read(to.join("a/zero")).unwrap(), b"");
    assert_eq!(fs::read(to.join("na\u{ef}ve name.txt")).unwrap(), b"text");
    assert!(to.join("empty/inner").is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |name: &str| fs::metadata(to.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("tool"), mode("a/zero"), mode("empty")), (0o755, 0o600, 0o700), "its owner can still delete a read-only folder");
        assert_eq!(fs::read_link(to.join("a/link")).unwrap(), Path::new("deep/er"));
        assert_eq!(fs::read_link(to.join("dangling")).unwrap(), Path::new("nowhere"));
        fs::set_permissions(from.join("empty"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let again = unpack(&bundle[..], &to).unwrap_err();
    assert_eq!(again.kind(), io::ErrorKind::AlreadyExists, "never over another tree");
}

#[test]
fn the_same_tree_makes_the_same_bytes() {
    let dir = Dir::new("same");
    let names = ["b/2", "b/1", "a", "c/x/y"];
    for (root, order) in [("one", names), ("two", ["c/x/y", "a", "b/1", "b/2"])] {
        for name in order {
            write(&dir.0.join(root), name, name.as_bytes());
        }
    }
    let one = pack(&dir.0.join("one"), Vec::new()).unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    File::options().write(true).open(dir.0.join("two/a")).unwrap().set_modified(old).unwrap();
    assert!(pack(&dir.0.join("two"), Vec::new()).unwrap() == one);
    write(&dir.0.join("two"), "a", b"A");
    assert!(pack(&dir.0.join("two"), Vec::new()).unwrap() != one);
}

#[test]
fn a_file_is_a_bundle_of_itself() {
    let dir = Dir::new("file");
    let file = dir.0.join("kernel");
    fs::write(&file, b"image").unwrap();
    assert!(!is_bundle(&file).unwrap());
    let bundle = dir.0.join("kernel.bundle");
    pack(&file, File::create(&bundle).unwrap()).unwrap();
    assert!(is_bundle(&bundle).unwrap());
    unpack(File::open(&bundle).unwrap(), &dir.0.join("to")).unwrap();
    assert_eq!(fs::read(dir.0.join("to/kernel")).unwrap(), b"image");
    assert!(pack(&dir.0.join("missing"), Vec::new()).unwrap_err().to_string().contains("missing"));
}

#[test]
fn a_file_that_changes_size_is_an_error() {
    let mut bundle = Writer::new(Vec::new()).unwrap();
    assert!(bundle.file("short", 0o644, 9, &b"four"[..]).is_err());
    let mut bundle = Writer::new(Vec::new()).unwrap();
    assert!(bundle.file("long", 0o644, 3, &b"four"[..]).is_err());
}

#[test]
fn damage_is_an_error() {
    let dir = Dir::new("damage");
    write(&dir.0, "from/text", &b"line of text\n".repeat(40));
    write(&dir.0, "from/noise", &big()[BLOCK / 2..BLOCK / 2 + 500]);
    let good = pack(&dir.0.join("from"), Vec::new()).unwrap();
    let to = dir.0.join("to");
    let fails = |bytes: &[u8], what: &str| {
        let _ = fs::remove_dir_all(&to);
        assert!(unpack(bytes, &to).is_err(), "{what}");
    };
    for len in 0..good.len() {
        fails(&good[..len], &format!("cut at {len}"));
    }
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0x10;
        fails(&bad, &format!("a bit of byte {i}"));
    }
    fails(&[&good[..], b"\0"].concat(), "a byte after it");
    fails(&[&good[..], &good[MAGIC.len()..]].concat(), "a frame after it");
    fails(b"\x1f\x8b not a bundle", "another magic");
    fails(&raw(&[(FILE, "f", &[&u64::MAX.to_le_bytes()[..], b"x"].concat())]), "a size past its end");
    fails(&raw(&[(END, "", b"")]), "data after the last entry");
    fails(&raw(&[(9, "f", EMPTY)]), "an unknown kind");
    let _ = fs::remove_dir_all(&to);
    unpack(&good[..], &to).unwrap();
}

#[test]
fn nothing_lands_outside_the_folder() {
    let dir = Dir::new("escape");
    let to = dir.0.join("in/to");
    let fails = |entries: &[(u8, &str, &[u8])]| {
        let _ = fs::remove_dir_all(dir.0.join("in"));
        assert!(unpack(&raw(entries)[..], &to).is_err(), "{entries:?}");
        let outside: Vec<_> = fs::read_dir(dir.0.join("in")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(outside, ["to"], "{entries:?}");
    };
    for path in ["../escape", "/abs/path", "C:drive", "C:/drive", "..\\escape", "\\\\host\\share", "a/../../escape",
        "a/..", "..", ".. ", "...", ".", "", "a//b", "a/", "nul\0byte", "no/parent"] {
        fails(&[(DIR, "a", b""), (FILE, path, EMPTY)]);
        fails(&[(DIR, "a", b""), (DIR, path, b"")]);
        assert!(Writer::new(Vec::new()).unwrap().file(path, 0o644, 0, io::empty()).is_err(), "{path:?} is not packed either");
    }
    // out of order, twice, or in a file
    fails(&[(FILE, "b", EMPTY), (FILE, "a", EMPTY)]);
    fails(&[(FILE, "a", EMPTY), (FILE, "a", EMPTY)]);
    fails(&[(FILE, "a", EMPTY), (FILE, "a/b", EMPTY)]);
    for target in ["../up", "/etc", "a/../../up", "C:x", "..\\up", ""] {
        let body = [&(target.len() as u16).to_le_bytes()[..], target.as_bytes()].concat();
        fails(&[(LINK, "link", &body)]);
        assert!(Writer::new(Vec::new()).unwrap().symlink("link", target).is_err(), "{target:?}");
    }
    // a symlink is no folder to write in
    #[cfg(unix)]
    {
        fails(&[(DIR, "d", b""), (LINK, "link", b"\x01\x00d"), (FILE, "link/through", EMPTY)]);
        assert_eq!(fs::read_dir(to.join("d")).unwrap().count(), 0);
    }
}
