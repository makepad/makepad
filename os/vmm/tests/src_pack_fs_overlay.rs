//! A lease's `/src` as a guest reads it through virtio-fs: makepad's tree with a nested
//! repository mounted at `apps/<name>/`, the lease's edits and whiteouts over both, and two
//! leases on two mounts read at the same time.
#![forbid(unsafe_code)]

use makepad_os_vmm::src_pack_fs::{RepoTree, SourceBlob, SourceEntry, SourceMount, SourceOverlay, SourceTree};
use makepad_os_vmm::virtio_fs::{FsAttr, FsBackend, EISDIR, ENOENT, ENOTDIR, FS_ROOT_INO, S_IFDIR, S_IFMT, S_IFREG};
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

/// A Git blob or an edit: its bytes and its mode.
struct File(Arc<[u8]>, bool);

impl SourceBlob for File {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn bytes(&self) -> io::Result<Arc<[u8]>> {
        Ok(self.0.clone())
    }
    fn executable(&self) -> bool {
        self.1
    }
}

fn file(bytes: &str) -> File {
    File(bytes.as_bytes().into(), false)
}

fn repo(files: &[(&str, &str)]) -> Arc<RepoTree<File>> {
    Arc::new(files.iter().map(|(path, bytes)| (path.to_string(), file(bytes))).collect())
}

type Overlay = SourceOverlay<File, File>;

/// makepad with `apps` both a file at the mount's parent in one revision and a directory with
/// a stale copy of the nested repository in another, and `apps/apps/` mounted over it.
fn lease(edits: Vec<(&str, Option<File>)>) -> Overlay {
    let makepad = repo(&[
        ("Cargo.toml", "[workspace]"),
        ("libs/a/lib.rs", "base a"),
        ("libs/a/gone.rs", "deleted by the lease"),
        ("libs/b/only.rs", "whited out, so libs/b goes"),
        ("apps/apps/stale.rs", "shadowed by the mount"),
        ("apps/README", "makepad's own"),
        ("tools/run.sh", "#!/bin/sh"),
    ]);
    let nested = repo(&[("Cargo.toml", "[package] apps"), ("fab/src/main.rs", "nested main")]);
    let edits = edits.into_iter().map(|(path, edit)| (path.to_string(), edit)).collect::<BTreeMap<_, _>>();
    SourceOverlay::new(vec![("apps/apps/".into(), nested), (String::new(), makepad)], edits).unwrap()
}

fn dirty() -> Overlay {
    lease(vec![
        ("libs/a/lib.rs", Some(file("edited a"))),
        ("libs/a/gone.rs", None),
        ("libs/b/only.rs", None),
        ("new/deep/dir/added.rs", Some(file("added"))),
        ("apps/apps/fab/src/main.rs", Some(file("edited nested main"))),
        ("apps/apps/Cargo.toml", None),
        ("tools/run.sh", Some(File(b"#!/bin/sh\nexit 0\n".as_slice().into(), true))),
    ])
}

/// The guest's path walk: one LOOKUP per component from the root.
fn walk(fs: &mut dyn FsBackend, path: &str) -> Result<FsAttr, i32> {
    let mut attr = fs.getattr(FS_ROOT_INO)?;
    for name in path.split('/').filter(|c| !c.is_empty()) {
        attr = fs.lookup(attr.ino, name.as_bytes())?;
    }
    Ok(attr)
}

fn cat(fs: &mut dyn FsBackend, path: &str) -> Result<String, i32> {
    let attr = walk(fs, path)?;
    let mut out = Vec::new();
    // Small reads, as a guest reading a large file in pages does.
    loop {
        let chunk = fs.read(attr.ino, out.len() as u64, 3)?;
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
    }
    assert_eq!(out.len() as u64, attr.size, "{path}: size and bytes agree");
    Ok(String::from_utf8(out).unwrap())
}

