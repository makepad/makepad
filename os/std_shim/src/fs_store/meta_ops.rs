//! Modes, times and extended attributes.

use super::*;

// The namespace lock excludes other metadata changes and write-back. A concurrent
// write through a descriptor still wins and leaves the new bytes dirty.
pub(super) fn edit_metadata(path: &[u8], edit: impl FnOnce(&mut Metadata) -> Result<(), i32>) -> Result<(), i32> {
    if !is_home(path) { return Err(EOPNOTSUPP); }
    PERSIST_NS.settle(|key| key == path);
    let found = lookup_home(path)?.ok_or(ENOENT)?;
    if let Found::Ram(file) = found {
        let (meta, data, generation) = {
            let bytes = file.bytes.lock();
            let mut meta = file.metadata.lock().clone().ok_or(EIO)?;
            meta.header.mtime_ns = file.mtime.load(Ordering::Relaxed);
            edit(&mut meta)?;
            let data = meta.encode(&bytes)?;
            (meta, data, file.write_gen.load(Ordering::Acquire))
        };
        persist_put(path, &data)?;
        let _bytes = file.bytes.lock();
        if file.write_gen.load(Ordering::Acquire) == generation {
            file.mtime.store(meta.header.mtime_ns, Ordering::Relaxed);
            file.dirty.store(false, Ordering::Release);
        }
        *file.metadata.lock() = Some(meta);
        return Ok(());
    }
    let (mut meta, bytes) = if matches!(found, Found::Dir) && fs_store_lazy::stat_ident_result(path)?.is_none() {
        (Metadata::new(Kind::Directory, 0o755), Vec::new())
    } else {
        Metadata::load(path)?
    };
    let stamp = FS.lock().dir_mtimes.get(path).copied();
    if let Some(ns) = stamp { meta.header.mtime_ns = ns; }
    edit(&mut meta)?;
    persist_put(path, &meta.encode(&bytes)?)?;
    let mut fs = FS.lock();
    if fs.dir_mtimes.get(path).copied() == stamp { fs.dir_mtimes.remove(path); }
    Ok(())
}

