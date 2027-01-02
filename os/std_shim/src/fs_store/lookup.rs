//! What a path names, across the mounts and layers, and what a folder lists.

use super::*;

/// Whether the calling thread may name `path` (absolute, normalized): always, unless the
/// thread is held to a folder (`set_domain_fs_cap`) and `path` is neither that folder nor
/// below it. `/apps/hostile_evil` is not below `/apps/hostile`.
pub(super) fn check_fs_cap(path: &[u8]) -> Result<(), i32> {
    let mut buf = [0u8; crate::pthread::FS_CAP_MAX];
    let Some(prefix) = crate::pthread::current_domain_fs_cap(&mut buf) else { return Ok(()) };
    let prefix = prefix.as_bytes();
    let allowed = path == prefix || (path.len() > prefix.len() && path.starts_with(prefix) && path[prefix.len()] == b'/');
    if allowed {
        Ok(())
    } else {
        Err(EACCES)
    }
}

/// The absolute path a call names with a folder descriptor and a C string, without `.` and
/// `..`; `EACCES` when the calling thread is held to a folder the path leaves. Every call
/// that takes a path comes through here, so this is the one place the limit is applied.
pub(super) unsafe fn resolve_path(dirfd: c_int, path: *const c_char) -> Result<Vec<u8>, i32> {
    let path = cstr(path);
    if path.is_empty() {
        return Err(ENOENT);
    }
    if path.len() >= 4096 {
        return Err(ENAMETOOLONG);
    }
    let normalized = if path[0] == b'/' {
        normalize(b"/", path)
    } else {
        let mut fs = FS.lock();
        if dirfd == AT_FDCWD {
            normalize(fs.cwd(), path)
        } else {
            match fs.get(dirfd) {
                Some(dir) if matches!(dir.node, Node::Dir { .. } | Node::MountedDir { .. }) => normalize(&dir.dir_path(), path),
                Some(_) => return Err(ENOTDIR),
                None => return Err(EBADF),
            }
        }
    };
    check_fs_cap(&normalized)?;
    Ok(normalized)
}

// Keep namespace checks and the resulting operation on the same side of a rename.
pub(super) unsafe fn resolve(dirfd: c_int, path: *const c_char, follow: bool)
    -> Result<(Vec<u8>, (Option<impl Drop>, Option<impl Drop>, Option<Arc<mnt::MountSlot>>)), i32>
{
    let path = resolve_path(dirfd, path)?;
    let guard = vault_fs::access(&path)?;
    let ns = namespace(&path)?;
    let mount = mnt::find(&path).map(|(slot, _)| slot);
    let path = if mount.is_some() { mounted_links(path, follow)? } else { follow_home_links(path, follow)? };
    Ok((path, (guard, ns, mount)))
}

// Resolve links in the VFS namespace so absolute targets and domain limits
// apply to the actual mountpoint. Never escape into the backing store.
pub(super) fn mounted_links(mut path: Vec<u8>, follow: bool) -> Result<Vec<u8>, i32> {
    'walk: for _ in 0..=40 {
        let Some((slot, rel)) = mnt::find(&path) else { return Err(EACCES) };
        if slot.is_read_only() || rel.is_empty() { return Ok(path); }
        let start = path.len() - rel.len();
        for end in start..=path.len() {
            if end == path.len() && !follow { break; }
            if end < path.len() && path[end] != b'/' { continue; }
            match slot.resolve(&path[start..end], false) {
                Ok(st) if st.kind == mnt::VFS_KIND_SYMLINK => {
                    let mut target = slot.read_link(st.ino)?;
                    if target.is_empty() { return Err(ENOENT); }
                    target.extend_from_slice(&path[end..]);
                    path = normalize(parent(&path[..end]), &target);
                    if path.len() >= 4096 { return Err(ENAMETOOLONG); }
                    check_fs_cap(&path)?;
                    continue 'walk;
                }
                Ok(_) => {}
                Err(ENOENT) if end == path.len() => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(path);
    }
    Err(ELOOP)
}

pub(super) fn follow_home_links(mut path: Vec<u8>, follow: bool) -> Result<Vec<u8>, i32> {
    if !is_home(&path) { return Ok(path); }
    // As on Linux, at most 40 symbolic links may be traversed during one resolution.
    let mut links = 0;
    'resolve: loop {
        if path.len() > STORE_MAX_KEY_LEN { return Err(ENAMETOOLONG); }
        for end in HOME.len() + 1..=path.len() {
            if end == path.len() && !follow { break; }
            if end < path.len() && path[end] != b'/' { continue; }
            let key = &path[..end];
            match lookup_home(key)? {
                Some(Found::Home(h)) if h.kind == Kind::Symlink => {
                    if links == 40 { return Err(ELOOP); }
                    links += 1;
                    let (_, mut target) = Metadata::load(key)?;
                    target.extend_from_slice(&path[end..]);
                    path = normalize(parent(key), &target);
                    if !is_home(&path) { return Err(EACCES); }
                    check_fs_cap(&path)?;
                    continue 'resolve;
                }
                Some(Found::Dir) => {}
                None if end != path.len() => return Err(ENOENT),
                Some(_) if end != path.len() => return Err(ENOTDIR),
                _ => {}
            }
        }
        return Ok(path);
    }
}

