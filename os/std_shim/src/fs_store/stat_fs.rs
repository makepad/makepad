//! `stat` and `statvfs`.

use super::*;

/// glibc's `struct stat64` on x86-64 (144 bytes).
#[cfg(target_arch = "x86_64")]
#[repr(C)]
pub struct Stat64 {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) nlink: u64,
    pub(super) mode: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) _pad: i32,
    pub(super) rdev: u64,
    pub(super) size: i64,
    pub(super) blksize: i64,
    pub(super) blocks: i64,
    pub(super) atime: [i64; 2],
    pub(super) mtime: [i64; 2],
    pub(super) ctime: [i64; 2],
    pub(super) _unused: [i64; 3],
}
#[cfg(target_arch = "x86_64")]
const _: () = assert!(core::mem::size_of::<Stat64>() == 144);

/// glibc's `struct stat64` on Linux AArch64 (`asm-generic/stat.h`, 128 bytes).
#[cfg(target_arch = "aarch64")]
#[repr(C)]
pub struct Stat64 {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mode: u32,
    pub(super) nlink: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) rdev: u64,
    pub(super) _pad1: u64,
    pub(super) size: i64,
    pub(super) blksize: i32,
    pub(super) _pad2: i32,
    pub(super) blocks: i64,
    pub(super) atime: [i64; 2],
    pub(super) mtime: [i64; 2],
    pub(super) ctime: [i64; 2],
    pub(super) _unused: [i32; 2],
}
#[cfg(target_arch = "aarch64")]
const _: () = assert!(core::mem::size_of::<Stat64>() == 128);

unsafe fn fill_stat(out: *mut Stat64, path: &[u8], mode: u32, size: u64) -> c_int {
    fill_stat_at(out, path, mode, size, FILE_TIME)
}

/// `fill_stat` with the file's modification time (`/cache` files: `RamFile::mtime`).
unsafe fn fill_stat_at(out: *mut Stat64, path: &[u8], mode: u32, size: u64, mtime: i64) -> c_int {
    fill_stat_ino(out, fs_store_lazy::ino(path, 0), mode, size, mtime)
}

unsafe fn fill_stat_ino(out: *mut Stat64, ino: u64, mode: u32, size: u64, mtime: i64) -> c_int {
    #[cfg(target_arch = "x86_64")]
    out.write(Stat64 {
        dev: 1,
        ino,
        nlink: 1,
        mode,
        uid: 0,
        gid: 0,
        _pad: 0,
        rdev: 0,
        size: size as i64,
        blksize: PAGE as i64,
        blocks: size.div_ceil(512) as i64,
        atime: [mtime, 0],
        mtime: [mtime, 0],
        ctime: [mtime, 0],
        _unused: [0; 3],
    });
    #[cfg(target_arch = "aarch64")]
    out.write(Stat64 {
        dev: 1,
        ino,
        mode,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        _pad1: 0,
        size: size as i64,
        blksize: PAGE as i32,
        _pad2: 0,
        blocks: size.div_ceil(512) as i64,
        atime: [mtime, 0],
        mtime: [mtime, 0],
        ctime: [mtime, 0],
        _unused: [0; 2],
    });
    0
}

unsafe fn fill_ram_stat(out: *mut Stat64, ino: u64, mode: u32, size: u64, ns: i64) -> c_int {
    let sec = ns.div_euclid(NS_PER_SEC);
    fill_stat_ino(out, ino, mode, size, sec);
    (*out).mtime[1] = ns.rem_euclid(NS_PER_SEC);
    (*out).ctime = (*out).mtime;
    0
}

unsafe fn fill_home_stat(out: *mut Stat64, ino: u64, h: VfsHeader, birth: &mut Option<i64>) -> c_int {
    *birth = Some(h.btime_ns);
    fill_ram_stat(out, ino, h.stat_mode(), h.size, h.mtime_ns)
}

unsafe fn fill_file_stat(out: *mut Stat64, path: &[u8], file: &RamFile, birth: &mut Option<i64>) -> c_int {
    let bytes = file.bytes.lock();
    let size = bytes.len() as u64;
    let ino = file.ino(path);
    if let Some(meta) = file.metadata.lock().as_ref() {
        let mut h = meta.header;
        h.size = size;
        h.mtime_ns = file.mtime.load(Ordering::Relaxed);
        return fill_home_stat(out, ino, h, birth);
    }
    fill_ram_stat(out, ino, S_IFREG, size, file.mtime())
}

