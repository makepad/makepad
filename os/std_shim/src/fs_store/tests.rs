use super::*;
use makepad_git::{
    build_pack_and_index, build_pack_index_v2, make_delta_bytes, verify_and_index_thin_pack,
    ObjectId, ObjectKind, PackBuildOptions, PackInputObject,
};
use makepad_os_core::store::{
    encode_overlay_manifest, git_delta_extent_id, git_pack_extent_layout, overlay_manifest_len,
    OverlayPackEntry, EXTENT_KIND_GIT_PACK, GIT_EXTENT_FLAG_CONTAINS_STD, bundle_encode, bundle_len, EXTENT_KIND_STD_BUNDLE,
    GIT_EXTENT_FLAG_SPARSE_TREE, GIT_EXTENT_FLAG_THIN_OVERLAY,
};
use std::collections::BTreeMap as StdBTreeMap;
use std::ffi::CString;

fn assert_park_and_wake(before: [usize; 3]) {
    let [waits, wakes, yields] = test_env::pal_counts();
    assert!(waits > before[0], "contended acquisition must call futex_wait");
    assert!(wakes > before[1], "contended unlock must call futex_wake");
    assert_eq!(yields, before[2], "lock acquisition must not call thread_yield");
}

#[test]
fn std_shim_lock_contended_sleeps_on_futex_and_wakes() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    let lock = Lock::new(0);
    let before = test_env::pal_counts();
    *lock.lock() = 1;
    assert_eq!(test_env::pal_counts(), before, "uncontended lock/unlock called the PAL");
    std::thread::scope(|s| {
        let held = lock.lock();
        s.spawn(|| *lock.lock() += 1);
        test_env::await_parked(1);
        drop(held);
    });
    assert_eq!(*lock.lock(), 2);
    assert_park_and_wake(before);
}

#[test]
fn std_shim_rwlock_blocks_on_futex_without_yield_spin() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    let lock = FutexRwLock::new(0);
    let before = test_env::pal_counts();
    std::thread::scope(|s| {
        let held = lock.read();
        s.spawn(|| *lock.write() = 1);
        test_env::await_parked(1);
        assert_eq!(lock.raw_state(), crate::sync::RW_WRITER_WAITING | 1);
        s.spawn(|| drop(lock.read()));
        test_env::await_parked(2);
        drop(held);
    });
    assert_park_and_wake(before);
    let before = test_env::pal_counts();
    std::thread::scope(|s| {
        let held = lock.write();
        s.spawn(|| assert_eq!(*lock.read(), 1));
        test_env::await_parked(1);
        drop(held);
    });
    assert_park_and_wake(before);
}

#[test]
fn mount_io_lock_contended_uses_futex_not_yield() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    let lock = RawFutexMutex::new();
    let before = test_env::pal_counts();
    std::thread::scope(|s| {
        let held = lock.lock();
        s.spawn(|| drop(lock.lock()));
        test_env::await_parked(1);
        drop(held);
    });
    assert_park_and_wake(before);
}

/// Helper: construct Git trees + commit for `(rel_path, bytes)` and return
/// `(commit_oid, root_tree_oid, all_objects)`.
fn make_git_commit(
    files: &[(&str, &[u8])],
    parent: Option<ObjectId>,
    msg: &str,
) -> (ObjectId, ObjectId, Vec<PackInputObject>) {
    #[derive(Default)]
    struct Dir {
        dirs: StdBTreeMap<String, Dir>,
        files: StdBTreeMap<String, ObjectId>,
    }
    let mut root = Dir::default();
    let mut objs = Vec::new();
    for &(path, data) in files {
        let oid = makepad_git::oid::hash_object("blob", data);
        objs.push(PackInputObject {
            kind: ObjectKind::Blob,
            data: data.to_vec(),
            path_hint: Some(path.to_string()),
        });
        let parts: Vec<&str> = path.split('/').collect();
        let mut cur = &mut root;
        for &d in &parts[..parts.len() - 1] {
            cur = cur.dirs.entry(d.to_string()).or_default();
        }
        cur.files.insert(parts[parts.len() - 1].to_string(), oid);
    }
    fn emit(dir: &Dir, objs: &mut Vec<PackInputObject>) -> ObjectId {
        let mut entries: Vec<(u32, String, ObjectId)> = Vec::new();
        for (name, sub) in &dir.dirs {
            let oid = emit(sub, objs);
            entries.push((0o040000, name.clone(), oid));
        }
        for (name, oid) in &dir.files {
            entries.push((0o100644, name.clone(), *oid));
        }
        entries.sort_by(|a, b| {
            let ak = if a.0 == 0o040000 { format!("{}/", a.1) } else { a.1.clone() };
            let bk = if b.0 == 0o040000 { format!("{}/", b.1) } else { b.1.clone() };
            ak.as_bytes().cmp(bk.as_bytes())
        });
        let mut raw = Vec::new();
        for (mode, name, oid) in entries {
            raw.extend_from_slice(format!("{mode:o} {name}").as_bytes());
            raw.push(0);
            raw.extend_from_slice(oid.as_bytes());
        }
        let oid = makepad_git::oid::hash_object("tree", &raw);
        objs.push(PackInputObject { kind: ObjectKind::Tree, data: raw, path_hint: None });
        oid
    }
    let root_tree = emit(&root, &mut objs);
    let mut commit_txt = format!("tree {}\n", root_tree.to_hex());
    if let Some(p) = parent {
        commit_txt.push_str(&format!("parent {}\n", p.to_hex()));
    }
    commit_txt.push_str(&format!(
        "author MakepadOS <os@makepad.dev> 1700000000 +0000\ncommitter MakepadOS <os@makepad.dev> 1700000000 +0000\n\n{msg}\n"
    ));
    let commit_bytes = commit_txt.into_bytes();
    let commit_oid = makepad_git::oid::hash_object("commit", &commit_bytes);
    objs.push(PackInputObject { kind: ObjectKind::Commit, data: commit_bytes, path_hint: None });
    (commit_oid, root_tree, objs)
}

fn install_pack_extent(
    extent_id: u64,
    head_commit: ObjectId,
    root_tree: ObjectId,
    flags: u32,
    pack: &[u8],
    idx: &[u8],
) -> (u64, u64, u64) {
    let (pack_off, idx_off, total) = git_pack_extent_layout(pack.len() as u64, idx.len() as u64).unwrap();
    let hdr = GitPackExtentHeader::new(
        *head_commit.as_bytes(),
        *root_tree.as_bytes(),
        flags,
        pack.len() as u64,
        idx.len() as u64,
        "refs/heads/main",
    )
    .unwrap();
    let mut img = vec![0u8; (total as usize).next_multiple_of(STORE_BLOCK_SIZE)];
    hdr.encode(&mut img[..GIT_PACK_HEADER_LEN]).unwrap();
    img[pack_off as usize..pack_off as usize + pack.len()].copy_from_slice(pack);
    img[idx_off as usize..idx_off as usize + idx.len()].copy_from_slice(idx);
    let start_block = test_env::with_store(|store| {
        let e = store.alloc_extent(extent_id, total, false, EXTENT_KIND_GIT_PACK).unwrap();
        store.write_extent(&e, 0, &img).unwrap();
        store.flush().unwrap();
        e.start_block
    });
    (start_block, pack_off, idx_off)
}

fn read_all_via_c_api(path: &str) -> Result<Vec<u8>, i32> {
    let c = CString::new(path).unwrap();
    let fd = unsafe { open(c.as_ptr(), 0, 0) };
    if fd < 0 {
        return Err(test_env::last_errno());
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n < 0 {
            let err = test_env::last_errno();
            close(fd);
            return Err(err);
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    close(fd);
    Ok(out)
}

fn list_dir_via_c_api(path: &str) -> Vec<(String, u8)> {
    let c = CString::new(path).unwrap();
    let dir = unsafe { opendir(c.as_ptr()) };
    assert!(!dir.is_null(), "opendir({path}) failed: errno={}", test_env::last_errno());
    let mut names = Vec::new();
    loop {
        let ent = unsafe { readdir64(dir) };
        if ent.is_null() {
            break;
        }
        let e = unsafe { &*ent };
        let nul = e.name.iter().position(|&b| b == 0).unwrap_or(e.name.len());
        names.push((String::from_utf8_lossy(&e.name[..nul]).into_owned(), e.kind));
    }
    unsafe { closedir(dir) };
    names
}

pub(crate) fn home(relative: &str) -> CString {
    CString::new(normalize(HOME, relative.as_bytes())).unwrap()
}

// Keep the raw Linux ABI on the shim side. The host driver harness supplies
// a sector device that can be remounted or inspected at a commit boundary.
pub(crate) const CACHE: usize = 8 * PAGE;

// Safe interface for the SQLite PageStore test. Keep pointers and Linux
// ABI layout here, out of the sandboxed driver's source tree.
pub(crate) struct TestFd(i32);

impl Drop for TestFd {
    fn drop(&mut self) { if self.0 >= 0 { assert_eq!(close(self.0), 0); } }
}

impl TestFd {
    fn error() -> std::io::Error { std::io::Error::from_raw_os_error(test_env::last_errno()) }

    pub fn close(mut self) -> std::io::Result<()> {
        let fd = core::mem::replace(&mut self.0, -1);
        if close(fd) == 0 { Ok(()) } else { Err(Self::error()) }
    }

    pub fn open(name: &str, write: bool, create: bool, truncate: bool) -> std::io::Result<Option<Self>> {
        let mut flags = if write { O_RDWR } else { 0 };
        if create { flags |= O_CREAT; }
        if truncate { flags |= O_TRUNC; }
        // SAFETY: the C string outlives the syscall.
        let fd = unsafe { open(home(name).as_ptr(), flags, 0o600) };
        if fd >= 0 { Ok(Some(Self(fd))) }
        else if !create && test_env::last_errno() == ENOENT { Ok(None) }
        else { Err(Self::error()) }
    }

    pub fn remove(name: &str) -> std::io::Result<()> {
        // SAFETY: the C string outlives the syscall.
        if unsafe { unlink(home(name).as_ptr()) } == 0 { Ok(()) } else { Err(Self::error()) }
    }

    pub fn read(&self, at: u64, buf: &mut [u8]) -> std::io::Result<()> {
        // SAFETY: buf is exclusive and writable for its full length.
        let n = unsafe { pread64(self.0, buf.as_mut_ptr().cast(), buf.len(), at as i64) };
        if n < 0 { return Err(Self::error()); }
        if n as usize != buf.len() { return Err(std::io::ErrorKind::UnexpectedEof.into()); }
        Ok(())
    }

    pub fn write(&self, at: u64, buf: &[u8]) -> std::io::Result<()> {
        // SAFETY: buf remains readable for its full length.
        let n = unsafe { pwrite64(self.0, buf.as_ptr().cast(), buf.len(), at as i64) };
        if n < 0 { return Err(Self::error()); }
        if n as usize != buf.len() { return Err(std::io::ErrorKind::WriteZero.into()); }
        Ok(())
    }

    pub fn len(&self) -> std::io::Result<u64> {
        u64::try_from(lseek64(self.0, 0, 2)).map_err(|_| Self::error())
    }

    pub fn truncate(&self, len: u64) -> std::io::Result<()> {
        if ftruncate64(self.0, len as i64) == 0 { Ok(()) } else { Err(Self::error()) }
    }

    pub fn sync(&self) -> std::io::Result<()> {
        if fsync(self.0) == 0 { Ok(()) } else { Err(Self::error()) }
    }

    pub fn lock(&self, start: u64, len: u64, exclusive: Option<bool>, probe: bool) -> std::io::Result<bool> {
        let kind = match exclusive { Some(true) => F_WRLCK, Some(false) => F_RDLCK, None => F_UNLCK };
        let mut range = Flock { kind, whence: 0, start: start as i64, len: len as i64, pid: 0 };
        // SAFETY: the initialized range is writable throughout the call.
        let rc = unsafe { fcntl(self.0, if probe { 5 } else { 6 }, (&raw mut range) as usize) };
        if rc == 0 { Ok(!probe || range.kind != F_UNLCK) }
        else if !probe && matches!(test_env::last_errno(), EAGAIN | EACCES) { Ok(false) }
        else { Err(Self::error()) }
    }
}

pub(crate) trait TestVolume: Sized {
    const KIND: u32;
    const CAPACITY: usize;
    fn format(path: &str) -> (Self, u32);
    fn remount(self, path: &str) -> u32;
    fn assert_committed(&self, name: &str, at: u64, expected: &[u8]);
    fn reset_stats(&self);
    fn read_calls(&self) -> u64;
}

fn open_fd(path: &std::ffi::CStr, flags: i32) -> i32 {
    // SAFETY: path is a live NUL-terminated string.
    let fd = unsafe { open(path.as_ptr(), flags, 0o600) };
    assert!(fd >= 0, "open {path:?} failed with errno {}", test_env::last_errno());
    fd
}

fn expect_bytes(fd: i32, at: i64, data: &[u8]) {
    let mut out = vec![0; data.len()];
    // SAFETY: out is writable for exactly the requested length.
    assert_eq!(unsafe { pread64(fd, out.as_mut_ptr().cast(), out.len(), at) }, data.len() as isize);
    assert_eq!(out, data);
}

fn info(id: u32) -> mnt::MountInfo {
    mnt::mount_info().unwrap().into_iter().find(|volume| volume.id == id).unwrap()
}

pub(crate) fn home_syscalls_persist_across_remount<Disk: TestVolume>() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (disk, id) = Disk::format("/home");
    let dir = home("docs");
    let file = home("docs/data");
    let peer = home("docs/other");
    let saved = home("docs/saved");
    let hard = home("docs/hard");
    let link = home("docs/link");
    let attr = c"user.tag";
    // SAFETY: paths are live C strings. All buffers, offsets and timestamps
    // remain live and suitably aligned through their respective calls.
    unsafe {
        assert_eq!(mkdir(dir.as_ptr(), 0o750), 0);
        let fd = open_fd(&file, O_RDWR | O_CREAT | O_EXCL);
        assert_eq!(open(file.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o600), -1);
        assert_eq!(test_env::last_errno(), EEXIST);
        assert_eq!(write(fd, b"abcdef".as_ptr().cast(), 6), 6);
        assert_eq!(pwrite64(fd, b"XY".as_ptr().cast(), 2, 1), 2);
        expect_bytes(fd, 0, b"aXYdef");
        assert_eq!(lseek64(fd, 0, 1), 6);
        assert_eq!(ftruncate64(fd, 4), 0);
        assert_eq!(ftruncate64(fd, 6), 0);
        expect_bytes(fd, 0, b"aXYd\0\0");
        assert_eq!(chmod(file.as_ptr(), 0o640), 0);
        assert_eq!(fchmod(fd, 0o660), 0);
        assert_eq!(setxattr(file.as_ptr(), attr.as_ptr(), b"tag".as_ptr().cast(), 3, 1), 0);
        assert_eq!(linkat(AT_FDCWD, file.as_ptr(), AT_FDCWD, hard.as_ptr(), 0), 0);
        assert_eq!(symlink(c"data".as_ptr(), link.as_ptr()), 0);
        let mut buf = [0u8; 16];
        assert_eq!(readlink(link.as_ptr(), buf.as_mut_ptr().cast(), buf.len()), 4);
        assert_eq!(&buf[..4], b"data");
        let other = open_fd(&peer, O_RDWR | O_CREAT);
        let (mut from, mut to) = (1i64, 0i64);
        assert_eq!(copy_file_range(fd, &mut from, other, &mut to, 3, 0), 3);
        assert_eq!((from, to), (4, 3));
        assert_eq!(renameat2(AT_FDCWD, file.as_ptr(), AT_FDCWD, peer.as_ptr(), 1), -1);
        assert_eq!(test_env::last_errno(), EEXIST);
        assert_eq!(renameat2(AT_FDCWD, file.as_ptr(), AT_FDCWD, peer.as_ptr(), 2), 0);
        assert_eq!(rename(peer.as_ptr(), saved.as_ptr()), 0);
        let via_link = open_fd(&link, 0);
        assert_eq!(read(via_link, buf.as_mut_ptr().cast(), buf.len()), 3);
        assert_eq!(&buf[..3], b"XYd");
        let times = [[42i64, 0], [57, 0]];
        assert_eq!(utimensat(AT_FDCWD, saved.as_ptr(), times.as_ptr().cast(), 0), 0);
        assert_eq!(fdatasync(other), 0);
        assert_eq!(fsync(fd), 0);
        assert_eq!(mnt::unmount_vfs(id), Err(16));
        for handle in [fd, other, via_link] { assert_eq!(close(handle), 0); }
        mnt::unmount_vfs(id).unwrap();

        let id = disk.remount("/home");
        let volume = info(id);
        assert_eq!(volume.path, "/home");
        assert_eq!(volume.kind, Disk::KIND);
        assert_eq!(volume.label, "Home");
        assert!(!volume.read_only && volume.free_bytes > 0 && volume.free_bytes < volume.capacity);
        assert_eq!(volume.capacity, Disk::CAPACITY as u64);
        let mut sv: StatVfs = core::mem::zeroed();
        assert_eq!(statvfs(saved.as_ptr(), &mut sv), 0);
        assert_eq!((sv.bsize, sv.bsize * sv.blocks, sv.bsize * sv.bfree, sv.flag & ST_RDONLY),
            (PAGE as u64, volume.capacity, volume.free_bytes, 0));
        let mut sx: Statx = core::mem::zeroed();
        assert_eq!(statx(AT_FDCWD, saved.as_ptr(), 0, 0x7ff, (&raw mut sx).cast()), 0);
        let ino = sx.ino;
        assert_eq!((sx.mode & 0o777, sx.size, sx.mtime[0]), (0o660, 6, 57));
        assert_eq!(statx(AT_FDCWD, hard.as_ptr(), 0, 0x7ff, (&raw mut sx).cast()), 0);
        assert_eq!(sx.ino, ino);
        assert_eq!(listxattr(saved.as_ptr(), buf.as_mut_ptr().cast(), buf.len()), 9);
        assert_eq!(&buf[..9], attr.to_bytes_with_nul());
        assert_eq!(getxattr(hard.as_ptr(), attr.as_ptr(), buf.as_mut_ptr().cast(), buf.len()), 3);
        assert_eq!(&buf[..3], b"tag");
        let reader = open_fd(&hard, 0);
        for path in [link, file, saved, hard] { assert_eq!(unlink(path.as_ptr()), 0); }
        expect_bytes(reader, 0, b"aXYd\0\0");
        assert_eq!(close(reader), 0);
        assert_eq!(rmdir(dir.as_ptr()), 0);
        mnt::unmount_vfs(id).unwrap();
    }
}

pub(crate) fn nested_mount_resolves_only_whole_components<Disk: TestVolume>() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (_, root_id) = Disk::format("/home");
    let mount = home("usb");
    let path = home("usb/entry");
    let sibling = home("usb2");
    // SAFETY: inputs are live C strings and fixed-size byte literals.
    unsafe {
        let outer = open_fd(&sibling, O_RDWR | O_CREAT);
        assert_eq!(mkdir(mount.as_ptr(), 0o755), 0);
        let hidden = open_fd(&path, O_RDWR | O_CREAT);
        assert_eq!(write(hidden, b"outer".as_ptr().cast(), 5), 5);
        assert_eq!(close(hidden), 0);
        let (_, nested) = Disk::format(mount.to_str().unwrap());
        let (_, extra) = Disk::format(home("portable").to_str().unwrap());
        let names = list_dir_via_c_api("/home");
        assert_eq!(names.iter().filter(|(name, _)| name == "usb").count(), 1);
        assert!(names.contains(&("portable".to_string(), DT_DIR)));
        mnt::unmount_vfs(extra).unwrap();
        let inner = open_fd(&path, O_RDWR | O_CREAT | O_EXCL);
        assert_eq!(flock(outer, 2), 0);
        assert_eq!(flock(inner, 2 | 4), 0, "inode numbers are local to the mount");
        assert_eq!(rename(sibling.as_ptr(), path.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EXDEV);
        assert_eq!(mnt::unmount_vfs(nested), Err(16));
        assert_eq!(close(inner), 0);
        mnt::unmount_vfs(nested).unwrap();
        let restored = open_fd(&path, 0);
        expect_bytes(restored, 0, b"outer");
        assert_eq!(close(restored), 0);
        assert_eq!(close(outer), 0);
        mnt::unmount_vfs(root_id).unwrap();
    }
}

pub(crate) fn mounted_advisory_locks_and_hot_journal_probe<Disk: TestVolume>() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (_, id) = Disk::format("/home");
    assert_advisory_locks(&home("reserved.db"));
    mnt::unmount_vfs(id).unwrap();
}

