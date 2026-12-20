//! Exercise the resident shim's Linux syscall ABI on a sector-backed MPFS volume.
#![cfg(feature = "mpfs")]

extern crate alloc;
#[path = "../../../../std_shim/src/fs_store.rs"]
mod fs_store;
use fs_store::*;
use fs_store::mnt as shim;
#[path = "../src/native.rs"]
mod native;

use fs_common::cache::MemBlockReader;
use fs_common::fs_mpfs::{Mpfs, BLOCK_SIZE, ROOT};
use fs_common::{path, BlockReader, BlockWriter, FileKind, FsError, FsKind, FsStat, ReadWriteFs, Rename, SectorDevice};
use fs_store::tests::{TestFd, TestVolume, CACHE};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
struct Disk {
    image: Arc<Mutex<MemBlockReader>>,
    fail_write: Arc<AtomicBool>,
    fail_flush: Arc<AtomicBool>,
}

impl Disk {
    fn new(image: MemBlockReader) -> Self {
        Self { image: Arc::new(Mutex::new(image)), fail_write: Arc::default(), fail_flush: Arc::default() }
    }

    fn snapshot(&self) -> Self { Self::new(self.image.lock().unwrap().clone()) }
}

impl BlockReader for Disk {
    fn sector_size(&self) -> u32 { self.image.lock().unwrap().sector_size() }
    fn sector_count(&self) -> u64 { self.image.lock().unwrap().sector_count() }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.image.lock().unwrap().read_sectors(lba, buf)
    }
}

impl BlockWriter for Disk {
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), FsError> {
        if self.fail_write.swap(false, Ordering::Relaxed) { return Err(FsError::Io); }
        self.image.lock().unwrap().write_sectors(lba, buf)
    }
    fn flush(&mut self) -> Result<(), FsError> {
        if self.fail_flush.swap(false, Ordering::Relaxed) { return Err(FsError::Io); }
        self.image.lock().unwrap().flush()
    }
}

impl TestVolume for Disk {
    const KIND: u32 = FsKind::Mpfs as u32;
    const CAPACITY: usize = 512 * BLOCK_SIZE;

    fn reset_stats(&self) { self.image.lock().unwrap().reset_stats(); }
    fn read_calls(&self) -> u64 { self.image.lock().unwrap().read_calls() }

    fn remount(self, path: &str) -> u32 {
        let fs = Mpfs::mount(SectorDevice::new(self).unwrap()).unwrap();
        native::mount_rw::<Disk, _>(path, fs, CACHE).unwrap()
    }

    fn format(path: &str) -> (Self, u32) {
        let disk = Self::new(MemBlockReader::new(vec![0; Self::CAPACITY], 512).unwrap());
        let fs = Mpfs::format(SectorDevice::new(disk.clone()).unwrap(), [1; 16], "Home").unwrap();
        let id = native::mount_rw::<Disk, _>(path, fs, CACHE).unwrap();
        (disk, id)
    }

    // Observe the last committed transaction without giving close or unmount
    // a chance to write back any additional state.
    fn assert_committed(&self, name: &str, at: u64, expected: &[u8]) {
        let image = self.image.lock().unwrap().clone();
        let mut fs = Mpfs::mount(SectorDevice::new(image).unwrap()).unwrap();
        let ino = fs.lookup(ROOT, name).unwrap().ino;
        let mut bytes = vec![0; expected.len()];
        assert_eq!(fs.read(ino, at, &mut bytes), Ok(bytes.len()));
        assert_eq!(bytes, expected);
    }
}

#[test]
fn home_syscalls_persist_across_remount() { fs_store::tests::home_syscalls_persist_across_remount::<Disk>(); }

#[test]
fn nested_mount_resolves_only_whole_components() { fs_store::tests::nested_mount_resolves_only_whole_components::<Disk>(); }

#[test]
fn mounted_advisory_locks_and_hot_journal_probe() { fs_store::tests::mounted_advisory_locks_and_hot_journal_probe::<Disk>(); }

#[test]
fn streaming_evicts_dirty_pages_and_keeps_cache_bounded() { fs_store::tests::streaming_evicts_dirty_pages_and_keeps_cache_bounded::<Disk>(); }

#[test]
fn shared_mappings_sync_with_descriptors_and_private_pages_diverge() { fs_store::tests::shared_mappings_sync_with_descriptors_and_private_pages_diverge::<Disk>(); }

#[test]
fn sparse_mapping_faults_only_touched_pages_and_reclaims_them() { fs_store::tests::sparse_mapping_faults_only_touched_pages_and_reclaims_them::<Disk>(); }

#[test]
fn failed_close_and_eject_keep_dirty_data_available_for_retry() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let (disk, id) = Disk::format("/home");
    let fd = TestFd::open("retry", true, true, false).unwrap().unwrap();
    fd.write(0, b"old").unwrap();
    fd.sync().unwrap();
    let data = [17; BLOCK_SIZE];
    fd.write(0, &data).unwrap();
    disk.fail_write.store(true, Ordering::Relaxed);
    assert_eq!(fd.close().unwrap_err().raw_os_error(), Some(5));
    disk.fail_flush.store(true, Ordering::Relaxed);
    assert_eq!(shim::unmount_vfs(id), Err(5));
    disk.assert_committed("retry", 0, b"old");
    let reader = TestFd::open("retry", false, false, false).unwrap().unwrap();
    let mut buf = [0; BLOCK_SIZE];
    reader.read(0, &mut buf).unwrap();
    assert_eq!(buf, data);
    reader.sync().unwrap();
    disk.assert_committed("retry", 0, &data);
    drop(reader);
    shim::unmount_vfs(id).unwrap();
}

