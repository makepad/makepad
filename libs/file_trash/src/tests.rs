use crate::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        loop {
            let path = base.join(format!("trash-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }

    fn store(&self) -> TrashStore {
        TrashStore::with_root(self.0.join("bin"), "Test".into(), 42)
    }

    fn write(&self, name: &str, data: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

const CONTEXT: TrashContext = TrashContext {
    desktop_pos: Some((12.25, -5.75)),
    source_surface: "desktop",
};

#[test]
fn file_round_trip_reopens_store_and_recreates_parents() {
    let temp = Temp::new();
    let store = temp.store();
    assert!(store.summary().unwrap().is_empty);
    let path = temp.write("parent/nested/report.pdf", "hello");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    assert!(!path.exists());
    assert_eq!(entry.trashed_path, temp.0.join("bin/files/report.pdf"));
    assert_eq!(entry.source_mount_id, 42);
    assert_eq!(entry.volume_label, "Test");
    assert_eq!(entry.item_count, 1);
    assert!(!entry.is_dir);
    assert_eq!(temp.store().list().unwrap(), vec![entry.clone()]);
    assert_eq!(store.summary().unwrap(), TrashSummary { item_count: 1, total_bytes: 5, is_empty: false });
    fs::remove_dir_all(temp.0.join("parent")).unwrap();
    let result = temp.store().put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap();
    assert_eq!(result, (path.clone(), CONTEXT.desktop_pos));
    assert_eq!(fs::read(path).unwrap(), b"hello");
    assert!(store.list().unwrap().is_empty());
    assert_eq!(fs::read_dir(temp.0.join("bin/info")).unwrap().count(), 0);
}

#[test]
fn nested_directory_round_trip() {
    let temp = Temp::new();
    let store = temp.store();
    let path = temp.write("folder/nested/data", "abc");
    temp.write("folder/other", "de");
    let entry = store.trash(temp.0.join("folder"), TrashContext::default()).unwrap().entry;
    assert!(entry.is_dir);
    assert_eq!((entry.size_bytes, entry.item_count), (5, 4));
    assert_eq!(store.list().unwrap(), vec![entry.clone()]);
    store.put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"abc");
}

#[test]
fn protected_roots_vault_and_trash_contents() {
    let temp = Temp::new();
    let store = temp.store();
    for root in ["/", "/home", "/sys", "/boot", "/std", "/dev", "/proc", "/mnt", "/src",
        "/overlay", "/mnt/volume", "/home/.makepad", "/home/.Trash"]
    {
        assert_eq!(store.trash(root, CONTEXT), Err(TrashError::ProtectedPath(root.into())));
    }
    for path in ["/secrets", "/secrets/gmail.key"] {
        assert_eq!(store.trash(path, CONTEXT), Err(TrashError::VaultRequiresShred(path.into())));
    }
    let path = Path::new("/mnt/volume/.Trashes/1000/files/item");
    assert_eq!(store.trash(path, CONTEXT), Err(TrashError::AlreadyInTrash(path.into())));
    let path = store.trash(temp.write("data", "abc"), CONTEXT).unwrap().entry.trashed_path;
    assert_eq!(store.trash(&path, CONTEXT), Err(TrashError::AlreadyInTrash(path)));
    let root = temp.0.join("bin");
    assert_eq!(store.trash(&root, CONTEXT), Err(TrashError::ProtectedPath(root)));
    assert_eq!(store.trash(&temp.0, CONTEXT), Err(TrashError::ProtectedPath(temp.0.clone())));
}

#[test]
fn cancelled_empty_then_selective_empty() {
    let temp = Temp::new();
    let store = temp.store();
    for name in ["a", "b", "c"] {
        store.trash(temp.write(name, "data"), CONTEXT).unwrap();
    }
    let cancel = AtomicBool::new(false);
    let mut progress = Vec::new();
    store.empty_trash(None, &cancel, &mut |p| {
        progress.push(p);
        cancel.store(true, Ordering::Release);
    }).unwrap();
    assert_eq!(progress.len(), 1);
    assert_eq!((progress[0].deleted_items, progress[0].total_items, progress[0].reclaimed_bytes), (1, 3, 4));
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.display_name != progress[0].current_name));
    cancel.store(false, Ordering::Release);
    let ids = [entries[0].id.clone()];
    store.empty_trash(Some(&ids), &cancel, &mut |p| progress.push(p)).unwrap();
    assert_eq!(progress[1], EmptyProgress {
        deleted_items: 1, total_items: 1, reclaimed_bytes: 4, current_name: entries[0].display_name.clone(),
    });
    assert_eq!(store.list().unwrap(), vec![entries[1].clone()]);
}

#[test]
fn three_collisions_and_unmanaged_payloads_keep_their_contents() {
    let temp = Temp::new();
    let store = temp.store();
    let mut entries = Vec::new();
    for data in ["first", "second", "third"] {
        let path = temp.write("report.pdf", data);
        let entry = store.trash(&path, CONTEXT).unwrap().entry;
        assert_eq!(entry.display_name, "report.pdf");
        entries.push(entry);
    }
    assert!(entries[0].trashed_path.ends_with("report.pdf"));
    for entry in &entries[1..] {
        let name = entry.trashed_path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("report ") && name.ends_with(".pdf"));
        assert_eq!(name.matches('-').count(), 2);
    }
    if entries[1].trashed_at_unix == entries[2].trashed_at_unix {
        assert!(entries[2].trashed_path.to_str().unwrap().ends_with(" (2).pdf"));
    }
    assert_eq!(store.summary().unwrap().item_count, 3);
    for (entry, expected) in entries.iter().zip(["first", "second", "third"]) {
        assert_eq!(fs::read_to_string(&entry.trashed_path).unwrap(), expected);
    }
    let unmanaged = temp.write("bin/files/existing", "preserve");
    let entry = store.trash(temp.write("existing", "new"), CONTEXT).unwrap().entry;
    assert_ne!(unmanaged, entry.trashed_path);
    assert_eq!(fs::read_to_string(unmanaged).unwrap(), "preserve");
    assert!(!temp.0.join("bin/info/existing.trashinfo.json").exists());
}

