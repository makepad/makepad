//! Files.
//!
//! Longest-prefix mounts take precedence over the built-in tree. Without a
//! mounted home volume the store remains the fallback for persistent files.
//!
//! - `/std/...` is the standard-library sources, read-only: `libs/relax/compiler/std` of the Git
//!   pack (`MKPGIT01`). An image whose pack has none carries the `MKPBDL01` bundle (`MKPSTD01`),
//!   read from the block device once and kept in RAM; a path is found by binary search.
//! - A key of the store is a file at the key's path (`/apps/hello_live/src/main.rs`); opening
//!   it reads its value. Under `/home` a versioned value holds metadata and file bytes or
//!   an explicit directory. Other store directories are inferred from key prefixes.
//! - Everything the image creates lives in RAM and is gone at the next boot, except below
//!   `/home`, `/secrets` and `/cache`: a file there is a key of the store too. It is read into RAM at its first open
//!   and written back to the store (`store_put`, one atomic commit per file) when a writer
//!   closes it, at `fsync`, when it is renamed and at `flush_persistent_cache`, never per
//!   `write`; `unlink` and `rename` there delete the store's key as well. A writable file
//!   under `/cache` whose name starts with `.tmp` is only written back by its rename (the store-and-rename
//!   of an atomic file write costs one commit, not two).
//!
//! Descriptors 0, 1 and 2 are an empty input and the console. Unless the thread redirects
//! them to a file, console writes go to the kernel and stdout also goes to a test ring.

#![cfg_attr(test, allow(dead_code))]

#[cfg(test)]
extern crate alloc;

#[cfg(not(test))]
use crate::heap as path_heap;
#[cfg(not(test))]
use crate::mnt;
#[cfg(not(test))]
use crate::pthread::pthread_once;
#[cfg(not(test))]
use crate::{
    console, cstr, fail, fail_long, pal, set_errno, Lock, Racy, EACCES, EBADF, EEXIST, EINVAL, EISDIR, EMFILE, ENAMETOOLONG, ENODEV, ENOENT, ENOSYS, ENOTDIR, ENOTEMPTY, ENOTTY,
    EOPNOTSUPP, EPERM, ERANGE, EROFS, ESPIPE,
};
#[cfg(not(test))]
use crate::{EAGAIN, EFAULT, EIO, ELOOP, ENOMEM, ENOSPC, EXDEV};
#[cfg(test)]
#[path = "mnt.rs"]
pub mod mnt;
#[cfg(test)]
extern crate self as fs_store;
// Cargo also builds this file as the standalone fs_store_git_mount test crate.
#[cfg(test)]
#[path = "alloc.rs"]
pub(crate) mod heap;
#[cfg(test)]
#[path = "lru.rs"]
pub(crate) mod lru;
#[cfg(test)]
#[path = "sync.rs"]
pub(crate) mod sync;
#[cfg(test)]
#[path = "fs_store_lazy.rs"]
mod fs_store_lazy;
#[cfg(test)]
#[path = "entropy.rs"]
mod entropy;
#[cfg(test)]
#[path = "tgkill.rs"]
mod tgkill;
#[cfg(test)]
pub(crate) use sync::SignalMutex as Lock;
use crate::sync::{FutexRwLock, RawFutexMutex, RawFutexMutexGuard};
#[cfg(test)]
pub(crate) use test_env::{
    console, cstr, fail, fail_long, heap as path_heap, net_sock, pal, pthread, pthread::pthread_once, set_errno, syscall, Console, Racy, __errno_location, EACCES, EBADF, EEXIST, EFAULT, EIO,
    EAGAIN, ENOMEM, EINVAL, EISDIR, ELOOP, EMFILE, ENAMETOOLONG, ENODEV, ENOENT, ENOSPC, ENOSYS, ENOTDIR, ENOTEMPTY, ENOTSOCK, ENOTTY, EOPNOTSUPP, EPERM, ERANGE, EROFS, ESPIPE, EXDEV,
};
#[cfg(not(test))]
use crate::fs_store_lazy;
use fs_store_lazy::LazyStored;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{
    UsbBlkDeviceInfo, UsbSerialPortInfo, PAL_PROT_READ, PAL_PROT_WRITE, USB_BLK_WRITE_ALLOW, USB_BLK_WRITE_FLUSH,
    USB_BLK_WRITE_PROTECTED, USB_SERIAL_IO_POLL, USB_SERIAL_IO_WRITE, USB_SERIAL_READY_HANGUP,
    USB_SERIAL_ACM, USB_SERIAL_BRIDGE, USB_SERIAL_READY_READ, USB_SERIAL_READY_WRITE,
};
use makepad_os_core::abi::time_zone::TIME_ZONE_PATH;
use makepad_os_core::ota::Sha256;
use makepad_os_core::store::{
    decode_overlay_manifest_count, decode_overlay_manifest_entry, Bundle, GitPackExtentHeader,
    StoreSuperblock, GIT_PACK_HEADER_LEN, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK,
    STORE_EXTENT_ID_GIT_PACK_APPS, STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE, STORE_MAX_KEY_LEN,
    STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B,
};

