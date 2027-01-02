//! Changing the namespace: folders, links, removal and rename.

use super::*;

/// Copies `path` and a terminator to `out` (`cap` bytes), or to a new block when `out` is null.
unsafe fn path_out(path: &[u8], out: *mut c_char, cap: usize) -> *mut c_char {
    let fresh = out.is_null();
    let out = if fresh { path_heap::malloc(path.len() + 1) as *mut c_char } else { out };
    if out.is_null() {
        return out;
    }
    if cap <= path.len() {
        if fresh {
            path_heap::free(out as *mut c_void);
        }
        set_errno(ERANGE);
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(path.as_ptr(), out as *mut u8, path.len());
    out.add(path.len()).write(0);
    out
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn getcwd(out: *mut c_char, cap: usize) -> *mut c_char {
    let cwd = FS.lock().cwd().to_vec();
    path_out(&cwd, out, if out.is_null() { usize::MAX } else { cap })
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, true) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup_with_follow(&path, true) {
        Ok(Some(Found::Dir)) => {
            FS.lock().cwd = path;
            0
        }
        Ok(Some(Found::Mounted { stat, .. })) if stat.kind == mnt::VFS_KIND_DIR => {
            FS.lock().cwd = path;
            0
        }
        Ok(Some(_)) => fail(ENOTDIR),
        Ok(None) => fail(ENOENT),
        Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn realpath(path: *const c_char, out: *mut c_char) -> *mut c_char {
    let resolved = match resolve(AT_FDCWD, path, true) {
        Ok((path, _guard)) => match lookup_with_follow(&path, true) {
            Ok(Some(_)) => path,
            Ok(None) => {
                set_errno(ENOENT);
                return core::ptr::null_mut();
            }
            Err(e) => {
                set_errno(e);
                return core::ptr::null_mut();
            }
        },
        Err(e) => {
            set_errno(e);
            return core::ptr::null_mut();
        }
    };
    path_out(&resolved, out, 4096)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn readlink(path: *const c_char, out: *mut c_char, cap: usize) -> isize {
    let (path, _guard) = match resolve(AT_FDCWD, path, false) {
        Ok(path) => path,
        Err(e) => return fail_long(e),
    };
    if mnt::find(&path).is_some() {
        return match lookup_with_follow(&path, false) {
            Ok(Some(Found::Mounted { slot, stat })) => {
                if stat.kind != mnt::VFS_KIND_SYMLINK {
                    return fail_long(EINVAL);
                }
                match slot.read_link(stat.ino) {
                    Ok(bytes) => {
                        let n = bytes.len().min(cap);
                        if n > 0 && !out.is_null() {
                            core::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
                        }
                        n as isize
                    }
                    Err(e) => fail_long(e),
                }
            }
            Ok(Some(_)) => fail_long(EINVAL),
            Ok(None) => fail_long(ENOENT),
            Err(e) => fail_long(e),
        };
    }
    match lookup_with_follow(&path, false) {
        Ok(Some(Found::Home(h))) if h.kind == Kind::Symlink => {
            let (_, target) = match Metadata::load(&path) { Ok(record) => record, Err(e) => return fail_long(e) };
            let n = target.len().min(cap);
            if n != 0 {
                if out.is_null() { return fail_long(EFAULT); }
                core::ptr::copy_nonoverlapping(target.as_ptr(), out.cast(), n);
            }
            n as isize
        }
        Ok(Some(_)) => fail_long(EINVAL),
        Ok(None) => fail_long(ENOENT),
        Err(e) => fail_long(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn linkat(old_dir: c_int, old: *const c_char, new_dir: c_int, new: *const c_char, flags: c_int) -> c_int {
    const AT_SYMLINK_FOLLOW: c_int = 0x400;
    if flags & !AT_SYMLINK_FOLLOW != 0 { return fail(EINVAL); }
    let old = match resolve_path(old_dir, old) { Ok(p) => p, Err(e) => return fail(e) };
    let new = match resolve_path(new_dir, new) { Ok(p) => p, Err(e) => return fail(e) };
    let follow = flags & AT_SYMLINK_FOLLOW != 0;
    match mounted_pair(old, new, follow, |slot, from, to| {
        slot.modify(|v| {
            let ino = v.resolve(from, follow)?.ino;
            v.link(ino, to)
        })
    }) {
        Some(result) => result.map_or_else(fail, |_| 0),
        None => fail(EPERM),
    }
}

fn mounted_pair(old: Vec<u8>, new: Vec<u8>, follow: bool,
    operation: impl FnOnce(&mnt::MountSlot, &[u8], &[u8]) -> Result<(), i32>,
) -> Option<Result<(), i32>> {
    if mnt::find(&old).is_none() && mnt::find(&new).is_none() { return None; }
    Some((|| {
        if mnt::find(&old).is_none() || mnt::find(&new).is_none() { return Err(EXDEV); }
        let old = mounted_links(old, follow)?;
        let new = mounted_links(new, false)?;
        let (source, from) = mnt::find(&old).ok_or(ENODEV)?;
        let (target, to) = mnt::find(&new).ok_or(ENODEV)?;
        if source.id() != target.id() { return Err(EXDEV); }
        operation(&source, from, to)
    })())
}

fn create_home(path: &[u8], kind: Kind, mode: u32, bytes: &[u8]) -> Result<(), i32> {
    if lookup_home(path)?.is_some() { return Err(EEXIST); }
    persist_put(path, &Metadata::new(kind, mode).encode(bytes)?)?;
    touch_parent(path);
    Ok(())
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn symlink(target: *const c_char, link: *const c_char) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, link, false) { Ok(p) => p, Err(e) => return fail(e) };
    let target = cstr(target);
    if target.is_empty() { return fail(ENOENT); }
    if target.len() >= 4096 { return fail(ENAMETOOLONG); }
    if let Some((slot, rel)) = mnt::find(&path) {
        let target = target.to_vec();
        return slot.modify(|v| v.symlink(&target, rel)).map_or_else(fail, |_| 0);
    }
    if !is_home(&path) { return fail(EPERM); }
    create_home(&path, Kind::Symlink, 0o777, target).map_or_else(fail, |_| 0)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: u32) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, false) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    if let Some((slot, rel)) = mnt::find(&path) {
        return slot.modify(|v| v.create(rel, mode, true)).map_or_else(fail, |_| 0);
    }
    if is_home(&path) {
        return create_home(&path, Kind::Directory, mode, &[]).map_or_else(fail, |_| 0);
    }
    if is_mnt_path(&path) {
        return fail(EROFS);
    }
    // A direct pool create can still be writing this key outside the namespace lock.
    if in_pool_namespace(&path, false) { PERSIST_NS.settle(|key| key == path); }
    if lookup(&path).is_some() {
        return fail(EEXIST);
    }
    if let Err(e) = check_pool_write(&path, None, true) { return fail(e); }
    if std_relative(&path).is_some() || is_proc_path(&path) {
        return fail(EROFS);
    }
    let mut fs = FS.lock();
    fs.namespace_changed(&path);
    fs.dir_mtimes.insert(path.clone(), next_ram_mtime());
    fs.ram.insert(path, RamNode::Dir);
    0
}

// Persistent path operations hold this through publication. Never hold FS across PAL I/O.
// Lock order: PERSIST_NS -> FS -> RamFile::bytes -> RamFile::metadata.
pub(super) struct Namespace {
    pub(super) recover: bool,
    pub(super) seeded: bool,
}

/// `Namespace` behind its mutex, and the write-backs that run outside of it: one file's commit
/// does not keep the other names waiting.
///
/// A write-back begins under the mutex and ends without it, so a thread that holds the mutex
/// may wait for one. While it runs its file stays in RAM under its name, where lookups find it
/// first. What must not overtake it is another change of the same key: `persist_put` and
/// `persist_delete` wait for that, and an operation that decides by what the store holds under
/// a key calls `settle` before it looks.
pub(super) struct NamespaceLock {
    names: Lock<Namespace>,
    /// The keys being written back, each with its thread (`this_thread`).
    writing: Lock<Vec<(Vec<u8>, usize)>>,
    /// Counts the write-backs that ended: what `settle` sleeps on.
    ended: AtomicU32,
}

pub(super) type NamespaceGuard = crate::sync::SignalMutexGuard<'static, Namespace>;

/// Tells the calling thread from every other live one: each has an `errno` of its own.
fn this_thread() -> usize {
    crate::__errno_location() as usize
}

/// A write-back that runs outside the mutex. Signal handlers stay off the thread until it
/// ends: one that used the same file would wait for it forever.
pub(super) struct WriteBack(&'static NamespaceLock);

impl Drop for WriteBack {
    fn drop(&mut self) {
        let thread = this_thread();
        self.0.writing.lock().retain(|(_, owner)| *owner != thread);
        self.0.ended.fetch_add(1, Ordering::Release);
        crate::pthread::futex_wake(self.0.ended.as_ptr(), u32::MAX);
        crate::pthread::release_signals();
    }
}

impl NamespaceLock {
    /// The names, with no write-back running: for changes that concern any key.
    pub(super) fn lock(&'static self) -> NamespaceGuard {
        let names = self.enter();
        self.settle(|_| true);
        names
    }

    /// The names alone.
    pub(super) fn enter(&'static self) -> NamespaceGuard {
        self.names.lock()
    }

    /// Nothing is being written back.
    pub(super) fn idle(&self) -> bool {
        self.writing.lock().is_empty()
    }

    /// Waits until no other thread writes back a key that `concerns` the caller. Under the
    /// mutex none can begin afterwards.
    pub(super) fn settle(&self, concerns: impl Fn(&[u8]) -> bool) {
        let thread = this_thread();
        loop {
            let seen = self.ended.load(Ordering::Acquire);
            if !self.writing.lock().iter().any(|(key, owner)| *owner != thread && concerns(key)) { return; }
            crate::pthread::futex_wait(self.ended.as_ptr(), seen, -1);
        }
    }

    /// Lets go of the names for as long as `key` is written back. `None` when another thread
    /// is doing that already: the caller waits (`settle`) and looks again.
    pub(super) fn begin_write(&'static self, names: NamespaceGuard, key: &[u8]) -> Option<WriteBack> {
        let mut writing = self.writing.lock();
        if writing.iter().any(|(other, _)| other == key) { return None; }
        writing.push((key.to_vec(), this_thread()));
        crate::pthread::hold_signals();
        drop(writing);
        drop(names);
        Some(WriteBack(self))
    }
}

pub(super) static PERSIST_NS: NamespaceLock = NamespaceLock {
    names: Lock::new(Namespace { recover: true, seeded: false }),
    writing: Lock::new(Vec::new()),
    ended: AtomicU32::new(0),
};
pub(super) const RENAME_JOURNAL: &[u8] = b"/sys/boot/rename_txn";
const RENAME_MAGIC: &[u8] = b"MKPR\x01";
const HOME_DIRS: [&[u8]; 7] = [
    b"", b"Desktop", b"Documents", b"Downloads", b"Projects", b".Trash", b".makepad",
];

pub(super) fn namespace(path: &[u8]) -> Result<Option<NamespaceGuard>, i32> {
    if !is_persistent(path) || vault_fs::contains(path) || mnt::find(path).is_some() { return Ok(None); }
    let mut ns = PERSIST_NS.enter();
    if ns.recover {
        PERSIST_NS.settle(|_| true);
        if fs_store_lazy::stat_ident_result(RENAME_JOURNAL)?.is_some() {
            cleanup_tree(&stored_value(RENAME_JOURNAL).ok_or(EIO)?)?;
        }
        ns.recover = false;
    }
    if is_home(path) && !ns.seeded {
        for name in HOME_DIRS {
            let dir = normalize(HOME, name);
            let dir = dir.as_slice();
            if fs_store_lazy::stat_ident_result(dir)?.is_none() {
                persist_put(dir, &Metadata::new(Kind::Directory, 0o755).encode(&[])?)?;
            } else if dir == HOME && !matches!(lookup_home(dir)?, Some(Found::Dir)) {
                return Err(ENOTDIR);
            }
        }
        ns.seeded = true;
    }
    Ok(Some(ns))
}

pub(crate) fn mount_home() -> Result<(), i32> {
    namespace(HOME).map(drop)
}

/// Import F1a records before publishing the mount. MPFS commits the new
/// inodes and the marker in one transaction. On failure the unmounted
/// instance is dropped and the original Store namespace remains authoritative.
pub(crate) fn migrate_store_home_to_mpfs(volume: &mut dyn mnt::Volume) -> Result<(), i32> {
    const MARKER: &[u8] = b"user.makepad.f1a-import";
    let root = volume.resolve(b"", false)?.ino;
    match volume.xattr(root, Some(MARKER)) {
        Ok(value) if value == b"1" => return Ok(()),
        Ok(_) => return Err(EIO),
        Err(61) => {} // ENODATA
        Err(e) => return Err(e),
    }
    // Complete any interrupted F1a rename before taking the source snapshot.
    let _guard = namespace(HOME)?.ok_or(mnt::EBUSY)?;
    PERSIST_NS.settle(|_| true);
    let mut keys = try_stored_keys(b"/home/").ok_or(EIO)?;
    keys.sort_unstable(); // parents precede children
    for key in keys {
        let rel = key.strip_prefix(b"/home/").ok_or(EIO)?;
        if rel.is_empty() || normalize(HOME, rel) != key { return Err(EIO); }
        // Legacy keys may have implicit parents. Never follow a pre-existing
        // symlink or replace a file already owned by the destination.
        for (i, &byte) in rel.iter().enumerate() {
            if byte != b'/' { continue; }
            let parent = &rel[..i];
            match volume.resolve(parent, false) {
                Ok(stat) if stat.kind == mnt::VFS_KIND_DIR => {}
                Ok(_) => return Err(ENOTDIR),
                Err(ENOENT) => { volume.create(parent, 0o755, true)?; }
                Err(e) => return Err(e),
            }
        }
        match volume.resolve(rel, false) {
            Ok(_) => continue,
            Err(ENOENT) => {}
            Err(e) => return Err(e),
        }
        let (meta, data) = Metadata::load(&key)?;
        let h = meta.header;
        let ino = match h.kind {
            Kind::Directory => volume.create(rel, h.mode, true)?,
            Kind::InlineFile => {
                let ino = volume.create(rel, h.mode, false)?;
                if !data.is_empty() && volume.write(ino, 0, &data)? != data.len() { return Err(EIO); }
                ino
            }
            Kind::Symlink => {
                volume.symlink(&data, rel)?;
                volume.resolve(rel, false)?.ino
            }
        };
        for name in meta.names().split(|&b| b == 0).filter(|n| !n.is_empty()) {
            volume.set_xattr(ino, name, Some(meta.get(name)?), 0)?;
        }
        volume.utimens(ino, Some(h.mtime_ns), Some(h.mtime_ns))?;
    }
    volume.set_xattr(root, MARKER, Some(b"1"), 1)?;
    volume.sync()
}

fn remove_persistent(path: &[u8], folder: bool) -> Result<(), i32> {
    if matches!(path, b"/home" | b"/cache") { return Err(EROFS); }
    // A first write-back may be about to create the key.
    PERSIST_NS.settle(|key| key == path);
    match lookup_with_follow(path, false)?.ok_or(ENOENT)? {
        Found::Dir if !folder => return Err(EISDIR),
        Found::Dir if has_children(path)? => return Err(ENOTEMPTY),
        Found::Dir => {}
        _ if folder => return Err(ENOTDIR),
        _ => {}
    }
    if fs_store_lazy::stat_ident_result(path)?.is_some() { persist_delete(path)?; }
    {
        let mut fs = FS.lock();
        fs.ram.remove(path);
        fs.dir_mtimes.remove(path);
        fs.namespace_changed(path);
    }
    touch_parent(path);
    Ok(())
}

pub(super) unsafe fn remove(dirfd: c_int, path: *const c_char, folder: bool) -> c_int {
    let (path, _guard) = match resolve(dirfd, path, false) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    if folder && !mnt::children(&path).is_empty() { return fail(mnt::EBUSY); }
    if let Some((slot, rel)) = mnt::find(&path) {
        return slot.remove(rel, folder).map_or_else(fail, |_| 0);
    }
    if is_mnt_path(&path) {
        return fail(EROFS);
    }
    if vault_fs::contains(&path) {
        return vault_fs::remove(&path, folder).map_or_else(fail, |_| { FS.lock().namespace_changed(&path); 0 });
    }
    if is_persistent(&path) { return remove_persistent(&path, folder).map_or_else(fail, |_| 0); }
    let _ns = is_src_overlay_file(&path).then(|| {
        let ns = PERSIST_NS.enter();
        let overlay = src_relative(&path).map(overlay_src_key);
        PERSIST_NS.settle(|key| overlay.as_deref() == Some(key));
        ns
    });
    let removed;
    {
        let mut fs = FS.lock();
        match fs.ram.get(&path) {
            Some(RamNode::Tombstone) => return fail(ENOENT),
            Some(RamNode::File(_)) if folder => return fail(ENOTDIR),
            Some(RamNode::Dir) if !folder => return fail(EISDIR),
            Some(RamNode::Dir) if fs.ram_has_below(&path) => return fail(ENOTEMPTY),
            Some(_) => {
                removed = fs.ram.remove(&path);
                fs.namespace_changed(&path);
                fs.dir_mtimes.remove(&path);
            }
            None => removed = None,
        }
    }
    if is_src_overlay_file(&path) && !folder {
        let rel = src_relative(&path).unwrap();
        let ov_key = overlay_src_key(rel);
        let ov_stored = stored_len(&ov_key).is_some();
        if ov_stored {
            if let Err(e) = persist_delete(&ov_key) {
                return fail(e);
            }
            if removed.is_none() { FS.lock().namespace_changed(&path); }
        }
        if matches!(lookup_src_git(rel), Some(Found::GitBlob(..))) {
            {
                let mut fs = FS.lock();
                fs.ram.insert(path.clone(), RamNode::Tombstone);
                fs.namespace_changed(&path);
            }
            let del_key = overlay_deleted_key(rel);
            if del_key.len() <= STORE_MAX_KEY_LEN {
                let _ = persist_put(&del_key, b"1");
            }
            return 0;
        }
        return if removed.is_some() || ov_stored { 0 } else { fail(ENOENT) };
    }
    if removed.is_some() { return 0; }
    // Not something the image made: the bundle and the store's keys stay.
    fail(if lookup(&path).is_some() { EROFS } else { ENOENT })
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    remove(AT_FDCWD, path, false)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    remove(AT_FDCWD, path, true)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
    remove(dirfd, path, flags & AT_REMOVEDIR != 0)
}

pub(super) const RENAME_NOREPLACE: u32 = 1;

fn moved_mount_dirs(id: u32, old: &[u8], new: &[u8], exchange: bool) {
    let mut fs = FS.lock();
    let redirect = |path: &[u8]| {
        for (from, to) in [(old, new), (new, old)] {
            if let Some(rest) = path.strip_prefix(from) {
                if rest.is_empty() || rest.starts_with(b"/") { return Some([to, rest].concat()); }
            }
            if !exchange { break; }
        }
        None
    };
    if let Some(path) = redirect(&fs.cwd) { fs.cwd = path; }
    let mut seen = BTreeSet::new();
    for dir in fs.fds.iter().flatten() {
        let Node::MountedDir { slot, moved, .. } = &dir.node else { continue };
        if slot.id() != id || !seen.insert(Arc::as_ptr(dir)) { continue; }
        if let Some(path) = redirect(&dir.dir_path()) { *moved.lock() = Some(path); }
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn rename(old: *const c_char, new: *const c_char) -> c_int {
    renameat2(AT_FDCWD, old, AT_FDCWD, new, 0)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn renameat2(old_dir: c_int, old: *const c_char, new_dir: c_int, new: *const c_char, flags: u32) -> c_int {
    if !matches!(flags, 0 | RENAME_NOREPLACE | mnt::RENAME_EXCHANGE) { return fail(EINVAL); }
    let exclusive = flags == RENAME_NOREPLACE;
    let (old, new) = match (resolve_path(old_dir, old), resolve_path(new_dir, new)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(e), _) | (_, Err(e)) => return fail(e),
    };
    if !mnt::children(&old).is_empty() || !mnt::children(&new).is_empty() { return fail(mnt::EBUSY); }
    if let Some(result) = mounted_pair(old.clone(), new.clone(), false, |slot, from, to| {
        slot.rename(from, to, flags)?;
        moved_mount_dirs(slot.id(), &old, &new, flags == mnt::RENAME_EXCHANGE);
        Ok(())
    }) {
        return result.map_or_else(fail, |_| 0);
    }
    if flags == mnt::RENAME_EXCHANGE { return fail(EOPNOTSUPP); }
    if vault_fs::contains(&old) || vault_fs::contains(&new) {
        if exclusive { return fail(EOPNOTSUPP); }
        return vault_fs::rename(&old, &new).map_or_else(fail, |_| {
            let mut fs = FS.lock();
            fs.namespace_changed(&old);
            fs.namespace_changed(&new);
            if let Some(RamNode::File(file)) = fs.ram.get(&new) {
                file.mtime.store(next_ram_mtime(), Ordering::Relaxed);
            }
            0
        });
    }
    if old == b"/" || new == b"/" { return fail(EROFS); }
    if std_relative(&new).is_some() || is_proc_path(&old) || is_proc_path(&new) || is_mnt_path(&old) || is_mnt_path(&new) {
        return fail(EROFS);
    }
    if is_persistent(&old) || is_persistent(&new) {
        return match rename_persistent(&old, &new, exclusive) {
            Ok(()) => 0,
            Err(e) => fail(e),
        };
    }
    let replaced;
    {
        let mut fs = FS.lock();
        if exclusive && (fs.ram.contains_key(&new) || fs.ram_has_below(&new)) { return fail(EEXIST); }
        let Some(node) = fs.ram.remove(&old) else {
            drop(fs);
            return fail(if lookup(&old).is_some() { EROFS } else { ENOENT });
        };
        let below = dir_prefix(&old);
        let moved: Vec<Vec<u8>> = fs.ram.range::<[u8], _>((core::ops::Bound::Included(&below[..]), core::ops::Bound::Unbounded)).map(|(key, _)| key).take_while(|key| key.starts_with(&below)).cloned().collect();
        for key in moved {
            if let Some(child) = fs.ram.remove(&key) {
                let mut to = dir_prefix(&new);
                to.extend_from_slice(&key[below.len()..]);
                fs.moved_node(&key, &to, &child);
                fs.ram.insert(to, child);
            }
        }
        fs.moved_node(&old, &new, &node);
        replaced = fs.ram.insert(new, node);
    }
    drop(replaced);
    0
}

// A journal names the tree to discard and, for rollback over an empty directory,
// the original directory record. Switching it from destination to source is the
// commit point. Both cleanup passes are idempotent, including after a power cut.
pub(super) fn tree_journal(path: &[u8], restore: &[u8]) -> Vec<u8> {
    let mut entry = RENAME_MAGIC.to_vec();
    entry.extend_from_slice(path);
    entry.push(0);
    entry.extend_from_slice(restore);
    entry
}

fn cleanup_tree(journal: &[u8]) -> Result<(), i32> {
    let mut fields = journal.strip_prefix(RENAME_MAGIC).ok_or(EIO)?.splitn(2, |&b| b == 0);
    let path = fields.next().ok_or(EIO)?;
    let restore = fields.next().ok_or(EIO)?;
    if !(path.starts_with(b"/home/") || path.starts_with(b"/cache/"))
        || path.len() > STORE_MAX_KEY_LEN || normalize(b"/", path) != path { return Err(EIO); }
    for key in try_stored_keys(&dir_prefix(path)).ok_or(EIO)? {
        persist_delete(&key)?;
    }
    if restore.is_empty() { persist_delete(path)?; } else { persist_put(path, restore)?; }
    persist_delete(RENAME_JOURNAL)
}

fn rename_tree(ns: &mut Namespace, old: &[u8], new: &[u8]) -> Result<(), i32> {
    if !is_persistent(old) || !is_persistent(new) || is_home(old) != is_home(new) { return Err(EXDEV); }
    // A tree rename deletes what it copied; a code pool's namespace refuses every delete.
    if in_pool_namespace(old, true) || in_pool_namespace(new, true) { return Err(EACCES); }
    let prefix = dir_prefix(old);
    if new.starts_with(&prefix) { return Err(EINVAL); }
    if has_children(new)? { return Err(ENOTEMPTY); }
    let live: Vec<_> = {
        use core::ops::Bound::{Included, Unbounded};
        let fs = FS.lock();
        fs.ram.range::<[u8], _>((Included(prefix.as_slice()), Unbounded))
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(path, node)| (path.clone(), match node { RamNode::File(f) => Some(f.clone()), _ => None }))
            .collect()
    };
    for (path, file) in &live {
        if let Some(file) = file { write_back(file, path)?; }
    }
    let mut keys = try_stored_keys(&prefix).ok_or(EIO)?;
    if fs_store_lazy::stat_ident_result(old)?.is_some() { keys.push(old.to_vec()); }
    if keys.iter().any(|key| new.len() + key.len() - old.len() > STORE_MAX_KEY_LEN) {
        return Err(ENAMETOOLONG);
    }
    let moved = |path: &[u8]| [new, &path[old.len()..]].concat();
    let previous = if fs_store_lazy::stat_ident_result(new)?.is_some() {
        stored_value(new).ok_or(EIO)?
    } else { Vec::new() };
    let rollback = tree_journal(new, &previous);
    let commit = tree_journal(old, &[]);
    check_rename_fence(new)?;
    persist_put(RENAME_JOURNAL, &rollback)?;
    ns.recover = true;
    let copied = (|| {
        for key in &keys {
            let value = stored_value(key).ok_or(EIO)?;
            persist_put(&moved(key), &value)?;
        }
        persist_put(RENAME_JOURNAL, &commit)
    })();
    if let Err(e) = copied {
        cleanup_tree(&rollback)?;
        ns.recover = false;
        return Err(e);
    }
    {
        let mut fs = FS.lock();
        fs.ram.remove(new);
        fs.dir_mtimes.remove(new);
        for path in core::iter::once(old).chain(live.iter().map(|(path, _)| path.as_slice())) {
            let dest = moved(path);
            if let Some(node) = fs.ram.remove(path) { fs.ram.insert(dest, node); }
        }
        let stamped: Vec<_> = fs.dir_mtimes.keys().filter(|path| *path == old || path.starts_with(&prefix)).cloned().collect();
        for path in stamped {
            if let Some(time) = fs.dir_mtimes.remove(&path) { fs.dir_mtimes.insert(moved(&path), time); }
        }
        for file in fs.fds.iter().flatten() {
            if let Node::Dir { moved: renamed } = &file.node {
                let mut renamed = renamed.lock();
                let path = renamed.as_deref().unwrap_or(&file.path);
                if path == old || path.starts_with(&prefix) { *renamed = Some(moved(path)); }
            }
        }
        if fs.cwd == old || fs.cwd.starts_with(&prefix) { fs.cwd = moved(&fs.cwd); }
        fs.namespace_changed(old);
        fs.namespace_changed(new);
    }
    // A committed rename must not be reported as failed. If cleanup failed,
    // the next namespace access retries it before admitting another reader.
    if cleanup_tree(&commit).is_ok() { ns.recover = false; }
    touch_parent(old);
    if parent(old) != parent(new) { touch_parent(new); }
    Ok(())
}

pub(super) fn rename_persistent(old: &[u8], new: &[u8], exclusive: bool) -> Result<(), i32> {
    let root = if is_home(old) || is_home(new) { HOME } else { b"/cache" };
    let mut ns = namespace(root)?.ok_or(EXDEV)?;
    // Either name may be a folder: everything below it has to be in the store.
    PERSIST_NS.settle(|_| true);
    let old = follow_home_links(old.to_vec(), false)?;
    let new = follow_home_links(new.to_vec(), false)?;
    let (old, new) = (old.as_slice(), new.as_slice());
    if matches!(old, b"/home" | b"/cache") || matches!(new, b"/home" | b"/cache") { return Err(EROFS); }
    if is_persistent(new) && new.len() > STORE_MAX_KEY_LEN { return Err(ENAMETOOLONG); }
    let source = lookup_with_follow(old, false)?.ok_or(ENOENT)?;
    if old == new { return if exclusive { Err(EEXIST) } else { Ok(()) }; }
    let dest = lookup_with_follow(new, false)?;
    if exclusive && dest.is_some() { return Err(EEXIST); }
    if matches!(source, Found::Dir) {
        if dest.is_some() && !matches!(dest, Some(Found::Dir)) { return Err(ENOTDIR); }
        return rename_tree(&mut ns, old, new);
    }
    if matches!(dest, Some(Found::Dir)) { return Err(EISDIR); }
    check_pool_write(new, dest.as_ref(), exclusive)?;
    let (file, old_was_ram) = match source {
        Found::Ram(file) => (file, true),
        Found::Home(h) => {
            if h.kind == Kind::Symlink && !is_home(new) { return Err(EXDEV); }
            let (meta, data) = Metadata::load(old)?;
            (RamFile::home(meta, data, false), false)
        }
        Found::Stored(_) if is_persistent(old) => (RamFile::new(stored_value(old).ok_or(EIO)?, true, false), false),
        _ => return Err(EROFS),
    };
    // PERSIST_NS covers promotion, rename, unlink and write-back through the old
    // name until deletion. Resolve all store metadata before replacing the destination.
    let old_stored = is_persistent(old) && fs_store_lazy::stat_ident_result(old)?.is_some();
    // Refused before the new name is written: the old one could never be deleted.
    if old_stored && in_pool_namespace(old, false) { return Err(EACCES); }
    let committed = if is_persistent(new) {
        let (snapshot, generation) = file.snapshot(new)?;
        check_rename_fence(new)?;
        let ident = persist_put_ident(new, &snapshot)?;
        let ino = fs_store_lazy::ino(new, ident);
        Some((generation, ino))
    } else { None };
    let mut delete_old_store = old_stored;
    let replaced = {
        let mut fs = FS.lock();
        let _bytes = file.bytes.lock();
        // Revalidate source identity under `FS` without holding an extra strong `Arc` that
        // would defeat clean eviction below.
        let same_old = if old_was_ram {
            matches!(fs.ram.get(old), Some(RamNode::File(cur)) if Arc::ptr_eq(cur, &file))
        } else {
            !fs.ram.contains_key(old)
        };
        if same_old {
            fs.ram.remove(old);
            fs.namespace_changed(old);
        } else {
            delete_old_store = false;
        }
        fs.namespace_changed(new);
        file.source.store(source_path(new), Ordering::Release);
        if !is_home(new) {
            file.mtime.store(next_ram_mtime(), Ordering::Relaxed);
            *file.metadata.lock() = None;
        }
        file.persist.store(committed.is_some(), Ordering::Release);
        let mut evict = false;
        if let Some((generation, ino)) = committed {
            file.renamed_ino.store(ino, Ordering::Release);
            let changed = file.write_gen.load(Ordering::Acquire) != generation;
            file.dirty.store(changed, Ordering::Release);
            evict = !changed && Arc::strong_count(&file) == 1;
        }
        if evict {
            fs.ram.remove(new)
        } else {
            fs.ram.insert(new.to_vec(), RamNode::File(file.clone()))
        }
    };
    drop(replaced);
    if delete_old_store {
        persist_delete(old)?;
    }
    touch_parent(old);
    if parent(old) != parent(new) { touch_parent(new); }
    Ok(())
}

/// How far a folder's stored modification time may lag behind the one it shows.
const DIR_STAMP_LAG_NS: i64 = 5 * NS_PER_SEC;

/// Stamps the folder of a name that came or went. The folder's record follows when it is
/// `DIR_STAMP_LAG_NS` behind, at the folder's next metadata change and at its `fsync`, so a
/// burst of names costs the store one commit for each, not two.
pub(super) fn touch_parent(path: &[u8]) {
    if !is_home(path) { return; }
    let dir = parent(path);
    let now = next_ram_mtime();
    FS.lock().dir_mtimes.insert(dir.to_vec(), now);
    // A folder without a record gets one now, so that it outlives its last entry.
    if matches!(vfs_record::header(dir), Ok(Some(h)) if (0..DIR_STAMP_LAG_NS).contains(&now.saturating_sub(h.mtime_ns))) { return; }
    // The name change has already succeeded. An ancillary failure must not cause a caller
    // to retry a move whose source no longer exists.
    if let Err(e) = sync_dir_stamp(dir) {
        let _ = writeln!(crate::Console, "[fs] parent timestamp update failed (errno {e})");
    }
}

/// Writes the stamp `touch_parent` left in RAM, if `dir` has one. A folder that only its
/// entries implied is gone with the last of them, and its stamp goes too.
pub(super) fn sync_dir_stamp(dir: &[u8]) -> Result<(), i32> {
    if !is_home(dir) { return Ok(()); }
    let Some(stamp) = FS.lock().dir_mtimes.get(dir).copied() else { return Ok(()) };
    match edit_metadata(dir, |_| Ok(())) {
        Err(ENOENT) => {
            let mut fs = FS.lock();
            if fs.dir_mtimes.get(dir) == Some(&stamp) { fs.dir_mtimes.remove(dir); }
            Ok(())
        }
        synced => synced,
    }
}

pub(super) fn fd_exists(fd: c_int) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    vault_fs::fd_access(&file).map_or_else(|e| fail(e), |_| 0)
}
