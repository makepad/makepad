//! Folder streams.

use super::*;

/// glibc's `struct dirent64`.
#[repr(C)]
pub struct Dirent64 {
    pub(super) ino: u64,
    pub(super) off: i64,
    pub(super) reclen: u16,
    pub(super) kind: u8,
    pub(super) name: [u8; 256],
}

pub(super) enum DirSource {
    Memory {
        entries: Vec<(Vec<u8>, u8)>,
        next: usize,
    },
    Mounted {
        slot: Arc<mnt::MountSlot>,
        dir_ino: u64,
        children: Vec<Vec<u8>>,
        cursor: u64,
        done: bool,
        batch: Vec<(u64, u8, Vec<u8>)>,
        idx: usize,
        emitted: i64,
    },
}

/// A `DIR`.
pub struct DirStream {
    pub(super) vault_epoch: Option<u64>,
    pub(super) fd: c_int,
    pub(super) source: DirSource,
    pub(super) entry: Dirent64,
}

fn empty_dirent() -> Dirent64 {
    Dirent64 { ino: 0, off: 0, reclen: 0, kind: 0, name: [0; 256] }
}

fn open_stream(fd: c_int, path: &[u8]) -> *mut DirStream {
    match list_dir(path) {
        Some(entries) => Box::into_raw(Box::new(DirStream {
            fd,
            vault_epoch: vault_fs::epoch(path),
            source: DirSource::Memory { entries, next: 0 },
            entry: empty_dirent(),
        })),
        None => {
            set_errno(ENOTDIR);
            core::ptr::null_mut()
        }
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut DirStream {
    let fd = open_path(AT_FDCWD, path, O_DIRECTORY, 0);
    if fd < 0 {
        return core::ptr::null_mut();
    }
    fdopendir(fd)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fdopendir(fd: c_int) -> *mut DirStream {
    let Some(dir) = file(fd) else {
        set_errno(EBADF);
        return core::ptr::null_mut();
    };
    let _guard = match vault_fs::fd_access(&dir) {
        Ok(g) => g, Err(e) => { close(fd); set_errno(e); return core::ptr::null_mut(); }
    };
    let stream = match &dir.node {
        Node::Dir { .. } => open_stream(fd, &dir.dir_path()),
        Node::MountedDir { slot, ino, .. } => Box::into_raw(Box::new(DirStream {
            fd,
            vault_epoch: None,
            source: DirSource::Mounted {
                slot: slot.clone(),
                dir_ino: *ino,
                children: mnt::children(&dir.dir_path()),
                cursor: 0,
                done: false,
                batch: Vec::new(),
                idx: 0,
                emitted: 0,
            },
            entry: empty_dirent(),
        })),
        _ => {
            set_errno(ENOTDIR);
            core::ptr::null_mut()
        }
    };
    drop(_guard);
    if stream.is_null() {
        let keep = *crate::__errno_location();
        close(fd);
        set_errno(keep);
    }
    stream
}

/// The next entry, or null at the end (with `errno` unchanged at normal EOF, or set on error such as `ENODEV`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn readdir64(stream: *mut DirStream) -> *mut Dirent64 {
    let stream = &mut *stream;
    if let Some(epoch) = stream.vault_epoch {
        if !vault_fs::current_epoch(epoch) { set_errno(EACCES); return core::ptr::null_mut(); }
    }
    match &mut stream.source {
        DirSource::Memory { entries, next } => {
            let Some((name, kind)) = entries.get(*next) else { return core::ptr::null_mut() };
            *next += 1;
            let len = name.len().min(255);
            stream.entry.ino = *next as u64 + 1;
            stream.entry.off = *next as i64;
            stream.entry.reclen = core::mem::size_of::<Dirent64>() as u16;
            stream.entry.kind = *kind;
            stream.entry.name[..len].copy_from_slice(&name[..len]);
            stream.entry.name[len] = 0;
            &mut stream.entry
        }
        DirSource::Mounted { slot, dir_ino, children, cursor, done, batch, idx, emitted } => {
            if !slot.is_mounted() {
                set_errno(ENODEV);
                return core::ptr::null_mut();
            }
            loop {
                if *idx < batch.len() {
                    let (ino, kind, ref name) = batch[*idx];
                    *idx += 1;
                    *emitted += 1;
                    let len = name.len().min(255);
                    stream.entry.ino = ino;
                    stream.entry.off = *emitted;
                    stream.entry.reclen = core::mem::size_of::<Dirent64>() as u16;
                    stream.entry.kind = kind;
                    stream.entry.name[..len].copy_from_slice(&name[..len]);
                    stream.entry.name[len] = 0;
                    return &mut stream.entry;
                }
                if *done {
                    return core::ptr::null_mut();
                }
                match slot.read_dir(*dir_ino, *cursor, 64) {
                    Ok((mut entries, next_cursor)) => {
                        *done = next_cursor == u64::MAX || entries.is_empty();
                        // Child volumes shadow any entry of the same name.
                        // Include mountpoints without an on-disk placeholder.
                        if !children.is_empty() {
                            entries.retain(|(_, _, name)| children.binary_search(name).is_err());
                            if *cursor == 0 {
                                entries.extend(children.iter().map(|name| (1, DT_DIR, name.clone())));
                            }
                        }
                        *batch = entries;
                        *idx = 0;
                        *cursor = next_cursor;
                    }
                    Err(e) => {
                        set_errno(e);
                        return core::ptr::null_mut();
                    }
                }
            }
        }
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn readdir(stream: *mut DirStream) -> *mut Dirent64 {
    readdir64(stream)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn rewinddir(stream: *mut DirStream) {
    match &mut (*stream).source {
        DirSource::Memory { next, .. } => *next = 0,
        DirSource::Mounted { cursor, done, batch, idx, emitted, .. } => {
            *cursor = 0;
            *done = false;
            batch.clear();
            *idx = 0;
            *emitted = 0;
        }
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn dirfd(stream: *mut DirStream) -> c_int {
    (*stream).fd
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn closedir(stream: *mut DirStream) -> c_int {
    let stream = Box::from_raw(stream);
    close(stream.fd)
}