#[test]
fn fail_keep_both_and_safe_replacement() {
    let temp = Temp::new();
    let store = temp.store();
    let path = temp.write("note.txt", "original");
    let id = store.trash(&path, CONTEXT).unwrap().entry.id;
    temp.write("note.txt", "occupant");
    assert_eq!(store.put_back(&id, RestoreConflictPolicy::Fail), Err(TrashError::DestinationExists(path.clone())));
    assert_eq!(fs::read_to_string(&path).unwrap(), "occupant");
    let (other, pos) = store.put_back(&id, RestoreConflictPolicy::KeepBoth).unwrap();
    assert_eq!(pos, CONTEXT.desktop_pos);
    assert!(other.ends_with("note (restored).txt"));
    assert_eq!(fs::read_to_string(other).unwrap(), "original");
    let new_id = store.trash(&path, CONTEXT).unwrap().entry.id;
    assert_ne!(new_id, id);
    assert!(matches!(store.put_back(&id, RestoreConflictPolicy::Fail), Err(TrashError::NotFound(_))));
    temp.write("note.txt", "replacement");
    let (restored, _) = store.put_back(&new_id, RestoreConflictPolicy::ReplaceSafely).unwrap();
    assert_eq!(restored, path);
    assert_eq!(fs::read_to_string(&path).unwrap(), "occupant");
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].original_path, path);
    assert_eq!(fs::read_to_string(&entries[0].trashed_path).unwrap(), "replacement");
}

#[test]
fn interrupted_writes_are_reaped_without_parsing_partial_json() {
    let temp = Temp::new();
    let store = temp.store();
    let partial = temp.write("bin/info/partial.trashinfo.json", "{");
    let unrelated = temp.write("bin/info/keep", "leave me");
    assert!(store.list().unwrap().is_empty());
    assert!(!partial.exists());
    assert!(unrelated.exists());
    let entry = store.trash(temp.write("file", "abc"), CONTEXT).unwrap().entry;
    fs::remove_file(entry.trashed_path).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(!temp.0.join("bin/info/file.trashinfo.json").exists());
}