pub(crate) fn streaming_evicts_dirty_pages_and_keeps_cache_bounded<Disk: TestVolume>() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (disk, id) = Disk::format("/home");
    let fd = open_fd(&home("stream"), O_RDWR | O_CREAT);
    for i in 0..32u8 {
        let page = [i + 1; PAGE];
        // SAFETY: page is readable for the complete write.
        assert_eq!(unsafe { write(fd, page.as_ptr().cast(), page.len()) }, PAGE as isize);
        let v = info(id);
        assert!(v.cache_bytes <= CACHE && v.dirty_pages * PAGE <= v.cache_bytes);
        if i == 0 { assert_eq!(v.dirty_pages, 1); }
    }
    disk.assert_committed("stream", 0, &[1; PAGE]);
    assert_eq!(fsync(fd), 0);
    assert_eq!(info(id).dirty_pages, 0);
    // The last eight pages remain cached. Touching the oldest before a
    // miss should evict its neighbour instead, with no I/O for a cache hit.
    let read_page = |i: u8| {
        disk.reset_stats();
        expect_bytes(fd, i as i64 * PAGE as i64, &[i + 1; PAGE]);
        disk.read_calls()
    };
    assert_eq!(read_page(24), 0);
    assert!(read_page(23) > 0);
    assert_eq!(read_page(24), 0);
    assert!(read_page(25) > 0);
    for i in (0..32u8).rev() {
        expect_bytes(fd, i as i64 * PAGE as i64, &[i + 1; PAGE]);
        assert!(info(id).cache_bytes <= CACHE);
    }
    assert_eq!(close(fd), 0);
    mnt::unmount_vfs(id).unwrap();
}

fn map(fd: i32, len: usize, flags: i32) -> *mut u8 {
    // SAFETY: the PAL chooses an unused address, with no fixed replacement.
    let ptr = unsafe { heap::mmap_impl(core::ptr::null_mut(), len, 3, flags, fd, 0) };
    assert_ne!(ptr, heap::MAP_FAILED, "mmap failed with errno {}", test_env::last_errno());
    ptr.cast()
}

pub(crate) fn shared_mappings_sync_with_descriptors_and_private_pages_diverge<Disk: TestVolume>() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (disk, id) = Disk::format("/home");
    let path = home("wal-shm");
    let first = open_fd(&path, O_RDWR | O_CREAT);
    let second = open_fd(&path, O_RDWR);
    assert_eq!(ftruncate64(first, PAGE as i64), 0);
    let a = map(first, PAGE, 1);
    let b = map(second, PAGE, 1);
    let private = map(first, PAGE, 2);
    assert_eq!(heap::resident_pages(id), 0);
    // The test PAL cannot dispatch faults, so explicitly enter the same
    // pager before each access. All addresses lie in live one-page mappings.
    // SAFETY: all accesses are serialized and preceded by successful faults.
    unsafe {
        assert!(heap::file_fault(a as usize, true));
        a.write(b'X');
        assert!(heap::file_fault(b as usize, false));
        assert_eq!(b.read(), b'X');
        assert!(heap::file_fault(b as usize, true));
        b.add(1).write(b'Y');
        assert!(heap::file_fault(a as usize, false));
        assert_eq!(a.add(1).read(), b'Y');
        assert_eq!(heap::msync(a.cast(), PAGE, 4), 0);
        disk.assert_committed("wal-shm", 0, b"XY");
        assert!(heap::file_fault(private as usize, true));
        assert_eq!(private.read(), b'X');
        private.write(b'P');
        assert_eq!(heap::msync(private.cast(), PAGE, 4), 0);
        expect_bytes(second, 0, b"XY");
        assert_eq!(pwrite64(first, b"Z".as_ptr().cast(), 1, 0), 1);
        assert!(heap::file_fault(b as usize, false));
        assert_eq!(b.read(), b'Z');
        assert!(heap::file_fault(private as usize, false));
        assert_eq!(private.read(), b'P');
        assert_eq!(heap::munmap_impl(private.cast(), PAGE), 0);
        assert_eq!(heap::munmap_impl(a.cast(), PAGE), 0);
        assert!(heap::file_fault(b as usize, true));
        b.add(1).write(b'!');
        expect_bytes(second, 0, b"Z!");
        assert!(heap::file_fault(b as usize, true));
        b.write(b'F');
        assert_eq!(fsync(first), 0);
        disk.assert_committed("wal-shm", 0, b"F!");
        assert_eq!(close(first), 0);
        assert_eq!(close(second), 0);
        assert_eq!(mnt::unmount_vfs(id), Err(16));
        assert!(heap::file_fault(b as usize, true));
        b.add(1).write(b'?');
    }
    assert_eq!(heap::munmap_impl(b.cast(), PAGE), 0);
    disk.assert_committed("wal-shm", 0, b"F?");
    assert_eq!(heap::resident_pages(id), 0);
    mnt::unmount_vfs(id).unwrap();
}

pub(crate) fn sparse_mapping_faults_only_touched_pages_and_reclaims_them<Disk: TestVolume>() {
    const LEN: usize = 16 << 30;
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (disk, id) = Disk::format("/home");
    let fd = open_fd(&home("model"), O_RDWR | O_CREAT);
    assert_eq!(ftruncate64(fd, LEN as i64), 0);
    let base = map(fd, LEN, 1);
    assert_eq!(heap::resident_pages(id), 0);
    let offsets = (1..=16usize).map(|i| (i << 30) - 1);
    for (n, offset) in offsets.clone().enumerate() {
        let ptr = base.wrapping_add(offset);
        assert!(heap::file_fault(ptr as usize, true));
        // SAFETY: this live mapping now has a writable page at offset.
        unsafe {
            assert_eq!(ptr.read(), 0);
            ptr.write(n as u8 + 1);
        }
        assert!(heap::resident_pages(id) * PAGE + info(id).cache_bytes <= CACHE);
    }
    for (n, offset) in offsets.enumerate() {
        let ptr = base.wrapping_add(offset);
        assert!(heap::file_fault(ptr as usize, false));
        // SAFETY: the refault populated a readable page inside this mapping.
        assert_eq!(unsafe { ptr.read() }, n as u8 + 1);
        assert!(heap::resident_pages(id) * PAGE + info(id).cache_bytes <= CACHE);
    }
    assert_eq!(heap::msync(base.cast(), LEN, 4), 0);
    disk.assert_committed("model", (LEN - 1) as u64, &[16]);
    assert_eq!(heap::munmap_impl(base.cast(), LEN), 0);
    assert_eq!(close(fd), 0);
    mnt::unmount_vfs(id).unwrap();
}

pub(crate) fn assert_advisory_locks(path: &std::ffi::CStr) {
    const SH: i32 = 1;
    const EX: i32 = 2;
    const NB: i32 = 4;
    const UN: i32 = 8;
    // SAFETY: path stays live for every open and the final unlink.
    let open_rw = || unsafe { open(path.as_ptr(), O_RDWR | O_CREAT, 0o600) };
    let (first, second) = (open_rw(), open_rw());
    assert!(first >= 0 && second >= 0);
    assert_eq!(flock(first, SH), 0);
    assert_eq!(flock(second, SH | NB), 0);
    assert_eq!(flock(second, EX | NB), -1);
    assert_eq!(test_env::last_errno(), EAGAIN);
    let alias = dup(first);
    let pinned = mmap_file(first).unwrap();
    assert_eq!(close(first), 0);
    assert_eq!(flock(second, EX | NB), -1);
    let before = test_env::pal_counts();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| flock(second, EX));
        test_env::await_parked(1);
        assert_eq!(close(alias), 0);
        assert_eq!(waiter.join().unwrap(), 0, "a file mapping cannot retain flock");
    });
    assert_park_and_wake(before);
    drop(pinned);

    // SQLite's reserved byte. An independent OFD blocks the guest
    // process's record locks, even with an unrelated flock in force.
    let writer = open_rw();
    let reserved = 0x4000_0001;
    let probe = || Flock { kind: F_WRLCK, whence: 0, start: reserved, len: 1, pid: 0 };
    // SAFETY: the initialized, writable flock is exclusive through each call.
    let check = |fd, cmd, l: &mut Flock| unsafe { fcntl(fd, cmd, l as *mut Flock as usize) };
    assert_eq!(check(writer, 37, &mut probe()), 0);
    let mut busy = probe();
    assert_eq!(check(second, 5, &mut busy), 0);
    assert_eq!((busy.kind, busy.start, busy.len, busy.pid), (F_WRLCK, reserved, 1, -1));
    assert_eq!(check(second, 6, &mut probe()), -1);
    assert_eq!(test_env::last_errno(), EAGAIN);
    let before = test_env::pal_counts();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| check(second, 7, &mut probe()));
        test_env::await_parked(1);
        assert_eq!(dup2(second, writer), writer, "dup2 closes the previous OFD");
        assert_eq!(waiter.join().unwrap(), 0);
    });
    assert_park_and_wake(before);
    let mut own = probe();
    assert_eq!(check(second, 5, &mut own), 0);
    assert_eq!(own.kind, F_UNLCK);
    let mut other = probe();
    assert_eq!(check(writer, 36, &mut other), 0);
    assert_eq!((other.kind, other.pid), (F_WRLCK, crate::syscall::PID));
    assert_eq!(close(writer), 0);
    let mut free = probe();
    assert_eq!(check(second, 36, &mut free), 0);
    assert_eq!(free.kind, F_UNLCK, "any close releases traditional locks");

    let blocked = open_rw();
    for start in [reserved - 1, reserved + 1, reserved] {
        assert_eq!(check(second, 37, &mut Flock { kind: F_RDLCK, start, ..probe() }), 0);
    }
    assert_eq!(check(blocked, 6, &mut Flock { kind: F_RDLCK, ..probe() }), 0);
    let mut shared = probe();
    assert_eq!(check(blocked, 5, &mut shared), 0);
    assert_eq!((shared.kind, shared.start, shared.len), (F_RDLCK, reserved - 1, 3));
    std::thread::scope(|s| {
        let waiter = s.spawn(|| (flock(blocked, SH), test_env::last_errno()));
        test_env::await_parked(1);
        assert_eq!(close(blocked), 0);
        assert_eq!(waiter.join().unwrap(), (-1, EBADF));
    });
    assert_eq!(flock(second, UN), 0);
    let key = file(second).unwrap().lock_key();
    assert_eq!(close(second), 0);
    assert!(!INODE_LOCKS.lock().contains_key(&key));
    // SAFETY: path is a live NUL-terminated string.
    assert_eq!(unsafe { unlink(path.as_ptr()) }, 0);
}

#[test]
fn advisory_locks_sleep_and_follow_descriptor_lifetimes() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    assert_advisory_locks(c"/tmp/reserved.db");
}

#[test]
fn f_getlk_hot_journal_reserved_byte_follows_the_live_owner() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    mount_home().unwrap();
    let path = home("Documents/test.db");
    let reserved = 0x4000_0001;
    let probe = || Flock { kind: F_WRLCK, whence: 0, start: reserved, len: 1, pid: 0 };
    // SAFETY: an exclusive initialized flock lives through each call.
    let check = |fd, cmd, lock: &mut Flock| unsafe { fcntl(fd, cmd, lock as *mut Flock as usize) };
    // SAFETY: both opens use a live nul-terminated path.
    let writer = unsafe { open(path.as_ptr(), O_RDWR | O_CREAT, 0o600) };
    assert!(writer >= 0);
    let reader = unsafe { open(path.as_ptr(), O_RDWR, 0) };
    assert!(reader >= 0);
    let mut free = probe();
    assert_eq!(check(reader, 5, &mut free), 0);
    assert_eq!((free.kind, free.start, free.len), (F_UNLCK, reserved, 1));
    // SAFETY: a null lock argument is rejected before use.
    assert_eq!(unsafe { fcntl(reader, 5, 0) }, -1);
    assert_eq!(test_env::last_errno(), EFAULT);
    // Traditional locks share the guest process. An OFD lock models an
    // independent writer and survives closing just one of its descriptors.
    assert_eq!(check(writer, 37, &mut probe()), 0);
    let dup_writer = dup(writer);
    assert_eq!(close(writer), 0);
    let mut busy = probe();
    assert_eq!(check(reader, 5, &mut busy), 0);
    assert_eq!((busy.kind, busy.start, busy.len, busy.pid), (F_WRLCK, reserved, 1, -1));
    assert_eq!(check(reader, 6, &mut probe()), -1);
    assert_eq!(test_env::last_errno(), EAGAIN);
    let mut adjacent = Flock { start: reserved + 1, ..probe() };
    assert_eq!(check(reader, 5, &mut adjacent), 0);
    assert_eq!(adjacent.kind, F_UNLCK);
    assert_eq!(check(dup_writer, 37, &mut Flock { start: reserved - 1, len: 3, ..probe() }), 0);
    assert_eq!(check(dup_writer, 37, &mut Flock { kind: F_UNLCK, ..probe() }), 0);
    for start in [reserved - 1, reserved, reserved + 1] {
        let mut range = Flock { start, ..probe() };
        assert_eq!(check(reader, 5, &mut range), 0);
        assert_eq!(range.kind, if start == reserved { F_UNLCK } else { F_WRLCK });
    }
    assert_eq!(close(dup_writer), 0);
    busy.start = reserved + 1;
    assert_eq!(check(reader, 5, &mut busy), 0);
    assert_eq!(busy.kind, F_UNLCK);
    assert_eq!(check(reader, 6, &mut probe()), 0);
    let mut own = probe();
    assert_eq!(check(reader, 5, &mut own), 0);
    assert_eq!(own.kind, F_UNLCK, "the calling process never blocks its own probe");
    assert_eq!(close(reader), 0);
    test_env::remount();
    // SAFETY: path is still live.
    let reopened = unsafe { open(path.as_ptr(), O_RDWR, 0) };
    let mut after = probe();
    assert_eq!(check(reopened, 5, &mut after), 0);
    assert_eq!(after.kind, F_UNLCK);
    assert_eq!(close(reopened), 0);
}

#[test]
fn home_remount_keeps_empty_directories_files_and_exact_times() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    let fence = ((pal().store_source_seq)(), source_overlay_gen());
    mount_home().unwrap();
    assert!(list_dir_via_c_api("/").contains(&("home".into(), DT_DIR)));
    let entries = list_dir_via_c_api("/home");
    for name in ["Desktop", "Documents", "Downloads", "Projects", ".Trash", ".makepad"] {
        assert!(entries.contains(&(name.into(), DT_DIR)));
    }
    let stamp = [1_701_234_567i64, 987_654_321];
    let times = [[0, UTIME_OMIT], stamp];
    let mut births = Vec::new();
    unsafe {
        let mut sx: Statx = core::mem::zeroed();
        for dir in ["Desktop", "Documents", "Downloads"] {
            let folder = home(&format!("{dir}/empty"));
            let path = home(&format!("{dir}/note.tmp"));
            assert_eq!(mkdir(folder.as_ptr(), 0o750), 0);
            assert_eq!(utimensat(AT_FDCWD, folder.as_ptr(), times.as_ptr().cast(), 0), 0);
            let fd = open(path.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0o640);
            assert!(fd >= 0);
            assert_eq!(write(fd, b"note".as_ptr().cast(), 4), 4);
            assert_eq!(futimens(fd, times.as_ptr().cast()), 0);
            assert_eq!(statx(fd, c"".as_ptr(), AT_EMPTY_PATH, 0xfff, (&raw mut sx).cast()), 0);
            assert_eq!((sx.mask & 0x800, sx.mtime, sx.mode, sx.size), (0x800, stamp, 0o100640, 4));
            assert!(sx.btime > stamp);
            births.push((path, folder, sx.btime));
            assert_eq!(close(fd), 0);
        }
        assert_eq!(((pal().store_source_seq)(), source_overlay_gen()), fence);
        test_env::remount();
        let mut st: Stat64 = core::mem::zeroed();
        for (path, folder, birth) in births {
            assert_eq!(stat64(folder.as_ptr(), &mut st), 0);
            assert_eq!((st.mode, st.mtime, st.size), (0o040750, stamp, 0));
            assert!(list_dir_via_c_api(folder.to_str().unwrap()).is_empty());
            assert_eq!(lstat64(path.as_ptr(), &mut st), 0);
            assert_eq!((st.mode, st.mtime, st.size), (0o100640, stamp, 4));
            assert_eq!(statx(AT_FDCWD, path.as_ptr(), 0, 0xfff, (&raw mut sx).cast()), 0);
            assert_eq!(sx.btime, birth);
            let fd = open(path.as_ptr(), 0, 0);
            assert_eq!(fstat64(fd, &mut st), 0);
            assert_eq!((st.mode, st.mtime, st.size), (0o100640, stamp, 4));
            assert_eq!(close(fd), 0);
            assert_eq!(read_all_via_c_api(path.to_str().unwrap()).unwrap(), b"note");
            assert_eq!(rmdir(folder.as_ptr()), 0);
            assert!(stored_value(folder.as_bytes()).is_none());
        }
    }
}

#[test]
fn home_tree_move_preserves_open_writer_and_refuses_clobber() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    let (old, new) = (home("Desktop/proj"), home(".Trash/proj"));
    let (item, moved) = (home("Desktop/proj/note"), home(".Trash/proj/note"));
    let nested = home("Desktop/proj/empty");
    unsafe {
        assert_eq!(mkdir(old.as_ptr(), 0o700), 0);
        assert_eq!(mkdir(nested.as_ptr(), 0o755), 0);
        assert_eq!(rename(old.as_ptr(), nested.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EINVAL);
        let fd = open(item.as_ptr(), O_CREAT | O_RDWR, 0o600);
        assert_eq!(write(fd, b"text".as_ptr().cast(), 4), 4);
        assert_eq!(rmdir(old.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), ENOTEMPTY);
        let src = open(old.as_ptr(), O_DIRECTORY, 0);
        let dst = open(home(".Trash").as_ptr(), O_DIRECTORY, 0);
        assert_eq!(renameat2(AT_FDCWD, old.as_ptr(), dst, c"proj".as_ptr(), RENAME_NOREPLACE), 0);
        assert_eq!(close(dst), 0);
        let mut st: Stat64 = core::mem::zeroed();
        assert_eq!(fstat64(src, &mut st), 0);
        assert_eq!(st.mode, 0o040700);
        assert_eq!(fstatat64(src, c"note".as_ptr(), &mut st, 0), 0);
        assert_eq!((st.mode, st.size), (0o100600, 4));
        assert_eq!(close(src), 0);
        assert!(stored_keys(&dir_prefix(old.as_bytes())).is_empty());
        assert!(stored_value(old.as_bytes()).is_none());
        assert_eq!(write(fd, b"!".as_ptr().cast(), 1), 1);
        assert_eq!(close(fd), 0);
        test_env::remount();
        assert_eq!(rmdir(new.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), ENOTEMPTY);
        assert!(list_dir_via_c_api(new.to_str().unwrap()).contains(&("empty".into(), DT_DIR)));
        assert_eq!(mkdir(old.as_ptr(), 0o755), 0);
        assert_eq!(rename(old.as_ptr(), new.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), ENOTEMPTY);
        let fd = open(item.as_ptr(), O_CREAT | O_RDWR, 0o644);
        assert_eq!(write(fd, b"other".as_ptr().cast(), 5), 5);
        assert_eq!(close(fd), 0);
        for (a, b) in [(&old, &new), (&item, &moved)] {
            assert_eq!(renameat2(AT_FDCWD, a.as_ptr(), AT_FDCWD, b.as_ptr(), RENAME_NOREPLACE), -1);
            assert_eq!(test_env::last_errno(), EEXIST);
        }
        assert_eq!(read_all_via_c_api(moved.to_str().unwrap()).unwrap(), b"text!");
        assert_eq!(read_all_via_c_api(item.to_str().unwrap()).unwrap(), b"other");
    }
}

#[test]
fn home_tree_recovery_discards_only_the_uncommitted_side() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    let (old, new) = (home("Desktop/src"), home("Documents/dst"));
    let (a, b) = (home("Desktop/src/file"), home("Documents/dst/file"));
    unsafe {
        assert_eq!(mkdir(old.as_ptr(), 0o700), 0);
        assert_eq!(mkdir(new.as_ptr(), 0o750), 0);
    }
    let saved = stored_value(new.as_bytes()).unwrap();
    persist_put(a.as_bytes(), b"legacy").unwrap();
    let original = stored_value(old.as_bytes()).unwrap();
    // Refuse the root copy after a child has already been published.
    test_env::BEFORE_PUT.set(Some(Box::new(|| {
        test_env::BEFORE_PUT.set(Some(Box::new(|| {
            test_env::BEFORE_PUT.set(Some(Box::new(|| test_env::PUT_ERRNO.set(ENOSPC))));
        })));
    })));
    assert_eq!(rename_persistent(old.as_bytes(), new.as_bytes(), false), Err(ENOSPC));
    assert_eq!(stored_value(new.as_bytes()).as_ref(), Some(&saved));
    assert!(stored_value(b.as_bytes()).is_none());
    assert!(stored_value(RENAME_JOURNAL).is_none());
    // Simulate a cut after copying a child and again just after the journal switches.
    for committed in [false, true] {
        persist_put(RENAME_JOURNAL, &tree_journal(new.as_bytes(), &saved)).unwrap();
        persist_put(b.as_bytes(), b"legacy").unwrap();
        if committed {
            persist_put(new.as_bytes(), &original).unwrap();
            persist_put(RENAME_JOURNAL, &tree_journal(old.as_bytes(), &[])).unwrap();
        }
        test_env::remount();
        assert_eq!(stored_value(new.as_bytes()).as_ref(), Some(if committed { &original } else { &saved }));
        assert_eq!(stored_value(old.as_bytes()).is_some(), !committed);
        assert_eq!(stored_value(a.as_bytes()).is_some(), !committed);
        assert_eq!(stored_value(b.as_bytes()).is_some(), committed);
        assert!(stored_value(RENAME_JOURNAL).is_none());
    }
}