unsafe fn fill_dir_stat(out: *mut Stat64, path: &[u8], birth: &mut Option<i64>) -> c_int {
    let stamp = FS.lock().dir_mtimes.get(path).copied();
    if is_home(path) {
        match vfs_record::header(path) {
            Ok(Some(mut h)) => {
                h.mtime_ns = stamp.unwrap_or(h.mtime_ns);
                return fill_home_stat(out, fs_store_lazy::ino(path, 0), h, birth);
            }
            Err(e) => return fail(e),
            Ok(None) => {}
        }
    }
    fill_ram_stat(out, fs_store_lazy::ino(path, 0), S_IFDIR, 0, stamp.unwrap_or(FILE_TIME * NS_PER_SEC))
}

unsafe fn fill_stat_vfs(out: *mut Stat64, mount_id: u32, st: &mnt::VfsStat) -> c_int {
    let dev = u64::from(mount_id).saturating_add(0x100);
    #[cfg(target_arch = "x86_64")]
    out.write(Stat64 {
        dev,
        ino: st.ino,
        nlink: u64::from(st.nlink),
        mode: st.mode,
        uid: st.uid,
        gid: st.gid,
        _pad: 0,
        rdev: 0,
        size: st.size as i64,
        blksize: PAGE as i64,
        blocks: st.blocks_512 as i64,
        atime: [st.atime_sec, 0],
        mtime: [st.mtime_sec, 0],
        ctime: [st.ctime_sec, 0],
        _unused: [0; 3],
    });
    #[cfg(target_arch = "aarch64")]
    out.write(Stat64 {
        dev,
        ino: st.ino,
        mode: st.mode,
        nlink: st.nlink,
        uid: st.uid,
        gid: st.gid,
        rdev: 0,
        _pad1: 0,
        size: st.size as i64,
        blksize: PAGE as i32,
        _pad2: 0,
        blocks: st.blocks_512 as i64,
        atime: [st.atime_sec, 0],
        mtime: [st.mtime_sec, 0],
        ctime: [st.ctime_sec, 0],
        _unused: [0; 2],
    });
    0
}