#[cfg(unix)]
#[test]
fn links_round_trip_and_empty_never_follows_them() {
    use std::os::unix::fs::symlink;
    let temp = Temp::new();
    let store = temp.store();
    let target = temp.write("outside/data", "safe");
    let link = temp.0.join("link");
    symlink(&target, &link).unwrap();
    let entry = store.trash(&link, CONTEXT).unwrap().entry;
    assert_eq!(fs::read_link(&entry.trashed_path).unwrap(), target);
    assert_eq!(fs::read_to_string(&target).unwrap(), "safe");
    store.put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), target);
    let dangling = temp.0.join("missing");
    symlink("does-not-exist", &dangling).unwrap();
    store.trash(&dangling, CONTEXT).unwrap();
    let child = temp.write("folder/nested/data", "gone");
    symlink(target.parent().unwrap(), child.with_file_name("escape")).unwrap();
    store.trash(temp.0.join("folder"), CONTEXT).unwrap();
    let total = store.summary().unwrap();
    assert_eq!(total.item_count, 2);
    let mut progress = Vec::new();
    store.empty_trash(None, &AtomicBool::new(false), &mut |p| progress.push(p)).unwrap();
    assert_eq!(progress.len(), 2);
    assert_eq!(progress[1].deleted_items, 2);
    assert_eq!(progress[1].reclaimed_bytes, total.total_bytes);
    assert_eq!(fs::read_to_string(target).unwrap(), "safe");
    assert!(store.list().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn redirected_parents_and_payload_directories_are_rejected() {
    use std::os::unix::fs::symlink;
    let temp = Temp::new();
    let store = temp.store();
    let path = temp.write("parent/item", "original");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    let outside = temp.write("outside/item", "safe");
    fs::remove_dir(path.parent().unwrap()).unwrap();
    symlink(outside.parent().unwrap(), path.parent().unwrap()).unwrap();
    assert!(matches!(store.put_back(&entry.id, RestoreConflictPolicy::ReplaceSafely), Err(TrashError::ProtectedPath(_))));
    let files = temp.0.join("bin/files");
    fs::rename(&files, temp.0.join("saved")).unwrap();
    symlink(outside.parent().unwrap(), files).unwrap();
    assert!(matches!(store.empty_trash(None, &AtomicBool::new(false), &mut |_| {}), Err(TrashError::VolumeTrashUnavailable(_))));
    assert_eq!(fs::read_to_string(outside).unwrap(), "safe");
}

#[test]
fn mounted_volumes_keep_payloads_local_and_share_one_listing() {
    let temp = Temp::new();
    let mut store = temp.store();
    store.mounts = Some((temp.0.join("mnt"), 1000));
    let path = temp.write("mnt/volume/folder/item", "volume");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    assert_eq!(entry.trashed_path, temp.0.join("mnt/volume/.Trashes/1000/files/item"));
    assert_eq!(entry.volume_label, "volume");
    store.trash(temp.write("item", "home"), CONTEXT).unwrap();
    assert_eq!(store.summary().unwrap().item_count, 2);
    store.put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "volume");
}

#[test]
fn mac_layout_puts_only_payloads_and_hidden_metadata_at_the_root() {
    let temp = Temp::new();
    let mut store = temp.store();
    store.primary.layout = crate::host::Layout::Mac;
    let path = temp.write("report", "abc");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    assert_eq!(entry.trashed_path, temp.0.join("bin/report"));
    assert!(temp.0.join("bin/.makepad_trashinfo/report.trashinfo.json").is_file());
    assert_eq!(fs::read_dir(temp.0.join("bin")).unwrap().count(), 2);
    assert_eq!(store.put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap(), (path, CONTEXT.desktop_pos));
}

#[test]
fn freedesktop_round_trip_with_and_without_makepad_fields() {
    let temp = Temp::new();
    let mut store = temp.store();
    store.primary.layout = crate::host::Layout::Freedesktop;
    let path = temp.write("a b%é", "abc");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    let info = temp.0.join("bin/info/a b%é.trashinfo");
    let content = fs::read_to_string(&info).unwrap();
    assert!(content.starts_with("[Trash Info]\nPath="));
    assert!(content.contains("a%20b%25%C3%A9\nDeletionDate="));
    #[cfg(unix)]
    assert!(content.starts_with("[Trash Info]\nPath=/"));
    assert_eq!(store.list().unwrap(), vec![entry]);
    fs::write(&info, content.split("X-Makepad=").next().unwrap()).unwrap();
    let external = store.list().unwrap().pop().unwrap();
    assert_eq!(external.original_path, path);
    assert_eq!(store.put_back(&external.id, RestoreConflictPolicy::Fail).unwrap(), (path, None));
}

#[test]
fn full_length_name_survives_the_extra_manifest_suffix() {
    let temp = Temp::new();
    let store = temp.store();
    let name = "a".repeat(255);
    let path = temp.write(&name, "long");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    assert_eq!(entry.display_name, name);
    assert_eq!(store.put_back(&entry.id, RestoreConflictPolicy::Fail).unwrap().0, path);
    assert_eq!(fs::read(path).unwrap(), b"long");
}