/// What Strict commits of the browser's paged store (`FsCaps::makepad_store`) rely on: a file's
/// `fsync` and every name change below `/home` commit before they return, so a power cut right
/// after them keeps them all, and a folder's own `fsync` has nothing left to write.
#[test]
fn home_name_changes_are_durable_without_a_folder_barrier() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    let (dir, sub) = (home("Documents/db"), home("Documents/db/x"));
    let (staged, blob, stale) = (home("Documents/db/t.1"), home("Documents/db/b_1"), home("Documents/db/w.1"));
    unsafe {
        assert_eq!(mkdir(dir.as_ptr(), 0o700), 0);
        let fd = open(stale.as_ptr(), O_CREAT | O_RDWR, 0o600);
        assert_eq!(write(fd, b"old".as_ptr().cast(), 3), 3);
        assert_eq!(close(fd), 0);
        // Left open across the cut, as the store keeps its files: nothing is written back later.
        let fd = open(staged.as_ptr(), O_CREAT | O_RDWR, 0o600);
        assert_eq!(write(fd, b"payload".as_ptr().cast(), 7), 7);
        assert_eq!(fsync(fd), 0);
        assert_eq!(rename(staged.as_ptr(), blob.as_ptr()), 0);
        assert_eq!(unlink(stale.as_ptr()), 0);
        assert_eq!(mkdir(sub.as_ptr(), 0o700), 0);
    }
    test_env::remount();
    assert_eq!(read_all_via_c_api(blob.to_str().unwrap()).unwrap(), b"payload");
    let mut names = list_dir_via_c_api(dir.to_str().unwrap());
    names.sort();
    assert_eq!(names, [("b_1".to_string(), DT_REG), ("x".to_string(), DT_DIR)]);
    let fd = unsafe { open(dir.as_ptr(), 0, 0) };
    assert!(fd >= 0);
    assert_eq!((fsync(fd), close(fd)), (0, 0));
}

#[test]
fn home_attributes_links_and_legacy_records_survive_mount() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    let path = home("Downloads/archive");
    let link = home("Downloads/alias");
    let attr = c"user.makepad.quarantine";
    let data = b"origin\0referrer";
    persist_put(b"/cache/raw", b"MKPF\x01\0\0\0raw").unwrap();
    persist_put(home("Projects").as_bytes(), b"keep").unwrap();
    persist_put(path.as_bytes(), b"archive").unwrap();
    unsafe {
        assert_eq!(symlink(c"archive".as_ptr(), link.as_ptr()), 0);
        let fd = open(path.as_ptr(), O_RDWR, 0);
        assert_eq!(setxattr(link.as_ptr(), attr.as_ptr(), data.as_ptr().cast(), data.len(), 1), 0);
        assert_eq!(setxattr(path.as_ptr(), attr.as_ptr(), data.as_ptr().cast(), data.len(), 1), -1);
        assert_eq!(test_env::last_errno(), EEXIST);
        assert_eq!(pwrite64(fd, b"A".as_ptr().cast(), 1, 0), 1);
        assert_eq!(fchmod(fd, 0o600), 0);
        assert_eq!(close(fd), 0);
        test_env::remount();
        let mut st: Stat64 = core::mem::zeroed();
        assert_eq!(lstat64(link.as_ptr(), &mut st), 0);
        assert_eq!((st.mode, st.size), (0o120777, 7));
        assert_eq!(stat64(link.as_ptr(), &mut st), 0);
        assert_eq!((st.mode, st.size), (0o100600, 7));
        assert_eq!(read_all_via_c_api(link.to_str().unwrap()).unwrap(), b"Archive");
        let mut buf = [0u8; 64];
        assert_eq!(getxattr(path.as_ptr(), attr.as_ptr(), core::ptr::null_mut(), 0), data.len() as isize);
        assert_eq!(getxattr(path.as_ptr(), attr.as_ptr(), buf.as_mut_ptr().cast(), buf.len()), data.len() as isize);
        assert_eq!(&buf[..data.len()], data);
        let n = listxattr(path.as_ptr(), buf.as_mut_ptr().cast(), buf.len());
        assert_eq!(&buf[..n as usize], attr.to_bytes_with_nul());
        assert_eq!(removexattr(path.as_ptr(), attr.as_ptr()), 0);
        test_env::remount();
        assert_eq!(getxattr(path.as_ptr(), attr.as_ptr(), buf.as_mut_ptr().cast(), buf.len()), -1);
        assert_eq!(test_env::last_errno(), 61);
        assert_eq!(listxattr(path.as_ptr(), core::ptr::null_mut(), 0), 0);
    }
    assert_eq!(read_all_via_c_api("/cache/raw").unwrap(), b"MKPF\x01\0\0\0raw");
    assert_eq!(stored_value(home("Projects").as_bytes()).unwrap(), b"keep");
}

#[test]
fn home_statvfs_matches_store_bitmap() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(128);
    mount_home().unwrap();
    let free = test_env::with_store(|store| store.free_blocks());
    for path in [c"/home", c"/cache"] {
        let mut st: StatVfs = unsafe { core::mem::zeroed() };
        assert_eq!(unsafe { statvfs(path.as_ptr(), &mut st) }, 0);
        assert_eq!((st.bsize, st.frsize), (STORE_BLOCK_SIZE as u64, STORE_BLOCK_SIZE as u64));
        assert_eq!((st.blocks, st.bfree, st.bavail), (128, free, free));
    }
}

#[test]
fn implicit_cache_tree_move_keeps_raw_values() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    persist_put(b"/cache/old/part/key", b"raw").unwrap();
    persist_put(b"/cache/older/key", b"other").unwrap();
    assert_eq!(rename_persistent(b"/cache/old", b"/cache/new", true), Ok(()));
    assert_eq!(stored_value(b"/cache/new/part/key").as_deref(), Some(b"raw".as_slice()));
    assert!(stored_keys(b"/cache/old/").is_empty());
    assert_eq!(stored_value(b"/cache/older/key").unwrap(), b"other");
    assert_eq!(unsafe { rmdir(c"/cache/new".as_ptr()) }, -1);
    assert_eq!(test_env::last_errno(), ENOTEMPTY);
}

#[test]
fn persist_put_preserves_errno() {
    for raw in [ENOMEM, EINVAL, EFAULT, ENOSPC, ENAMETOOLONG, ENODEV] {
        test_env::PUT_ERRNO.with(|e| e.set(raw));
        assert_eq!(persist_put(b"/cache/test", b"bytes"), Err(if raw == ENODEV { EIO } else { raw }));
    }
}

#[test]
fn dev_usb_serial_and_block_nodes() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(makepad_os_core::store::STORE_MIN_BLOCKS as usize);
    *test_env::TEST_USB.lock().unwrap() = Some(test_env::UsbDevices {
        configs: Vec::new(),
        serial: Vec::new(), serial_timeout: 0, disk: core::array::from_fn(|i| (i % 251) as u8),
        protected: false, flushed: false, hangup: false,
    });
    let entries = list_dir_via_c_api("/dev");
    assert!(entries.contains(&("ttyUSB0".into(), DT_CHR)));
    assert!(entries.contains(&("ttyACM0".into(), DT_CHR)), "the loopback port must be listed as a character device");
    assert!(entries.contains(&("usb-blk0".into(), DT_BLK)), "the disk must be listed as a block device");
    assert!(entries.iter().any(|(name, _)| name == "null"), "/dev must still list null");
    let disk = c"/dev/usb-blk0".as_ptr();
    let mut st: Stat64 = unsafe { core::mem::zeroed() };
    let mut buf = [0u8; 6];
    unsafe {
        let missing = c"/dev/ttyACM1".as_ptr();
        assert_eq!(open(missing, O_CREAT | O_RDWR, 0), -1, "an absent port cannot become a RAM file");
        assert_eq!(test_env::last_errno(), ENOENT, "opening an absent port must set ENOENT");
        assert_eq!(stat64(missing, &mut st), -1, "stat must reject an absent port");
        assert_eq!(test_env::last_errno(), ENOENT, "stat of an absent port must set ENOENT");

        let serial = open(c"/dev/ttyACM0".as_ptr(), O_RDWR, 0);
        assert!(serial >= 0, "the loopback port must open");
        assert!(test_env::TEST_USB.lock().unwrap().as_ref().unwrap().configs.is_empty());
        assert_eq!(ioctl(serial, 0x540c, 0), 0);
        assert_eq!(open(c"/dev/ttyACM0".as_ptr(), O_RDWR, 0), -1);
        assert_eq!(test_env::last_errno(), 16);
        let mut term = [0u32; 11];
        assert_eq!(ioctl(serial, 0x802c_542a, term.as_mut_ptr() as usize), 0);
        term[0] = 4;
        term[2] |= 0o4200;
        term[9..].fill(921600);
        assert_eq!(ioctl(serial, 0x402c_542b, term.as_ptr() as usize), 0);
        for (request, mask) in [(0x5416, 2u32), (0x5416, 4), (0x5417, 2)] {
            assert_eq!(ioctl(serial, request, &mask as *const u32 as usize), 0);
        }
        term[9] = 0;
        assert_eq!(ioctl(serial, 0x402c_542b, term.as_ptr() as usize), -1);
        assert_eq!(test_env::last_errno(), EINVAL);
        assert_eq!(ioctl(serial, 0x802c_542a, term.as_mut_ptr() as usize), 0);
        assert_eq!(term[9], 921600, "failed update leaves prior baud in place");
        {
            let state = test_env::TEST_USB.lock().unwrap();
            let settings = &state.as_ref().unwrap().configs;
            assert_eq!((settings[0].baud, settings[0].data_bits, settings[0].what), (921600, 8, 1));
            assert_eq!(settings.iter().map(|s| s.control).collect::<Vec<_>>(), [0, 1, 3, 2]);
        }
        assert_eq!(ioctl(serial, 0x540d, 0), 0);
        let another = open(c"/dev/ttyACM0".as_ptr(), O_RDWR, 0);
        assert!(another >= 0);
        assert_eq!(close(another), 0);
        let bridge = c"/dev/ttyUSB0".as_ptr();
        for _ in 0..2 {
            let fd = open(bridge, O_RDWR, 0);
            assert!(fd >= 0);
            assert_eq!(open(bridge, O_RDWR, 0), -1);
            assert_eq!(test_env::last_errno(), 16);
            assert_eq!(write(fd, b"x".as_ptr().cast(), 1), -1, "a new open must configure its own line");
            assert_eq!(test_env::last_errno(), EPERM);
            assert_eq!(ioctl(fd, 0x402c_542b, term.as_ptr() as usize), 0);
            assert_eq!(write(fd, b"x".as_ptr().cast(), 1), 1);
            assert_eq!(close(fd), 0);
        }
        assert_eq!(fstat64(serial, &mut st), 0, "the open port must support fstat");
        assert_eq!((st.mode, st.size), (S_IFCHR, 0), "the port must be a zero-length character device");
        assert_eq!(lseek64(serial, 0, 0), -1, "a port must reject seeks");
        assert_eq!(test_env::last_errno(), ESPIPE, "seeking the port must set ESPIPE");
        let mut pfd = PollFd { fd: serial, events: POLLIN, revents: 0 };
        assert_eq!(poll(&mut pfd, 1, 0), 0, "an empty, writable port must not poll readable");
        let start = (pal().monotonic_ns)();
        assert_eq!(poll(&mut pfd, 1, 75), 0, "a read-only poll on an empty port must time out");
        assert_eq!((pal().monotonic_ns)() - start, 75_000_000, "serial poll must respect its deadline");
        assert_eq!(write(serial, b"USB".as_ptr().cast(), 3), 3, "the loopback port must accept three bytes");
        assert_eq!(poll(&mut pfd, 1, 0), 1, "queued serial data must wake a reader");
        assert_eq!(pfd.revents, POLLIN, "poll must return only the requested readiness");
        assert_eq!(read(serial, buf.as_mut_ptr().cast(), buf.len()), 3, "blocking read must return the queued byte count");
        assert_eq!(test_env::TEST_USB.lock().unwrap().as_ref().unwrap().serial_timeout, -1, "blocking reads must wait without a deadline");
        assert_eq!(&buf[..3], b"USB", "serial data must loop back intact");
        assert_eq!(fcntl(serial, 4, O_NONBLOCK as usize), 0, "the port must accept F_SETFL");
        assert_eq!(read(serial, buf.as_mut_ptr().cast(), 1), -1, "an empty nonblocking read must fail");
        assert_eq!(test_env::last_errno(), EAGAIN, "an empty nonblocking read must set EAGAIN");
        test_env::TEST_USB.lock().unwrap().as_mut().unwrap().hangup = true;
        assert_eq!(poll(&mut pfd, 1, 0), 1, "hangup must wake a reader");
        assert_eq!(pfd.revents, 0x10, "hangup must report POLLHUP");
        assert_eq!(read(serial, buf.as_mut_ptr().cast(), 1), 0, "a drained, hung-up port must return EOF");
        assert_eq!(close(serial), 0, "the port must close");

        assert_eq!(stat64(disk, &mut st), 0, "the disk must support path stat");
        assert_eq!((st.mode & 0o170000, st.size), (S_IFBLK, 8192), "stat must report a 16-sector block device");
        let reader = open(disk, 0, 0);
        assert!(reader >= 0, "the disk must open read-only");
        assert_eq!(lseek64(reader, 510, 0), 510, "the disk must seek to an unaligned byte");
        assert_eq!(read(reader, buf.as_mut_ptr().cast(), 6), 6, "a read must span both sectors");
        assert_eq!(buf, [8, 9, 10, 11, 12, 13], "unaligned bytes must match the disk at 510");
        assert_eq!(lseek64(reader, -2, 2), 8190, "SEEK_END must use the disk's byte size");
        assert_eq!(read(reader, buf.as_mut_ptr().cast(), 6), 2, "a read crossing the disk end must be short");
        assert_eq!(read(reader, buf.as_mut_ptr().cast(), 6), 0, "a read at the disk end must return EOF");
        assert_eq!(open(disk, O_RDWR, 0), -1, "a write open must opt in with O_EXCL");
        assert_eq!(test_env::last_errno(), EROFS, "a write open without opt-in must set EROFS");
        let writer = open(disk, O_RDWR | O_EXCL, 0);
        assert!(writer >= 0, "O_EXCL must allow writes on an unprotected disk");
        assert_eq!(pwrite64(writer, b"abc".as_ptr().cast(), 3, 511), 3, "a partial write must span both sectors");
        assert_eq!(pread64(reader, buf.as_mut_ptr().cast(), 6, 510), 6, "the other descriptor must see both changed sectors");
        assert_eq!(&buf, b"\x08abc\x0c\x0d", "the write must preserve bytes on both sides");
        assert_eq!(lseek64(writer, 0, 1), 0, "pwrite must preserve the descriptor's position");
        assert_eq!(fsync(writer), 0, "an opted-in writer must be able to flush the disk");
        assert!(test_env::TEST_USB.lock().unwrap().as_ref().unwrap().flushed, "fsync must reach the device cache");
        test_env::TEST_USB.lock().unwrap().as_mut().unwrap().protected = true;
        assert_eq!(open(disk, O_RDWR | O_EXCL, 0), -1, "O_EXCL must respect write protection");
        assert_eq!(test_env::last_errno(), EROFS, "a write-protected disk must set EROFS");
        *test_env::TEST_USB.lock().unwrap() = None;
        assert_eq!(pread64(reader, buf.as_mut_ptr().cast(), 1, 0), -1, "an unplugged disk must reject I/O on an open fd");
        assert_eq!(test_env::last_errno(), ENODEV, "a stale disk fd must propagate ENODEV");
        assert_eq!(close(writer), 0, "the writer must close after unplug");
        assert_eq!(close(reader), 0, "the reader must close after unplug");
    }
}

#[test]
fn fs_store_git_cache_readers_survive_replacement_and_eviction() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    let cache = Lock::new(ObjectLruCache::new(16));
    let first = cache_git_object(&cache, [0; 20], 3, true, &[0]);
    let replaced = cache_git_object(&cache, [0; 20], 3, true, &[0]);
    assert_eq!(Arc::strong_count(&first), 1);
    assert!(Arc::ptr_eq(&cache.lock().get(&[0; 20]).unwrap().data, &replaced));
    for i in 1..=16 {
        cache_git_object(&cache, [i; 20], 3, true, &[i]);
    }
    assert!(cache.lock().get(&[0; 20]).is_none());
    // One copy per OID, and an unchecked delta base never displaces a checked object.
    cache_git_object(&cache, [16; 20], 3, false, &[99]);
    let kept = cache.lock().get(&[16; 20]).unwrap();
    assert!(kept.verified);
    assert_eq!(&*kept.data, &[16]);
    assert_eq!(cache.lock().used_bytes, 16);
    assert_eq!(Arc::strong_count(&replaced), 1);
    assert_eq!(&*first, &[0]);
    assert_eq!(&*replaced, &[0]);
}

#[test]
fn fs_store_git_mount_reads_src_and_std_without_mkpstd() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);

    let std_core_src = b"#![no_std]\npub mod option;\npub fn std_core_marker() -> u32 { 0xCAFE }\n";
    let kernel_main_src = b"#![no_std]\n// MakepadOS kernel entry\npub extern \"C\" fn _start() -> ! { loop {} }\n";
    let core_store_src = b"pub const STORE_MAGIC: [u8; 8] = *b\"MKPSTR01\";\n";

    let (commit1, tree1, objs1) = make_git_commit(
        &[
            ("libs/relax/compiler/std/core/src/lib.rs", std_core_src),
            ("os/kernel/src/main.rs", kernel_main_src),
            ("os/core/src/store.rs", core_store_src),
        ],
        None,
        "initial sparse git pack",
    );
    let built = build_pack_and_index(&objs1, PackBuildOptions::default()).unwrap();

    // Install ONLY MKPGIT01 — ZERO MKPSTD01!
    let (start_lba, pack_off, _) = install_pack_extent(
        STORE_EXTENT_ID_GIT_PACK,
        commit1,
        tree1,
        GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD,
        &built.pack,
        &built.idx,
    );
    assert!(std_bundle().is_none(), "MKPSTD01 must be completely absent");
    assert!(git_mount_has_std());

    // 1. Read /std/core/src/lib.rs (aliased from /src/libs/relax/compiler/std/...) and
    //    /src/os/kernel/src/main.rs.
    assert_eq!(read_all_via_c_api("/std/core/src/lib.rs"), Ok(std_core_src.to_vec()));
    assert_eq!(read_all_via_c_api("/src/os/kernel/src/main.rs"), Ok(kernel_main_src.to_vec()));
    assert_eq!(read_all_via_c_api("/src/os/core/src/store.rs"), Ok(core_store_src.to_vec()));

    // 2. Verify stat64 on both /std and /src files and directories.
    let mut st = unsafe { core::mem::zeroed::<Stat64>() };
    let c_std = CString::new("/std/core/src/lib.rs").unwrap();
    assert_eq!(unsafe { stat64(c_std.as_ptr(), &mut st) }, 0);
    assert_eq!(st.size as usize, std_core_src.len());
    assert_eq!(st.mode, S_IFREG_READ_ONLY);

    let c_kern = CString::new("/src/os/kernel/src/main.rs").unwrap();
    assert_eq!(unsafe { stat64(c_kern.as_ptr(), &mut st) }, 0);
    assert_eq!(st.size as usize, kernel_main_src.len());

    let c_dir = CString::new("/std/core/src").unwrap();
    assert_eq!(unsafe { stat64(c_dir.as_ptr(), &mut st) }, 0);
    assert_eq!(st.mode, S_IFDIR);

    // 3. Verify pread64 random-access slice reads and lseek64.
    let fd = unsafe { open(c_kern.as_ptr(), 0, 0) };
    assert!(fd >= 0);
    let mut slice = [0u8; 16];
    let got = unsafe { pread64(fd, slice.as_mut_ptr() as *mut c_void, slice.len(), 14) };
    assert_eq!(got, 16);
    assert_eq!(&slice, &kernel_main_src[14..30]);
    assert_eq!(lseek64(fd, 0, 2) as usize, kernel_main_src.len());
    close(fd);

    // 4. Verify readdir64 on /, /src, /std, and nested directories.
    let root_ents = list_dir_via_c_api("/");
    assert!(root_ents.iter().any(|(n, k)| n == "src" && *k == DT_DIR));
    assert!(root_ents.iter().any(|(n, k)| n == "std" && *k == DT_DIR));
    let std_ents = list_dir_via_c_api("/std/core/src");
    assert_eq!(std_ents, vec![("lib.rs".to_string(), DT_REG)]);
    let kern_ents = list_dir_via_c_api("/src/os/kernel/src");
    assert_eq!(kern_ents, vec![("main.rs".to_string(), DT_REG)]);

    // 5. An unchecked cache entry (a delta base) is checked before it is served as a file: a
    //    wrong one is read again from the pack, a right one is marked checked.
    let mount = git_mount(&GIT_MOUNT).unwrap();
    let entry_idx = mount.find_entry("os/kernel/src/main.rs").unwrap();
    let oid = mount.entries[entry_idx].oid;
    for unchecked in [&b"not the blob"[..], &kernel_main_src[..]] {
        mount.objects.lock().map.clear();
        mount.objects.lock().used_bytes = 0;
        mount.objects.lock().insert(oid, CachedObject { kind: 3, verified: false, data: Arc::from(unchecked) });
        assert_eq!(read_all_via_c_api("/src/os/kernel/src/main.rs"), Ok(kernel_main_src.to_vec()));
        assert!(mount.objects.lock().get(&oid).unwrap().verified);
    }

    // 6. Tamper with a packed blob's bytes on disk, empty the caches, and verify OID
    //    verification returns EIO!
    let blob_pack_off = mount.entries[entry_idx].pack_off;
    // Flip a byte inside the compressed blob payload (after the 2-byte header + 2-byte zlib hdr).
    let disk_byte = start_lba as usize * STORE_BLOCK_SIZE + pack_off as usize + blob_pack_off as usize + 6;
    test_env::tamper_disk_byte(disk_byte);
    mount.objects.lock().map.clear();
    mount.objects.lock().used_bytes = 0;
    // The mount keeps the pack bytes it read and checked before; inflated again, they still
    // hash to the blob's OID.
    assert_eq!(read_all_via_c_api("/src/os/kernel/src/main.rs"), Ok(kernel_main_src.to_vec()));
    // Clear both caches so the next open re-reads from the block device and checks SHA-1 / zlib.
    mount.objects.lock().map.clear();
    mount.objects.lock().used_bytes = 0;
    mount.chunks.lock().clear();

    assert_eq!(
        read_all_via_c_api("/src/os/kernel/src/main.rs"),
        Err(EIO),
        "tampered blob must be caught by inflate/SHA-1 verification and return EIO"
    );
    assert_eq!(mount.chunks.lock().used_bytes, 0, "the damaged bytes are not kept");
}

