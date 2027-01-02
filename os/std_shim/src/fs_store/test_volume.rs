// Files, descriptors and whole-volume scenarios for any test crate that mounts a real driver
// on the shim. `tests.rs`, the shim's own suite, builds on them.
use super::*;
use std::ffi::CString;

fn assert_park_and_wake(before: [usize; 3]) {
    let [waits, wakes, yields] = test_env::pal_counts();
    assert!(waits > before[0], "contended acquisition must call futex_wait");
    assert!(wakes > before[1], "contended unlock must call futex_wake");
    assert_eq!(yields, before[2], "lock acquisition must not call thread_yield");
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