#[test]
fn unavailable_trash_and_read_only_roots_leave_source_alone() {
    let temp = Temp::new();
    let store = temp.store();
    temp.write("bin/files", "occupied");
    let path = temp.write("source", "preserve");
    assert!(matches!(store.trash(&path, CONTEXT), Err(TrashError::VolumeTrashUnavailable(_))));
    assert_eq!(fs::read(path).unwrap(), b"preserve");
    for path in ["/std/library", "/src/code"] {
        assert_eq!(store.trash(path, CONTEXT), Err(TrashError::ReadOnlyVolume(path.into())));
    }
}

#[test]
fn provenance_sidecar_travels_through_trash_and_back() {
    let temp = Temp::new();
    let store = temp.store();
    let sidecar = temp.0.join(".makepad.quarantine/a.txt");
    let trashed = temp.0.join("bin/files/.makepad.quarantine/a.txt");
    let path = temp.write("a.txt", "old");
    temp.write(".makepad.quarantine/a.txt", "mark\0bytes");
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    assert!(!sidecar.parent().unwrap().exists());
    assert_eq!(fs::read(&trashed).unwrap(), b"mark\0bytes");

    // A new file of the same name does not inherit the old mark, and keeps
    // its own when the old one is restored beside it.
    temp.write("a.txt", "new");
    assert!(!sidecar.exists());
    temp.write(".makepad.quarantine/a.txt", "newer mark");
    let (other, _) = store.put_back(&entry.id, RestoreConflictPolicy::KeepBoth).unwrap();
    assert_eq!(fs::read(&sidecar).unwrap(), b"newer mark");
    let restored = other.with_file_name(".makepad.quarantine").join(other.file_name().unwrap());
    assert_eq!(fs::read(&restored).unwrap(), b"mark\0bytes");
    assert!(!trashed.parent().unwrap().exists());

    // Replacing trashes the occupant with its mark.
    let entry = store.trash(&other, CONTEXT).unwrap().entry;
    temp.write("a (restored).txt", "occupant");
    store.put_back(&entry.id, RestoreConflictPolicy::ReplaceSafely).unwrap();
    assert_eq!(fs::read(&restored).unwrap(), b"mark\0bytes");
    assert!(!trashed.parent().unwrap().exists());

    // Deletion, emptying and a payload that vanished all drop the sidecar.
    let entry = store.trash(&path, CONTEXT).unwrap().entry;
    store.empty_trash(Some(&[entry.id]), &AtomicBool::new(false), &mut |_| {}).unwrap();
    assert!(!trashed.exists());
    let entry = store.trash(&other, CONTEXT).unwrap().entry;
    fs::remove_file(&entry.trashed_path).unwrap();
    store.list().unwrap();
    assert!(!temp.0.join("bin/files/.makepad.quarantine").exists());
    assert!(!temp.0.join(".makepad.quarantine").exists());
}

#[test]
fn leftover_and_blocked_provenance_in_trash() {
    let temp = Temp::new();
    let store = temp.store();
    // A leftover in Trash never attaches to an unmarked arrival.
    let leftover = temp.write("bin/files/.makepad.quarantine/a", "stale");
    store.trash(temp.write("a", "a"), CONTEXT).unwrap();
    assert!(!leftover.exists());
    // The reserved name itself is stored under another one.
    let entry = store.trash(temp.write("b/.makepad.quarantine", "b"), CONTEXT).unwrap().entry;
    assert_ne!(entry.trashed_path.file_name().unwrap(), ".makepad.quarantine");
    // A mark that cannot be kept leaves the payload where it was.
    temp.write("bin/files/.makepad.quarantine", "blocked");
    let path = temp.write("c", "c");
    let mark = temp.write(".makepad.quarantine/c", "mark");
    assert!(matches!(store.trash(&path, CONTEXT), Err(TrashError::Io { .. })));
    assert_eq!((fs::read(path).unwrap(), fs::read(mark).unwrap()), (b"c".to_vec(), b"mark".to_vec()));
}

#[cfg(makepad_os)]
#[test]
fn system_routes_home_and_mounted_paths_to_separate_roots() {
    let store = TrashBackend::system().unwrap();
    assert_eq!(store.primary.root, Path::new("/home/.Trash"));
    let mounted = store.volume(Path::new("/mnt/volume/folder/item"));
    assert_eq!(mounted.root.parent(), Some(Path::new("/mnt/volume/.Trashes")));
    assert!(mounted.root.file_name().unwrap().to_str().unwrap().parse::<u32>().is_ok());
}