unsafe fn stat_path(dirfd: c_int, path: *const c_char, out: *mut Stat64, follow: bool, birth: &mut Option<i64>) -> c_int {
    let (path, _guard) = match resolve(dirfd, path, follow) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup_with_follow(&path, follow) {
        Ok(Some(Found::Dir)) => fill_dir_stat(out, &path, birth),
        Ok(Some(Found::Home(h))) => fill_home_stat(out, fs_store_lazy::ino(&path, 0), h, birth),
        Ok(Some(Found::Null | Found::UsbSerial(_))) => fill_stat(out, &path, S_IFCHR, 0),
        Ok(Some(Found::UsbBlk(info))) => match usb_blk_size(&info) {
            Ok(size) => fill_stat(out, &path, usb_blk_mode(info.flags & USB_BLK_WRITE_PROTECTED == 0), size),
            Err(e) => fail(e),
        },
        Ok(Some(Found::BootId)) => fill_stat(out, &path, S_IFREG_READ_ONLY, 37),
        Ok(Some(Found::MemInfo)) => fill_stat(out, &path, S_IFREG_READ_ONLY, meminfo_bytes().len() as u64),
        Ok(Some(Found::Fixed(bytes))) => fill_stat(out, &path, S_IFREG_READ_ONLY, bytes.len() as u64),
        Ok(Some(Found::Overlay(_, len))) => fill_stat_at(out, &path, S_IFREG, len as u64, boot_secs()),
        Ok(Some(Found::GitBlob(mount, idx))) => match mount.blob_size(idx) {
            Ok(len) => fill_stat(out, &path, S_IFREG_READ_ONLY, len),
            Err(e) => fail(e),
        },
        Ok(Some(Found::Stored(len))) if is_persistent(&path) && !vault_fs::contains(&path) => {
            match fs_store_lazy::stat_ident(&path) {
                Some((size, id)) => fill_stat_ino(out, fs_store_lazy::ino(&path, id), S_IFREG, size, boot_secs()),
                None => fill_stat_at(out, &path, S_IFREG, len as u64, boot_secs()),
            }
        }
        Ok(Some(Found::Stored(len))) if is_persistent(&path) => fill_stat_at(out, &path, S_IFREG, len as u64, boot_secs()),
        Ok(Some(Found::Stored(len))) => fill_stat(out, &path, S_IFREG_READ_ONLY, len as u64),
        Ok(Some(Found::Ram(file))) => fill_file_stat(out, &path, &file, birth),
        Ok(Some(Found::Mounted { slot, stat })) => fill_stat_vfs(out, slot.id(), &stat),
        Ok(None) => fail(ENOENT),
        Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn stat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out, true, &mut None)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn stat(path: *const c_char, out: *mut Stat64) -> c_int {
    stat64(path, out)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn lstat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out, false, &mut None)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn lstat(path: *const c_char, out: *mut Stat64) -> c_int {
    lstat64(path, out)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fstat64(fd: c_int, out: *mut Stat64) -> c_int {
    stat_fd(fd, out, &mut None)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fstat(fd: c_int, out: *mut Stat64) -> c_int {
    fstat64(fd, out)
}

unsafe fn stat_fd(fd: c_int, out: *mut Stat64, birth: &mut Option<i64>) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    match &file.node {
        Node::Stdin | Node::Console { .. } | Node::Null | Node::UsbSerial { .. } => fill_stat(out, &file.path, S_IFCHR, 0),
        Node::UsbBlk { writable, .. } => fill_stat(out, &file.path, usb_blk_mode(*writable), node_len(&file.node)),
        Node::Dir { .. } => {
            let _ns = match namespace(&file.path) { Ok(ns) => ns, Err(e) => return fail(e) };
            fill_dir_stat(out, &file.dir_path(), birth)
        }
        Node::Fixed(bytes) => fill_stat(out, &file.path, S_IFREG_READ_ONLY, bytes.len() as u64),
        Node::GitBlob(bytes) => fill_stat(out, &file.path, S_IFREG_READ_ONLY, bytes.len() as u64),
        Node::StoredLazy(snap) => fill_stat_ino(out, fs_store_lazy::ino(&file.path, snap.ident), S_IFREG, snap.len, boot_secs()),
        Node::StoredSnapshot(bytes) => {
            if is_persistent(&file.path) {
                fill_stat_at(out, &file.path, S_IFREG, bytes.len() as u64, boot_secs())
            } else {
                fill_stat(out, &file.path, S_IFREG_READ_ONLY, bytes.len() as u64)
            }
        }
        Node::Ram(ram) => fill_file_stat(out, &file.path, ram, birth),
        Node::MountedFile(mf) => {
            match mf.slot.stat_ino(mf.ino) {
                Ok(st) => fill_stat_vfs(out, mf.slot.id(), &st),
                Err(e) => fail(e),
            }
        }
        Node::MountedDir { slot, ino, .. } => {
            match slot.stat_ino(*ino) {
                Ok(st) => fill_stat_vfs(out, slot.id(), &st),
                Err(e) => fail(e),
            }
        }
        Node::Socket(_) | Node::LocalStream(_) => fill_stat(out, &file.path, S_IFSOCK, 0),
        Node::EventFd(_) | Node::Epoll(_) => fill_stat(out, &file.path, 0o600, 0), // no type, as on Linux
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fstatat64(dirfd: c_int, path: *const c_char, out: *mut Stat64, flags: c_int) -> c_int {
    if flags & AT_EMPTY_PATH != 0 && cstr(path).is_empty() {
        return fstat64(dirfd, out);
    }
    stat_path(dirfd, path, out, flags & AT_SYMLINK_NOFOLLOW == 0, &mut None)
}

// Linux stat64 has no birth time. statx carries it separately from the change time.
#[repr(C)]
pub(super) struct Statx {
    pub(super) mask: u32, pub(super) blksize: u32, pub(super) attributes: u64,
    pub(super) nlink: u32, pub(super) uid: u32, pub(super) gid: u32, pub(super) mode: u16, pub(super) _pad: u16,
    pub(super) ino: u64, pub(super) size: u64, pub(super) blocks: u64, pub(super) attributes_mask: u64,
    pub(super) atime: [i64; 2], pub(super) btime: [i64; 2], pub(super) ctime: [i64; 2], pub(super) mtime: [i64; 2],
    pub(super) rdev_major: u32, pub(super) rdev_minor: u32, pub(super) dev_major: u32, pub(super) dev_minor: u32,
    pub(super) _rest: [u64; 14],
}
const _: () = assert!(core::mem::size_of::<Statx>() == 256);

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn statx(dirfd: c_int, path: *const c_char, flags: c_int, _mask: u32, out: *mut c_void) -> c_int {
    if out.is_null() { return fail(EFAULT); }
    let mut st: Stat64 = core::mem::zeroed();
    let mut birth = None;
    let rc = if flags & AT_EMPTY_PATH != 0 && cstr(path).is_empty() {
        stat_fd(dirfd, &mut st, &mut birth)
    } else {
        stat_path(dirfd, path, &mut st, flags & AT_SYMLINK_NOFOLLOW == 0, &mut birth)
    };
    if rc != 0 { return rc; }
    let ns = birth.unwrap_or(0);
    out.cast::<Statx>().write(Statx {
        mask: 0x7ff | if birth.is_some() { 0x800 } else { 0 },
        blksize: st.blksize as u32, attributes: 0, nlink: st.nlink as u32,
        uid: st.uid, gid: st.gid, mode: st.mode as u16, _pad: 0,
        ino: st.ino, size: st.size as u64, blocks: st.blocks as u64, attributes_mask: 0,
        atime: st.atime, btime: [ns.div_euclid(NS_PER_SEC), ns.rem_euclid(NS_PER_SEC)],
        ctime: st.ctime, mtime: st.mtime,
        rdev_major: 0, rdev_minor: st.rdev as u32, dev_major: 0, dev_minor: st.dev as u32, _rest: [0; 14],
    });
    0
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, _mode: c_int) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path, true) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup_with_follow(&path, true) {
        Ok(Some(_)) => 0,
        Ok(None) => fail(ENOENT),
        Err(e) => fail(e),
    }
}

/// glibc's `struct statvfs` on x86-64.
#[repr(C)]
pub struct StatVfs {
    pub(super) bsize: u64,
    pub(super) frsize: u64,
    pub(super) blocks: u64,
    pub(super) bfree: u64,
    pub(super) bavail: u64,
    pub(super) files: u64,
    pub(super) ffree: u64,
    pub(super) favail: u64,
    pub(super) fsid: u64,
    pub(super) flag: u64,
    pub(super) namemax: u64,
    pub(super) _spare: [c_int; 6],
}

/// Mounts report their driver's statistics. Other persistent paths use the
/// store bitmap, while volatile paths report RAM.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn statvfs(path: *const c_char, out: *mut StatVfs) -> c_int {
    if !path.is_null() {
        let resolved = match resolve_path(AT_FDCWD, path) { Ok(path) => path, Err(e) => return fail(e) };
        {
            let _guard = match vault_fs::access(&resolved) { Ok(g) => g, Err(e) => return fail(e) };
            if let Some((slot, _)) = mnt::find(&resolved) {
                let sv = match slot.statfs() {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                let bsize = sv.block_size.max(512);
                let flag = if sv.read_only != 0 || slot.is_read_only() { ST_RDONLY } else { 0 };
                out.write(StatVfs {
                    bsize,
                    frsize: bsize,
                    blocks: sv.total_blocks,
                    bfree: sv.free_blocks,
                    bavail: sv.free_blocks,
                    files: sv.total_inodes,
                    ffree: sv.free_inodes,
                    favail: sv.free_inodes,
                    fsid: u64::from(slot.id()).saturating_add(0x100),
                    flag,
                    namemax: u64::from(sv.max_name_len.max(1)),
                    _spare: [0; 6],
                });
                return 0;
            }
            if resolved.starts_with(b"/mnt/") { return fail(ENOENT); }
            if is_persistent(&resolved) {
                let _ns = match namespace(&resolved) { Ok(ns) => ns, Err(e) => return fail(e) };
                let Some((free, total)) = store_free_bytes() else { return fail(EIO) };
                let bsize = STORE_BLOCK_SIZE as u64;
                out.write(StatVfs {
                    bsize, frsize: bsize, blocks: total / bsize, bfree: free / bsize, bavail: free / bsize,
                    files: 0, ffree: 0, favail: 0, fsid: 2, flag: 0, namemax: STORE_MAX_KEY_LEN as u64, _spare: [0; 6],
                });
                return 0;
            }
        }
    }
    let pages = pal().total_ram_bytes / PAGE as u64;
    out.write(StatVfs { bsize: PAGE as u64, frsize: PAGE as u64, blocks: pages, bfree: pages / 2, bavail: pages / 2, files: 1 << 20, ffree: 1 << 19, favail: 1 << 19, fsid: 1, flag: 0, namemax: 255, _spare: [0; 6] });
    0
}