/// Everything a program can see below `path`: each entry's type, `stat` and bytes.
fn std_tree(path: &str, out: &mut Vec<(String, u8, u32, u64, u64, i64, Vec<u8>)>) {
    for (name, kind) in list_dir_via_c_api(path) {
        let child = format!("{path}/{name}");
        let c = CString::new(child.as_str()).unwrap();
        let mut st = unsafe { core::mem::zeroed::<Stat64>() };
        assert_eq!(unsafe { stat64(c.as_ptr(), &mut st) }, 0, "{child}");
        let bytes = if kind == DT_DIR { Vec::new() } else { read_all_via_c_api(&child).unwrap() };
        out.push((child.clone(), kind, st.mode as u32, st.size as u64, st.ino as u64, st.mtime[0], bytes));
        if kind == DT_DIR { std_tree(&child, out); }
    }
}

#[test]
fn std_reads_identically_from_mkpgit01_and_mkpstd01() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    // In the bundle's order: sorted by path.
    let files: [(&str, &[u8]); 4] = [
        ("alloc/src/lib.rs", b"#![no_std]\npub mod vec;\n"),
        ("core/src/lib.rs", b"#![no_std]\npub mod option;\n"),
        ("core/src/option.rs", b"pub enum Option<T> { None, Some(T) }\n"),
        ("core/src/option/tests.rs", b""),
    ];
    let install_bundle = || {
        let bundle: Vec<(&[u8], &[u8])> = files.iter().map(|&(path, data)| (path.as_bytes(), data)).collect();
        let total = bundle_len(bundle.iter().map(|(path, data)| (path.len(), data.len())));
        let mut image = vec![0u8; total.next_multiple_of(STORE_BLOCK_SIZE)];
        assert_eq!(bundle_encode(&bundle, &mut image).unwrap(), total);
        test_env::with_store(|store| {
            let extent = store.alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, total as u64, false, EXTENT_KIND_STD_BUNDLE).unwrap();
            store.write_extent(&extent, 0, &image).unwrap();
            store.flush().unwrap();
        });
    };
    let paths: Vec<String> = files.iter().map(|(path, _)| format!("{STD_IN_GIT_PREFIX}/{path}")).collect();
    let in_git: Vec<(&str, &[u8])> = paths.iter().zip(&files).map(|(path, &(_, data))| (path.as_str(), data)).collect();
    let (commit, tree, objects) = make_git_commit(&in_git, None, "std");
    let built = build_pack_and_index(&objects, PackBuildOptions::default()).unwrap();
    let install_pack = || {
        install_pack_extent(STORE_EXTENT_ID_GIT_PACK, commit, tree,
            GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD, &built.pack, &built.idx);
    };
    // The image as the programs see it, and whether the bundle was ever looked for.
    let observe = |bundle: bool, pack: bool| {
        test_env::install_fresh_store(256);
        if bundle { install_bundle(); }
        if pack { install_pack(); }
        assert!(list_dir_via_c_api("/").iter().any(|(name, kind)| name == "std" && *kind == DT_DIR));
        let mut seen = Vec::new();
        std_tree("/std", &mut seen);
        for (path, flags, errno) in [("/std/core/src/lib.rs", 1, EROFS), ("/std/core/src/new.rs", O_CREAT | 1, EROFS), ("/std/core/src/new.rs", 0, ENOENT)] {
            let c = CString::new(path).unwrap();
            assert_eq!(unsafe { open(c.as_ptr(), flags, 0o644) }, -1, "{path}");
            assert_eq!(test_env::last_errno(), errno, "{path}");
        }
        (seen, unsafe { *STD_ONCE.get() != 0 })
    };
    let (bundled, looked) = observe(true, false);
    assert!(looked);
    let read: StdBTreeMap<&str, &[u8]> = bundled.iter().filter(|e| e.1 == DT_REG).map(|e| (e.0.strip_prefix("/std/").unwrap(), e.6.as_slice())).collect();
    assert_eq!(read, StdBTreeMap::from(files));
    // Without a bundle, and beside one (an image built before): the same tree, and the bundle
    // is never read into RAM.
    for (with_bundle, label) in [(false, "MKPGIT01 alone"), (true, "MKPGIT01 beside MKPSTD01")] {
        let (from_git, looked) = observe(with_bundle, true);
        assert_eq!(from_git, bundled, "{label}");
        assert!(!looked, "{label}");
    }
}

#[test]
fn fs_store_optional_commercial_git_mount() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);

    let (base_head, base_tree, base_objects) =
        make_git_commit(&[("apps/wm/Cargo.toml", b"wm")], None, "base");
    let (head, tree, objects) =
        make_git_commit(&[("dso/src/main.rs", b"packed")], None, "commercial");
    let base = build_pack_and_index(&base_objects, PackBuildOptions::default()).unwrap();
    let commercial = build_pack_and_index(&objects, PackBuildOptions::default()).unwrap();
    install_pack_extent(
        STORE_EXTENT_ID_GIT_PACK, base_head, base_tree, GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD,
        &base.pack, &base.idx,
    );
    let (lba, _, _) = install_pack_extent(
        STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, head, tree, GIT_EXTENT_FLAG_SPARSE_TREE,
        &commercial.pack, &commercial.idx,
    );
    test_env::with_store(|store| store.put_kv(GIT_HEAD_KEY, base_head.to_hex().as_bytes()).unwrap());

    assert_eq!(git_commercial_head_oid(), Some(*head.as_bytes()));
    assert_eq!(git_commercial_tree_oid(), Some(*tree.as_bytes()));
    assert_eq!(git_head_oid(), Some(*base_head.as_bytes()));
    assert_eq!(git_tree_oid(), Some(*base_tree.as_bytes()));
    assert!(!git_mount_has_std(), "the flag alone cannot establish a mounted /std");
    assert_eq!(read_all_via_c_api("/src/apps/wm/Cargo.toml").unwrap(), b"wm");
    assert_eq!(list_dir_via_c_api("/src/apps"), [("commercial".into(), DT_DIR), ("wm".into(), DT_DIR)]);
    assert_eq!(list_dir_via_c_api("/src/apps/commercial"), [("dso".into(), DT_DIR)]);
    assert_eq!(list_dir_via_c_api("/src/apps/commercial/dso/src"), [("main.rs".into(), DT_REG)]);

    let file = "/src/apps/commercial/dso/src/main.rs";
    assert_eq!(read_all_via_c_api(file).unwrap(), b"packed");
    test_env::with_store(|store| store.put_kv(b"/overlay/src/apps/commercial/dso/src/main.rs", b"edited").unwrap());
    assert_eq!(read_all_via_c_api(file).unwrap(), b"edited");
    assert_eq!(unsafe { unlink(CString::new(file).unwrap().as_ptr()) }, 0);
    invalidate_ram_path(file);
    assert_eq!(read_all_via_c_api(file), Err(ENOENT));
    assert!(list_dir_via_c_api("/src/apps/commercial/dso/src").is_empty());

    let (apps, tree, objects) = make_git_commit(&[("msh/src/lib.rs", b"shell")], None, "apps");
    let pack = build_pack_and_index(&objects, PackBuildOptions::default()).unwrap();
    install_pack_extent(STORE_EXTENT_ID_GIT_PACK_APPS, apps, tree, GIT_EXTENT_FLAG_SPARSE_TREE, &pack.pack, &pack.idx);
    reload_git_mount().unwrap();
    assert_eq!(base_git("apps").unwrap().head_commit, *apps.as_bytes());
    assert_eq!(base_git("commercial").unwrap().head_commit, *head.as_bytes());
    assert_eq!(read_all_via_c_api("/src/apps/apps/msh/src/lib.rs").unwrap(), b"shell");
    assert_eq!(list_dir_via_c_api("/src/apps/apps"), [("msh".into(), DT_DIR)]);
    assert_eq!(list_dir_via_c_api("/src/apps"), [("apps".into(), DT_DIR), ("commercial".into(), DT_DIR), ("wm".into(), DT_DIR)]);
    assert!(lookup(b"/src/apps/apps2/msh/src/lib.rs").is_none());
    test_env::with_store(|store| store.free_extent(STORE_EXTENT_ID_GIT_PACK_APPS).unwrap());

    // A damaged commercial header must clear the old mount and leave the base readable.
    test_env::tamper_disk_byte(lba as usize * STORE_BLOCK_SIZE);
    reload_git_mount().unwrap();
    assert_eq!(git_commercial_head_oid(), None);
    assert!(base_git("apps").is_none());
    assert_eq!(read_all_via_c_api("/src/apps/wm/Cargo.toml").unwrap(), b"wm");

    test_env::with_store(|store| store.free_extent(STORE_EXTENT_ID_GIT_PACK_COMMERCIAL).unwrap());
    reload_git_mount().unwrap();
    assert_eq!(git_commercial_head_oid(), None);
    assert_eq!(git_commercial_tree_oid(), None);
    assert!(lookup(b"/src/apps/commercial").is_none());
    assert_eq!(list_dir_via_c_api("/src/apps"), [("wm".into(), DT_DIR)]);
}

#[test]
fn src_lookup_makes_no_store_calls_with_empty_overlay() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    install_mirror_test_tree();
    let _ = mirror();
    let before = test_env::store_counts();
    assert!(matches!(lookup(b"/src/a.rs"), Some(Found::GitBlob(..))));
    assert!(matches!(lookup(b"/src/sub"), Some(Found::Dir)));
    assert!(lookup(b"/src/missing").is_none());
    let after = test_env::store_counts();
    assert_eq!((after.gets, after.lists), (before.gets, before.lists));
}

fn install_mirror_test_tree() {
    test_env::install_fresh_store(64);
    let (commit, tree, objects) = make_git_commit(&[("a.rs", b"a"), ("sub/b.rs", b"b")], None, "mirror");
    let pack = build_pack_and_index(&objects, PackBuildOptions::default()).unwrap();
    install_pack_extent(STORE_EXTENT_ID_GIT_PACK, commit, tree, GIT_EXTENT_FLAG_SPARSE_TREE, &pack.pack, &pack.idx);
    reload_git_mount().unwrap();
}

#[test]
fn overlay_put_visible_after_seq_bump() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    install_mirror_test_tree();
    let old = mirror();
    persist_put(b"/overlay/src/a.rs", b"edited").unwrap();
    assert!(mirror().seq > old.seq);
    assert!(!old.has(b"/overlay/src/a.rs"));
    assert_eq!(read_all_via_c_api("/src/a.rs").unwrap(), b"edited");
}

#[test]
fn deleted_tombstone_hides_git_file() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    install_mirror_test_tree();
    assert!(lookup(b"/src/a.rs").is_some());
    persist_put(b"/overlay/deleted/a.rs", b"").unwrap();
    test_env::LIST_ERRNO.set(EIO);
    assert!(lookup(b"/src/a.rs").is_none(), "a failed overlay list must still respect the tombstone");
    assert!(lookup(b"/src/a.rs").is_none());
    assert_eq!(list_dir_via_c_api("/src"), [("sub".into(), DT_DIR)]);
    persist_delete(b"/overlay/deleted/a.rs").unwrap();
    assert!(matches!(lookup(b"/src/a.rs"), Some(Found::GitBlob(..))));
}

#[test]
fn list_dir_src_has_no_per_entry_stats() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    install_mirror_test_tree();
    persist_put(b"/overlay/deleted/a.rs", b"").unwrap();
    persist_put(b"/overlay/src/new.rs", b"overlay").unwrap();
    persist_put(b"/src/raw.rs", b"raw").unwrap();
    let _ = mirror();
    let before = test_env::store_counts();
    assert_eq!(list_dir_via_c_api("/src"), [("new.rs".into(), DT_REG), ("raw.rs".into(), DT_REG), ("sub".into(), DT_DIR)]);
    let after = test_env::store_counts();
    assert_eq!((after.gets, after.lists), (before.gets, before.lists));
}

#[test]
fn external_commit_invalidates_mirror() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    assert!(lookup(b"/src/sub/new").is_none());
    test_env::with_store(|s| s.put_kv(b"/src/sub/new", b"external").unwrap());
    assert!(matches!(lookup(b"/src/sub"), Some(Found::Dir)));
    assert!(matches!(lookup(b"/src/sub/new"), Some(Found::Stored(8))));
    // The overlay enumeration sees the old generation. Commit its tombstone
    // before the /src/ enumeration so only a retried snapshot can see it.
    test_env::with_store(|s| s.put_kv(b"/src/other", b"").unwrap());
    test_env::BEFORE_SRC_LIST.set(Some(|| {
        test_env::with_store(|s| s.put_kv(b"/overlay/deleted/sub/new", b"").unwrap());
    }));
    assert!(lookup(b"/src/sub/new").is_none(), "published a snapshot assembled across a commit");
}

#[test]
fn fs_store_git_overlay_precedence_and_reload() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);

    let foo_v1 = b"pub const FOO: u32 = 1;\n";
    let bar_v1: Vec<u8> = (0..120)
        .map(|i| format!("pub fn bar_step_{i:03}() -> u32 {{ {i} }}\n"))
        .collect::<String>()
        .into_bytes();
    let std_v1 = b"pub mod core_v1;\n";

    let (commit1, tree1, objs1) = make_git_commit(
        &[
            ("foo.rs", foo_v1),
            ("bar.rs", &bar_v1),
            ("libs/relax/compiler/std/core/src/lib.rs", std_v1),
        ],
        None,
        "commit 1",
    );
    let built1 = build_pack_and_index(&objs1, PackBuildOptions::default()).unwrap();
    install_pack_extent(
        STORE_EXTENT_ID_GIT_PACK,
        commit1,
        tree1,
        GIT_EXTENT_FLAG_SPARSE_TREE | GIT_EXTENT_FLAG_CONTAINS_STD,
        &built1.pack,
        &built1.idx,
    );
    test_env::with_store(|store| {
        store.put_kv(b"/git/HEAD", b"ref: refs/heads/main\n").unwrap();
        store.put_kv(b"/git/refs/heads/main", format!("{}\n", commit1.to_hex()).as_bytes()).unwrap();
    });

    let status1 = reload_git_mount().unwrap();
    assert_eq!(status1.head_commit, *commit1.as_bytes());
    assert_eq!(status1.pack_count, 1);

    // 1. Open an FD on `/src/bar.rs` at commit #1 and keep it open across reload!
    let c_bar = CString::new("/src/bar.rs").unwrap();
    let fd_bar_v1 = unsafe { open(c_bar.as_ptr(), 0, 0) };
    assert!(fd_bar_v1 >= 0);

    // 2. Write a local edit to `/src/foo.rs` (must land in persistent `/overlay/src/foo.rs`!).
    let local_foo = b"pub const FOO: u32 = 999; // local override\n";
    let c_foo = CString::new("/src/foo.rs").unwrap();
    let fd_foo_w = unsafe { open(c_foo.as_ptr(), O_RDWR | O_CREAT | O_TRUNC, 0o644) };
    assert!(fd_foo_w >= 0);
    assert_eq!(
        unsafe { write(fd_foo_w, local_foo.as_ptr() as *const c_void, local_foo.len()) } as usize,
        local_foo.len()
    );
    assert_eq!(close(fd_foo_w), 0);
    assert_eq!(
        stored_value(b"/overlay/src/foo.rs"),
        Some(local_foo.to_vec()),
        "local /src edit must persist under /overlay/src/<rel>"
    );

    // 3. Build commit #2 where `foo.rs` and `bar.rs` change and `baz.rs` is added, using a
    //    TRUE thin REF_DELTA entry for `bar.rs` referencing commit #1's base blob!
    let foo_v2 = b"pub const FOO: u32 = 2;\n";
    let mut bar_v2 = bar_v1.clone();
    bar_v2.extend_from_slice(b"pub fn bar_step_new() -> u32 { 2026 }\n");
    let baz_v2 = b"pub const BAZ: &str = \"added in commit 2\";\n";

    let (commit2, tree2, objs2) = make_git_commit(
        &[
            ("foo.rs", foo_v2),
            ("bar.rs", &bar_v2),
            ("baz.rs", baz_v2),
            ("libs/relax/compiler/std/core/src/lib.rs", std_v1),
        ],
        Some(commit1),
        "commit 2",
    );

    // Build a thin pack for commit #2 where bar_v2 is stored as REF_DELTA against bar_v1!
    let bar_v1_oid = makepad_git::oid::hash_object("blob", &bar_v1);
    let bar_v2_oid = makepad_git::oid::hash_object("blob", &bar_v2);
    let delta_bar = make_delta_bytes(&bar_v1, &bar_v2).expect("bar delta");
    let mut thin_entries = Vec::new();
    for o in &objs2 {
        let oid = makepad_git::oid::hash_object(o.kind.as_str(), &o.data);
        if oid == bar_v2_oid {
            thin_entries.push(makepad_git::test_support::PackEntry::RefDelta {
                kind: ObjectKind::Blob,
                base: bar_v1_oid,
                delta: delta_bar.clone(),
                result: bar_v2.clone(),
            });
        } else if o.data != std_v1 {
            thin_entries.push(makepad_git::test_support::PackEntry::Full(o.kind, o.data.clone()));
        }
    }
    let (thin_pack, _) = makepad_git::test_support::build_pack_bytes(&thin_entries);
    let base_map: StdBTreeMap<ObjectId, (ObjectKind, Vec<u8>)> = objs1
        .iter()
        .map(|o| (makepad_git::oid::hash_object(o.kind.as_str(), &o.data), (o.kind, o.data.clone())))
        .collect();
    let verified = verify_and_index_thin_pack(&thin_pack, |oid| base_map.get(oid).cloned()).unwrap();
    assert!(verified.is_thin, "overlay pack must be a thin REF_DELTA pack");
    let _ = build_pack_index_v2; // keep import clean

    // 4. Crash-consistency test: write overlay extent FIRST (before manifest commit);
    //    reloading before manifest/ref commit must keep commit #1 completely intact!
    let ov_ext_id = git_delta_extent_id(1).unwrap();
    let (_, _, ov_idx_off) = install_pack_extent(
        ov_ext_id,
        commit2,
        tree2,
        GIT_EXTENT_FLAG_THIN_OVERLAY,
        &verified.pack,
        &verified.idx,
    );
    let pre_manifest_status = reload_git_mount().unwrap();
    assert_eq!(pre_manifest_status.head_commit, *commit1.as_bytes());
    assert_eq!(pre_manifest_status.pack_count, 1);

    // 5. Now commit `/git/packs/manifest.bin` (CoW), then `/git/refs/heads/main` (CoW),
    //    and call `reload_git_mount()`.
    let ov_rec = OverlayPackEntry {
        extent_id: ov_ext_id,
        pack_sha1: verified.pack_sha1,
        _pad0: [0; 4],
        pack_len: verified.pack.len() as u64,
        idx_offset: ov_idx_off,
        idx_len: verified.idx.len() as u64,
        obj_count: verified.object_count,
        flags: GIT_EXTENT_FLAG_THIN_OVERLAY,
    };
    let mut manifest_buf = vec![0u8; overlay_manifest_len(1)];
    encode_overlay_manifest(&[ov_rec], &mut manifest_buf).unwrap();
    test_env::with_store(|store| {
        store.put_kv(GIT_MANIFEST_KEY, &manifest_buf).unwrap();
        store.put_kv(b"/git/refs/heads/main", format!("{}\n", commit2.to_hex()).as_bytes()).unwrap();
    });

    let status2 = reload_git_mount().unwrap();
    assert_eq!(status2.head_commit, *commit2.as_bytes());
    assert_eq!(status2.pack_count, 2);
    assert!(status2.changed_paths.contains(&"bar.rs".to_string()));
    assert!(status2.changed_paths.contains(&"baz.rs".to_string()));
    assert!(status2.changed_paths.contains(&"foo.rs".to_string()));

    // 6. Unmodified `/src/bar.rs` (resolved via cross-pack REF_DELTA!) and new `/src/baz.rs`
    //    advance to commit #2; `/src/foo.rs` retains local overlay precedence!
    static INSERTS: AtomicU64 = AtomicU64::new(0);
    set_git_cache_scope(|insert| {
        let data = insert();
        assert_eq!(Arc::strong_count(&data), 2, "the cache must own its copy before leaving the scope");
        INSERTS.fetch_add(1, Ordering::Relaxed);
        data
    });
    assert_eq!(read_all_via_c_api("/src/bar.rs"), Ok(bar_v2.clone()));
    // The reload's tree walk read only the overlay pack: the base pack's chunk is new too.
    assert_eq!(INSERTS.load(Ordering::Relaxed), 3, "the base pack's chunk, the delta base and the blob must be retained");
    assert_eq!(read_all_via_c_api("/src/bar.rs"), Ok(bar_v2.clone()));
    *GIT_CACHE_SCOPE.lock() = None;
    assert_eq!(INSERTS.load(Ordering::Relaxed), 3, "a hit needs no allocation scope");
    assert_eq!(read_all_via_c_api("/src/baz.rs"), Ok(baz_v2.to_vec()));
    assert_eq!(read_all_via_c_api("/src/foo.rs"), Ok(local_foo.to_vec()));

    // Even after dropping RAM cache, persistent `/overlay/src/foo.rs` still takes precedence!
    invalidate_ram_path("/src/foo.rs");
    assert_eq!(read_all_via_c_api("/src/foo.rs"), Ok(local_foo.to_vec()));

    // 7. Already-open FD from commit #1 (`fd_bar_v1`) MUST still read commit #1 consistently!
    let mut v1_read = vec![0u8; bar_v1.len() + 64];
    let got = unsafe { pread64(fd_bar_v1, v1_read.as_mut_ptr() as *mut c_void, v1_read.len(), 0) };
    assert_eq!(got as usize, bar_v1.len());
    assert_eq!(&v1_read[..bar_v1.len()], bar_v1.as_slice());
    close(fd_bar_v1);

    // 8. Verify git_head_oid, git_tree_oid, overlay_diff_sha256 and their C-ABI exports.
    assert_eq!(git_head_oid(), Some(*commit2.as_bytes()));
    assert_eq!(git_tree_oid(), Some(*tree2.as_bytes()));
    let mut head_out = [0u8; 20];
    let mut tree_out = [0u8; 20];
    let mut ov_out = [0u8; 32];
    assert_eq!(unsafe { makepad_os_git_head_oid(head_out.as_mut_ptr()) }, 0);
    assert_eq!(unsafe { makepad_os_git_tree_oid(tree_out.as_mut_ptr()) }, 0);
    assert_eq!(unsafe { makepad_os_overlay_digest(ov_out.as_mut_ptr()) }, 0);
    assert_eq!(head_out, *commit2.as_bytes());
    assert_eq!(tree_out, *tree2.as_bytes());
    let d_with_overlay = overlay_diff_sha256();
    assert_eq!(ov_out, d_with_overlay);

    // Deleting `/src/bar.rs` records `/overlay/deleted/bar.rs` and changes `overlay_diff_sha256`.
    let c_bar = CString::new("/src/bar.rs").unwrap();
    assert_eq!(unsafe { unlink(c_bar.as_ptr()) }, 0);
    let d_after_del = overlay_diff_sha256();
    assert_ne!(d_after_del, d_with_overlay, "overlay deletion must change overlay_diff_sha256");
}