#[path = "vault_fs.rs"]
pub mod vault_fs;
#[path = "usb_tty.rs"]
mod usb_tty;
#[path = "vfs_record.rs"]
mod vfs_record;
use vfs_record::{Kind, Metadata, VfsHeader};

const O_ACCMODE: c_int = 3;
const O_CREAT: c_int = 0o100;
const O_EXCL: c_int = 0o200;
const O_TRUNC: c_int = 0o1000;
const O_APPEND: c_int = 0o2000;
#[cfg(target_arch = "x86_64")]
const O_DIRECTORY: c_int = 0o200000;
#[cfg(target_arch = "aarch64")]
const O_DIRECTORY: c_int = 0o40000;
const O_RDWR: c_int = 2;
const O_NONBLOCK: c_int = 0o4000;
const AT_FDCWD: c_int = -100;
const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
const AT_REMOVEDIR: c_int = 0x200;
const AT_EMPTY_PATH: c_int = 0x1000;
const S_IFDIR: u32 = 0o040755;
const S_IFREG: u32 = 0o100644;
const S_IFREG_READ_ONLY: u32 = 0o100444;
const S_IFCHR: u32 = 0o020620;
const S_IFBLK: u32 = 0o060000;
const S_IFSOCK: u32 = 0o140666;
const DT_DIR: u8 = 4;
const DT_CHR: u8 = 2;
const DT_BLK: u8 = 6;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;
const ST_RDONLY: u64 = 1;
const MNT_ROOT: &[u8] = b"/mnt";
const STD_ROOT: &[u8] = b"/std";
const SRC_ROOT: &[u8] = b"/src";
const STD_IN_GIT_PREFIX: &str = "libs/relax/compiler/std";
const OVERLAY_SRC_PREFIX: &[u8] = b"/overlay/src/";
const OVERLAY_DELETED_PREFIX: &[u8] = b"/overlay/deleted/";
const GIT_MANIFEST_KEY: &[u8] = b"/git/packs/manifest.bin";
const GIT_HEAD_KEY: &[u8] = b"/git/HEAD";
/// Inflated objects kept per Git mount: blobs and the bases of deltas.
const GIT_OBJECT_LRU_CAP: usize = 12 * 1024 * 1024;
const HOME: &[u8] = b"/home";