fn ls(fs: &mut dyn FsBackend, path: &str) -> Result<Vec<(String, bool)>, i32> {
    let dir = walk(fs, path)?;
    let mut names = Vec::new();
    loop {
        let page = fs.readdir_at(dir.ino, names.len() as u64)?;
        if page.is_empty() {
            return Ok(names);
        }
        for entry in page.into_iter().take(2) {
            assert!(matches!(entry.kind, S_IFDIR | S_IFREG));
            assert_eq!(fs.getattr(entry.ino).unwrap().mode & S_IFMT, entry.kind);
            names.push((String::from_utf8(entry.name).unwrap(), entry.kind == S_IFDIR));
        }
    }
}

fn names(list: &[(&str, bool)]) -> Vec<(String, bool)> {
    list.iter().map(|(name, dir)| (name.to_string(), *dir)).collect()
}

#[test]
fn nested_mounts_edits_whiteouts_and_new_directories_as_the_guest_sees_them() {
    let mount = SourceMount::default();
    mount.bind("lease-a", Arc::new(dirty()), 1_700_000_000).unwrap();
    let mut fs = mount.fs();
    let fs: &mut dyn FsBackend = &mut fs;
    assert!(fs.read_only());

    assert_eq!(ls(fs, "").unwrap(), names(&[("Cargo.toml", false), ("apps", true), ("libs", true), ("new", true), ("tools", true)]));
    // An edit overrides the base blob; a whiteout hides one; a directory whose files are all
    // deleted is gone.
    assert_eq!(cat(fs, "libs/a/lib.rs").unwrap(), "edited a");
    assert_eq!(walk(fs, "libs/a/gone.rs"), Err(ENOENT));
    assert_eq!(ls(fs, "libs").unwrap(), names(&[("a", true)]));
    assert_eq!(ls(fs, "libs/a").unwrap(), names(&[("lib.rs", false)]));
    assert_eq!(walk(fs, "libs/b"), Err(ENOENT));
    // New files in new directories: every directory above them exists.
    for dir in ["new", "new/deep", "new/deep/dir"] {
        let attr = walk(fs, dir).unwrap();
        assert_eq!((attr.mode, attr.nlink, attr.size), (S_IFDIR | 0o555, 2, 0), "{dir}");
    }
    assert_eq!(cat(fs, "new/deep/dir/added.rs").unwrap(), "added");
    // The nested repository owns everything under its mount point; makepad's own `apps/`
    // files outside it stay.
    assert_eq!(ls(fs, "apps").unwrap(), names(&[("README", false), ("apps", true)]));
    assert_eq!(ls(fs, "apps/apps").unwrap(), names(&[("fab", true)]), "stale.rs is shadowed, Cargo.toml whited out");
    assert_eq!(walk(fs, "apps/apps/stale.rs"), Err(ENOENT));
    assert_eq!(cat(fs, "apps/apps/fab/src/main.rs").unwrap(), "edited nested main");
    assert_eq!(cat(fs, "apps/README").unwrap(), "makepad's own");
    // Exact stat: sizes, read-only modes, the executable bit and the binding's time.
    let script = walk(fs, "tools/run.sh").unwrap();
    assert_eq!((script.mode, script.size, script.nlink, script.times.mtime.secs, script.times.mtime.nanos), (S_IFREG | 0o555, 17, 1, 1_700_000_000, 0));
    let toml = walk(fs, "Cargo.toml").unwrap();
    assert_eq!((toml.mode, toml.size), (S_IFREG | 0o444, 11));
    let libs = walk(fs, "libs").unwrap();
    assert_eq!(fs.read(libs.ino, 0, 8), Err(EISDIR));
    assert_eq!(fs.readdir(toml.ino), Err(ENOTDIR));
    assert_eq!(fs.lookup(toml.ino, b"x"), Err(ENOTDIR));
}

