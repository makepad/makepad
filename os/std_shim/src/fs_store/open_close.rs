//! Opening, closing and duplicating descriptors.

use super::*;

pub(super) unsafe fn open_path(dirfd: c_int, path: *const c_char, flags: c_int, mode: u32) -> c_int {
    let exclusive = flags & (O_CREAT | O_EXCL) == (O_CREAT | O_EXCL);
    #[cfg(target_arch = "aarch64")]
    let nofollow = flags & 0o100000 != 0;
    #[cfg(target_arch = "x86_64")]
    let nofollow = flags & 0o400000 != 0;
    let (path, _guard) = match resolve(dirfd, path, !exclusive && !nofollow) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    let writes = flags & O_ACCMODE != 0 || flags & (O_TRUNC | O_APPEND) != 0;
    if let Some((slot, rel)) = mnt::find(&path) {
        let create = (flags & O_CREAT != 0).then_some(mode);
        if slot.is_read_only() && (writes || create.is_some()) { return fail(EROFS); }
        if flags & O_ACCMODE == O_ACCMODE { return fail(EINVAL); }
        let (stat, handle) = match slot.open(rel, create, exclusive, flags & O_DIRECTORY != 0, nofollow) {
            Ok(open) => open,
            Err(e) => return fail(e),
        };
        let node = if let Some(handle) = handle {
            let mf = MountedOpenFile { slot, handle: Some(handle), ino: stat.ino };
            if flags & O_TRUNC != 0 {
                if let Err(e) = mf.truncate(0) { return fail(e); }
            }
            Node::MountedFile(mf)
        } else {
            if writes || create.is_some() { return fail(EISDIR); }
            Node::MountedDir { slot, ino: stat.ino, moved: Lock::new(None) }
        };
        let file = open_file(node, flags, &path);
        let fd = FS.lock().install(file.clone(), 0);
        return fd;
    }
    if is_mnt_path(&path) && (writes || flags & O_CREAT != 0) {
        return fail(EROFS);
    }
    // A direct pool create has no RAM entry while its commit is in flight.
    if flags & O_CREAT != 0 && in_pool_namespace(&path, false) {
        PERSIST_NS.settle(|key| key == path);
    }
    let found = match lookup_with_follow(&path, true) {
        Ok(found) => found,
        Err(e) => return fail(e),
    };
    if vault_fs::contains(&path) && (writes || flags & O_CREAT != 0) {
        if let Err(e) = vault_fs::prepare_write() { return fail(e); }
    }
    if (writes || flags & O_CREAT != 0 && found.is_none()) && !matches!(found, Some(Found::Dir)) {
        if let Err(e) = check_pool_write(&path, found.as_ref(), exclusive) { return fail(e); }
    }
    if found.is_some() && flags & (O_CREAT | O_EXCL) == (O_CREAT | O_EXCL) && is_home(&path) { return fail(EEXIST); }
    if is_home(&path) && flags & O_DIRECTORY != 0 && !matches!(found, Some(Found::Dir)) {
        return fail(if found.is_none() { ENOENT } else { ENOTDIR });
    }
    let node = match found {
        Some(Found::Dir) if writes || flags & O_CREAT != 0 => return fail(EISDIR),
        Some(Found::Dir) => Node::Dir { moved: Lock::new(None) },
        Some(Found::Mounted { .. }) => return fail(EAGAIN), // mounted during lookup
        Some(Found::Null) => Node::Null,
        Some(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return fail(EEXIST),
        Some(Found::UsbSerial(port)) => match usb_tty::open(port.port_id, port.transport == USB_SERIAL_BRIDGE) {
            Ok(line) => Node::UsbSerial { port_id: port.port_id, line },
            Err(e) => return fail(e),
        },
        Some(Found::UsbBlk(info)) => {
            let writable = info.flags & USB_BLK_WRITE_PROTECTED == 0;
            if writes && (flags & O_EXCL == 0 || !writable) {
                return fail(EROFS);
            }
            if !(1..=USB_BLOCK_TRANSFER).contains(&(info.block_size as usize)) || usb_blk_size(&info).is_err() {
                return fail(EINVAL);
            }
            Node::UsbBlk { dev_id: info.dev_id, block_size: info.block_size, blocks: info.blocks, writable }
        }
        Some(Found::Home(_)) => {
            let (meta, mut bytes) = match Metadata::load(&path) { Ok(record) => record, Err(e) => return fail(e) };
            let truncate = flags & O_TRUNC != 0;
            if truncate { bytes.clear(); }
            let file = RamFile::home(meta, bytes, truncate);
            if truncate { file.mark_written(); }
            FS.lock().ram.insert(path.clone(), RamNode::File(file.clone()));
            Node::Ram(file)
        }
        Some(Found::BootId | Found::MemInfo) if writes => return fail(EROFS),
        Some(Found::BootId) => Node::StoredSnapshot(Arc::from(&boot_id_bytes()[..])),
        Some(Found::MemInfo) => Node::StoredSnapshot(Arc::from(meminfo_bytes())),
        Some(Found::Stored(_)) if is_persistent(&path) && !writes && !vault_fs::contains(&path) => {
            match fs_store_lazy::open(&path) {
                Ok(snapshot) => Node::StoredLazy(Arc::new(snapshot)),
                Err(ENOMEM) => {
                    let Some(bytes) = stored_value(&path) else { return fail(ENOENT) };
                    LAZY_OPEN_FALLBACKS.note(bytes.len());
                    Node::StoredSnapshot(Arc::from(bytes))
                }
                Err(e) => return fail(e),
            }
        }
        Some(Found::Stored(_)) if is_persistent(&path) && !writes => {
            let Some(value) = stored_value(&path) else { return fail(ENOENT) };
            Node::StoredSnapshot(Arc::from(value))
        }
        Some(Found::Stored(_)) if is_persistent(&path) => {
            let Some(mut value) = stored_value(&path) else { return fail(ENOENT) };
            WRITABLE_OPEN_COPIES.note(value.len());
            if flags & O_TRUNC != 0 { value.clear(); }
            let file = RamFile::new(value, true, flags & O_TRUNC != 0);
            match FS.lock().ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
        }
        Some(Found::Fixed(_) | Found::Stored(_)) if writes => return fail(EROFS),
        Some(Found::Fixed(bytes)) => Node::Fixed(bytes),
        Some(Found::Overlay(ov_key, _)) if writes => {
            let initial = if flags & O_TRUNC != 0 {
                Vec::new()
            } else {
                match stored_value(&ov_key) {
                    Some(v) => v,
                    None => return fail(ENOENT),
                }
            };
            let file = RamFile::new_with_key(initial, true, flags & O_TRUNC != 0, ov_key);
            let mut fs = FS.lock();
            if matches!(fs.ram.get(&path), Some(RamNode::Tombstone)) {
                fs.ram.remove(&path);
            }
            let file = match fs.ram_file(&path, file) { Ok(f) => f, Err(e) => return fail(e) };
            if flags & O_TRUNC != 0 {
                let mut bytes = file.bytes.lock();
                bytes.clear();
                file.mark_written();
            }
            Node::Ram(file)
        }
        Some(Found::Overlay(ov_key, _)) => match stored_value(&ov_key) {
            Some(value) => Node::Ram(RamFile::new(value, false, false)),
            None => return fail(ENOENT),
        },
        Some(Found::GitBlob(mount, idx)) if writes => {
            let Some(rel) = src_relative(&path).filter(|r| !r.is_empty()) else {
                return fail(EROFS);
            };
            let ov_key = overlay_src_key(rel);
            if ov_key.len() > STORE_MAX_KEY_LEN {
                return fail(ENAMETOOLONG);
            }
            let initial = if flags & O_TRUNC != 0 {
                Vec::new()
            } else {
                match mount.read_blob(idx) {
                    Ok(bytes) => bytes.to_vec(),
                    Err(e) => return fail(e),
                }
            };
            let _ = persist_delete(&overlay_deleted_key(rel));
            let file = RamFile::new_with_key(initial, true, flags & O_TRUNC != 0, ov_key);
            let mut fs = FS.lock();
            if matches!(fs.ram.get(&path), Some(RamNode::Tombstone)) {
                fs.ram.remove(&path);
            }
            let file = match fs.ram_file(&path, file) { Ok(f) => f, Err(e) => return fail(e) };
            if flags & O_TRUNC != 0 {
                let mut bytes = file.bytes.lock();
                bytes.clear();
                file.mark_written();
            }
            Node::Ram(file)
        }
        Some(Found::GitBlob(mount, idx)) => match mount.read_blob(idx) {
            Ok(bytes) => Node::GitBlob(bytes),
            Err(e) => return fail(e),
        },
        Some(Found::Stored(_)) => match stored_value(&path) {
            Some(value) => Node::Ram(RamFile::new(value, false, false)),
            None => return fail(ENOENT),
        },
        Some(Found::Ram(file)) => {
            if flags & O_TRUNC != 0 {
                let mut bytes = file.bytes.lock();
                if let Err(e) = vault_fs::resize(&path, &mut bytes, 0) { return fail(e); }
                file.mark_written();
            }
            Node::Ram(file)
        }
        None if flags & O_CREAT == 0 || path.strip_prefix(b"/dev/").and_then(usb_node_name).is_some() => return fail(ENOENT),
        None if std_relative(&path).is_some() || is_proc_path(&path) => return fail(EROFS),
        None if is_src_overlay_file(&path) => {
            let rel = src_relative(&path).unwrap();
            let ov_key = overlay_src_key(rel);
            if ov_key.len() > STORE_MAX_KEY_LEN {
                return fail(ENAMETOOLONG);
            }
            let _ = persist_delete(&overlay_deleted_key(rel));
            let file = RamFile::new_with_key(Vec::new(), true, true, ov_key);
            let mut fs = FS.lock();
            if matches!(fs.ram.get(&path), Some(RamNode::Tombstone)) {
                fs.ram.remove(&path);
            }
            match fs.ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
        }
        None if is_persistent(&path) && path.len() > STORE_MAX_KEY_LEN => return fail(ENAMETOOLONG),
        None if is_persistent(&path) => {
            if flags & O_DIRECTORY != 0 { return fail(ENOTDIR); }
            let file = if is_home(&path) {
                touch_parent(&path);
                RamFile::home(Metadata::new(Kind::InlineFile, mode), Vec::new(), true)
            } else {
                RamFile::new(Vec::new(), true, true)
            };
            match FS.lock().ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
        }
        None => {
            let file = RamFile::new(Vec::new(), false, false);
            // Two threads may create the same name at once: the first one's file is the file.
            match FS.lock().ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
        }
    };
    if flags & O_DIRECTORY != 0 && !matches!(node, Node::Dir { .. } | Node::MountedDir { .. }) {
        return fail(ENOTDIR);
    }
    FS.lock().install(open_file(node, flags, &path), 0)
}

impl OpenFile {
    /// The inflated, SHA-1-checked bytes of a Git blob this descriptor holds whole: a
    /// mapping of it copies straight from them, with nothing staged in between.
    pub(crate) fn inflated_blob(&self) -> Option<&[u8]> {
        match &self.node {
            Node::GitBlob(bytes) => Some(bytes),
            _ => None,
        }
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags, mode)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags, mode)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn openat(dirfd: c_int, path: *const c_char, flags: c_int, mode: u32) -> c_int {
    open_path(dirfd, path, flags, mode)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn openat64(dirfd: c_int, path: *const c_char, flags: c_int, mode: u32) -> c_int {
    open_path(dirfd, path, flags, mode)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn creat(path: *const c_char, mode: u32) -> c_int {
    open_path(AT_FDCWD, path, O_CREAT | O_TRUNC | 1, mode)
}

/// A file in RAM that has no name (`memfd_create`).
pub(crate) fn open_anonymous() -> c_int {
    let node = Node::Ram(RamFile::new(Vec::new(), false, false));
    FS.lock().install(open_file(node, O_RDWR, b""), 0)
}

/// A new file in RAM named by `template`, whose last six bytes (`XXXXXX`) are replaced.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mkstemp(template: *mut c_char) -> c_int {
    const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let len = cstr(template).len();
    if len < 6 || &cstr(template)[len - 6..] != b"XXXXXX" {
        return fail(EINVAL);
    }
    for _ in 0..64 {
        let mut random = [0u8; 6];
        (pal().getrandom)(random.as_mut_ptr(), 6);
        for (i, byte) in random.iter().enumerate() {
            (template as *mut u8).add(len - 6 + i).write(LETTERS[usize::from(*byte) % 32]);
        }
        let fd = open_path(AT_FDCWD, template, O_CREAT | O_EXCL | O_RDWR, 0o600);
        if fd >= 0 || *crate::__errno_location() != EEXIST {
            return fd;
        }
    }
    fail(EEXIST)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn close(fd: c_int) -> c_int {
    let closed = {
        let mut fs = FS.lock();
        match usize::try_from(fd).ok().and_then(|i| fs.table().get_mut(i)) {
            Some(slot) => slot.take(),
            None => None,
        }
    };
    // The file itself goes (outside the lock) when this was its last descriptor. A writer's
    // close of a file below `/cache` writes it back to the store.
    match closed {
        Some(mut file) => {
            file.close_descriptor();
            // Return delayed allocation errors to the final closer. A live
            // mapping or in-flight operation still owns the driver handle.
            if let Some(OpenFile { node: Node::MountedFile(mf), .. }) = Arc::get_mut(&mut file) {
                if !mf.slot.is_read_only() { return mf.finish(false).map_or_else(fail, |_| 0); }
            }
            match sync_persistent(&file, false) {
                Ok(()) => 0,
                Err(e) => fail(e),
            }
        }
        None => fail(EBADF),
    }
}

/// Whether a descriptor that can write `ram` is open: its own `fsync` or close writes it back.
fn has_writer(ram: &Arc<RamFile>) -> bool {
    FS.lock().table().iter().flatten()
        .any(|f| f.flags() & O_ACCMODE != 0 && matches!(&f.node, Node::Ram(r) if Arc::ptr_eq(r, ram)))
}

/// The write-back of a close (`fsync`: also a reader's, and a transient file's) of `file`.
pub(super) fn sync_persistent(file: &Arc<OpenFile>, fsync: bool) -> Result<(), i32> {
    let _guard = match vault_fs::fd_access(file) {
        Ok(g) => g,
        Err(e) if fsync => return Err(e),
        Err(_) => return Ok(()), // a revoked descriptor can still be closed
    };
    let Node::Ram(ram) = &file.node else { return Ok(()) };
    if !ram.persist.load(Ordering::Acquire) {
        return Ok(());
    }
    if !fsync && file.flags() & O_ACCMODE == 0 && !is_home(&file.path) {
        return Ok(());
    }
    let in_vault = vault_fs::contains(&file.path);
    let (path, writing) = loop {
        let ns = (!in_vault).then(|| PERSIST_NS.enter());
        // Clean, but maybe only because another descriptor's write-back is still running.
        if !ram.dirty.load(Ordering::Acquire) && !is_home(&file.path) && (in_vault || PERSIST_NS.idle()) { return Ok(()); }
        // A reader's close leaves a writer's unsynced bytes to the writer, also those that came
        // while it waited for a write-back.
        if !fsync && file.flags() & O_ACCMODE == 0 && ram.dirty.load(Ordering::Acquire) && has_writer(ram) { return Ok(()); }
        // Renamed while open: what it is called now.
        let path = current_path(ram, &file.path);
        let Some(path) = path else { return Ok(()) }; // unlinked: nothing to keep
        if (!is_persistent(&path) && !is_src_overlay_file(&path)) || (!fsync && !is_home(&path) && is_transient(&path)) {
            return Ok(());
        }
        let Some(ns) = ns else { break (path, None) };
        // The store's commit runs without the names: only this key waits for it.
        let key = if !ram.store_key.is_empty() && is_src_overlay_file(&path) { &ram.store_key } else { &path };
        if let Some(writing) = PERSIST_NS.begin_write(ns, key) { break (path, Some(writing)); }
        PERSIST_NS.settle(|other| other == key.as_slice());
    };
    write_back(ram, &path)?;
    drop(writing);
    // A dup shares the OpenFile. Independent opens share the RamFile with the namespace.
    if !fsync && is_home(&path) && Arc::strong_count(file) == 1 {
        let _ns = PERSIST_NS.enter();
        let mut fs = FS.lock();
        if Arc::strong_count(ram) == 2 && !ram.dirty.load(Ordering::Acquire)
            && matches!(fs.ram.get(&path), Some(RamNode::File(f)) if Arc::ptr_eq(f, ram)) {
            fs.ram.remove(&path);
        }
    }
    Ok(())
}

pub(super) fn duplicate(fd: c_int, from: usize) -> c_int {
    let mut fs = FS.lock();
    match fs.get(fd) {
        Some(file) => {
            let copy = fs.install(file.clone(), from);
            if copy >= 0 { file.descriptors.fetch_add(1, Ordering::Relaxed); }
            copy
        }
        None => fail(EBADF),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn dup(fd: c_int) -> c_int {
    duplicate(fd, 0)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn dup2(fd: c_int, to: c_int) -> c_int {
    dup3(fd, to, 0)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn dup3(fd: c_int, to: c_int, _flags: c_int) -> c_int {
    let Ok(at) = usize::try_from(to) else { return fail(EBADF) };
    let replaced;
    {
        let mut fs = FS.lock();
        let Some(file) = fs.get(fd) else { return fail(EBADF) };
        if at >= 4096 {
            return fail(EBADF);
        }
        let table = fs.table();
        if table.len() <= at {
            table.resize_with(at + 1, || None);
        }
        if fd == to { return to; }
        file.descriptors.fetch_add(1, Ordering::Relaxed);
        replaced = table[at].replace(file);
    }
    if let Some(file) = replaced {
        file.close_descriptor();
        // As Linux has it, `to` is open either way and a failed write-back is not reported. The
        // bytes stay dirty, for the next close or `flush_persistent_cache`.
        let _ = sync_persistent(&file, false);
    }
    to
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;
    use crate::fs_store::tests::home;
    use core::ffi::CStr;
    use std::sync::mpsc;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    fn write_all(fd: c_int, bytes: &[u8]) {
        assert_eq!(unsafe { pwrite64(fd, bytes.as_ptr().cast(), bytes.len(), 0) }, bytes.len() as isize);
    }

    /// `fsync`s `fd` and runs `meanwhile` on another thread while the store commits, which
    /// goes on once `in_commit` returns. What both came to.
    fn sync_while<T: Send + 'static>(fd: c_int, meanwhile: impl FnOnce() -> T + Send + 'static, in_commit: impl FnOnce(&mpsc::Receiver<()>) + 'static) -> (c_int, T) {
        let (give, thread) = mpsc::channel();
        test_env::BEFORE_PUT.set(Some(Box::new(move || {
            let (sent, finished) = mpsc::channel();
            let spawned = std::thread::spawn(move || {
                let out = meanwhile();
                let _ = sent.send(());
                out
            });
            in_commit(&finished);
            give.send(spawned).unwrap();
        })));
        let synced = fsync(fd);
        (synced, thread.recv().unwrap().join().unwrap())
    }

    #[test]
    fn a_commit_leaves_the_other_names_alone() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        mount_home().unwrap();
        persist_put(b"/cache/stored", b"stored").unwrap();
        let fd = unsafe { open(c"/cache/slow".as_ptr(), O_RDWR | O_CREAT, 0o644) };
        write_all(fd, b"slow");
        let new = home("new");
        let name = new.clone();
        let others = move || unsafe {
            let read = open(c"/cache/stored".as_ptr(), 0, 0);
            let same = open(c"/cache/slow".as_ptr(), 0, 0);
            let made = open(name.as_ptr(), O_RDWR | O_CREAT, 0o600);
            let opened = read >= 0 && same >= 0 && made >= 0;
            let written = write(made, b"home".as_ptr().cast(), 4) == 4 && close(made) == 0;
            opened && written && close(read) == 0 && close(same) == 0 && unlink(c"/cache/stored".as_ptr()) == 0
        };
        let done = sync_while(fd, others, |finished| {
            assert_eq!(finished.recv_timeout(WAIT), Ok(()), "opens, a write-back and an unlink go on during the commit");
        });
        assert_eq!((done, close(fd)), ((0, true), 0));
        assert_eq!(stored_value(b"/cache/slow").unwrap(), b"slow");
        assert_eq!(stored_value(b"/cache/stored"), None);
        assert_eq!(Metadata::load(new.as_bytes()).unwrap().1, b"home");
        assert!(PERSIST_NS.idle());
    }

    #[test]
    fn one_files_write_backs_keep_their_order() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let fd = unsafe { open(c"/cache/file".as_ptr(), O_RDWR | O_CREAT, 0o644) };
        let other = unsafe { open(c"/cache/file".as_ptr(), O_RDWR, 0) };
        write_all(fd, b"older");
        // The first commit has its bytes already when the file changes again.
        let done = sync_while(fd, move || { write_all(other, b"newer"); fsync(other) }, |_| test_env::await_parked(1));
        assert_eq!(done, (0, 0));
        assert_eq!(stored_value(b"/cache/file").unwrap(), b"newer");

        // A file that looks clean is not synced before the commit under way ends, and is
        // written again if that one failed.
        write_all(fd, b"third");
        let done = sync_while(fd, move || fsync(other), |_| {
            test_env::await_parked(1);
            test_env::PUT_ERRNO.set(ENOSPC);
        });
        assert_eq!(done, (-1, 0), "one commit failed, the other did its work");
        assert_eq!(stored_value(b"/cache/file").unwrap(), b"third");
        assert_eq!((close(fd), close(other)), (0, 0));
    }

    #[test]
    fn a_name_removed_during_its_first_commit_stays_removed() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        for path in [c"/cache/gone".to_owned(), home("gone")] {
            mount_home().unwrap();
            let fd = unsafe { open(path.as_ptr(), O_RDWR | O_CREAT, 0o644) };
            write_all(fd, b"bytes");
            let name = path.clone();
            assert_eq!(sync_while(fd, move || unsafe { unlink(name.as_ptr()) }, |_| test_env::await_parked(1)), (0, 0));
            assert_eq!(fs_store_lazy::stat_ident_result(path.to_bytes()), Ok(None), "the commit does not bring the name back");
            assert_eq!(close(fd), 0);
            assert_eq!(fs_store_lazy::stat_ident_result(path.to_bytes()), Ok(None));
        }
    }

    #[test]
    fn a_tree_moves_with_the_commit_under_way_below_it() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let fd = unsafe { open(c"/cache/old/file".as_ptr(), O_RDWR | O_CREAT, 0o644) };
        write_all(fd, b"moved");
        let done = sync_while(fd, || rename_persistent(b"/cache/old", b"/cache/new", false), |_| test_env::await_parked(1));
        assert_eq!(done, (0, Ok(())));
        assert_eq!(stored_value(b"/cache/old/file"), None);
        assert_eq!(stored_value(b"/cache/new/file").unwrap(), b"moved");
        write_all(fd, b"later");
        assert_eq!((fsync(fd), close(fd)), (0, 0));
        assert_eq!(stored_value(b"/cache/new/file").unwrap(), b"later");
    }

    /// Only a change since the last write-back costs a store commit, whoever closes or syncs.
    #[test]
    fn clean_files_and_readers_write_nothing_back() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        mount_home().unwrap();
        let commits = |change: &dyn Fn()| {
            let before = (pal().store_seq)();
            change();
            (pal().store_seq)() - before
        };
        let path = home("db");
        let open = |flags| unsafe { open(path.as_ptr(), flags, 0o600) };
        let stored = || Metadata::load(path.as_bytes()).unwrap().1;
        let fd = open(O_RDWR | O_CREAT);
        write_all(fd, b"first");
        assert_eq!((fsync(fd), stored()), (0, b"first".to_vec()));
        assert_eq!(commits(&|| {
            assert_eq!((fsync(fd), fdatasync(fd), ftruncate64(fd, 5)), (0, 0, 0));
            write_all(fd, b"");
            assert_eq!(fsync(fd), 0);
            assert_eq!(close(open(0)), 0);
            assert_eq!(close(open(O_RDWR)), 0);
        }), 0, "nothing changed");
        // A reader comes and goes while the writer has bytes it did not sync yet.
        write_all(fd, b"newer");
        assert_eq!(commits(&|| assert_eq!(close(open(0)), 0)), 0);
        assert_eq!(stored(), b"first");
        assert_eq!(commits(&|| assert_eq!(fdatasync(fd), 0)), 1);
        assert_eq!(stored(), b"newer");
        write_all(fd, b"last!");
        assert_eq!(commits(&|| assert_eq!(close(fd), 0)), 1);
        assert_eq!(stored(), b"last!");
        assert_eq!(commits(&|| for flags in [0, O_RDWR] { assert_eq!(close(open(flags)), 0); }), 0);
        // With no writer left the reader's close is the last chance: a failed write-back is tried again.
        let (reader, fd) = (open(0), open(O_RDWR));
        write_all(fd, b"retry");
        test_env::PUT_ERRNO.set(ENOSPC);
        assert_eq!(close(fd), -1);
        assert_eq!(commits(&|| assert_eq!(close(reader), 0)), 1);
        assert_eq!(stored(), b"retry");
        test_env::remount();
        assert_eq!(stored(), b"retry");
    }

    #[test]
    fn a_reader_that_waited_for_a_commit_leaves_newer_bytes_to_the_writer() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        mount_home().unwrap();
        let path = home("db");
        let (fd, reader) = unsafe { (open(path.as_ptr(), O_RDWR | O_CREAT, 0o600), open(path.as_ptr(), 0, 0)) };
        let stored = || Metadata::load(path.as_bytes()).unwrap().1;
        write_all(fd, b"older");
        // The file is clean when the reader closes, and changes while it waits for the commit.
        let done = sync_while(fd, move || close(reader), move |_| {
            test_env::await_parked(1);
            write_all(fd, b"newer");
        });
        assert_eq!((done, stored()), ((0, 0), b"older".to_vec()));
        assert_eq!((close(fd), stored()), (0, b"newer".to_vec()));
    }

    #[test]
    fn a_descriptor_replaced_by_dup2_is_written_back() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        mount_home().unwrap();
        let path = home("db");
        let open = |path: &CStr, flags| unsafe { open(path.as_ptr(), flags, 0o600) };
        let stored = || Metadata::load(path.as_bytes()).unwrap().1;
        let other = open(c"/tmp/other", O_RDWR | O_CREAT);
        let fd = open(&path, O_RDWR | O_CREAT);
        write_all(fd, b"first");
        assert_eq!((dup2(other, fd), stored()), (fd, b"first".to_vec()));
        // The reader's close left the bytes to the writer, whose descriptor goes by `dup3`.
        let (writer, reader) = (open(&path, O_RDWR), open(&path, 0));
        write_all(writer, b"again");
        assert_eq!((close(reader), stored()), (0, b"first".to_vec()));
        assert_eq!((dup3(other, writer, 0), stored()), (writer, b"again".to_vec()));
        // A failed write-back keeps the bytes for the next close.
        let (writer, reader) = (open(&path, O_RDWR), open(&path, 0));
        write_all(writer, b"retry");
        test_env::PUT_ERRNO.set(ENOSPC);
        assert_eq!((dup2(other, writer), stored()), (writer, b"again".to_vec()));
        assert_eq!((close(reader), stored()), (0, b"retry".to_vec()));
        for fd in [other, fd, writer] { assert_eq!(close(fd), 0); }
    }

    #[test]
    fn a_mode_change_lands_after_the_commit_under_way() {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        mount_home().unwrap();
        let path = home("file");
        let fd = unsafe { open(path.as_ptr(), O_RDWR | O_CREAT, 0o644) };
        write_all(fd, b"bytes");
        let name = path.clone();
        let done = sync_while(fd, move || unsafe { chmod(name.as_ptr(), 0o600) }, |_| test_env::await_parked(1));
        assert_eq!(done, (0, 0));
        let (meta, bytes) = Metadata::load(path.as_bytes()).unwrap();
        assert_eq!((meta.header.mode, &bytes[..]), (0o600, &b"bytes"[..]), "the store holds the later record");
        assert_eq!(close(fd), 0);
    }
}