#[test]
fn fs_store_readonly_cache_open_no_ram_leak() {
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    // 24 MiB store (6144 x 4 KiB blocks) so we can store 20 MiB of `/cache/*` payloads.
    test_env::install_fresh_store(6144);

    // Verify store_free_bytes reports total == 24 MiB and free < total.
    let (free_before, total_bytes) = store_free_bytes().expect("store_free_bytes available");
    assert_eq!(total_bytes, 6144 * STORE_BLOCK_SIZE as u64);
    assert!(free_before > 20 * 1024 * 1024 && free_before < total_bytes);

    // Verify /proc/sys/kernel/random/boot_id is readable, >= 32 bytes, stable within boot,
    // read-only, and never pins into FS.ram.
    let boot_id_1 = read_all_via_c_api("/proc/sys/kernel/random/boot_id").expect("read boot_id");
    assert_eq!(boot_id_1.len(), 37);
    assert_eq!(boot_id_1[36], b'\n');
    let boot_id_2 = read_all_via_c_api("/proc/sys/kernel/random/boot_id").expect("read boot_id again");
    assert_eq!(boot_id_1, boot_id_2, "boot_id must be stable within a boot");
    let c_bid = CString::new("/proc/sys/kernel/random/boot_id").unwrap();
    assert_eq!(unsafe { open(c_bid.as_ptr(), O_RDWR, 0) }, -1, "boot_id must be read-only");
    assert_eq!(test_env::last_errno(), EROFS);
    // The machine's memory, for the budgets that apps size by it.
    let meminfo = String::from_utf8(read_all_via_c_api("/proc/meminfo").expect("read meminfo")).unwrap();
    let kib = |key: &str| meminfo.lines().find_map(|l| l.strip_prefix(key)?.trim().strip_suffix(" kB")?.parse::<u64>().ok());
    assert_eq!(kib("MemTotal:"), Some(pal().total_ram_bytes / 1024));
    assert!(kib("MemAvailable:").is_some_and(|free| free > 0 && free <= pal().total_ram_bytes / 1024));

    // Persist 20 MiB across 20 x 1 MiB `/cache/relax/crate_NN.rcs` store keys directly.
    let chunk_len = 1024 * 1024;
    for i in 0..20usize {
        let key = format!("/cache/relax/crate_{i:02}.rcs");
        let mut payload = vec![0u8; chunk_len];
        for (j, b) in payload.iter_mut().enumerate() {
            *b = ((i * 37 + j * 13) & 0xff) as u8;
        }
        persist_put(key.as_bytes(), &payload).unwrap();
    }

    // Verify free space dropped by at least 20 MiB.
    let (free_after, total_after) = store_free_bytes().unwrap();
    assert_eq!(total_after, total_bytes);
    assert!(free_before - free_after >= 20 * 1024 * 1024);

    // Open, fstat, lseek, read_at (simulating mmap), read, and close all 20 MiB O_RDONLY.
    for i in 0..20usize {
        let path = format!("/cache/relax/crate_{i:02}.rcs");
        let c_path = CString::new(path.as_str()).unwrap();
        let before = test_env::store_counts();
        let fd = unsafe { open(c_path.as_ptr(), 0, 0) }; // O_RDONLY == 0
        assert!(fd >= 0, "O_RDONLY open of {path} failed");
        let opened = test_env::store_counts();
        assert_eq!(opened.opens, before.opens + 1);
        assert_eq!(opened.gets_with_buffer, 0, "read-only open fetched a whole KV value");
        assert_eq!(opened.range_calls, before.range_calls, "read-only open read file data");
        assert!(mmap_file(fd).is_some() && lazy_backing(fd).is_some());

        let mut st = unsafe { core::mem::zeroed::<Stat64>() };
        assert_eq!(unsafe { fstat64(fd, &mut st) }, 0);
        assert_eq!(st.size as usize, chunk_len);
        let ino = st.ino;
        assert_eq!(unsafe { stat64(c_path.as_ptr(), &mut st) }, 0);
        assert_eq!(st.ino, ino, "stat and fstat must identify the same snapshot");
        assert_eq!(lseek64(fd, 0, 2) as usize, chunk_len);

        for off in [0, 4091, chunk_len - 10, chunk_len] {
            let mut buf = [0xa5; 64];
            let n = buf.len().min(chunk_len - off);
            assert_eq!(unsafe { pread64(fd, buf.as_mut_ptr().cast(), buf.len(), off as i64) }, n as isize);
            for (j, &b) in buf[..n].iter().enumerate() {
                assert_eq!(b, ((i * 37 + (off + j) * 13) & 0xff) as u8);
            }
            assert!(buf[n..].iter().all(|&b| b == 0xa5));
        }
        if i == 0 {
            let mut whole = vec![0xa5; chunk_len + 5];
            let before = test_env::store_counts();
            file(fd).unwrap().read_at(0, &mut whole).unwrap();
            let after = test_env::store_counts();
            assert_eq!(after.range_calls - before.range_calls, 1, "whole-record CRC needs one request");
            assert_eq!(after.last_range_len, chunk_len);
            assert_eq!(after.range_bytes - before.range_bytes, chunk_len);
            assert!(whole[..chunk_len].iter().enumerate().all(|(j, &b)| b == (j * 13) as u8));
            assert_eq!(whole[chunk_len..], [0xa5; 5]);
        }
        assert_eq!(close(fd), 0);
    }

    // Assert FS.ram retains strictly 0 bytes (and 0 entries) for read-only `/cache` snapshots!
    let ram_bytes: usize = {
        let fs = FS.lock();
        assert!(fs.ram.is_empty(), "O_RDONLY /cache opens must never pin into FS.ram; found {} entries", fs.ram.len());
        fs.ram.values().map(|node| match node {
            RamNode::File(f) => f.bytes.lock().len(),
            RamNode::Dir | RamNode::Tombstone => 0,
        }).sum()
    };
    assert_eq!(ram_bytes, 0, "FS.ram must retain 0 bytes after O_RDONLY /cache open/close");

    // Verify `.tmp` suffix atomic write deferral (`jit_boot_manifest.bin.tmp` -> `jit_boot_manifest.bin`):
    // writing and closing `.tmp` does NOT write a store key until `rename`.
    let c_tmp = CString::new("/cache/jit_boot_manifest.bin.tmp").unwrap();
    let c_dst = CString::new("/cache/jit_boot_manifest.bin").unwrap();
    let fd = unsafe { open(c_tmp.as_ptr(), O_CREAT | O_TRUNC | O_RDWR, 0o644) };
    assert!(fd >= 0);
    let payload = [0x5Au8; 192];
    assert_eq!(unsafe { write(fd, payload.as_ptr() as *const c_void, payload.len()) }, 192);
    assert_eq!(close(fd), 0);
    assert_eq!(stored_len(b"/cache/jit_boot_manifest.bin.tmp"), None, "transient .tmp must defer store_put until rename");
    assert_eq!(unsafe { rename(c_tmp.as_ptr(), c_dst.as_ptr()) }, 0);
    assert_eq!(stored_value(b"/cache/jit_boot_manifest.bin"), Some(payload.to_vec()));
    assert_eq!(stored_len(b"/cache/jit_boot_manifest.bin.tmp"), None);
}

#[test]
fn fs_store_lazy_snapshot_survives_rename_replace() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (a, b) = (c"/cache/a", c"/cache/b");
    persist_put(a.to_bytes(), b"first").unwrap();
    persist_put(b.to_bytes(), b"later").unwrap();
    unsafe {
        let old = open(a.as_ptr(), 0, 0);
        let mut st: Stat64 = core::mem::zeroed();
        assert_eq!(fstat64(old, &mut st), 0);
        let first_ino = st.ino;
        assert_eq!(rename(b.as_ptr(), a.as_ptr()), 0);
        let mut buf = [0; 5];
        assert_eq!(pread64(old, buf.as_mut_ptr().cast(), buf.len(), 0), 5);
        assert_eq!(&buf, b"first");
        assert_eq!(fstat64(old, &mut st), 0);
        assert_eq!(st.ino, first_ino);
        assert_eq!(stat64(a.as_ptr(), &mut st), 0);
        assert_ne!(st.ino, first_ino);
        let second_ino = st.ino;
        let new = open(a.as_ptr(), 0, 0);
        let new_snapshot = lazy_backing(new).unwrap();
        assert_eq!(second_ino, fs_store_lazy::ino(a.to_bytes(), new_snapshot.ident));
        drop(new_snapshot);
        assert_eq!(fstat64(new, &mut st), 0);
        assert_eq!(st.ino, second_ino);
        assert_eq!(read(new, buf.as_mut_ptr().cast(), buf.len()), 5);
        assert_eq!(&buf, b"later");
        assert_eq!(close(new), 0);
        assert_eq!(close(old), 0);
        assert_eq!(test_env::open_handles(), 0);
        assert!(!FS.lock().ram.contains_key(a.to_bytes()),
            "clean rename of closed temp file must evict RAM copy once committed to store");

        // A writer that remains open across rename still owns the live destination.
        let writer = open(b.as_ptr(), O_RDWR | O_CREAT, 0);
        assert!(writer >= 0);
        assert_eq!(write(writer, b"third".as_ptr().cast(), 5), 5);
        assert_eq!(rename(b.as_ptr(), a.as_ptr()), 0);
        let (_, id) = fs_store_lazy::stat_ident(a.to_bytes()).unwrap();
        assert_eq!(stat64(a.as_ptr(), &mut st), 0);
        assert_eq!(st.ino, fs_store_lazy::ino(a.to_bytes(), id));
        assert_eq!(fstat64(writer, &mut st), 0);
        assert_eq!(st.ino, fs_store_lazy::ino(a.to_bytes(), id));
        assert_eq!(pwrite64(writer, b"T".as_ptr().cast(), 1, 0), 1);
        assert_eq!(close(writer), 0);
        assert_eq!(stored_value(a.to_bytes()).unwrap(), b"Third");

        // Interleave a same-length edit and the last writer close between the snapshot
        // and its store commit. Only the dirty RAM entry can preserve this edit.
        let tmp = c"/tmp/rename-race";
        let writer = open(tmp.as_ptr(), O_RDWR | O_CREAT, 0);
        assert_eq!(write(writer, b"old".as_ptr().cast(), 3), 3);
        test_env::BEFORE_PUT.set(Some(Box::new(move || {
            assert_eq!(pwrite64(writer, b"new".as_ptr().cast(), 3, 0), 3);
            assert_eq!(close(writer), 0);
        })));
        assert_eq!(rename(tmp.as_ptr(), a.as_ptr()), 0);
        assert_eq!(stored_value(a.to_bytes()).unwrap(), b"old");
        assert_eq!(read_all_via_c_api("/cache/a").unwrap(), b"new");
        assert_eq!(flush_persistent_cache(), Ok(1));
        assert_eq!(stored_value(a.to_bytes()).unwrap(), b"new");
    }
}

#[test]
fn persistent_rename_with_all_mock_pin_slots_in_use() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let old = b"/cache/before";
    let new = b"/cache/after";
    persist_put(old, b"source").unwrap();
    persist_put(new, b"previous").unwrap();
    let held: Vec<_> = (0..64).map(|_| fs_store_lazy::open(new).unwrap()).collect();
    assert_eq!(fs_store_lazy::open(new).err(), Some(ENOMEM));
    let opens = test_env::store_counts().opens;
    assert_eq!(rename_persistent(old, new, false), Ok(()));
    assert_eq!(stored_value(new).unwrap(), b"source");
    assert_eq!(fs_store_lazy::stat_ident_result(old), Ok(None));
    assert_eq!(test_env::store_counts().opens, opens);
    drop(held);
    assert_eq!(test_env::open_handles(), 0);
}

#[test]
fn read_only_store_open_without_a_pin_slot_reads_whole_and_counts_it() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let path = c"/cache/relax/cache/core-0000000000000001.rcs";
    persist_put(path.to_bytes(), b"store bytes").unwrap();
    let held: Vec<_> = (0..64).map(|_| fs_store_lazy::open(path.to_bytes()).unwrap()).collect();
    let counted = || (LAZY_OPEN_FALLBACKS.calls.load(Ordering::Relaxed), LAZY_OPEN_FALLBACKS.bytes.load(Ordering::Relaxed));
    let before = counted();
    set_boot_io_main();
    let fd = unsafe { open(path.as_ptr(), 0, 0) };
    end_boot_io_prof();
    assert!(matches!(file(fd).unwrap().node, Node::StoredSnapshot(_)), "no slot: a whole copy");
    assert_eq!((counted().0 - before.0, counted().1 - before.1), (1, 11));
    assert!(format_boot_io_prof("test").contains(" lazy_open_fallbacks="));
    assert_eq!(close(fd), 0);
    drop(held);
    let fd = unsafe { open(path.as_ptr(), 0, 0) };
    assert!(lazy_backing(fd).is_some(), "a free slot: mapped lazily again");
    assert_eq!(close(fd), 0);
    assert_eq!(counted().0 - before.0, 1);
}

#[test]
fn rename_waits_for_selected_write_back() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    for flush_all in [false, true] {
        test_env::install_fresh_store(64);
        let old = c"/cache/before";
        let new = b"/cache/after";
        persist_put(old.to_bytes(), b"before").unwrap();
        let fd = unsafe { open(old.as_ptr(), O_RDWR, 0) };
        assert!(fd >= 0);
        assert_eq!(unsafe { write(fd, b"latest".as_ptr().cast(), 6) }, 6);
        let (start, go) = std::sync::mpsc::channel();
        let renamer = std::thread::spawn(move || {
            go.recv().unwrap();
            rename_persistent(old.to_bytes(), new, false)
        });
        test_env::BEFORE_PUT.set(Some(Box::new(move || {
            start.send(()).unwrap();
            test_env::await_parked(1);
        })));
        if flush_all { assert_eq!(flush_persistent_cache(), Ok(1)); } else { assert_eq!(fsync(fd), 0); }
        assert_eq!(renamer.join().unwrap(), Ok(()));
        assert_eq!(close(fd), 0);
        assert_eq!(stored_value(old.to_bytes()), None);
        assert_eq!(stored_value(new).unwrap(), b"latest");
    }
}