pub(super) enum Found {
    Dir,
    Null,
    UsbSerial(UsbSerialPortInfo),
    UsbBlk(UsbBlkDeviceInfo),
    /// Virtual read-only `/proc/sys/kernel/random/boot_id`.
    BootId,
    /// Virtual read-only `/proc/meminfo`.
    MemInfo,
    Fixed(&'static [u8]),
    Ram(Arc<RamFile>),
    /// Layer 2: persistent `/overlay/src/<rel>` KV override for `/src/<rel>`.
    Overlay(Vec<u8>, usize),
    /// Layer 3: content-addressed blob in `GitTreeMount` (`/src` or `/std` alias).
    GitBlob(Arc<GitTreeMount>, usize),
    Home(VfsHeader),
    /// Layer 4: a key of the store, with its value's length.
    Stored(usize),
    /// An entry on the volume covering this path.
    Mounted { slot: Arc<mnt::MountSlot>, stat: mnt::VfsStat },
}

pub(super) fn lookup_with_follow(path: &[u8], follow: bool) -> Result<Option<Found>, i32> {
    if vault_fs::contains(path) { return vault_fs::lookup_record(path); }
    if let Some((slot, rel)) = mnt::find(path) {
        return match slot.resolve(rel, follow) {
            Ok(stat) => Ok(Some(Found::Mounted { slot, stat })),
            Err(ENOENT) => Ok(None),
            Err(e) => Err(e),
        };
    }
    if is_home(path) && mnt::children(path).is_empty() { return lookup_home(path); }
    if path == MNT_ROOT { return Ok(Some(Found::Dir)); }
    Ok(lookup(path))
}

pub(super) fn lookup_home(path: &[u8]) -> Result<Option<Found>, i32> {
    {
        let fs = FS.lock();
        if let Some(RamNode::File(file)) = fs.ram.get(path) { return Ok(Some(Found::Ram(file.clone()))); }
    }
    if let Some(h) = vfs_record::header(path)? {
        return Ok(Some(if h.kind == Kind::Directory { Found::Dir } else { Found::Home(h) }));
    }
    Ok((path == HOME || has_children(path)?).then_some(Found::Dir))
}

pub(super) fn has_children(path: &[u8]) -> Result<bool, i32> {
    if FS.lock().ram_has_below(path) { return Ok(true); }
    let prefix = dir_prefix(path);
    let len = (pal().store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::dangling().as_ptr(), 0);
    if len < 0 { Err(EIO) } else { Ok(len != 0) }
}

pub(super) fn lookup(path: &[u8]) -> Option<Found> {
    if !mnt::children(path).is_empty() { return Some(Found::Dir); }
    if is_home(path) { return lookup_home(path).ok().flatten(); }
    if matches!(
        path,
        b"/" | b"/tmp" | b"/dev" | b"/cache" | b"/secrets" | b"/mnt"
            | b"/proc" | b"/proc/sys" | b"/proc/sys/kernel" | b"/proc/sys/kernel/random"
    ) {
        return Some(Found::Dir);
    }
    if path == b"/dev/null" {
        return Some(Found::Null);
    }
    if let Some((prefix, index)) = path.strip_prefix(b"/dev/").and_then(usb_node_name) {
        return if prefix == BLOCK_PREFIX {
            usb_record(pal().usb_blk_list, index).map(Found::UsbBlk)
        } else {
            serial_nodes().find(|&(p, i, _)| p == prefix && i == index).map(|(_, _, port)| Found::UsbSerial(port))
        };
    }
    if path == PROC_BOOT_ID_PATH {
        return Some(Found::BootId);
    }
    if path == PROC_MEMINFO_PATH {
        return Some(Found::MemInfo);
    }
    // Layer 1: in-memory RAM edits and tombstones.
    if let Some(fs) = ram_for_lookup(path) {
        match fs.ram.get(path) {
            Some(RamNode::Tombstone) => return None,
            Some(RamNode::File(file)) => return Some(Found::Ram(file.clone())),
            Some(RamNode::Dir) => return Some(Found::Dir),
            None if fs.ram_has_below(path) => return Some(Found::Dir),
            None => {}
        }
    }
    // Layer 2 & 3 for `/src/...`: persistent `/overlay/src/...` then `GitTreeMount`.
    if let Some(rel) = src_relative(path) {
        let m = mirror();
        if !rel.is_empty() {
            let del_key = overlay_deleted_key(rel);
            if m.has(&del_key) {
                return None;
            }
            let ov_key = overlay_src_key(rel);
            if m.has(&ov_key) {
                if let Some(len) = stored_len(&ov_key) {
                    return Some(Found::Overlay(ov_key, len));
                }
            }
            let ov_prefix = dir_prefix(&ov_key);
            if m.has_below(&ov_prefix) {
                return Some(Found::Dir);
            }
        }
        if let Some(found) = lookup_src_git(rel) {
            return Some(found);
        }
        if !rel.is_empty() {
            if m.has(path) {
                if let Some(len) = stored_len(path) { return Some(Found::Stored(len)); }
            }
            return m.has_below(&dir_prefix(path)).then_some(Found::Dir);
        }
        if m.has_below(OVERLAY_SRC_PREFIX) {
            return Some(Found::Dir);
        }
        // The literal /src key is outside the mirrored /src/ prefix.
        return stored_len(path).map(Found::Stored).or_else(|| m.has_below(b"/src/").then_some(Found::Dir));
    }
    // Layer 3 for `/std/...`: alias to `GitTreeMount`'s `libs/relax/compiler/std/...` if present,
    // otherwise fall back to legacy `STD_BUNDLE` (`MKPSTD01`).
    if let Some(relative) = std_relative(path) {
        if let Some(mount) = git_mount(&GIT_MOUNT) {
            if mount.has_std {
                if relative.is_empty() {
                    return Some(Found::Dir);
                }
                let mapped = std_git_path(relative)?;
                return mount.lookup(&mapped);
            }
        }
        let bundle = std_bundle()?;
        if relative.is_empty() {
            return Some(Found::Dir);
        }
        if let Some(i) = bundle.find(relative) {
            return Some(Found::Fixed(bundle.data(i)));
        }
        let prefix = dir_prefix(relative);
        let first = bundle.lower_bound(&prefix);
        return (first < bundle.len() && bundle.path(first).starts_with(&prefix)).then_some(Found::Dir);
    }
    // Layer 4: direct `makepad-store` KV keys.
    if let Some(len) = stored_len(path) {
        return Some(Found::Stored(len));
    }
    let prefix = dir_prefix(path);
    ((pal().store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0) > 0).then_some(Found::Dir)
}

/// The entries of the folder `path` (name, `d_type`), sorted; `None` when it is no folder.
pub(super) fn list_dir(path: &[u8]) -> Option<Vec<(Vec<u8>, u8)>> {
    let _ns = namespace(path).ok()?;
    if !matches!(lookup(path), Some(Found::Dir)) {
        return None;
    }
    let mut entries: Vec<(Vec<u8>, u8)> = Vec::new();
    // The first component of `rest` is an entry: a folder when more follows.
    let mut add = |rest: &[u8], is_dir: bool| {
        let (name, more) = match rest.iter().position(|&b| b == b'/') {
            Some(at) => (&rest[..at], true),
            None => (rest, false),
        };
        if !name.is_empty() {
            entries.push((name.to_vec(), if more || is_dir { DT_DIR } else { DT_REG }));
        }
    };
    let gm = (!is_persistent(path)).then(|| git_mount(&GIT_MOUNT)).flatten();
    if path == b"/" {
        add(b"cache", true);
        add(b"dev", true);
        add(b"home", true);
        add(b"mnt", true);
        add(b"proc", true);
        add(b"secrets", true);
        add(b"tmp", true);
        if gm.is_some() {
            add(b"src", true);
        }
        if gm.as_ref().is_some_and(|m| m.has_std) || std_bundle().is_some() {
            add(b"std", true);
        }
    }
    for name in mnt::children(path) { add(&name, true); }
    if path == b"/dev" {
        add(b"null", false);
    }
    if path == b"/proc" {
        add(b"meminfo", false);
        add(b"sys", true);
    }
    if path == b"/proc/sys" {
        add(b"kernel", true);
    }
    if path == b"/proc/sys/kernel" {
        add(b"random", true);
    }
    if path == b"/proc/sys/kernel/random" {
        add(b"boot_id", false);
    }
    let prefix = dir_prefix(path);
    let m = (prefix.starts_with(b"/src/") || prefix.starts_with(b"/overlay/")).then(mirror);
    if let Some(rel) = src_relative(path) {
        if let Ok(rel) = core::str::from_utf8(rel) {
            if matches!(rel, "" | "apps") {
                for (name, _, slot) in NESTED_GIT {
                    if git_mount(slot).is_some() {
                        add(if rel.is_empty() { b"apps" } else { name.as_bytes() }, true);
                    }
                }
            } else if let Some((mount, inner)) = nested_git_path(rel) {
                mount.list_entries(inner, &mut add);
            }
            if let Some(mount) = &gm {
                mount.list_entries(rel, &mut add);
            }
        }
        // Persistent `/overlay/src/<rel>/...` additions.
        let ov_prefix = if rel.is_empty() {
            OVERLAY_SRC_PREFIX.to_vec()
        } else {
            dir_prefix(&overlay_src_key(rel))
        };
        visit_stored_keys(m.as_deref(), &ov_prefix, |key| {
            add(&key[ov_prefix.len()..], false);
        });
    }
    if let Some(relative) = std_relative(path) {
        if let Some(mount) = gm.as_ref().filter(|m| m.has_std) {
            if let Some(mapped) = std_git_path(relative) {
                mount.list_entries(&mapped, &mut add);
            }
        } else if let Some(bundle) = std_bundle() {
            let inner = if relative.is_empty() { Vec::new() } else { dir_prefix(relative) };
            let mut i = bundle.lower_bound(&inner);
            while i < bundle.len() && bundle.path(i).starts_with(&inner) {
                add(&bundle.path(i)[inner.len()..], false);
                i += 1;
            }
        }
    }
    // Collect direct tombstones in key order during the same RAM visit. The
    // mirror may fall back to store I/O, so filter against it after dropping FS.
    let mut tombstones = Vec::new();
    if let Some(fs) = ram_for_lookup(path) {
        for (key, node) in fs.ram.range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded)) {
            if !key.starts_with(&prefix) {
                break;
            }
            let rest = &key[prefix.len()..];
            if matches!(node, RamNode::Tombstone) {
                if !rest.contains(&b'/') { tombstones.push(rest.to_vec()); }
            } else {
                add(rest, matches!(node, RamNode::Dir));
            }
        }
    }
    if is_home(path) {
        for key in try_stored_keys(&prefix)? {
            let rest = &key[prefix.len()..];
            if let Some(at) = rest.iter().position(|&b| b == b'/') {
                entries.push((rest[..at].to_vec(), DT_DIR));
            } else {
                entries.push((rest.to_vec(), vfs_record::header(&key).ok()??.dirent()));
            }
        }
    } else {
        visit_stored_keys(m.as_deref(), &prefix, |key| {
            if !vault_fs::hidden(key) && key != RENAME_JOURNAL { add(&key[prefix.len()..], false); }
        });
    }
    if path == b"/dev" {
        list_usb_nodes(&mut entries);
    }
    entries.sort();
    entries.dedup_by(|b, a| {
        // One name from two sources: a folder if either says so.
        if a.0 == b.0 {
            a.1 = a.1.min(b.1);
            true
        } else {
            false
        }
    });
    // Filter out entries explicitly deleted via tombstone.
    if let (Some(m), Some(rel)) = (m.as_ref(), src_relative(path)) {
        let mut deleted = overlay_deleted_key(rel);
        if !rel.is_empty() { deleted.push(b'/'); }
        if tombstones.is_empty() && m.complete && !m.has_below(&deleted) {
            return Some(entries);
        }
        let start = deleted.len();
        entries.retain(|(name, _)| {
            deleted.truncate(start);
            deleted.extend_from_slice(name);
            tombstones.binary_search(name).is_err() && !m.has(&deleted)
        });
    }
    Some(entries)
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use makepad_os_core::store::{bundle_encode, EXTENT_KIND_STD_BUNDLE};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn parallel_source_reads_and_tmp_writes() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        persist_put(b"/overlay/src/lib.rs", b"src").unwrap();
        let mut bundle = vec![0; STORE_BLOCK_SIZE];
        let len = bundle_encode(&[(b"lib.rs", b"std")], &mut bundle).unwrap();
        test_env::with_store(|store| {
            let extent = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).unwrap();
            store.write_extent(&extent, 0, &bundle).unwrap();
            store.flush().unwrap();
        });
        let check = || {
            for (root, path) in [(SRC_ROOT, c"/src/lib.rs"), (STD_ROOT, c"/std/lib.rs")] {
                assert_eq!(list_dir(root).unwrap(), [(b"lib.rs".to_vec(), DT_REG)]);
                let mut stat = core::mem::MaybeUninit::uninit();
                // SAFETY: stat64 initializes the output on success.
                assert_eq!(unsafe { stat64(path.as_ptr(), stat.as_mut_ptr()) }, 0);
                assert_eq!(unsafe { stat.assume_init() }.size, 3);
            }
        };
        check(); // Load the mirror, mount and bundle before contention.
        const READERS: usize = 4;
        std::thread::scope(|s| {
            let (done, completed) = mpsc::channel();
            let held = FS.lock();
            for _ in 0..READERS {
                let done = done.clone();
                s.spawn(move || {
                    check();
                    done.send(()).unwrap();
                    // Descriptor installation waits for the writer to release FS.
                    for _ in 0..32 {
                        check();
                        // SAFETY: each descriptor is private and the buffer spans the read.
                        unsafe {
                            let fd = open(c"/src/lib.rs".as_ptr(), 0, 0);
                            assert!(fd >= 0);
                            let mut bytes = [0u8; 3];
                            assert_eq!(read(fd, bytes.as_mut_ptr().cast(), bytes.len()), 3);
                            assert_eq!(&bytes, b"src");
                            assert_eq!(close(fd), 0);
                        }
                    }
                });
            }
            let independent = (0..READERS).all(|_| completed.recv_timeout(Duration::from_secs(2)).is_ok());
            drop(held);
            assert!(independent, "file stats and directory listings waited for the descriptor table");
            for _ in 0..32 {
                // SAFETY: paths are terminated, and the write borrows a live byte.
                unsafe {
                    let fd = open(c"/tmp/a".as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o600);
                    assert!(fd >= 0);
                    assert_eq!(write(fd, b"x".as_ptr().cast(), 1), 1);
                    assert_eq!(close(fd), 0);
                    assert_eq!(rename(c"/tmp/a".as_ptr(), c"/tmp/b".as_ptr()), 0);
                    assert_eq!(unlink(c"/tmp/b".as_ptr()), 0);
                }
            }
        });
        // A RAM edit supersedes the warm negative result, including for directory reads.
        let path = c"/src/new.rs";
        let fd = unsafe { open(path.as_ptr(), O_RDWR | O_CREAT, 0o600) };
        assert!(fd >= 0 && matches!(lookup(path.to_bytes()), Some(Found::Ram(_))));
        assert_eq!(list_dir(SRC_ROOT).unwrap().len(), 2);
        assert_eq!(close(fd), 0);
        assert_eq!(unsafe { unlink(path.as_ptr()) }, 0);
        assert!(lookup(path.to_bytes()).is_none());
        check();
    }
}