#[test]
fn a_file_at_a_mount_point_or_above_one_is_a_directory() {
    let makepad = repo(&[("apps", "a file in an older layout"), ("apps2", "x")]);
    let nested = repo(&[("lib.rs", "nested")]);
    let overlay: Overlay = SourceOverlay::new(vec![(String::new(), makepad), ("apps/fab/".into(), nested.clone())], BTreeMap::new()).unwrap();
    assert_eq!(overlay.entry("apps").unwrap(), SourceEntry::Dir);
    assert_eq!(overlay.read("apps").unwrap_err().kind(), io::ErrorKind::IsADirectory);
    assert_eq!(overlay.children("").unwrap(), names(&[("apps", true), ("apps2", false)]));
    assert_eq!(overlay.children("apps").unwrap(), names(&[("fab", true)]));
    // An empty repository still mounts as a directory, and a whiteout of every file in it
    // leaves the mount point.
    let empty: Overlay = SourceOverlay::new(vec![(String::new(), repo(&[])), ("apps/fab/".into(), nested)],
        [("apps/fab/lib.rs".to_string(), None)].into_iter().collect()).unwrap();
    assert!(empty.children("apps/fab").unwrap().is_empty());
    assert_eq!(empty.entry("apps/fab/lib.rs").unwrap_err().kind(), io::ErrorKind::NotFound);
    // An edit that names a path holding files is shadowed by the directory.
    let clash: Overlay = SourceOverlay::new(vec![(String::new(), repo(&[("d/x.rs", "x")]))],
        [("d".to_string(), Some(file("not a file")))].into_iter().collect()).unwrap();
    assert_eq!(clash.entry("d").unwrap(), SourceEntry::Dir);
    assert_eq!(clash.children("").unwrap(), names(&[("d", true)]));
}

#[test]
fn concurrent_leases_read_their_own_snapshots_while_a_third_rebinds() {
    let clean = Arc::new(lease(Vec::new()));
    let edited = Arc::new(dirty());
    let (a, b, c) = (SourceMount::default(), SourceMount::default(), SourceMount::default());
    a.bind("clean", clean.clone(), 1).unwrap();
    b.bind("dirty", edited.clone(), 2).unwrap();
    std::thread::scope(|scope| {
        let readers = [(a.clone(), "base a"), (b.clone(), "edited a")].map(|(mount, want)| {
            scope.spawn(move || {
                let mut fs = mount.fs();
                for _ in 0..200 {
                    assert_eq!(cat(&mut fs, "libs/a/lib.rs").unwrap(), want);
                    assert_eq!(walk(&mut fs, "libs/a/gone.rs").is_ok(), want == "base a");
                }
            })
        });
        let mut fs = c.fs();
        for round in 0..200 {
            let (id, tree, want) = if round % 2 == 0 { ("clean", clean.clone(), "base a") } else { ("dirty", edited.clone(), "edited a") };
            let tree: Arc<dyn SourceTree> = tree;
            c.bind(id, tree, round).unwrap();
            assert_eq!(cat(&mut fs, "libs/a/lib.rs").unwrap(), want);
            c.release();
            assert_eq!(walk(&mut fs, "libs"), Err(ENOENT));
        }
        for reader in readers {
            reader.join().unwrap();
        }
    });
    assert_eq!((a.source_id().as_deref(), b.source_id().as_deref(), c.source_id()), (Some("clean"), Some("dirty"), None));
}

#[test]
fn wide_directories_resume_at_the_next_entry_and_invalidate_on_release() {
    let count = makepad_os_vmm::virtio_fs::FS_MAX_IO as usize / 32 + 3;
    let files = (0..count).map(|i| (format!("f{i:05}"), file(""))).collect();
    let tree: Overlay = SourceOverlay::new(vec![(String::new(), Arc::new(files))], BTreeMap::new()).unwrap();
    let mount = SourceMount::default();
    mount.bind("wide", Arc::new(tree), 1).unwrap();
    let mut fs = mount.fs();
    let first = fs.readdir(FS_ROOT_INO).unwrap();
    assert_eq!(first.len(), count - 3);
    let last = fs.readdir_at(FS_ROOT_INO, first.len() as u64).unwrap();
    assert_eq!(last.len(), 3);
    assert_eq!(last[0].name, format!("f{:05}", first.len()).as_bytes());
    assert_eq!(fs.lookup(FS_ROOT_INO, &last[0].name).unwrap().ino, last[0].ino);
    assert!(fs.readdir_at(FS_ROOT_INO, u64::MAX).unwrap().is_empty());
    mount.release();
    assert!(fs.readdir(FS_ROOT_INO).unwrap().is_empty());
}