fn edit_fd(file: &OpenFile, edit: impl FnOnce(&mut Metadata) -> Result<(), i32>) -> Result<(), i32> {
    let _ns = namespace(HOME)?;
    match &file.node {
        Node::Ram(ram) => match current_path(ram, &file.path) {
            Some(path) => edit_metadata(&path, edit),
            None => {
                let _bytes = ram.bytes.lock();
                let mut meta = ram.metadata.lock();
                let meta = meta.as_mut().ok_or(EIO)?;
                meta.header.mtime_ns = ram.mtime.load(Ordering::Relaxed);
                edit(meta)?;
                ram.mtime.store(meta.header.mtime_ns, Ordering::Relaxed);
                Ok(())
            }
        },
        Node::Dir { .. } => edit_metadata(&file.dir_path(), edit),
        _ => Err(EBADF),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn chmod(path: *const c_char, mode: u32) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, true) { Ok(p) => p, Err(e) => return fail(e) };
    if let Some((slot, rel)) = mnt::find(&path) {
        return slot.modify(|v| {
            let ino = v.resolve(rel, true)?.ino;
            v.chmod(ino, mode)
        }).map_or_else(fail, |_| 0);
    }
    if is_home(&path) {
        return edit_metadata(&path, |meta| { meta.header.mode = mode & 0o7777; Ok(()) }).map_or_else(fail, |_| 0);
    }
    match lookup_with_follow(&path, true) {
        Ok(Some(_)) => 0, Ok(None) => fail(ENOENT), Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fchmod(fd: c_int, mode: u32) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    if let Some((slot, ino)) = file.volume() {
        return slot.modify(|v| v.chmod(ino, mode)).map_or_else(fail, |_| 0);
    }
    if !is_home(&file.path) { return fd_exists(fd); }
    edit_fd(&file, |meta| { meta.header.mode = mode & 0o7777; Ok(()) }).map_or_else(fail, |_| 0)
}

unsafe fn time_arg(times: *const c_void, index: usize) -> Result<Option<i64>, i32> {
    if times.is_null() { return Ok(Some(next_ram_mtime())); }
    let [sec, nsec] = *times.cast::<[i64; 2]>().add(index);
    match nsec {
        UTIME_OMIT => Ok(None),
        UTIME_NOW => Ok(Some(next_ram_mtime())),
        0..NS_PER_SEC => sec.checked_mul(NS_PER_SEC).and_then(|s| s.checked_add(nsec)).map(Some).ok_or(EINVAL),
        _ => Err(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn utimensat(dirfd: c_int, path: *const c_char, times: *const c_void, flags: c_int) -> c_int {
    if flags & !AT_SYMLINK_NOFOLLOW != 0 { return fail(EINVAL); }
    let (path, _guard) = match resolve(dirfd, path, flags & AT_SYMLINK_NOFOLLOW == 0) { Ok(p) => p, Err(e) => return fail(e) };
    if let Some((slot, rel)) = mnt::find(&path) {
        let times = (time_arg(times, 0), time_arg(times, 1));
        return slot.modify(|v| {
            let ino = v.resolve(rel, flags & AT_SYMLINK_NOFOLLOW == 0)?.ino;
            v.utimens(ino, times.0?, times.1?)
        }).map_or_else(fail, |_| 0);
    }
    let stamp = match time_arg(times, 1) { Ok(Some(t)) => t, Ok(None) => return 0, Err(e) => return fail(e) };
    edit_metadata(&path, |meta| { meta.header.mtime_ns = stamp; Ok(()) }).map_or_else(fail, |_| 0)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn futimens(fd: c_int, times: *const c_void) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    if let Some((slot, ino)) = file.volume() {
        let times = (time_arg(times, 0), time_arg(times, 1));
        return slot.modify(|v| v.utimens(ino, times.0?, times.1?)).map_or_else(fail, |_| 0);
    }
    let stamp = match time_arg(times, 1) { Ok(Some(t)) => t, Ok(None) => return 0, Err(e) => return fail(e) };
    if is_home(&file.path) {
        return edit_fd(&file, |meta| { meta.header.mtime_ns = stamp; Ok(()) }).map_or_else(fail, |_| 0);
    }
    if let Node::Ram(ram) = &file.node {
        if ram.persist.load(Ordering::Relaxed) {
            let _bytes = ram.bytes.lock();
            ram.mtime.store(stamp, Ordering::Relaxed);
            if ram.source.load(Ordering::Acquire) { source_changed(); }
        }
    }
    0
}

unsafe fn read_xattr(path: *const c_char, name: Option<&[u8]>, out: *mut c_void, cap: usize) -> Result<isize, i32> {
    let (path, _guard) = resolve(AT_FDCWD, path, true)?;
    let value = if let Some((slot, rel)) = mnt::find(&path) {
        slot.xattr(rel, name)?
    } else {
        if !is_home(&path) { return Err(EOPNOTSUPP); }
        let meta = match lookup_home(&path)?.ok_or(ENOENT)? {
            Found::Ram(file) => *file.metadata.lock().clone().ok_or(EIO)?,
            Found::Dir if fs_store_lazy::stat_ident_result(&path)?.is_none() => Metadata::new(Kind::Directory, 0o755),
            _ => Metadata::load(&path)?.0,
        };
        match name { Some(name) => meta.get(name)?.to_vec(), None => meta.names() }
    };
    if cap != 0 {
        if cap < value.len() { return Err(ERANGE); }
        if out.is_null() { return Err(EFAULT); }
        core::ptr::copy_nonoverlapping(value.as_ptr(), out.cast(), value.len());
    }
    Ok(value.len() as isize)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn getxattr(path: *const c_char, name: *const c_char, out: *mut c_void, cap: usize) -> isize {
    read_xattr(path, Some(cstr(name)), out, cap).unwrap_or_else(fail_long)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn listxattr(path: *const c_char, out: *mut c_char, cap: usize) -> isize {
    read_xattr(path, None, out.cast(), cap).unwrap_or_else(fail_long)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn setxattr(path: *const c_char, name: *const c_char, data: *const c_void, len: usize, flags: c_int) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, true) { Ok(p) => p, Err(e) => return fail(e) };
    if len > u32::MAX as usize { return fail(ERANGE); }
    if len != 0 && data.is_null() { return fail(EFAULT); }
    let value = if len == 0 { &[] } else { core::slice::from_raw_parts(data.cast::<u8>(), len) };
    if let Some((slot, rel)) = mnt::find(&path) {
        let name = cstr(name).to_vec();
        let data = crate::heap::is_file_map(value.as_ptr(), len).then(|| value.to_vec());
        return slot.modify(|v| {
            let ino = v.resolve(rel, true)?.ino;
            v.set_xattr(ino, &name, Some(data.as_deref().unwrap_or(value)), flags)
        }).map_or_else(fail, |_| 0);
    }
    edit_metadata(&path, |meta| meta.set(cstr(name), Some(value), flags)).map_or_else(fail, |_| 0)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn removexattr(path: *const c_char, name: *const c_char) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, true) { Ok(p) => p, Err(e) => return fail(e) };
    if let Some((slot, rel)) = mnt::find(&path) {
        let name = cstr(name).to_vec();
        return slot.modify(|v| {
            let ino = v.resolve(rel, true)?.ino;
            v.set_xattr(ino, &name, None, 0)
        }).map_or_else(fail, |_| 0);
    }
    edit_metadata(&path, |meta| meta.set(cstr(name), None, 0)).map_or_else(fail, |_| 0)
}
