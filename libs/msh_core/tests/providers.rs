#![forbid(unsafe_code)]

use makepad_file_trash::TrashStore;
use makepad_msh_core::{FsErr, FsProvider, LocalFsProvider, MockFsProvider};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("msh-provider-{}-{id}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn provider(&self) -> LocalFsProvider {
        LocalFsProvider::with_trash(TrashStore::with_root(self.0.join(".Trash"), "Fixture".into(), 1))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn read(fs: &dyn FsProvider, path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    fs.open_read(path).unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn write_contract(fs: &dyn FsProvider, dir: &Path) {
    let src = dir.join("data");
    let dst = dir.join("destination");
    fs.open_write_exclusive(&src).unwrap().write_all(b"old").unwrap();
    assert!(matches!(fs.open_write_exclusive(&src), Err(FsErr::DestinationExists(_))));
    fs.open_append(&src).unwrap().write_all(&[0, 255]).unwrap();
    let mut replacement = fs.open_replace(&src).unwrap();
    replacement.write_all(b"aborted").unwrap();
    assert_eq!(read(fs, &src), b"old\0\xff");
    drop(replacement);
    assert_eq!(read(fs, &src), b"old\0\xff");
    let mut replacement = fs.open_replace(&src).unwrap();
    replacement.write_all(b"new").unwrap();
    replacement.commit().unwrap();
    fs.touch(&src).unwrap();
    fs.touch(&dst).unwrap();
    assert!(matches!(fs.rename_noreplace(&src, &dst), Err(FsErr::DestinationExists(_))));
    assert_eq!(read(fs, &src), b"new");
    assert!(read(fs, &dst).is_empty());
    fs.remove_permanent(&dst, false).unwrap();
    fs.rename_noreplace(&src, &dst).unwrap();
    assert_eq!(read(fs, &dst), b"new");
    let entries = fs.list_dir(dir, true, &AtomicBool::new(false)).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, Some(3));
    assert_eq!(entries[0].path.path, dst);
    assert!(fs.list_dir(dir, true, &AtomicBool::new(true)).unwrap().is_empty());
}

#[test]
fn writers_exclusive_append_abort_commit_and_rename() {
    write_contract(&MockFsProvider::new(), Path::new("/"));
    let dir = Temp::new();
    write_contract(&dir.provider(), &dir.0);
}

fn trash_contract(fs: &dyn FsProvider, dir: &Path) {
    let tree = dir.join("tree");
    let file = tree.join("sub/payload");
    let stop = AtomicBool::new(false);
    fs.mkdir(&tree.join("sub"), true).unwrap();
    fs.open_write_exclusive(&file).unwrap().write_all(b"\0\xff\x01").unwrap();
    let receipt = fs.trash(&tree).unwrap();
    assert!(receipt.entry.is_dir);
    assert_eq!(receipt.entry.item_count, 3);
    assert_eq!(receipt.entry.size_bytes, 3);
    assert!(matches!(fs.stat(&file), Err(FsErr::NotFound(_))));
    fs.touch(&tree).unwrap();
    assert!(matches!(fs.trash_restore(&receipt.entry.id), Err(FsErr::DestinationExists(_))));
    assert_eq!(fs.trash_list().unwrap(), vec![receipt.entry.clone()]);
    fs.remove_permanent(&tree, false).unwrap();
    assert_eq!(fs.trash_restore(&receipt.entry.id).unwrap(), tree);
    assert_eq!(read(fs, &file), b"\0\xff\x01");
    let first = fs.trash(&file).unwrap();
    let second = fs.trash(&tree).unwrap();
    fs.trash_empty(&[], &AtomicBool::new(true)).unwrap();
    assert_eq!(fs.trash_list().unwrap().len(), 2);
    fs.trash_empty(&[first.entry.id], &stop).unwrap();
    assert_eq!(fs.trash_list().unwrap(), vec![second.entry]);
    fs.trash_empty(&[], &stop).unwrap();
    assert!(fs.trash_list().unwrap().is_empty());
}

#[test]
fn trash_keeps_trees_exact_and_rejects_restore_collisions() {
    trash_contract(&MockFsProvider::new(), Path::new("/"));
    let dir = Temp::new();
    trash_contract(&dir.provider(), &dir.0);
}

#[test]
fn native_trash_failure_leaves_source_in_place() {
    let dir = Temp::new();
    let source = dir.0.join("file");
    fs::write(&source, b"preserved").unwrap();
    fs::write(dir.0.join(".Trash"), b"occupied").unwrap();
    let fs = dir.provider();
    assert!(matches!(fs.trash(&source), Err(FsErr::VolumeTrashUnavailable(_))));
    assert_eq!(read(&fs, &source), b"preserved");
}

#[test]
fn authorization_survives_neither_provider_changes_nor_remounts() {
    let mock = MockFsProvider::new();
    let path = Path::new("/item");
    mock.add_file(path, b"original");
    let item = mock.stat(path).unwrap().path;
    assert!(MockFsProvider::new().validate(&item, false).is_err());
    mock.validate(&item, true).unwrap();
    mock.set_read_only(true);
    assert!(matches!(mock.validate(&item, true), Err(FsErr::ReadOnlyVolume(_))));
    assert!(matches!(mock.trash(path), Err(FsErr::ReadOnlyVolume(_))));
    assert!(mock.remove_permanent(path, false).is_err());
    mock.set_read_only(false);
    mock.set_trash_supported(false);
    assert!(matches!(mock.trash(path), Err(FsErr::VolumeTrashUnavailable(_))));
    let pending = mock.open_replace(path).unwrap();
    mock.remount();
    assert!(pending.commit().is_err());
    assert!(mock.validate(&item, false).is_err());
    assert_eq!(read(&mock, path), b"original");

    let dir = Temp::new();
    let native = dir.provider();
    let path = dir.0.join("file");
    let item = native.path_ref(&path).unwrap();
    let pending = native.open_replace(&path).unwrap();
    native.remount();
    assert!(native.validate(&item, true).is_err());
    assert!(pending.commit().is_err());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_swapped_staging_file_without_deleting_it() {
    let dir = Temp::new();
    let fs = dir.provider();
    let target = dir.0.join("target");
    let writer = fs.open_replace(&target).unwrap();
    let tmp = fs::read_dir(&dir.0).unwrap().next().unwrap().unwrap().path();
    fs::remove_file(&tmp).unwrap();
    fs::write(&tmp, b"unrelated").unwrap();
    assert!(writer.commit().is_err());
    assert!(!target.exists());
    assert_eq!(fs::read(&tmp).unwrap(), b"unrelated");
}

#[test]
fn vault_is_inaccessible_and_absent_from_directory_listings() {
    let mock = MockFsProvider::new();
    mock.add_file("/secrets/item", b"private");
    mock.add_file("/public", b"visible");
    for name in ["/secrets", "/secrets/item", "/dir/../secrets/item", "/vault_fs/key", "/mnt/vault_fs/key"] {
        let path = Path::new(name);
        assert!(mock.is_protected_vault(path));
        assert!(matches!(mock.stat(path), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.open_read(path), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.trash(path), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.remove_permanent(path, true), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.touch(path), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.open_replace(path), Err(FsErr::VaultRequiresShred(_))));
        assert!(matches!(mock.rename_noreplace(Path::new("/public"), path), Err(FsErr::VaultRequiresShred(_))));
    }
    assert!(mock.trash_list().unwrap().is_empty());
    let rows = mock.list_dir(Path::new("/"), true, &AtomicBool::new(false)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path.display_name, "public");
    for name in ["/std/item", "/proc/item", "/sys/item", "/dev/item"] {
        assert!(matches!(mock.touch(Path::new(name)), Err(FsErr::ReadOnlyVolume(_))));
    }
}

#[cfg(unix)]
#[test]
fn native_checks_link_aliases_before_io_and_recognizes_shared_inodes() {
    use std::os::unix::fs::symlink;
    let dir = Temp::new();
    let fs = dir.provider();
    let alias = dir.0.join("alias");
    symlink("/secrets", &alias).unwrap();
    assert!(matches!(fs.path_ref(&alias), Err(FsErr::VaultRequiresShred(_))));
    assert!(matches!(fs.path_ref(&alias.join("child")), Err(FsErr::VaultRequiresShred(_))));
    assert!(fs.list_dir(&dir.0, true, &AtomicBool::new(false)).unwrap().is_empty());
    let file = dir.0.join("file");
    let hard = dir.0.join("hard");
    let link = dir.0.join("link");
    fs::write(&file, b"data").unwrap();
    fs::hard_link(&file, &hard).unwrap();
    symlink(&file, &link).unwrap();
    assert!(fs.same_file(&file, &link));
    assert!(fs.same_file(&file, &hard));
    assert_eq!(fs.stat(&link).unwrap().kind, "symlink");
    fs.remove_permanent(&link, false).unwrap();
    assert_eq!(read(&fs, &file), b"data");
}