#[test]
fn fs_store_mmap_falls_back_when_map_unsupported() {
    use crate::heap::{madvise_impl, mmap_impl, mprotect, mremap, munmap_impl, MADV_DONTNEED, MAP_FAILED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let path = c"/cache/map";
    let bytes: Vec<u8> = (0..PAGE + 13).map(|i| (1 + i % 251) as u8).collect();
    persist_put(path.to_bytes(), &bytes).unwrap();
    unsafe {
        let fd = open(path.as_ptr(), 0, 0);
        let calls_before = FALLBACK_MMAP_COPIES.calls.load(Ordering::Relaxed);
        let bytes_before = FALLBACK_MMAP_COPIES.bytes.load(Ordering::Relaxed);
        let lazy_before = FALLBACK_MMAP_NODES[0].calls.load(Ordering::Relaxed);
        set_boot_io_main();
        let p = mmap_impl(core::ptr::null_mut(), bytes.len(), PAL_PROT_READ as i32, 2, fd, 0);
        end_boot_io_prof();
        assert_eq!(FALLBACK_MMAP_NODES[0].calls.load(Ordering::Relaxed) - lazy_before, 1, "a copy of a lazy store node");
        assert!(format_boot_io_prof("test").contains(" fallback_mmap_from=lazy:"));
        assert_eq!(FALLBACK_MMAP_COPIES.calls.load(Ordering::Relaxed) - calls_before, 1);
        assert_eq!(FALLBACK_MMAP_COPIES.bytes.load(Ordering::Relaxed) - bytes_before, bytes.len() as u64,
            "fallback records file bytes, excluding zero-filled page padding");
        assert_ne!(p, MAP_FAILED);
        let counts = test_env::store_counts();
        assert_eq!((counts.map_calls, counts.range_calls, counts.range_bytes), (1, 1, bytes.len()));
        assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), bytes.len()), bytes);
        assert_eq!(close(fd), 0);
        assert_eq!(test_env::open_handles(), 0, "an eager copy no longer needs a store pin");
        let rw = PAL_PROT_READ | PAL_PROT_WRITE;
        assert_eq!(mprotect(p, PAGE, rw as i32), 0);
        p.cast::<u8>().write(0x99);
        // Growing a fallback file copy is refused until mremap can extend with file bytes.
        assert_eq!(mremap(p, bytes.len(), 3 * PAGE, 1, core::ptr::null_mut()), MAP_FAILED);
        assert_eq!(test_env::last_errno(), EACCES);
        // PROT_NONE -> PROT_READ preserves resident contents even when kernel releases pages on PROT_NONE.
        assert_eq!(mprotect(p, bytes.len(), 0), 0);
        assert_eq!(mprotect(p, bytes.len(), PAL_PROT_READ as i32), 0);
        assert_eq!(p.cast::<u8>().read(), 0x99, "PROT_NONE roundtrip keeps private edits");
        assert_eq!(&core::slice::from_raw_parts(p.cast::<u8>(), bytes.len())[1..], &bytes[1..]);
        assert_eq!(madvise_impl(p, PAGE, MADV_DONTNEED), 0);
        assert_eq!(p.cast::<u8>().read(), 0x99, "advisory discard keeps a file copy resident");
        // Fixed-address mremap must be rejected rather than succeeding in place or unmapping tail.
        assert_eq!(mremap(p, 2 * PAGE, PAGE, 1 | 2, p.add(4 * PAGE)), MAP_FAILED);
        assert_eq!(test_env::last_errno(), crate::EOPNOTSUPP);
        assert_eq!(&core::slice::from_raw_parts(p.cast::<u8>(), bytes.len())[1..], &bytes[1..]);
        assert_eq!(mremap(p, 2 * PAGE, PAGE, 0, core::ptr::null_mut()), p);
        assert_eq!(munmap_impl(p, PAGE), 0);
        // Fallback mmap created directly with PROT_NONE must preserve file contents once made readable.
        let fd2 = open(path.as_ptr(), 0, 0);
        let p2 = mmap_impl(core::ptr::null_mut(), bytes.len(), 0, 2 | crate::heap::MAP_ANONYMOUS, -1, 0);
        assert_ne!(p2, MAP_FAILED);
        let maps_before = test_env::vm_counts();
        *test_env::LAST_PROTECT.lock().unwrap() = (0, 0, 0);
        assert_eq!(mmap_impl(p2, bytes.len(), 0, 2 | crate::heap::MAP_FIXED, fd2, 0), p2);
        assert_eq!(*test_env::LAST_COPY.lock().unwrap(), (p2 as u64, bytes.len(), 0));
        assert_eq!(*test_env::LAST_PROTECT.lock().unwrap(), (0, 0, 0));
        assert_eq!(test_env::vm_counts(), maps_before, "fixed copy must publish directly with PROT_NONE");
        assert_eq!(close(fd2), 0);
        assert_eq!(mprotect(p2, bytes.len(), PAL_PROT_READ as i32), 0);
        assert_eq!(core::slice::from_raw_parts(p2.cast::<u8>(), bytes.len()), bytes);
        assert_eq!(munmap_impl(p2, bytes.len()), 0);
        assert_eq!(test_env::open_handles(), 0, "munmap must release the copy's last reference");
    }
}

#[test]
fn git_blob_mapping_copies_straight_from_the_inflated_blob() {
    use crate::heap::{mmap_impl, munmap_impl, MAP_FAILED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let face: Vec<u8> = (0..3 * PAGE + 7).map(|i| (1 + i * 7 % 251) as u8).collect();
    let (commit, tree, objects) = make_git_commit(&[("res/face.ttf", &face), ("a.rs", b"a")], None, "blob");
    let pack = build_pack_and_index(&objects, PackBuildOptions::default()).unwrap();
    install_pack_extent(STORE_EXTENT_ID_GIT_PACK, commit, tree, GIT_EXTENT_FLAG_SPARSE_TREE, &pack.pack, &pack.idx);
    reload_git_mount().unwrap();
    let fonts = &GIT_BLOB_IO[0];
    let count = |io: &IoCount| (io.calls.load(Ordering::Relaxed), io.bytes.load(Ordering::Relaxed));
    let delta = |now: (u64, u64), before: (u64, u64)| (now.0 - before.0, (now.1 - before.1) as usize);
    let (inflated, mapped, hits, git_copies) = (count(&fonts.inflated), count(&fonts.mapped), count(&fonts.hits), count(&FALLBACK_MMAP_NODES[3]));
    let path = c"/src/res/face.ttf";
    unsafe {
        set_boot_io_main();
        let fd = open(path.as_ptr(), 0, 0);
        assert!(fd >= 0);
        assert_eq!(file(fd).unwrap().inflated_blob(), Some(&face[..]));
        let whole = mmap_impl(core::ptr::null_mut(), face.len(), PAL_PROT_READ as i32, 2, fd, 0);
        let tail = mmap_impl(core::ptr::null_mut(), 2 * PAGE, PAL_PROT_READ as i32, 2, fd, 2 * PAGE as i64);
        assert_eq!(*test_env::LAST_COPY.lock().unwrap(), (tail as u64, 2 * PAGE, PAL_PROT_READ));
        end_boot_io_prof();
        assert!(whole != MAP_FAILED && tail != MAP_FAILED);
        assert_eq!(delta(count(&fonts.inflated), inflated), (1, face.len()), "inflated and checked once");
        assert_eq!(delta(count(&fonts.mapped), mapped), (2, face.len() + PAGE + 7));
        assert_eq!(delta(count(&FALLBACK_MMAP_NODES[3]), git_copies), (2, face.len() + PAGE + 7));
        assert_eq!(close(fd), 0);
        assert_eq!(core::slice::from_raw_parts(whole.cast::<u8>(), face.len()), face);
        let tail_bytes = core::slice::from_raw_parts(tail.cast::<u8>(), 2 * PAGE);
        assert_eq!(&tail_bytes[..PAGE + 7], &face[2 * PAGE..]);
        assert!(tail_bytes[PAGE + 7..].iter().all(|&b| b == 0), "the page past the end of the blob reads zero");
        assert_eq!(munmap_impl(whole, face.len()), 0);
        assert_eq!(munmap_impl(tail, 2 * PAGE), 0);
        set_boot_io_main();
        let fd = open(path.as_ptr(), 0, 0);
        end_boot_io_prof();
        assert_eq!(delta(count(&fonts.hits), hits), (1, face.len()), "a second open is served from the checked blob");
        assert_eq!(delta(count(&fonts.inflated), inflated), (1, face.len()));
        assert_eq!(close(fd), 0);
    }
    let totals = GitBlobTotals.to_string();
    assert!(totals.starts_with(" font=hits:") && totals.contains(" source=hits:"), "{totals}");
}

#[test]
fn fs_store_dontneed_keeps_file_copies_and_discards_anonymous_holes() {
    use crate::heap::{madvise_impl, mmap_impl, munmap_impl, MADV_DONTNEED, MADV_FREE,
        MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let path = c"/cache/discard";
    let bytes: Vec<u8> = (0..3 * PAGE + 317).map(|i| (1 + i % 251) as u8).collect();
    persist_put(path.to_bytes(), &bytes).unwrap();
    let len = bytes.len() - PAGE;
    unsafe {
        let fd = open(path.as_ptr(), 0, 0);
        let p = mmap_impl(core::ptr::null_mut(), len, PAL_PROT_READ as i32, 2, fd, PAGE as i64);
        assert_ne!(p, MAP_FAILED);
        assert_eq!(close(fd), 0);
        assert_eq!(unlink(path.as_ptr()), 0);
        let before = test_env::store_counts();
        assert_eq!(madvise_impl(p, len, MADV_DONTNEED), 0);
        let after = test_env::store_counts();
        assert_eq!((after.range_calls - before.range_calls, after.range_bytes - before.range_bytes), (0, 0));
        assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), len), &bytes[PAGE..]);
        assert!(core::slice::from_raw_parts(p.cast::<u8>().add(len), 3 * PAGE - len).iter().all(|&b| b == 0));

        // Replacing the middle page splits the backing. Discard must leave that page
        // anonymous while leaving the surviving file pages intact.
        let middle = p.add(PAGE);
        assert_eq!(mmap_impl(middle, PAGE, (PAL_PROT_READ | PAL_PROT_WRITE) as i32,
            2 | MAP_FIXED | MAP_ANONYMOUS, -1, 0), middle);
        middle.cast::<u8>().write(0xdd);
        assert_eq!(madvise_impl(p, len, MADV_FREE), 0);
        let contents = core::slice::from_raw_parts(p.cast::<u8>(), len);
        assert_eq!(&contents[..PAGE], &bytes[PAGE..2 * PAGE]);
        assert!(contents[PAGE..2 * PAGE].iter().all(|&b| b == 0), "decommit must zero the replacement");
        assert_eq!(&contents[2 * PAGE..], &bytes[3 * PAGE..]);
        assert_eq!(test_env::store_counts().range_calls - after.range_calls, 0);
        assert_eq!(munmap_impl(p, len), 0);
        assert_eq!(test_env::open_handles(), 0);
    }
}

#[test]
fn direct_store_remap_preserves_both_ranges_and_fixed_retires_tracking() {
    use crate::heap::{mmap_impl, mremap, munmap_impl, MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    persist_put(b"/cache/direct", b"store").unwrap();
    test_env::TEST_STORE.lock().unwrap().as_mut().unwrap().direct_maps = true;
    unsafe {
        let fd = open(c"/cache/direct".as_ptr(), 0, 0);
        let p = mmap_impl(core::ptr::null_mut(), PAGE, 1, 2, fd, 0);
        assert_ne!(p, MAP_FAILED);
        assert_eq!(close(fd), 0);
        let before = test_env::vm_counts();
        assert_eq!(mremap(p, PAGE, PAGE, 1 | 2, p.add(PAGE)), MAP_FAILED);
        assert_eq!(test_env::last_errno(), crate::EOPNOTSUPP);
        assert_eq!(mremap(p, PAGE, 2 * PAGE, 1, core::ptr::null_mut()), MAP_FAILED);
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(test_env::vm_counts(), before, "rejection cannot change either VA");
        assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), 5), b"store");
        assert_eq!(mmap_impl(p, PAGE, 3, 2 | MAP_FIXED | MAP_ANONYMOUS, -1, 0), p);
        let grown = mremap(p, PAGE, 2 * PAGE, 1, core::ptr::null_mut());
        assert_ne!(grown, MAP_FAILED);
        assert_eq!(munmap_impl(grown, 2 * PAGE), 0);

        // Anonymous PROT_NONE and PROT_READ mappings reject mremap growth before mutating
        // either VA range, and RW -> RO -> RW transitions track/release the guard cleanly.
        for prot in [0i32, PAL_PROT_READ as i32] {
            let a = mmap_impl(core::ptr::null_mut(), PAGE, prot, 2 | MAP_ANONYMOUS, -1, 0);
            assert_ne!(a, MAP_FAILED);
            let before = test_env::vm_counts();
            assert_eq!(mremap(a, PAGE, 2 * PAGE, 0, core::ptr::null_mut()), MAP_FAILED);
            assert_eq!(test_env::last_errno(), EACCES);
            assert_eq!(mremap(a, PAGE, 2 * PAGE, 1, core::ptr::null_mut()), MAP_FAILED);
            assert_eq!(test_env::last_errno(), EACCES);
            assert_eq!(test_env::vm_counts(), before, "non-RW anon mremap rejection must not mutate VM");
            assert_eq!(munmap_impl(a, PAGE), 0);
        }
        let rw = (PAL_PROT_READ | PAL_PROT_WRITE) as i32;
        let b = mmap_impl(core::ptr::null_mut(), PAGE, rw, 2 | MAP_ANONYMOUS, -1, 0);
        assert_ne!(b, MAP_FAILED);
        assert_eq!(crate::heap::mprotect(b, PAGE, PAL_PROT_READ as i32), 0);
        let before = test_env::vm_counts();
        assert_eq!(mremap(b, PAGE, 2 * PAGE, 1, core::ptr::null_mut()), MAP_FAILED);
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(test_env::vm_counts(), before);
        assert_eq!(crate::heap::mprotect(b, PAGE, rw), 0);
        let grown_b = mremap(b, PAGE, 2 * PAGE, 1, core::ptr::null_mut());
        assert_ne!(grown_b, MAP_FAILED);
        assert_eq!(munmap_impl(grown_b, 2 * PAGE), 0);
    }
}

#[test]
fn pool_snapshot_maps_protects_and_counts_the_pal_pages() {
    use crate::heap::{mmap_impl, mprotect, munmap_impl, MAP_FAILED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let path = c"/cache/code/index";
    let bytes: Vec<u8> = (0..3 * 16384 + 7).map(|i| (i % 251) as u8).collect();
    let key = path.to_bytes();
    let claim = pool_hold(STORE_HOLD_CLAIM, key).unwrap();
    // SAFETY: the claim covers this key. Each synchronous call borrows its bytes.
    let stage = |data: &[u8]| unsafe { __mkp_store_stage_immutable(key.as_ptr(), key.len(), data.as_ptr(), data.len()) };
    test_env::PUT_ERRNO.set(ENOSPC);
    assert_eq!(stage(&bytes), -ENOSPC);
    assert!(stored_value(key).is_none());
    assert_eq!(stage(&bytes), 0);
    assert_eq!(stage(b"replacement"), -EEXIST);
    assert_eq!(stored_value(key).unwrap(), bytes);
    // The publisher verified the file but still holds its claim. A second
    // writer must not change what the pending selector will name.
    let unchanged = || {
        assert_eq!(check_pool_write(key, None, false), Err(EACCES), "a missed lookup cannot authorize replacement");
        for flags in [O_RDWR, O_TRUNC, O_CREAT | O_RDWR | O_TRUNC] {
            assert_eq!(unsafe { open(path.as_ptr(), flags, 0) }, -1);
            assert_eq!(test_env::last_errno(), EACCES);
        }
        assert_eq!(unsafe { open(path.as_ptr(), O_RDWR | O_CREAT | O_EXCL, 0) }, -1);
        assert_eq!(test_env::last_errno(), EEXIST);
        assert!(!FS.lock().ram.contains_key(key));
        assert_eq!(stored_value(key).unwrap(), bytes);
    };
    persist_put(b"/cache/replacement", b"replacement").unwrap();
    assert_eq!(unsafe { rename(c"/cache/replacement".as_ptr(), path.as_ptr()) }, -1);
    assert_eq!(test_env::last_errno(), EACCES);
    assert_eq!(stored_value(b"/cache/replacement").unwrap(), b"replacement");
    unchanged();
    assert_eq!(unsafe { __mkp_store_release(claim.handle) }, 0);
    unchanged();
    let fresh = open_fd(c"/cache/code/fresh", O_CREAT | O_EXCL | O_RDWR);
    // SAFETY: the one-byte payload lives through the write.
    assert_eq!(unsafe { write(fresh, b"x".as_ptr().cast(), 1) }, 1);
    assert_eq!(close(fresh), 0);
    assert_eq!(stored_value(b"/cache/code/fresh").unwrap(), b"x");
    for page in [4096, 16384] {
        test_env::USE_16K.set(page == 16384);
        let len = page + 7;
        // SAFETY: the snapshot contains the entire requested range. Both
        // pages stay mapped until the final unmap, even after close.
        unsafe {
            let fd = open(path.as_ptr(), 0, 0);
            assert!(fd >= 0);
            assert!(matches!(FS.lock().get(fd).unwrap().node, Node::StoredLazy(_)));
            let p = mmap_impl(core::ptr::null_mut(), len, PAL_PROT_READ as i32, 2, fd, page as i64);
            assert_ne!(p, MAP_FAILED);
            assert_eq!(p as usize % page, 0);
            assert_eq!(close(fd), 0);
            assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), len), &bytes[page..page + len]);
            let mut short = [7];
            assert_eq!((pal().vm_mincore)(p as u64, len as u64, short.as_mut_ptr(), 1), -EINVAL);
            assert_eq!(short, [7]);
            let before = *test_env::LAST_PROTECT.lock().unwrap();
            assert_eq!(mprotect(p.add(page / 2), 1, 0), -1);
            assert_eq!(test_env::last_errno(), EINVAL);
            assert_eq!(*test_env::LAST_PROTECT.lock().unwrap(), before);
            assert_eq!(mprotect(p.add(page), 7, 0), 0);
            assert_eq!(mprotect(p.add(page), 7, PAL_PROT_READ as i32), 0);
            assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), len), &bytes[page..page + len]);
            assert_eq!(munmap_impl(p, len), 0);
        }
        test_env::USE_16K.set(false);
    }
}

#[test]
fn pool_files_stream_into_the_store_behind_the_stage_guards() {
    use makepad_os_core::abi::PAL_STAGE_STREAMS;
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let key = b"/cache/code/streamed";
    let bytes: Vec<u8> = (0..2 * 4096 + 9).map(|i| (i % 253) as u8).collect();
    // SAFETY: each call borrows its key, chunk and result slot for the call.
    let open = |key: &[u8], len: usize| {
        let mut handle = 0;
        (unsafe { __mkp_store_stage_open(key.as_ptr(), key.len(), len as u64, &mut handle) }, handle)
    };
    let write = |handle: u64, data: &[u8]| unsafe { __mkp_store_stage_write(handle, data.as_ptr(), data.len()) };
    let close = |handle: u64, commit: u32| {
        let mut ident = 0;
        (unsafe { __mkp_store_stage_close(handle, commit, &mut ident) }, ident)
    };
    assert_eq!(open(key, bytes.len()).0, -EACCES, "only inside a known pool");
    let claim = pool_hold(STORE_HOLD_CLAIM, key).unwrap();
    let (rc, handle) = open(key, bytes.len());
    assert_eq!(rc, 0);
    assert_eq!(write(handle, &bytes[..4096]), 0);
    assert!(stored_value(key).is_none());
    assert_eq!(write(handle, &bytes[4096..]), 0);
    let (rc, ident) = close(handle, 1);
    assert_eq!((rc, ident != 0), (0, true));
    assert_eq!(stored_value(key).unwrap(), bytes);
    assert_eq!(open(key, 1).0, -EEXIST);
    assert_eq!(close(handle, 1).0, -EBADF);
    // A discarded stream leaves nothing; one whose key appeared meanwhile is refused at close.
    let other = b"/cache/code/other";
    let (_, handle) = open(other, 3);
    assert_eq!(write(handle, b"abc"), 0);
    assert_eq!(close(handle, 0).0, 0);
    assert!(stored_value(other).is_none());
    let (_, handle) = open(other, 3);
    assert_eq!(write(handle, b"abc"), 0);
    // SAFETY: the key and payload live through the call.
    assert_eq!(unsafe { __mkp_store_stage_immutable(other.as_ptr(), other.len(), b"xyz".as_ptr(), 3) }, 0);
    assert_eq!(close(handle, 1).0, -EEXIST);
    assert_eq!(stored_value(other).unwrap(), b"xyz");
    // A torn chunk ends its stream; the kernel's limit on open streams reaches the caller.
    let torn = b"/cache/code/torn";
    let (_, handle) = open(torn, 8192);
    assert_eq!(write(handle, &[1; 100]), -EINVAL);
    assert_eq!(close(handle, 1).0, -EBADF);
    assert!(stored_value(torn).is_none());
    let handles: Vec<u64> = (0..PAL_STAGE_STREAMS).map(|i| {
        let (rc, handle) = open(format!("/cache/code/s{i}").as_bytes(), 1);
        assert_eq!(rc, 0);
        handle
    }).collect();
    assert_eq!(open(b"/cache/code/one-more", 1).0, -EAGAIN);
    for handle in handles { assert_eq!(close(handle, 0).0, 0); }
    assert_eq!(test_env::open_stage_streams(), 0);
    assert_eq!(unsafe { __mkp_store_release(claim.handle) }, 0);
}

