#![forbid(unsafe_code)]

use makepad_msh_core::*;
use makepad_file_trash::TrashStore;
use std::{fs, path::Path, sync::Arc};

fn restore_twice(fs: Arc<dyn FsProvider>, dir: &Path) {
    let path = dir.join("sample");
    let payload = b"before\0\xff\n";
    fs.open_write_exclusive(&path).unwrap().write_all(payload).unwrap();
    let mut s = Session::new(fs.clone(), dir);
    for command in ["undo", "trash restore $last.rows[0].id"] {
        let deleted = s.run("rm sample").unwrap();
        assert!(deleted.succeeded(), "{}", deleted.err);
        assert_eq!(deleted.receipts.len(), 1);
        assert_eq!(deleted.receipts[0].entry.original_path, path);
        assert_eq!(fs.trash_list().unwrap()[0].id, deleted.receipts[0].entry.id);
        assert!(fs.stat(&path).is_err());
        let restored = s.run(command).unwrap();
        assert!(restored.succeeded(), "{}", restored.err);
        assert_eq!(s.run("cat sample").unwrap().value().unwrap().bytes().unwrap(), payload);
    }
    assert!(s.run("rm sample; trash list").unwrap().succeeded());
    assert!(s.run("trash empty").is_err());
    assert!(s.run("trash empty --confirm").unwrap().succeeded());
    assert!(fs.trash_list().unwrap().is_empty());
    assert!(!s.run("undo").unwrap().succeeded());
}

#[test]
fn trash_receipts_and_restore_are_exact_on_mock_and_native() {
    restore_twice(Arc::new(MockFsProvider::new()), Path::new("/"));
    let root = std::env::temp_dir().join(format!("msh-restore-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let dir = root.canonicalize().unwrap();
    let store = TrashStore::with_root(dir.join(".Trash"), "Fixture".into(), 1);
    restore_twice(Arc::new(LocalFsProvider::with_trash(store)), &dir);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn zero_mutations_for_protected_read_only_and_unavailable_trash() {
    let fs = Arc::new(MockFsProvider::new());
    fs.add_file("/ordinary", b"before");
    fs.add_file("/secrets/item", b"protected");
    let mut s = Session::new(fs.clone(), "/");
    for src in ["rm ordinary /secrets/item", "rm --permanent /secrets/item", "rm -r /secrets",
        "cat /secrets/item > leaked", "preview /secrets/item", "open /x/../secrets/item"] {
        let b = s.run(src).unwrap();
        assert!(b.err.contains("VaultRequiresShred"), "{src} {}", b.err);
        assert!(b.pages.is_empty() && b.requests.is_empty());
    }
    assert!(fs.stat(Path::new("/leaked")).is_err());
    assert!(s.history().iter().all(|h| !h.source.contains("secrets")));
    fs.set_read_only(true);
    for src in ["rm ordinary", "rm --permanent ordinary", "echo x >|ordinary"] {
        assert!(s.run(src).unwrap().err.contains("ReadOnlyVolume"));
    }
    fs.set_read_only(false);
    fs.set_trash_supported(false);
    let unavailable = s.run("rm ordinary").unwrap();
    assert!(unavailable.err.contains("VolumeTrashUnavailable"));
    assert!(unavailable.receipts.is_empty());
    assert!(matches!(fs.trash_list(), Err(FsErr::VolumeTrashUnavailable(_))));
    fs.set_trash_supported(true);
    assert!(fs.trash_list().unwrap().is_empty());
    assert_eq!(s.run("cat ordinary").unwrap().value().unwrap().bytes().unwrap(), b"before");
    assert!(s.run("rm --permanent ordinary").unwrap().succeeded());
    assert!(fs.stat(Path::new("/ordinary")).is_err());
}

#[test]
fn all_globs_bind_before_effects_and_permanent_batches_need_confirmation() {
    let fs = Arc::new(MockFsProvider::new());
    for name in ["/a.txt", "/b.txt", "/-rf", "/--permanent"] { fs.add_file(name, b""); }
    let mut s = Session::new(fs.clone(), "/");
    for cmd in ["rm a.txt *.absent", "rm a.txt missing", "rm --permanent *.txt"] {
        assert!(!s.run(cmd).unwrap().succeeded());
        assert!(fs.stat(Path::new("/a.txt")).is_ok());
        assert!(fs.trash_list().unwrap().is_empty());
    }
    let b = s.run("rm '-rf' '--permanent'").unwrap();
    assert_eq!(b.receipts.len(), 2);
    assert!(s.run("rm --permanent --confirm *.txt").unwrap().succeeded());
    assert_eq!(fs.trash_list().unwrap().len(), 2);
    assert!(fs.stat(Path::new("/b.txt")).is_err());
}