#[path = "fs_store/proc_dev.rs"]
mod proc_dev;
pub(crate) use proc_dev::*;
#[path = "fs_store/paths.rs"]
mod paths;
use paths::*;
#[path = "fs_store/clock.rs"]
mod clock;
pub use clock::*;
#[path = "fs_store/ramfs.rs"]
mod ramfs;
pub use ramfs::*;
#[path = "fs_store/store_kv.rs"]
mod store_kv;
pub use store_kv::*;
#[path = "fs_store/fd_table.rs"]
mod fd_table;
pub(crate) use fd_table::*;
#[path = "fs_store/epoll.rs"]
mod epoll;
#[cfg(not(test))]
pub use epoll::*;
#[cfg(not(test))]
pub(crate) use epoll::{socket_ready, sockets_down};
#[path = "fs_store/eventfd.rs"]
mod eventfd;
pub use eventfd::{eventfd, eventfd_read, eventfd_write};
#[path = "fs_store/local_pair.rs"]
mod local_pair;
use local_pair::LocalEnd;
#[cfg(not(test))]
pub(crate) use local_pair::local_shutdown;
#[cfg(not(test))]
pub use local_pair::socketpair;
#[path = "fs_store/lookup.rs"]
mod lookup;
use lookup::*;
#[path = "fs_store/std_mount.rs"]
mod std_mount;
use std_mount::*;
#[path = "fs_store/git_codec.rs"]
mod git_codec;
pub use git_codec::*;
#[path = "fs_store/cache.rs"]
mod cache;
pub use cache::*;
#[path = "fs_store/git_pack_fs.rs"]
mod git_pack_fs;
pub use git_pack_fs::*;
#[path = "fs_store/overlay_fs.rs"]
mod overlay_fs;
pub use overlay_fs::*;
#[path = "fs_store/open_close.rs"]
mod open_close;
pub use open_close::*;
#[path = "fs_store/locks.rs"]
mod locks;
pub use locks::*;
#[path = "fs_store/file_io.rs"]
mod file_io;
pub use file_io::*;
#[path = "fs_store/stat_fs.rs"]
mod stat_fs;
pub use stat_fs::*;
#[path = "fs_store/namespace_ops.rs"]
mod namespace_ops;
pub use namespace_ops::*;
#[path = "fs_store/meta_ops.rs"]
mod meta_ops;
pub use meta_ops::*;
#[path = "fs_store/dir_stream.rs"]
mod dir_stream;
pub use dir_stream::*;

#[cfg(all(test, feature = "self-tests"))]
#[path = "../../../platform/src/test_alloc.rs"]
mod test_alloc;
#[cfg(test)]
#[path = "fs_store/test_env.rs"]
pub(crate) mod test_env;
/// A lease owns its source namespace. None from a lookup means absent, with
/// no fallback to RAM, the desktop's overlay, or a different Git generation.
pub trait SourceOverlay: Send + Sync {
    fn read(&self, rel: &str) -> Result<Option<Arc<[u8]>>, i32>;
    fn list(&self, rel: &str) -> Option<Vec<(String, bool)>>;
    fn enter(&self, main: &mut dyn FnMut());
}

pub struct DomainEnv {
    pub cwd: String,
    pub vars: BTreeMap<String, String>,
    pub source: Arc<dyn SourceOverlay>,
}

/// Keep the immutable mount alive even if the desktop changes revisions.
pub fn base_git(repo: &str) -> Option<Arc<GitTreeMount>> {
    if repo == "makepad" { return git_mount(&GIT_MOUNT); }
    let (_, _, slot) = NESTED_GIT.iter().find(|(name, _, _)| *name == repo)?;
    git_mount(slot)
}