#[test]
fn pool_snapshot_faults_only_fill_touched_clusters_and_keep_the_open_handle() {
    use crate::heap::{file_fault, madvise_impl, mmap_impl, mprotect, munmap_impl, MADV_DONTNEED, MAP_FAILED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(512);
    let path = c"/cache/code/index";
    let bytes: Vec<u8> = (0..(1 << 20) + 7).map(|i| (1 + i % 251) as u8).collect();
    persist_put(path.to_bytes(), &bytes).unwrap();
    note_pool(POOL);
    for page in [4096, 16384] {
        test_env::USE_16K.set(page == 16384);
        let len = bytes.len() - page;
        let before = test_env::store_counts();
        // SAFETY: the mock reserves a complete view, and each read below
        // follows a successful fault on the corresponding page.
        unsafe {
            let fd = open(path.as_ptr(), 0, 0);
            let p = mmap_impl(core::ptr::null_mut(), len, PAL_PROT_READ as i32, 1, fd, page as i64);
            assert_ne!(p, MAP_FAILED);
            assert_eq!(p as usize % page, 0);
            assert_eq!(close(fd), 0);
            assert_eq!(test_env::open_handles(), 1);
            assert_eq!(test_env::store_counts().range_calls, before.range_calls);
            assert!(!file_fault(p as usize, true));
            test_env::RANGE_ERRNO.set(EIO);
            assert!(!file_fault(p as usize, false));
            assert!(file_fault(p as usize + page, false));
            assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), 2 * page), &bytes[page..3 * page]);
            assert_eq!(mprotect(p, page, 0), 0);
            assert!(!file_fault(p as usize, false));
            assert_eq!(mprotect(p, page, PAL_PROT_READ as i32), 0);
            assert!(file_fault(p as usize, false));
            assert_eq!(test_env::store_counts().range_calls - before.range_calls, 1);
            assert_eq!(mprotect(p, page, PAL_PROT_WRITE as i32), -1);
            let tail = p.add(len - 7);
            assert!(file_fault(tail as usize, false));
            assert_eq!(core::slice::from_raw_parts(tail.cast::<u8>(), 7), &bytes[bytes.len() - 7..]);
            assert_eq!(*tail.cast::<u8>().add(7), 0);
            let after = test_env::store_counts();
            assert_eq!(after.range_calls - before.range_calls, 2);
            assert!(after.range_bytes - before.range_bytes < len);
            assert_eq!(madvise_impl(p, page, MADV_DONTNEED), 0);
            assert!(file_fault(p as usize + page, false));
            assert_eq!(test_env::store_counts().range_calls, after.range_calls);
            assert!(file_fault(p as usize, false));
            assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), 2 * page), &bytes[page..3 * page]);
            assert_eq!(test_env::store_counts().range_bytes - after.range_bytes, page);
            assert_eq!(madvise_impl(p, len, MADV_DONTNEED), 0);
            assert!(file_fault(tail as usize, false));
            assert_eq!(core::slice::from_raw_parts(tail.cast::<u8>(), 7), &bytes[bytes.len() - 7..]);
            assert_eq!(*tail.cast::<u8>().add(7), 0);
            assert_eq!(test_env::store_counts().range_calls - after.range_calls, 2);
            assert_eq!(munmap_impl(p, len), 0);
            assert_eq!(test_env::open_handles(), 0);
        }
        test_env::USE_16K.set(false);
    }
}

#[test]
fn snapshot_discard_and_failed_fixed_copy_preserve_resident_bytes() {
    use crate::heap::{madvise_impl, mmap_impl, munmap_impl, MADV_DONTNEED, MAP_FAILED, MAP_FIXED};
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    persist_put(b"/cache/replacement", b"replacement").unwrap();
    unsafe {
        let fd = open(c"/proc/sys/kernel/random/boot_id".as_ptr(), 0, 0);
        assert!(matches!(file(fd).unwrap().node, Node::StoredSnapshot(_)));
        test_env::USE_16K.set(true);
        assert_eq!(crate::heap::page_size(), 16384);
        assert_eq!(mmap_impl(core::ptr::null_mut(), PAGE, 1, 2, fd, PAGE as i64), MAP_FAILED);
        assert_eq!(test_env::last_errno(), EINVAL, "the file offset must use the PAL granule");
        test_env::USE_16K.set(false);
        let p = mmap_impl(core::ptr::null_mut(), PAGE, 1, 2, fd, 0);
        assert_ne!(p, MAP_FAILED);
        assert_eq!(close(fd), 0);
        let expected = boot_id_bytes();
        let before = test_env::vm_counts();
        assert_eq!(madvise_impl(p, PAGE, MADV_DONTNEED), 0);
        let replacement = open(c"/cache/replacement".as_ptr(), 0, 0);
        test_env::RANGE_ERRNO.set(EIO);
        assert_eq!(mmap_impl(p, PAGE, 1, 2 | MAP_FIXED, replacement, 0), MAP_FAILED);
        assert_eq!(test_env::last_errno(), EIO);
        assert_eq!(test_env::vm_counts(), before);
        assert_eq!(core::slice::from_raw_parts(p.cast::<u8>(), expected.len()), expected);
        assert_eq!(close(replacement), 0);
        assert_eq!(munmap_impl(p, PAGE), 0);
    }
}

#[test]
fn source_generation_and_mtimes_follow_namespace_and_open_writers() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let empty = overlay_diff_sha256();
    let initial = source_overlay_gen();
    unsafe {
        let dir = c"/src/new-dir";
        let path = c"/tmp/edited";
        let dest = c"/src/new-dir/source";
        assert_eq!(mkdir(dir.as_ptr(), 0), 0);
        assert!(source_overlay_gen() > initial);
        let dirs = overlay_diff_sha256();
        assert_ne!(dirs, empty);
        let writer = open(path.as_ptr(), O_CREAT | O_RDWR, 0);
        let mut st: Stat64 = core::mem::zeroed();
        assert_eq!(write(writer, b"A".as_ptr().cast(), 1), 1);
        assert_eq!(fstat64(writer, &mut st), 0);
        let t = st.mtime;
        assert_eq!(pwrite64(writer, b"B".as_ptr().cast(), 1, 0), 1);
        assert_eq!(fstat64(writer, &mut st), 0);
        assert!(st.mtime > t);
        assert_eq!(stat64(dir.as_ptr(), &mut st), 0);
        let t = st.mtime;
        assert_eq!(rename(path.as_ptr(), dest.as_ptr()), 0);
        assert_eq!(stat64(dir.as_ptr(), &mut st), 0);
        assert!(st.mtime > t);
        let fence = ((pal().store_source_seq)(), source_overlay_gen());
        let digest = overlay_diff_sha256();
        assert_eq!(pwrite64(writer, b"C".as_ptr().cast(), 1, 0), 1);
        assert_ne!(digest, overlay_diff_sha256());
        assert!(source_overlay_gen() > fence.1, "an older fd follows a rename into the source tree");
        let tmp = c"/cache/memo.tmp";
        let fd = open(tmp.as_ptr(), O_RDWR | O_CREAT, 0);
        assert_eq!(write(fd, b"memo".as_ptr().cast(), 4), 4);
        assert_eq!(close(fd), 0);
        let publish = || rename(tmp.as_ptr(), c"/cache/memo".as_ptr());
        assert_eq!(with_source_fence(fence, b"/cache/memo", publish), -1);
        assert_eq!(test_env::last_errno(), EAGAIN);
        assert!(stored_value(b"/cache/memo").is_none());
        // Cache-only store commits do NOT invalidate source publication fences.
        let fence = ((pal().store_source_seq)(), source_overlay_gen());
        persist_put(b"/cache/other", b"x").unwrap();
        assert_eq!(((pal().store_source_seq)(), source_overlay_gen()), fence);
        // An external OTA write to /overlay/src/ followed by a revert to identical state
        // MUST still invalidate the fence (no ABA false hit).
        test_env::with_store(|s| s.put_kv(b"/overlay/src/aba.rs", b"v2").unwrap());
        test_env::with_store(|s| s.delete_kv(b"/overlay/src/aba.rs").unwrap());
        assert_eq!(with_source_fence(fence, b"/cache/memo", publish), -1, "source-affecting store ABA must invalidate publication");
        assert_eq!(test_env::last_errno(), EAGAIN);
        let current = ((pal().store_source_seq)(), source_overlay_gen());
        assert_eq!(with_source_fence(current, b"/cache/memo", publish), 0);
        assert_eq!(ftruncate64(writer, 0), 0);
        assert!(source_overlay_gen() > current.1);
        assert_eq!(close(writer), 0);
        assert_eq!(unlink(dest.as_ptr()), 0);
        assert_eq!(overlay_diff_sha256(), dirs);
        assert_eq!(rmdir(dir.as_ptr()), 0);
        assert_eq!(overlay_diff_sha256(), empty);
    }
}

#[test]
fn fs_store_vault_paths_never_lazy() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let path = c"/secrets/private";
    let pass = b"vault test";
    unsafe {
        assert_eq!(vault_fs::makepad_os_vault_create(pass.as_ptr(), pass.len(), 1, 0), 0);
        let fd = open(path.as_ptr(), O_RDWR | O_CREAT, 0);
        assert!(fd >= 0);
        assert_eq!(write(fd, b"secret".as_ptr().cast(), 6), 6);
        assert_eq!(close(fd), 0);
        assert_eq!(vault_fs::makepad_os_vault_lock(), 0);
        assert_eq!(vault_fs::makepad_os_vault_unlock_passphrase(pass.as_ptr(), pass.len()), 0);
        let fd = open(path.as_ptr(), 0, 0);
        assert!(matches!(file(fd).unwrap().node, Node::Ram(_)));
        assert_eq!(test_env::store_counts().opens, 0);
        let mut buf = [0u8; 6];
        assert_eq!(pread64(fd, buf.as_mut_ptr().cast(), buf.len(), 0), 6);
        assert_eq!(&buf, b"secret");
        assert_eq!(vault_fs::makepad_os_vault_lock(), 0);
        assert_eq!(pread64(fd, buf.as_mut_ptr().cast(), buf.len(), 0), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(close(fd), 0);
    }
}

#[test]
fn mnt_vfs_readonly_symlinks_readdir_and_sudden_unplug_ok() {
    use core::sync::atomic::AtomicUsize;

    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);

    struct MockVol {
        payload: Vec<u8>,
        sub_files: Vec<(u64, String)>,
        unmount_calls: Arc<AtomicUsize>,
        close_calls: Arc<AtomicUsize>,
    }

    const INO_ROOT: u64 = 1;
    const INO_HELLO: u64 = 2;
    const INO_LINK: u64 = 3;
    const INO_SUB: u64 = 4;
    const INO_LOOP: u64 = 5;

    fn mk_stat(ino: u64, kind: u8, size: u64) -> mnt::VfsStat {
        let mode = match kind {
            mnt::VFS_KIND_DIR => 0o040555,
            mnt::VFS_KIND_REGULAR => 0o100444,
            mnt::VFS_KIND_SYMLINK => 0o120777,
            _ => 0,
        };
        mnt::VfsStat {
            ino,
            size,
            blocks_512: size.div_ceil(512),
            atime_sec: 1_767_225_600,
            mtime_sec: 1_767_225_600,
            ctime_sec: 1_767_225_600,
            mode,
            nlink: 1,
            uid: 0,
            gid: 0,
            kind,
            _pad: [0; 7],
        }
    }

    extern "C" fn mock_resolve(ctx: *mut u8, rel: *const u8, rel_len: usize, follow: u32, out: *mut mnt::VfsStat) -> i32 {
        let v = unsafe { &*(ctx as *const MockVol) };
        let rel_s = core::str::from_utf8(unsafe { core::slice::from_raw_parts(rel, rel_len) }).unwrap_or("");
        let st = match rel_s {
            "" => mk_stat(INO_ROOT, mnt::VFS_KIND_DIR, 0),
            "hello.txt" => mk_stat(INO_HELLO, mnt::VFS_KIND_REGULAR, v.payload.len() as u64),
            "link" if follow != 0 => mk_stat(INO_HELLO, mnt::VFS_KIND_REGULAR, v.payload.len() as u64),
            "link" => mk_stat(INO_LINK, mnt::VFS_KIND_SYMLINK, 9),
            "sub" => mk_stat(INO_SUB, mnt::VFS_KIND_DIR, 0),
            "loop" if follow != 0 => return -ELOOP,
            "loop" => mk_stat(INO_LOOP, mnt::VFS_KIND_SYMLINK, 4),
            other => {
                if let Some(name) = other.strip_prefix("sub/") {
                    if let Some((ino, _)) = v.sub_files.iter().find(|(_, n)| n == name) {
                        mk_stat(*ino, mnt::VFS_KIND_REGULAR, 16)
                    } else {
                        return -ENOENT;
                    }
                } else {
                    return -ENOENT;
                }
            }
        };
        unsafe { out.write(st) };
        0
    }

    extern "C" fn mock_stat_ino(ctx: *mut u8, ino: u64, out: *mut mnt::VfsStat) -> i32 {
        let v = unsafe { &*(ctx as *const MockVol) };
        let st = match ino {
            INO_ROOT | INO_SUB => mk_stat(ino, mnt::VFS_KIND_DIR, 0),
            INO_HELLO => mk_stat(INO_HELLO, mnt::VFS_KIND_REGULAR, v.payload.len() as u64),
            INO_LINK => mk_stat(INO_LINK, mnt::VFS_KIND_SYMLINK, 9),
            _ => return -ENOENT,
        };
        unsafe { out.write(st) };
        0
    }

    extern "C" fn mock_read_dir(
        ctx: *mut u8,
        dir_ino: u64,
        cursor: u64,
        max_entries: usize,
        out_buf: *mut u8,
        out_cap: usize,
        out_written: *mut usize,
        out_next: *mut u64,
    ) -> i32 {
        let v = unsafe { &*(ctx as *const MockVol) };
        let all: Vec<(u64, u8, &[u8])> = if dir_ino == INO_ROOT {
            vec![
                (INO_HELLO, mnt::VFS_KIND_REGULAR, b"hello.txt"),
                (INO_LINK, mnt::VFS_KIND_SYMLINK, b"link"),
                (INO_SUB, mnt::VFS_KIND_DIR, b"sub"),
            ]
        } else if dir_ino == INO_SUB {
            v.sub_files.iter().map(|(ino, n)| (*ino, mnt::VFS_KIND_REGULAR, n.as_bytes())).collect()
        } else {
            return -ENOTDIR;
        };
        let dst = unsafe { core::slice::from_raw_parts_mut(out_buf, out_cap) };
        let mut idx = cursor as usize;
        let mut pos = 0usize;
        let mut emitted = 0usize;
        while idx < all.len() && emitted < max_entries {
            let (ino, kind, name) = all[idx];
            let need = 10 + name.len();
            if pos + need > dst.len() {
                break;
            }
            dst[pos..pos + 8].copy_from_slice(&ino.to_le_bytes());
            dst[pos + 8] = kind;
            dst[pos + 9] = name.len() as u8;
            dst[pos + 10..pos + need].copy_from_slice(name);
            pos += need;
            idx += 1;
            emitted += 1;
        }
        unsafe {
            *out_written = pos;
            *out_next = if idx >= all.len() { u64::MAX } else { idx as u64 };
        }
        0
    }

    extern "C" fn mock_open_file(_ctx: *mut u8, ino: u64, out_handle: *mut u64) -> i32 {
        if ino == INO_HELLO {
            unsafe { *out_handle = 100 };
            0
        } else {
            -ENOENT
        }
    }

    extern "C" fn mock_read_file(ctx: *mut u8, handle: u64, offset: u64, out: *mut u8, len: usize, out_read: *mut usize) -> i32 {
        if handle != 100 {
            return -EBADF;
        }
        let v = unsafe { &*(ctx as *const MockVol) };
        let off = offset as usize;
        let n = if off >= v.payload.len() { 0 } else { (v.payload.len() - off).min(len) };
        if n > 0 {
            unsafe { core::ptr::copy_nonoverlapping(v.payload.as_ptr().add(off), out, n) };
        }
        unsafe { *out_read = n };
        0
    }

    extern "C" fn mock_close_file(ctx: *mut u8, _handle: u64) -> i32 {
        let v = unsafe { &*(ctx as *const MockVol) };
        v.close_calls.fetch_add(1, Ordering::SeqCst);
        0
    }

    extern "C" fn mock_read_link(_ctx: *mut u8, ino: u64, out: *mut u8, cap: usize, out_len: *mut usize) -> i32 {
        if ino != INO_LINK {
            return -EINVAL;
        }
        let target = b"hello.txt";
        let n = target.len().min(cap);
        unsafe {
            core::ptr::copy_nonoverlapping(target.as_ptr(), out, n);
            *out_len = n;
        }
        0
    }

    extern "C" fn mock_statfs(_ctx: *mut u8, out: *mut mnt::VfsStatVfs) -> i32 {
        let mut label = [0u8; 62];
        label[..7].copy_from_slice(b"USBTEST");
        unsafe {
            out.write(mnt::VfsStatVfs {
                block_size: 4096,
                total_blocks: 65536,
                free_blocks: 12345,
                total_inodes: 4096,
                free_inodes: 2048,
                max_name_len: 255,
                fs_kind: 3,
                read_only: 1,
                label_len: 7,
                label,
            });
        }
        0
    }

    extern "C" fn mock_unmount(ctx: *mut u8) -> i32 {
        let boxed = unsafe { Box::from_raw(ctx as *mut MockVol) };
        boxed.unmount_calls.fetch_add(1, Ordering::SeqCst);
        0
    }

    let payload: Vec<u8> = (0..8192).map(|i| ((i * 29 + 7) & 0xFF) as u8).collect();
    let sub_files: Vec<(u64, String)> = (0..75u64).map(|i| (1000 + i, format!("f_{i:03}.bin"))).collect();
    let unmount_calls = Arc::new(AtomicUsize::new(0));
    let close_calls = Arc::new(AtomicUsize::new(0));
    let vol = Box::into_raw(Box::new(MockVol {
        payload: payload.clone(),
        sub_files,
        unmount_calls: unmount_calls.clone(),
        close_calls: close_calls.clone(),
    }));
    let ops = mnt::MountedFsOps {
        ctx: vol as *mut u8,
        resolve: mock_resolve,
        stat_ino: mock_stat_ino,
        read_dir: mock_read_dir,
        open_file: mock_open_file,
        read_file: mock_read_file,
        close_file: mock_close_file,
        read_link: mock_read_link,
        statfs: mock_statfs,
        unmount: mock_unmount,
    };

    let mount_id = unsafe { mnt::mount_vfs("usb0p1", true, &ops) }.expect("mount /mnt/usb0p1");
    assert_eq!(mnt::list_mounts(), vec![(mount_id, "usb0p1".to_string())]);
    assert!(list_dir_via_c_api("/").iter().any(|(n, k)| n == "mnt" && *k == DT_DIR));
    assert_eq!(list_dir_via_c_api("/mnt"), vec![("usb0p1".to_string(), DT_DIR)]);

    // 1. open / read / pread64 / lseek64 / mmap(is_file + read_at)
    let c_hello = CString::new("/mnt/usb0p1/hello.txt").unwrap();
    let fd = unsafe { open(c_hello.as_ptr(), 0, 0) };
    assert!(fd >= 0);
    assert!(mmap_file(fd).is_some());
    assert_eq!(lseek64(fd, 0, 2) as usize, payload.len());
    assert_eq!(lseek64(fd, 100, 0), 100);
    let mut chunk = [0u8; 64];
    assert_eq!(unsafe { read(fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) }, 64);
    assert_eq!(&chunk, &payload[100..164]);
    let mut pread_buf = [0u8; 32];
    assert_eq!(unsafe { pread64(fd, pread_buf.as_mut_ptr() as *mut c_void, pread_buf.len(), 5000) }, 32);
    assert_eq!(&pread_buf, &payload[5000..5032]);
    let mut mmap_buf = vec![0u8; 4096];
    assert_eq!(file(fd).unwrap().read_at(4096, &mut mmap_buf), Ok(4096));
    assert_eq!(&mmap_buf[..], &payload[4096..8192]);
    assert_eq!(close(fd), 0);
    assert_eq!(close_calls.load(Ordering::SeqCst), 1);

    // 2. stat64 (follows symlink), lstat64 (no follow), fstatat64 (AT_SYMLINK_NOFOLLOW), readlink, ELOOP
    let c_link = CString::new("/mnt/usb0p1/link").unwrap();
    let mut st = unsafe { core::mem::zeroed::<Stat64>() };
    assert_eq!(unsafe { stat64(c_link.as_ptr(), &mut st) }, 0);
    assert_eq!(st.ino, INO_HELLO);
    assert_eq!(st.size as usize, payload.len());
    assert_eq!(unsafe { lstat64(c_link.as_ptr(), &mut st) }, 0);
    assert_eq!(st.ino, INO_LINK);
    assert_eq!(st.mode & 0o170000, 0o120000);
    let mut rl = [0u8; 64];
    let rlen = unsafe { readlink(c_link.as_ptr(), rl.as_mut_ptr() as *mut c_char, rl.len()) };
    assert_eq!(rlen, 9);
    assert_eq!(&rl[..9], b"hello.txt");
    let c_loop = CString::new("/mnt/usb0p1/loop").unwrap();
    assert_eq!(unsafe { stat64(c_loop.as_ptr(), &mut st) }, -1);
    assert_eq!(test_env::last_errno(), ELOOP);

    // 3. opendir / readdir64 (streaming > 64 entries) + DT_LNK + statvfs
    let root_ents = list_dir_via_c_api("/mnt/usb0p1");
    assert_eq!(
        root_ents,
        vec![
            ("hello.txt".to_string(), DT_REG),
            ("link".to_string(), DT_LNK),
            ("sub".to_string(), DT_DIR),
        ]
    );
    let sub_ents = list_dir_via_c_api("/mnt/usb0p1/sub");
    assert_eq!(sub_ents.len(), 75, "streaming DirStream must fetch across 64-entry batches");
    let mut sv = unsafe { core::mem::zeroed::<StatVfs>() };
    let c_mnt = CString::new("/mnt/usb0p1").unwrap();
    assert_eq!(unsafe { statvfs(c_mnt.as_ptr(), &mut sv) }, 0);
    assert_eq!((sv.bsize, sv.blocks, sv.bfree, sv.flag), (4096, 65536, 12345, ST_RDONLY));

    // 4. All mutating calls return EROFS
    let c_new = CString::new("/mnt/usb0p1/new.txt").unwrap();
    let c_subnew = CString::new("/mnt/usb0p1/newdir").unwrap();
    assert_eq!(unsafe { open(c_hello.as_ptr(), 1 /* O_WRONLY */, 0) }, -1);
    assert_eq!(test_env::last_errno(), EROFS);
    assert_eq!(unsafe { open(c_new.as_ptr(), O_CREAT | O_RDWR, 0o644) }, -1);
    assert_eq!(test_env::last_errno(), EROFS);
    assert_eq!(unsafe { mkdir(c_subnew.as_ptr(), 0o755) }, -1);
    assert_eq!(test_env::last_errno(), EROFS);
    assert_eq!(unsafe { unlink(c_hello.as_ptr()) }, -1);
    assert_eq!(test_env::last_errno(), EROFS);
    assert_eq!(unsafe { rename(c_hello.as_ptr(), c_new.as_ptr()) }, -1);
    assert_eq!(test_env::last_errno(), EROFS);

    // 5. Sudden USB hot-unplug while a file FD and DIR* remain open!
    let open_fd = unsafe { open(c_hello.as_ptr(), 0, 0) };
    assert!(open_fd >= 0);
    // SAFETY: the mock PAL chooses both addresses. Only the private view
    // permits writes, and the first page is populated before use.
    unsafe {
        assert_eq!(heap::mmap_impl(core::ptr::null_mut(), PAGE, 3, 1, open_fd, 0), heap::MAP_FAILED);
    }
    assert_eq!(test_env::last_errno(), EACCES);
    let mapped = map(open_fd, 2 * PAGE, 2);
    assert!(heap::file_fault(mapped as usize, false));
    assert_eq!(unsafe { mapped.read() }, payload[0]);
    let c_sub = CString::new("/mnt/usb0p1/sub").unwrap();
    let open_dir = unsafe { opendir(c_sub.as_ptr()) };
    assert!(!open_dir.is_null());

    // A waiter owns no drain guard. Detaching wakes it even while
    // another open description still holds an exclusive lock.
    // SAFETY: the symlink path remains live during open.
    let blocked = unsafe { open(c_link.as_ptr(), 0, 0) };
    assert!(blocked >= 0);
    assert_eq!(flock(open_fd, 2), 0);
    std::thread::scope(|s| {
        let waiter = s.spawn(|| (flock(blocked, 1), test_env::last_errno()));
        test_env::await_parked(1);
        mnt::unmount_vfs(mount_id).expect("unmount_vfs succeeds cleanly");
        assert_eq!(waiter.join().unwrap(), (-1, ENODEV));
    });
    assert_eq!(close(blocked), 0);
    assert_eq!(unmount_calls.load(Ordering::SeqCst), 1, "unmount callback must run exactly once");
    assert!(mnt::list_mounts().is_empty());

    // Subsequent operations on already-open FD and DIR* MUST fail cleanly with ENODEV!
    let mut after_buf = [0u8; 16];
    assert_eq!(unsafe { read(open_fd, after_buf.as_mut_ptr() as *mut c_void, after_buf.len()) }, -1);
    assert_eq!(test_env::last_errno(), ENODEV);
    assert_eq!(unsafe { fstat64(open_fd, &mut st) }, -1);
    assert_eq!(test_env::last_errno(), ENODEV);
    assert_eq!(file(open_fd).unwrap().read_at(0, &mut after_buf), Err(ENODEV));
    assert_eq!(lseek64(open_fd, 0, 2), -1);
    assert_eq!(test_env::last_errno(), ENODEV);
    assert!(!heap::file_fault(mapped as usize + PAGE, false));
    test_env::set_errno(0);
    assert!(unsafe { readdir64(open_dir) }.is_null());
    assert_eq!(test_env::last_errno(), ENODEV);

    // Closing detached handles succeeds cleanly without calling into freed ctx!
    assert_eq!(close(open_fd), 0);
    assert_eq!(unsafe { closedir(open_dir) }, 0);
    assert_eq!(heap::munmap_impl(mapped.cast(), 2 * PAGE), 0);
    assert_eq!(close_calls.load(Ordering::SeqCst), 1, "detached close must not call freed ops.close_file");
}