mod sqlite {
    use super::*;
    use makepad_sqlite::{lock::ProcessLock, Connection, PageStore, PageStoreSet, StoreKind,
        StoreLock, StoreOpenOptions};
    use std::{io, sync::OnceLock, time::Duration};

    impl PageStore for TestFd {
        fn read_at(&self, at: u64, buf: &mut [u8]) -> io::Result<()> { self.read(at, buf) }
        fn write_at(&self, at: u64, buf: &[u8]) -> io::Result<()> { self.write(at, buf) }
        fn len(&self) -> io::Result<u64> { self.len() }
        fn truncate(&self, len: u64) -> io::Result<()> { self.truncate(len) }
        fn sync(&self) -> io::Result<()> { self.sync() }
        fn lock(&self, kind: StoreLock, at: u64, len: u64) -> io::Result<bool> {
            self.lock(at, len, Some(kind == StoreLock::Exclusive), false)
        }
        fn unlock(&self, at: u64, len: u64) -> io::Result<()> {
            self.lock(at, len, None, false).map(|_| ())
        }
        fn is_write_locked(&self, at: u64, len: u64) -> io::Result<bool> {
            self.lock(at, len, Some(true), true)
        }
    }

    fn name(kind: StoreKind) -> &'static str {
        match kind {
            StoreKind::Main => "test.db", StoreKind::Journal => "test.db-journal",
            StoreKind::Wal => "test.db-wal", StoreKind::Shm => "test.db-shm",
        }
    }

    struct Stores {
        lock: Arc<ProcessLock>,
        before_unlink: Option<(Disk, OnceLock<Disk>)>,
    }

    impl Stores {
        fn new() -> Arc<Self> {
            Arc::new(Self { lock: Arc::new(ProcessLock::new()), before_unlink: None })
        }
    }

    impl PageStoreSet for Stores {
        fn open(&self, kind: StoreKind, opts: StoreOpenOptions) -> io::Result<Option<Arc<dyn PageStore>>> {
            Ok(TestFd::open(name(kind), opts.write, opts.create, opts.truncate)?
                .map(|fd| Arc::new(fd) as Arc<dyn PageStore>))
        }
        fn remove(&self, kind: StoreKind) -> io::Result<()> {
            if let (StoreKind::Journal, Some((disk, image))) = (kind, &self.before_unlink) {
                // Open also asks to remove a missing or empty journal.
                if self.open(kind, StoreOpenOptions::READ_ONLY)?.is_some() {
                    image.get_or_init(|| disk.snapshot());
                }
            }
            TestFd::remove(name(kind))
        }
        fn process_lock(&self) -> Arc<ProcessLock> { self.lock.clone() }
    }

    fn count(db: &mut Connection) -> i64 {
        db.query("SELECT COUNT(*) FROM t", &[]).unwrap().rows[0][0].as_integer().unwrap()
    }

    fn recover(wal: bool) {
        let _serial = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let (disk, id) = Disk::format("/home");
        let stores = Stores::new();
        let mut writer = Connection::open_with(stores.clone()).unwrap();
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY)", &[]).unwrap();
        if wal { writer.execute("PRAGMA journal_mode=WAL", &[]).unwrap(); }
        // Keep a write transaction open while another thread reads the last
        // committed state. No timing assumptions about the competing threads.
        std::thread::scope(|s| {
            let (request, calls) = std::sync::mpsc::channel();
            let (reply, results) = std::sync::mpsc::channel();
            let other = stores.clone();
            s.spawn(move || {
                let mut reader = Connection::open_store_read_only(other, Duration::from_millis(200)).unwrap();
                reply.send(count(&mut reader)).unwrap();
                for () in calls { reply.send(count(&mut reader)).unwrap(); }
            });
            assert_eq!(results.recv().unwrap(), 0);
            for i in 0..4 {
                writer.execute("BEGIN IMMEDIATE", &[]).unwrap();
                writer.execute("INSERT INTO t VALUES (NULL)", &[]).unwrap();
                request.send(()).unwrap();
                assert_eq!(results.recv().unwrap(), i);
                writer.execute("COMMIT", &[]).unwrap();
                request.send(()).unwrap();
                assert_eq!(results.recv().unwrap(), i + 1);
            }
        });
        let crash = if wal {
            // A torn final frame after the last complete commit.
            let log = stores.open(StoreKind::Wal, StoreOpenOptions::READ_WRITE).unwrap().unwrap();
            let end = log.len().unwrap();
            assert!(end > 32);
            log.write_at(end, &[0x5a; 15]).unwrap();
            log.sync().unwrap();
            disk.snapshot()
        } else {
            // Main pages are durable but the journal is still hot.
            let cut = Arc::new(Stores {
                lock: stores.lock.clone(), before_unlink: Some((disk, OnceLock::new())),
            });
            let mut last = Connection::open_with(cut.clone()).unwrap();
            last.execute("DELETE FROM t", &[]).unwrap();
            assert_eq!(count(&mut last), 0);
            cut.before_unlink.as_ref().unwrap().1.get().unwrap().clone()
        };
        drop(writer);
        shim::unmount_vfs(id).unwrap();
        let id = crash.remount("/home");
        let mut recovered = Connection::open_with(Stores::new()).unwrap();
        assert_eq!(count(&mut recovered), 4);
        assert_eq!(recovered.query("PRAGMA quick_check", &[]).unwrap().rows[0][0].as_text(), Some("ok"));
        drop(recovered);
        shim::unmount_vfs(id).unwrap();
    }

    #[test]
    fn rollback_restores_hot_journal_after_power_cut() { recover(false); }

    #[test]
    fn wal_preserves_committed_rows_after_torn_frame() { recover(true); }
}