#[cfg(not(test))]
use crate::pthread::domain_env;
#[cfg(test)]
std::thread_local! {
    static TEST_DOMAIN: std::cell::RefCell<Option<Arc<DomainEnv>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn domain_env() -> Option<Arc<DomainEnv>> { TEST_DOMAIN.with(|d| d.borrow().clone()) }

// Interpose at the shared path/lookup boundary of open, stat, directory
// streams and namespace operations. A scoped file descriptor holds a private
// snapshot and never enters the shared RAM file table.
fn is_mnt_path(path: &[u8]) -> bool {
    paths::is_mnt_path(path) || (src_relative(path).is_some() || path.starts_with(b"/overlay/")) && domain_env().is_some()
}

fn lookup_with_follow(path: &[u8], follow: bool) -> Result<Option<Found>, i32> {
    if let Some(rel) = src_relative(path) {
        if let Some(env) = domain_env() {
            let rel = core::str::from_utf8(rel).map_err(|_| ENOENT)?;
            return Ok(match env.source.read(rel)? {
                Some(blob) => Some(Found::Ram(RamFile::new(blob.to_vec(), false, false))),
                None => env.source.list(rel).map(|_| Found::Dir),
            });
        }
    }
    lookup::lookup_with_follow(path, follow)
}

fn list_dir(path: &[u8]) -> Option<Vec<(Vec<u8>, u8)>> {
    if let Some(rel) = src_relative(path) {
        if let Some(env) = domain_env() {
            let entries = env.source.list(core::str::from_utf8(rel).ok()?)?;
            return Some(entries.into_iter().map(|(name, dir)| (name.into_bytes(), if dir { DT_DIR } else { DT_REG })).collect());
        }
    }
    lookup::list_dir(path)
}

unsafe fn resolve(dirfd: c_int, path: *const c_char, follow: bool)
    -> Result<(Vec<u8>, (Option<impl Drop>, Option<impl Drop>, Option<Arc<mnt::MountSlot>>)), i32>
{
    // SAFETY: callers supply the same C path required by lookup::resolve.
    let bytes = unsafe { cstr(path) };
    if dirfd == AT_FDCWD && !bytes.is_empty() && bytes[0] != b'/' {
        if let Some(env) = domain_env() {
            let mut absolute = env.cwd.as_bytes().to_vec();
            absolute.push(b'/');
            absolute.extend_from_slice(bytes);
            absolute.push(0);
            // SAFETY: the terminated buffer lives through resolution.
            return unsafe { lookup::resolve(dirfd, absolute.as_ptr().cast(), follow) };
        }
    }
    unsafe { lookup::resolve(dirfd, path, follow) }
}

#[cfg(test)]
pub(crate) mod tests {
include!("fs_store/test_volume.rs");

// `feature` is the including crate's: one that only borrows the mock runs none of these.
#[cfg(feature = "self-tests")]
mod cases {
include!("fs_store/tests.rs");

#[test]
fn scoped_source_reads_and_whiteouts_are_private_and_read_only() {
    struct View(u8);
    impl SourceOverlay for View {
        fn read(&self, rel: &str) -> Result<Option<Arc<[u8]>>, i32> {
            Ok((rel == "dir/a").then(|| Arc::from([self.0])))
        }
        fn list(&self, rel: &str) -> Option<Vec<(String, bool)>> {
            (rel == "dir").then(|| vec![("a".into(), false)])
        }
        fn enter(&self, main: &mut dyn FnMut()) { main() }
    }
    let _guard = test_env::TEST_SERIAL.lock().unwrap();
    install_mirror_test_tree();
    let base = base_git("makepad").unwrap();
    let original = base.find_entry("a.rs").unwrap();
    let sync = std::sync::Barrier::new(3);
    std::thread::scope(|s| {
        for id in [1, 2] {
            let sync = &sync;
            s.spawn(move || {
                let env = Arc::new(DomainEnv {
                    cwd: "/src/dir".into(), vars: BTreeMap::from([("USER_SETTING".into(), id.to_string())]), source: Arc::new(View(id)),
                });
                TEST_DOMAIN.with(|d| d.replace(Some(env)));
                let inherited = domain_env().unwrap();
                sync.wait();
                std::thread::spawn(move || {
                    TEST_DOMAIN.with(|d| d.replace(Some(inherited)));
                    assert_eq!(domain_env().unwrap().vars["USER_SETTING"], id.to_string());
                    let mut b = 0u8;
                    // SAFETY: paths are terminated, and b holds the single byte requested.
                    unsafe {
                        let fd = open(c"a".as_ptr(), 0, 0);
                        assert!(fd >= 0);
                        assert_eq!(read(fd, (&mut b as *mut u8).cast(), 1), 1);
                        assert_eq!(close(fd), 0);
                        assert_eq!(open(c"/src/a.rs".as_ptr(), 0, 0), -1);
                        assert_eq!(test_env::last_errno(), ENOENT);
                        assert_eq!(open(c"/src/dir/a".as_ptr(), O_RDWR, 0), -1);
                        assert_eq!(test_env::last_errno(), EROFS);
                        assert_eq!(unlink(c"/src/dir/a".as_ptr()), -1);
                    }
                    assert_eq!(b, id);
                    assert_eq!(list_dir(b"/src/dir").unwrap(), [(b"a".to_vec(), DT_REG)]);
                }).join().unwrap();
            });
        }
        sync.wait();
        assert!(domain_env().is_none());
        assert_eq!(&*base.read_blob(original).unwrap(), b"a");
        assert!(matches!(lookup_with_follow(b"/src/a.rs", true), Ok(Some(Found::GitBlob(..)))));
        assert!(lookup_with_follow(b"/src/dir/a", true).unwrap().is_none());
    });
    assert!(Arc::ptr_eq(&base, &base_git("makepad").unwrap()));
    assert!(!mirror().has_below(OVERLAY_SRC_PREFIX));
    assert!(!mirror().has_below(OVERLAY_DELETED_PREFIX));
}
}
}