// --- PAL v20: the code pool's Store protocol and checked code publication ----------------------

use makepad_os_core::abi::{
    StoreHold, StorePublishResult, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION, PAL_CODE_SYNC_ALL_CORES, PAL_CODE_SYNC_CHECKED, PAL_NO_SOURCE_FENCE, PAL_SELECTOR_LEN,
    STORE_HOLD_CLAIM, STORE_HOLD_COLLECT, STORE_HOLD_LEASE, STORE_PUBLISH_COMMITTED, STORE_PUBLISH_INDETERMINATE, STORE_PUBLISH_MISMATCH,
};
use makepad_os_core::pool_wire::{Digest32, FileId16, GenTuple, SelectorV2};
use test_env::DiskFault;

const POOL: &[u8] = b"/cache/code/selector.bin";

/// Generation `g`'s selector, its previous generation `g - 1`.
fn pool_selector(g: u64) -> [u8; PAL_SELECTOR_LEN] {
    let tuple = |g: u64| GenTuple { generation: g, index_id: FileId16([g as u8; 16]), root_len: 64, root_sha256: Digest32([g as u8; 32]) };
    SelectorV2::new(tuple(g), (g > 1).then(|| tuple(g - 1))).unwrap().encode().unwrap()
}

/// Here a generation's closure is its one pack.
fn pack_of(g: u64) -> Vec<u8> {
    format!("/cache/code/packs/{g}.pack").into_bytes()
}

fn source_fence() -> (u64, u64) {
    ((pal().store_source_seq)(), source_overlay_gen())
}

fn publish(expected: Option<&[u8; PAL_SELECTOR_LEN]>, candidate: &[u8; PAL_SELECTOR_LEN], fence: (u64, u64)) -> (i32, StorePublishResult) {
    let mut out = StorePublishResult::ZERO;
    let expected = expected.map_or(core::ptr::null(), |bytes| bytes.as_ptr());
    let status = unsafe { __mkp_store_compare_publish(POOL.as_ptr(), POOL.len(), expected, candidate.as_ptr(), fence.0, fence.1, &mut out) };
    (status, out)
}

fn pool_hold(kind: u32, key: &[u8]) -> Result<StoreHold, i32> {
    let mut out = StoreHold::ZERO;
    match unsafe { __mkp_store_hold(kind, POOL.as_ptr(), POOL.len(), key.as_ptr(), key.len(), &mut out) } {
        0 => Ok(out),
        e => Err(e),
    }
}

fn collect_delete(gc: &StoreHold, key: &[u8]) -> i32 {
    unsafe { __mkp_store_collect_delete(gc.handle, key.as_ptr(), key.len()) }
}

/// One pass of a collector: it keeps what the selector, every lease and every claim names and
/// deletes the other packs. Returns what it deleted.
fn collect_pool() -> Result<Vec<Vec<u8>>, i32> {
    let gc = pool_hold(STORE_HOLD_COLLECT, b"")?;
    let closure = |selector: &[u8]| {
        let selector = SelectorV2::decode(selector).unwrap();
        [Some(selector.current), selector.previous].into_iter().flatten().map(|t| pack_of(t.generation))
    };
    let mut keep: std::collections::BTreeSet<Vec<u8>> = gc.selector().into_iter().flat_map(|s| closure(&s[..])).collect();
    let need = unsafe { __mkp_store_list_holds(POOL.as_ptr(), POOL.len(), core::ptr::null_mut(), 0) };
    let mut list = vec![0; need as usize];
    assert_eq!(unsafe { __mkp_store_list_holds(POOL.as_ptr(), POOL.len(), list.as_mut_ptr(), list.len()) }, need);
    let mut records = list.as_slice();
    while let [kind, len, rest @ ..] = records {
        let (bytes, tail) = rest.split_at(usize::from(*len));
        if u32::from(*kind) == STORE_HOLD_LEASE { keep.extend(closure(bytes)); } else { keep.insert(bytes.to_vec()); }
        records = tail;
    }
    let doomed: Vec<_> = stored_keys(b"/cache/code/packs/").into_iter().filter(|key| !keep.contains(key)).collect();
    let deleted = doomed.iter().map(|key| collect_delete(&gc, key)).find(|&status| status != 0);
    assert_eq!(unsafe { __mkp_store_release(gc.handle) }, 0);
    deleted.map_or(Ok(doomed), Err)
}

#[test]
fn pal_v20_table_is_complete_and_its_code_caps_honest() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let table = pal();
    assert_eq!((table.magic, table.version), (KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION));
    let slots = [
        table.store_compare_publish as usize, table.store_hold as usize, table.store_release as usize,
        table.store_list_holds as usize, table.store_collect_delete as usize, table.code_publish_sync as usize,
        table.code_publish_caps as usize,
    ];
    assert!(slots.iter().all(|&f| f != 0), "every v20 entry is set");
    // No entry answers ENOSYS: each does its work on an empty pool.
    assert_eq!((table.store_list_holds)(POOL.as_ptr(), POOL.len(), core::ptr::null_mut(), 0), 0, "no holds yet");
    assert_eq!((table.store_release)(7), -EBADF);
    assert_eq!(pool_hold(STORE_HOLD_LEASE, b""), Err(-ENOENT), "a cold pool has nothing to lease");
    // The mock checks every range and serializes no other core, and says exactly that.
    assert_eq!((table.code_publish_caps)(), PAL_CODE_SYNC_CHECKED);
    assert_eq!((table.code_publish_caps)() & PAL_CODE_SYNC_ALL_CORES, 0);
    assert_eq!((table.code_publish_sync)(0x1000, 16), -EFAULT, "a checked sync refuses what is not JIT code");
}

#[test]
fn store_compare_publish_commits_only_what_the_caller_expected() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let (g1, g2, g3) = (pool_selector(1), pool_selector(2), pool_selector(3));
    // A damaged selector is never compared against or replaced.
    persist_put(POOL, &[0xA5; PAL_SELECTOR_LEN]).unwrap();
    assert_eq!(publish(None, &g1, source_fence()).0, -test_env::EBADMSG);
    assert_eq!(pool_hold(STORE_HOLD_LEASE, b""), Err(-test_env::EBADMSG));
    test_env::with_store(|s| s.delete_kv(POOL).unwrap());

    let (status, out) = publish(None, &g1, source_fence());
    assert_eq!((status, out.generation), (STORE_PUBLISH_COMMITTED, 1), "a cold pool expects absence");
    assert_eq!(stored_value(POOL).unwrap(), g1);
    let seq = (pal().store_seq)();
    let untouched = |why: &str| {
        assert_eq!((pal().store_seq)(), seq, "{why}: nothing was written");
        assert_eq!(stored_value(POOL).unwrap(), g1, "{why}");
    };

    let (status, out) = publish(None, &g2, source_fence());
    assert_eq!((status, out.observed()), (STORE_PUBLISH_MISMATCH, Some(&g1)), "a stale absence sees the selector in place");
    untouched("stale absence");
    assert_eq!(publish(Some(&g3), &g2, source_fence()).0, STORE_PUBLISH_MISMATCH);
    untouched("stale bytes");
    assert_eq!(publish(Some(&g1), &g1, source_fence()).0, STORE_PUBLISH_MISMATCH, "the selector in place is no advance");
    untouched("same bytes");
    assert_eq!(publish(Some(&g1), &pool_selector(5), source_fence()).0, -test_env::EBADMSG, "a candidate that skips its previous");
    untouched("invalid advance");

    let stale = source_fence();
    test_env::with_store(|s| s.put_kv(b"/overlay/src/edit.rs", b"edit").unwrap());
    let (status, out) = publish(Some(&g1), &g2, stale);
    assert_eq!((status, out.observed()), (STORE_PUBLISH_MISMATCH, Some(&g1)), "a stored source edit since the fence");
    assert_eq!(out.source_seq, (pal().store_source_seq)());
    let seq = (pal().store_seq)();
    let pinned = source_fence();
    source_changed();
    let (status, out) = publish(Some(&g1), &g2, pinned);
    assert_eq!((status, out.observed()), (STORE_PUBLISH_MISMATCH, Some(&g1)), "a source edit still in RAM");
    assert_eq!(((pal().store_seq)(), stored_value(POOL).unwrap()), (seq, g1.to_vec()));

    let (status, out) = publish(Some(&g1), &g2, source_fence());
    assert_eq!((status, out.generation, out.observed()), (STORE_PUBLISH_COMMITTED, 2, None));
    assert!(out.store_seq > seq);
    assert_eq!(stored_value(POOL).unwrap(), g2);
    assert_eq!(publish(Some(&g2), &g3, (PAL_NO_SOURCE_FENCE, 0)).0, STORE_PUBLISH_COMMITTED, "a candidate that pins no sources");
    assert_eq!(stored_value(POOL).unwrap(), g3);
}

#[test]
fn store_compare_publish_reports_a_failure_after_the_write_began_as_indeterminate() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let (g1, g2, g3) = (pool_selector(1), pool_selector(2), pool_selector(3));
    assert_eq!(publish(None, &g1, source_fence()).0, STORE_PUBLISH_COMMITTED);

    test_env::DISK_FAULT.set(DiskFault::FirstFlush);
    assert_eq!(publish(Some(&g1), &g2, source_fence()).0, -EIO, "a failure before the write began is a plain error");
    assert_eq!(stored_value(POOL).unwrap(), g1);

    test_env::DISK_FAULT.set(DiskFault::SuperblockLost);
    assert_eq!(publish(Some(&g1), &g2, source_fence()).0, STORE_PUBLISH_INDETERMINATE);
    assert_eq!(stored_value(POOL).unwrap(), g1, "this time the old selector is the durable one");

    test_env::DISK_FAULT.set(DiskFault::FlushAfterSuperblock);
    assert_eq!(publish(Some(&g1), &g2, source_fence()).0, STORE_PUBLISH_INDETERMINATE);
    assert_eq!(stored_value(POOL).unwrap(), g2, "and this time the candidate is");
    assert_eq!(test_env::DISK_FAULT.get(), DiskFault::None, "every fault was met");
    assert_eq!(publish(Some(&g2), &g3, source_fence()).0, STORE_PUBLISH_COMMITTED, "the writer re-reads and goes on");
}

#[test]
fn a_named_pools_namespace_refuses_unauthorized_changes() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let (g1, g2) = (pool_selector(1), pool_selector(2));
    persist_put(&pack_of(1), b"one").unwrap();
    persist_put(b"/cache/code/packs/loose.pack", b"debris").unwrap();
    assert_eq!(publish(None, &g1, source_fence()).0, STORE_PUBLISH_COMMITTED);

    assert_eq!(persist_put(POOL, &g2), Err(EACCES), "only the conditional publish writes the selector");
    assert_eq!(persist_delete(POOL), Err(EACCES));
    assert_eq!(persist_put(&pack_of(1), b"rogue"), Err(EEXIST), "a published file never changes");
    let pack = CString::new(pack_of(1)).unwrap();
    unsafe {
        assert_eq!(unlink(pack.as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(rename(pack.as_ptr(), c"/cache/stolen.pack".as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(rename(c"/cache/code".as_ptr(), c"/cache/moved".as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EACCES);
    }
    assert!(stored_value(b"/cache/stolen.pack").is_none() && stored_keys(b"/cache/moved/").is_empty(), "nothing was half moved");
    assert_eq!(stored_value(&pack_of(1)).unwrap(), b"one");

    persist_put(&pack_of(2), b"two").unwrap();
    assert_eq!(persist_put(&pack_of(2), b"two again"), Err(EEXIST), "a new key may be staged once");
    let claim = pool_hold(STORE_HOLD_CLAIM, &pack_of(3)).unwrap();
    persist_put(&pack_of(3), b"three, first part").unwrap();
    persist_put(&pack_of(3), b"three").unwrap();

    let gc = pool_hold(STORE_HOLD_COLLECT, b"").unwrap();
    assert_eq!(gc.selector(), Some(&g1));
    assert_eq!(pool_hold(STORE_HOLD_COLLECT, b""), Err(-test_env::EBUSY), "one collector per pool");
    assert_eq!(collect_delete(&gc, &pack_of(3)), -test_env::EBUSY, "a claim beats the collector");
    assert_eq!(collect_delete(&gc, POOL), -EACCES);
    assert_eq!(collect_delete(&gc, b"/cache/elsewhere"), -EINVAL);
    assert_eq!(collect_delete(&claim, b"/cache/code/packs/loose.pack"), -EBADF, "a claim is no collector");
    assert_eq!(collect_delete(&gc, b"/cache/code/packs/loose.pack"), 0);
    assert!(stored_value(b"/cache/code/packs/loose.pack").is_none());
    assert_eq!(unsafe { __mkp_store_release(gc.handle) }, 0);

    assert_eq!(unsafe { __mkp_store_release(claim.handle) }, 0);
    assert_eq!(persist_put(&pack_of(3), b"rogue"), Err(EEXIST), "an unclaimed file is published");
    persist_put(b"/cache/other/key", b"x").unwrap();
    persist_delete(b"/cache/other/key").unwrap();
}

#[test]
fn a_lease_keeps_its_generation_until_the_last_one_is_released() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(256);
    let (g1, g2, g3) = (pool_selector(1), pool_selector(2), pool_selector(3));
    for g in 1..=3 {
        persist_put(&pack_of(g), b"pack").unwrap();
    }
    assert_eq!(publish(None, &g1, source_fence()).0, STORE_PUBLISH_COMMITTED);
    let leases = [pool_hold(STORE_HOLD_LEASE, b"").unwrap(), pool_hold(STORE_HOLD_LEASE, b"").unwrap()];
    assert!(leases.iter().all(|lease| lease.selector() == Some(&g1)), "a lease pins the selector it read");
    assert_eq!(publish(Some(&g1), &g2, source_fence()).0, STORE_PUBLISH_COMMITTED);
    assert_eq!(publish(Some(&g2), &g3, source_fence()).0, STORE_PUBLISH_COMMITTED);
    persist_put(b"/cache/code/packs/9.pack", b"orphan").unwrap();

    assert_eq!(collect_pool(), Ok(vec![b"/cache/code/packs/9.pack".to_vec()]), "the leased generation stays");
    assert_eq!(persist_put(&pack_of(1), b"rogue"), Err(EEXIST));
    assert_eq!(persist_delete(&pack_of(1)), Err(EACCES));

    let gc = pool_hold(STORE_HOLD_COLLECT, b"").unwrap();
    let late = pool_hold(STORE_HOLD_LEASE, b"").unwrap();
    assert_eq!(collect_delete(&gc, &pack_of(1)), -EAGAIN, "a lease taken while a collector works fences it");
    assert_eq!(stored_value(&pack_of(1)).unwrap(), b"pack");
    for hold in [gc, late, leases[0]] {
        assert_eq!(unsafe { __mkp_store_release(hold.handle) }, 0);
    }
    assert_eq!(unsafe { __mkp_store_release(leases[0].handle) }, -EBADF, "released once");
    assert_eq!(collect_pool(), Ok(Vec::new()), "one lease still pins generation 1");

    assert_eq!(unsafe { __mkp_store_release(leases[1].handle) }, 0);
    assert_eq!(collect_pool(), Ok(vec![pack_of(1)]), "the last release lets the next pass clean up");
    assert!(stored_value(&pack_of(1)).is_none());
    assert!(stored_value(&pack_of(2)).is_some() && stored_value(&pack_of(3)).is_some(), "the selector's two generations stay");
}

#[test]
fn checked_code_publication_reports_every_failure() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let table = pal();
    test_env::add_code_range(0x4000_0000, 0x1_0000);
    assert_eq!((table.code_publish_sync)(0x4000_0100, 0x200), 0);
    assert_eq!((table.code_publish_sync)(0x4000_0000, 0), -EINVAL, "an empty range");
    assert_eq!((table.code_publish_sync)(u64::MAX - 8, 16), -EINVAL, "a wrapping range");
    assert_eq!((table.code_publish_sync)(0x4000_ff00, 0x200), -EFAULT, "a range past the end of the code");
    test_env::CODE_SYNC_ERRNO.set(EIO);
    assert_eq!((table.code_publish_sync)(0x4000_0100, 0x200), -EIO, "an injected failure is reported");
    assert_eq!((table.code_publish_sync)(0x4000_0100, 0x200), 0, "once");
    (table.icache_sync)(0x4000_0100, 0x200);
}
