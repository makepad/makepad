//! Files.
//!
//! One tree, three sources:
//!
//! - `/std/...` is the store's bundle of standard-library sources (`MKPBDL01`), read from the
//!   block device once and kept in RAM, read-only; a path is found by binary search.
//! - A key of the store is a file at the key's path (`/apps/hello_live/src/main.rs`); opening
//!   it reads its value. Folders are whatever prefixes the keys have.
//! - Everything the image creates lives in RAM and is gone at the next boot, except below
//!   `/cache`: a file there is a key of the store too. It is read into RAM at its first open
//!   and written back to the store (`store_put`, one atomic commit per file) when a writer
//!   closes it, at `fsync`, when it is renamed and at `flush_persistent_cache`, never per
//!   `write`; `unlink` and `rename` there delete the store's key as well. A writable file
//!   whose name starts with `.tmp` is only written back by its rename (the store-and-rename
//!   of an atomic file write costs one commit, not two).
//!
//! Descriptors 0, 1 and 2 are an empty input and the kernel's console. What goes to
//! descriptor 1 is also kept in a ring, so a test can read back what a program printed.

#![cfg_attr(test, allow(dead_code))]

#[cfg(test)]
extern crate alloc;

#[cfg(not(test))]
use crate::heap;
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
use crate::{EAGAIN, EFAULT, EIO, ENOMEM, ENOSPC, EXDEV};
#[cfg(test)]
#[path = "mnt.rs"]
pub mod mnt;
#[cfg(test)]
use crate::Lock;
use crate::sync::{FutexRwLock, RawFutexMutex, RawFutexMutexGuard};
#[cfg(test)]
pub(crate) use test_env::{
    console, cstr, fail, fail_long, heap, net_sock, pal, pthread, pthread::pthread_once, set_errno, syscall, Console, Racy, __errno_location, EACCES, EBADF, EEXIST, EFAULT, EIO,
    EAGAIN, ENOMEM, EINVAL, EISDIR, ELOOP, EMFILE, ENAMETOOLONG, ENODEV, ENOENT, ENOSPC, ENOSYS, ENOTDIR, ENOTEMPTY, ENOTSOCK, ENOTTY, EOPNOTSUPP, EPERM, ERANGE, EROFS, ESPIPE, EXDEV,
};
use crate::fs_store_lazy::{self, LazyStored};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use makepad_os_core::abi::{
    UsbBlkDeviceInfo, PAL_PROT_READ, PAL_PROT_WRITE, USB_BLK_WRITE_ALLOW, USB_BLK_WRITE_FLUSH,
    USB_BLK_WRITE_PROTECTED, USB_SERIAL_IO_POLL, USB_SERIAL_IO_WRITE, USB_SERIAL_READY_HANGUP,
    USB_SERIAL_READY_READ, USB_SERIAL_READY_WRITE,
};
use makepad_os_core::ota::Sha256;
use makepad_os_core::store::{
    decode_overlay_manifest_count, decode_overlay_manifest_entry, Bundle, GitPackExtentHeader,
    StoreSuperblock, GIT_PACK_HEADER_LEN, STORE_BLOCK_SIZE, STORE_EXTENT_ID_GIT_PACK,
    STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE, STORE_MAX_KEY_LEN,
    STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B,
};

#[path = "vault_fs.rs"]
pub mod vault_fs;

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
#[cfg(test)]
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
const GIT_BLOB_LRU_CAP: usize = 8 * 1024 * 1024;
const GIT_DELTA_LRU_CAP: usize = 4 * 1024 * 1024;
/// The folder whose files are kept in the store across boots.
const PERSIST_PREFIX: &[u8] = b"/cache";
/// Virtual read-only Linux-compatible boot identity synthesized from `pal().boot_epoch`.
const PROC_BOOT_ID_PATH: &[u8] = b"/proc/sys/kernel/random/boot_id";
/// Cached `(boot_epoch, uuid_with_newline)` so `/proc/sys/kernel/random/boot_id` is stable within
/// a single boot and changes across kexecs and cold power-cycles.
static BOOT_ID_CACHE: Lock<Option<(u64, [u8; 37])>> = Lock::new(None);

fn is_proc_path(path: &[u8]) -> bool {
    path == b"/proc" || path.starts_with(b"/proc/")
}

fn is_mnt_path(path: &[u8]) -> bool {
    path == MNT_ROOT || path.starts_with(b"/mnt/")
}

/// Splits `/mnt/<mount_name>[/<rel>]` into `(<mount_name>, <rel>)` (empty `<rel>` for the mount root).
fn mnt_split(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = path.strip_prefix(b"/mnt/")?;
    if rest.is_empty() {
        return None;
    }
    match rest.iter().position(|&b| b == b'/') {
        Some(at) => Some((&rest[..at], &rest[at + 1..])),
        None => Some((rest, b"")),
    }
}

/// Synthesizes a 37-byte RFC 4122 UUID line (`xxxxxxxx-xxxx-4xxx-8xxx-xxxxxxxxxxxx\n`) from
/// `pal().boot_epoch` plus once-per-boot entropy from `pal().getrandom`.
fn boot_id_bytes() -> [u8; 37] {
    let epoch = pal().boot_epoch;
    let mut cache = BOOT_ID_CACHE.lock();
    if let Some((cached_epoch, bytes)) = *cache {
        if cached_epoch == epoch {
            return bytes;
        }
    }
    let mut rand = [0u8; 8];
    let _ = (pal().getrandom)(rand.as_mut_ptr(), rand.len());
    let mut h = Sha256::new();
    h.update(b"MKPBOOTID1");
    h.update(&epoch.to_le_bytes());
    h.update(&rand);
    let digest = h.finalize();
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&digest[..16]);
    uuid[6] = (uuid[6] & 0x0f) | 0x40; // version 4
    uuid[8] = (uuid[8] & 0x3f) | 0x80; // RFC 4122 variant

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 37];
    let mut pos = 0usize;
    for (i, &b) in uuid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out[pos] = b'-';
            pos += 1;
        }
        out[pos] = HEX[(b >> 4) as usize];
        out[pos + 1] = HEX[(b & 0x0f) as usize];
        pos += 2;
    }
    out[36] = b'\n';
    *cache = Some((epoch, out));
    out
}
/// Timestamp of unchanged files supplied by the image.
const FILE_TIME: i64 = 1_767_225_600;
/// `futimens`' "now" and "leave it" times.
const UTIME_NOW: i64 = (1 << 30) - 1;
const UTIME_OMIT: i64 = (1 << 30) - 2;
/// The wall clock's second at the first look at a `/cache` file's time (0: not yet).
static BOOT_SECS: AtomicI64 = AtomicI64::new(0);

/// The wall clock's second.
fn wall_secs() -> i64 {
    (pal().wall_clock_secs)() as i64
}

/// The time a `/cache` file shows that was neither written nor stamped this boot: the store keeps
/// no file times, so it counts as used when the machine started. (A cache's rule that drops what
/// no run used for days then sees only this boot's age; its rule for a full volume still holds.)
fn boot_secs() -> i64 {
    match BOOT_SECS.load(Ordering::Relaxed) {
        0 => {
            let now = wall_secs().max(1);
            match BOOT_SECS.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => now,
                Err(first) => first,
            }
        }
        t => t,
    }
}
const PAGE: usize = 4096;
const NS_PER_SEC: i64 = 1_000_000_000;
static RAM_MTIME_SEQ: AtomicU64 = AtomicU64::new(1);
static SOURCE_OVERLAY_GEN: AtomicU64 = AtomicU64::new(1);

fn next_ram_mtime() -> i64 {
    let now = wall_secs().max(FILE_TIME).saturating_mul(NS_PER_SEC) as u64;
    let prev = RAM_MTIME_SEQ.try_update(Ordering::Relaxed, Ordering::Relaxed,
        |v| Some(now.max(v + 1))).unwrap();
    now.max(prev + 1) as i64
}

pub fn source_overlay_gen() -> u64 { SOURCE_OVERLAY_GEN.load(Ordering::Acquire) }

#[derive(Clone, Copy)]
struct RenameFence {
    tid: u64,
    versions: (u64, u64),
    destination_prefix: &'static [u8],
}

static RENAME_FENCES: Lock<Vec<RenameFence>> = Lock::new(Vec::new());

/// A producer may spend time resolving or encoding after checking its input versions.
/// Recheck `(store_source_seq, source_overlay_gen)` just before its atomic rename writes
/// a matching destination to the store. Cache-only writes never bump `store_source_seq`,
/// while any source-affecting store commit (including an edit later reverted to the same
/// bytes) advances it monotonically.
pub fn with_source_fence<T>(versions: (u64, u64), destination_prefix: &'static [u8], produce: impl FnOnce() -> T) -> T {
    struct Guard(u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut active = RENAME_FENCES.lock();
            let index = active.iter().rposition(|f| f.tid == self.0).unwrap();
            active.remove(index);
        }
    }
    let tid = (pal().thread_current)();
    RENAME_FENCES.lock().push(RenameFence { tid, versions, destination_prefix });
    let _guard = Guard(tid);
    produce()
}

fn check_rename_fence(new: &[u8]) -> Result<(), i32> {
    let tid = (pal().thread_current)();
    let active = RENAME_FENCES.lock();
    let stale = active.iter().any(|f| {
        f.tid == tid
            && new.starts_with(f.destination_prefix)
            && ((pal().store_source_seq)(), source_overlay_gen()) != f.versions
    });
    if stale { Err(EAGAIN) } else { Ok(()) }
}

fn source_path(path: &[u8]) -> bool {
    [b"/src".as_slice(), b"/std", b"/overlay"].iter().any(|root|
        path == *root || path.strip_prefix(*root).is_some_and(|tail| tail.starts_with(b"/")))
}

fn source_changed() { SOURCE_OVERLAY_GEN.fetch_add(1, Ordering::Release); }

/// A file in RAM.
struct RamFile {
    bytes: Lock<Vec<u8>>,
    // A file renamed into the store can still have open RAM descriptors.
    renamed_ino: AtomicU64,
    write_gen: AtomicU64,
    source: AtomicBool,
    /// Below `/cache` or a `/src` overlay: its bytes are persisted to the store.
    persist: AtomicBool,
    /// Written since its bytes last went to the store.
    dirty: AtomicBool,
    /// Nanoseconds since the epoch of the last mutation or explicit stamp (zero uses the backing default).
    mtime: AtomicI64,
    /// Optional explicit store KV key (e.g. `/overlay/src/<rel>` for a `/src/<rel>` edit);
    /// when empty, the file's VFS path is used directly.
    store_key: Vec<u8>,
}

impl RamFile {
    fn new(bytes: Vec<u8>, persist: bool, dirty: bool) -> Arc<RamFile> {
        Self::new_with_key(bytes, persist, dirty, Vec::new())
    }

    fn new_with_key(bytes: Vec<u8>, persist: bool, dirty: bool, store_key: Vec<u8>) -> Arc<RamFile> {
        let mtime = if dirty { next_ram_mtime() } else { 0 };
        Arc::new(RamFile {
            bytes: Lock::new(bytes),
            renamed_ino: AtomicU64::new(0),
            write_gen: AtomicU64::new(0),
            source: AtomicBool::new(false),
            persist: AtomicBool::new(persist),
            dirty: AtomicBool::new(dirty),
            mtime: AtomicI64::new(mtime),
            store_key,
        })
    }

    // Called with bytes locked, including the generation bump and metadata publication.
    fn mark_written(&self) {
        self.write_gen.fetch_add(1, Ordering::Release);
        self.mtime.store(next_ram_mtime(), Ordering::Relaxed);
        if self.source.load(Ordering::Acquire) { source_changed(); }
        if self.persist.load(Ordering::Relaxed) {
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn ino(&self, path: &[u8]) -> u64 {
        match self.renamed_ino.load(Ordering::Acquire) {
            0 => fs_store_lazy::ino(path, 0),
            ino => ino,
        }
    }

    /// The modification time it shows.
    fn mtime(&self) -> i64 {
        match self.mtime.load(Ordering::Relaxed) {
            0 if self.persist.load(Ordering::Relaxed) => boot_secs().saturating_mul(NS_PER_SEC),
            0 => FILE_TIME * NS_PER_SEC,
            t => t,
        }
    }
}

/// Whether `path` (absolute, normalized) is kept in the store across boots.
fn is_persistent(path: &[u8]) -> bool {
    vault_fs::contains(path) || path == PERSIST_PREFIX || (path.starts_with(PERSIST_PREFIX) && path.get(PERSIST_PREFIX.len()) == Some(&b'/'))
}

/// `path`'s place below `/src`: empty for `/src` itself; `None` when it is elsewhere.
fn src_relative(path: &[u8]) -> Option<&[u8]> {
    let rest = path.strip_prefix(SRC_ROOT)?;
    match rest.first() {
        None => Some(rest),
        Some(b'/') => Some(&rest[1..]),
        Some(_) => None,
    }
}

fn overlay_src_key(rel: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(OVERLAY_SRC_PREFIX.len() + rel.len());
    k.extend_from_slice(OVERLAY_SRC_PREFIX);
    k.extend_from_slice(rel);
    k
}

fn overlay_deleted_key(rel: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(OVERLAY_DELETED_PREFIX.len() + rel.len());
    k.extend_from_slice(OVERLAY_DELETED_PREFIX);
    k.extend_from_slice(rel);
    k
}

fn is_src_overlay_file(path: &[u8]) -> bool {
    src_relative(path).is_some_and(|rel| !rel.is_empty())
}

/// A file written by an atomic write before its rename: written back by the rename alone.
fn is_transient(path: &[u8]) -> bool {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    name.starts_with(b".tmp") || name.ends_with(b".tmp")
}

/// Puts `bytes` in the store under `path` (one committed transaction).
fn persist_put(path: &[u8], bytes: &[u8]) -> Result<(), i32> {
    persist_put_inner(path, bytes, None)
}

fn persist_put_ident(path: &[u8], bytes: &[u8]) -> Result<u64, i32> {
    let mut ident = 0;
    persist_put_inner(path, bytes, Some(&mut ident))?;
    Ok(ident)
}

fn persist_put_inner(path: &[u8], bytes: &[u8], ident: Option<&mut u64>) -> Result<(), i32> {
    if path.len() > STORE_MAX_KEY_LEN {
        return Err(ENAMETOOLONG);
    }
    let put = match ident {
        Some(out) => (pal().store_put_ident)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len(), out),
        None => (pal().store_put)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len()),
    };
    if put >= 0 {
        if source_path(path) { source_changed(); }
        return Ok(());
    }
    let raw = -put;
    let _ = writeln!(crate::Console, "[fs] store put {} ({} bytes) failed: errno {}", String::from_utf8_lossy(path), bytes.len(), raw);
    Err(persist_errno(raw))
}

fn persist_errno(raw: i32) -> i32 {
    match raw {
        ENOSPC | ENOMEM | EINVAL | EFAULT | ENAMETOOLONG => raw,
        _ => EIO,
    }
}

/// Deletes the store's key `path`; one that is not there is no error.
fn persist_delete(path: &[u8]) -> Result<(), i32> {
    let deleted = (pal().store_delete)(path.as_ptr(), path.len());
    if deleted < 0 && -deleted != ENOENT {
        let raw = -deleted;
        let _ = writeln!(crate::Console, "[fs] store delete {} failed: errno {}", String::from_utf8_lossy(path), raw);
        Err(persist_errno(raw))
    } else {
        if deleted >= 0 && source_path(path) { source_changed(); }
        Ok(())
    }
}

/// Writes `file`'s bytes to the store under its store key when it changed since.
fn write_back(file: &Arc<RamFile>, path: &[u8]) -> Result<bool, i32> {
    if !file.persist.load(Ordering::Acquire) || !file.dirty.swap(false, Ordering::AcqRel) {
        return Ok(false);
    }
    let key = if !file.store_key.is_empty() && is_src_overlay_file(path) { &file.store_key } else { path };
    // A copy, so the file's lock is not held across the store's commit. A copy of a secret's
    // plaintext is wiped before it goes back to the allocator.
    let mut bytes = file.bytes.lock().clone();
    WRITE_BACKS.note(bytes.len());
    let result = if vault_fs::contains(key) {
        let sealed = vault_fs::seal_put(key, &bytes);
        makepad_os_core::aead::wipe_bytes(&mut bytes);
        sealed
    } else {
        persist_put(key, &bytes)
    };
    result.map(|_| true).inspect_err(|_| file.dirty.store(true, Ordering::Release))
}

/// The path `file` has in RAM now (a rename since its open moved it), if it has one.
fn current_path(file: &Arc<RamFile>) -> Option<Vec<u8>> {
    let fs = FS.lock();
    fs.ram.iter().find(|(_, node)| matches!(node, RamNode::File(f) if Arc::ptr_eq(f, file))).map(|(path, _)| path.clone())
}

/// Writes every file below `/cache` (and `/src` overlays) that changed since it was last written back to the store.
/// The number written back; `Err` with the first error (the others are still tried).
pub fn flush_persistent_cache() -> Result<usize, i32> {
    let dirty: Vec<(Vec<u8>, Arc<RamFile>)> = {
        let _ns = PERSIST_NS.lock();
        let fs = FS.lock();
        fs.ram
            .iter()
            .filter_map(|(path, node)| match node {
                RamNode::File(f) if f.persist.load(Ordering::Acquire) && f.dirty.load(Ordering::Acquire) => Some((path.clone(), f.clone())),
                _ => None,
            })
            .collect()
    };
    let retry = vault_fs::flush_pending();
    let mut written = retry.unwrap_or(0);
    let mut first_err = retry.err();
    for (path, file) in dirty {
        let _guard = vault_fs::serialize(&path);
        let _ns = (!vault_fs::contains(&path)).then(|| PERSIST_NS.lock());
        if !matches!(FS.lock().ram.get(&path), Some(RamNode::File(f)) if Arc::ptr_eq(f, &file)) { continue; }
        match write_back(&file, &path) {
            Ok(true) => written += 1,
            Ok(false) => {}
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(written),
    }
}

enum Node {
    Stdin,
    Console { capture: bool },
    Null,
    UsbSerial { port_id: u32 },
    UsbBlk { dev_id: u32, block_size: u32, blocks: u64, writable: bool },
    /// A file of the bundle.
    Fixed(&'static [u8]),
    /// An inflated, OID-verified immutable blob from `GitTreeMount`.
    GitBlob(Arc<[u8]>),
    /// A read-only snapshot of a persisted `/cache/*` KV value or virtual `/proc/*` file;
    /// NOT pinned in `FS.ram` and freed immediately on `close` (avoids 2x RAM copy with `mmap`).
    StoredSnapshot(Arc<[u8]>),
    StoredLazy(Arc<LazyStored>),
    Ram(Arc<RamFile>),
    Dir,
    /// A file open on a mounted volume under `/mnt/<name>`.
    MountedFile(MountedOpenFile),
    /// A directory open on a mounted volume under `/mnt/<name>`.
    MountedDir { slot: Arc<mnt::MountSlot>, ino: u64, mtime: i64 },
    /// A socket of the network domain (`net_sock`).
    Socket(SocketHandle),
}

struct MountedOpenFile {
    slot: Arc<mnt::MountSlot>,
    handle: u64,
    ino: u64,
    size: u64,
    mode: u32,
    mtime: i64,
}

impl Drop for MountedOpenFile {
    fn drop(&mut self) {
        self.slot.close_file(self.handle);
    }
}

/// A socket's id in the network domain. The socket is closed when the last descriptor that
/// names it goes: `dup` and `close` move descriptors, the last `Arc<OpenFile>` drops this.
struct SocketHandle(u32);

impl Drop for SocketHandle {
    fn drop(&mut self) {
        crate::net_sock::on_close(self.0);
    }
}

pub(crate) struct OpenFile {
    node: Node,
    /// The status flags (`O_ACCMODE`, `O_APPEND`, `O_NONBLOCK`): `fcntl(F_SETFL)` and
    /// `ioctl(FIONBIO)` change `O_NONBLOCK` on an open file.
    flags: AtomicI32,
    pos: Lock<u64>,
    path: Vec<u8>,
}

impl OpenFile {
    fn flags(&self) -> c_int {
        self.flags.load(Ordering::Relaxed)
    }

    fn set_nonblock(&self, on: bool) {
        if on {
            self.flags.fetch_or(O_NONBLOCK, Ordering::Relaxed);
        } else {
            self.flags.fetch_and(!O_NONBLOCK, Ordering::Relaxed);
        }
    }

    /// The socket's id and whether its descriptor does not block.
    fn socket(&self) -> Option<(u32, bool)> {
        match &self.node {
            Node::Socket(handle) => Some((handle.0, self.flags() & O_NONBLOCK != 0)),
            _ => None,
        }
    }
}

enum RamNode {
    File(Arc<RamFile>),
    Dir,
    /// Masks an underlying persistent overlay or `GitTreeMount` file after `unlink`.
    Tombstone,
}

struct Fs {
    fds: Vec<Option<Arc<OpenFile>>>,
    ram: BTreeMap<Vec<u8>, RamNode>,
    dir_mtimes: BTreeMap<Vec<u8>, i64>,
    cwd: Vec<u8>,
}

static FS: Lock<Fs> = Lock::new(Fs { fds: Vec::new(), ram: BTreeMap::new(), dir_mtimes: BTreeMap::new(), cwd: Vec::new() });

fn open_file(node: Node, flags: c_int, path: &[u8]) -> Arc<OpenFile> {
    Arc::new(OpenFile { node, flags: AtomicI32::new(flags), pos: Lock::new(0), path: path.to_vec() })
}

/// Gives the network domain's socket `sock_id` a descriptor. On failure (`-1`, `errno` set)
/// the socket is closed again.
pub(crate) fn install_socket(sock_id: u32, nonblock: bool) -> c_int {
    let file = open_file(Node::Socket(SocketHandle(sock_id)), O_RDWR | if nonblock { O_NONBLOCK } else { 0 }, b"socket:");
    let fd = FS.lock().install(file.clone(), 0);
    drop(file); // on failure the last reference: the socket goes with it
    fd
}

/// The socket behind `fd` and whether the descriptor does not block. `Err`: the errno for a
/// descriptor that is not open (`EBADF`) or is not a socket (`ENOTSOCK`).
pub(crate) fn socket_id(fd: c_int) -> Result<(u32, bool), i32> {
    file(fd).ok_or(EBADF)?.socket().ok_or(crate::ENOTSOCK)
}

/// Sets or clears `O_NONBLOCK` on the open file behind `fd` (`ioctl(FIONBIO)`).
pub(crate) fn set_socket_nonblock(fd: c_int, on: bool) {
    if let Some(file) = file(fd) {
        file.set_nonblock(on);
    }
}

impl Fs {
    fn namespace_changed(&mut self, path: &[u8]) {
        let end = path.iter().rposition(|b| *b == b'/').unwrap_or(0).max(1);
        self.dir_mtimes.insert(path[..end].to_vec(), next_ram_mtime());
        if source_path(path) { source_changed(); }
    }

    fn ram_file(&mut self, path: &[u8], file: Arc<RamFile>) -> Result<Arc<RamFile>, i32> {
        match self.ram.get(path) {
            Some(RamNode::File(f)) => return Ok(f.clone()),
            Some(RamNode::Dir) => return Err(EISDIR),
            _ => {}
        }
        file.source.store(source_path(path), Ordering::Release);
        if !file.persist.load(Ordering::Acquire) {
            file.mtime.store(next_ram_mtime(), Ordering::Relaxed);
        }
        self.ram.insert(path.to_vec(), RamNode::File(file.clone()));
        self.namespace_changed(path);
        Ok(file)
    }

    fn moved_node(&mut self, old: &[u8], new: &[u8], node: &RamNode) {
        match node {
            RamNode::File(f) => {
                let _bytes = f.bytes.lock();
                f.source.store(source_path(new), Ordering::Release);
                f.mtime.store(next_ram_mtime(), Ordering::Relaxed);
            }
            RamNode::Dir => {
                self.dir_mtimes.remove(old);
                self.dir_mtimes.insert(new.to_vec(), next_ram_mtime());
            }
            RamNode::Tombstone => {}
        }
        self.namespace_changed(old);
        self.namespace_changed(new);
    }
    fn table(&mut self) -> &mut Vec<Option<Arc<OpenFile>>> {
        if self.fds.is_empty() {
            self.fds.push(Some(open_file(Node::Stdin, 0, b"/dev/stdin")));
            self.fds.push(Some(open_file(Node::Console { capture: true }, 1, b"/dev/stdout")));
            self.fds.push(Some(open_file(Node::Console { capture: false }, 1, b"/dev/stderr")));
        }
        &mut self.fds
    }

    fn get(&mut self, fd: c_int) -> Option<Arc<OpenFile>> {
        self.table().get(usize::try_from(fd).ok()?)?.clone()
    }

    /// Puts `file` at the lowest free descriptor from `from` up.
    fn install(&mut self, file: Arc<OpenFile>, from: usize) -> c_int {
        let table = self.table();
        let at = (from..table.len()).find(|&i| table[i].is_none()).unwrap_or(table.len().max(from));
        if at >= 4096 {
            return fail(EMFILE);
        }
        if table.len() <= at {
            table.resize_with(at + 1, || None);
        }
        table[at] = Some(file);
        at as c_int
    }

    fn cwd(&self) -> &[u8] {
        if self.cwd.is_empty() {
            b"/"
        } else {
            &self.cwd
        }
    }

    /// Whether some live file or folder in RAM lies below `path`.
    fn ram_has_below(&self, path: &[u8]) -> bool {
        let prefix = dir_prefix(path);
        self.ram
            .range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .any(|(_, node)| !matches!(node, RamNode::Tombstone))
    }
}

fn file(fd: c_int) -> Option<Arc<OpenFile>> {
    FS.lock().get(fd)
}

/// `path` with a slash behind it: what its children start with.
fn dir_prefix(path: &[u8]) -> Vec<u8> {
    let mut prefix = path.to_vec();
    if prefix.last() != Some(&b'/') {
        prefix.push(b'/');
    }
    prefix
}

/// `path` seen from the folder `base`, as an absolute path without `.`, `..` or doubled slashes.
fn normalize(base: &[u8], path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let sources: [&[u8]; 2] = [if path.first() == Some(&b'/') { b"" } else { base }, path];
    for source in sources {
        for part in source.split(|&b| b == b'/') {
            match part {
                b"" | b"." => {}
                b".." => {
                    parts.pop();
                }
                _ => parts.push(part),
            }
        }
    }
    let mut out = Vec::new();
    for part in &parts {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}

/// Whether the calling thread may name `path` (absolute, normalized): always, unless the
/// thread is held to a folder (`set_domain_fs_cap`) and `path` is neither that folder nor
/// below it. `/apps/hostile_evil` is not below `/apps/hostile`.
fn check_fs_cap(path: &[u8]) -> Result<(), i32> {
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
unsafe fn resolve_path(dirfd: c_int, path: *const c_char) -> Result<Vec<u8>, i32> {
    let path = cstr(path);
    if path.is_empty() {
        return Err(ENOENT);
    }
    if path.len() >= 4096 {
        return Err(ENAMETOOLONG);
    }
    let normalized = {
        let mut fs = FS.lock();
        if path[0] == b'/' || dirfd == AT_FDCWD {
            normalize(fs.cwd(), path)
        } else {
            match fs.get(dirfd) {
                Some(dir) if matches!(dir.node, Node::Dir | Node::MountedDir { .. }) => normalize(&dir.path, path),
                Some(_) => return Err(ENOTDIR),
                None => return Err(EBADF),
            }
        }
    };
    check_fs_cap(&normalized)?;
    Ok(normalized)
}

// Keep the vault operation serialized from path validation through its last VFS side effect.
unsafe fn resolve(dirfd: c_int, path: *const c_char) -> Result<(Vec<u8>, Option<impl Drop>), i32> {
    let path = resolve_path(dirfd, path)?;
    let guard = vault_fs::access(&path)?;
    Ok((path, guard))
}

/// Forgets the file in RAM at `path`, if there is one, so that the store's value under that
/// key is what the path names: after a `store_put` the next open reads what was put.
pub fn invalidate_ram_path(path: &str) {
    let _guard = vault_fs::serialize(path.as_bytes());
    let removed = {
        let mut fs = FS.lock();
        let removed = fs.ram.remove(path.as_bytes());
        if removed.is_some() { fs.namespace_changed(path.as_bytes()); }
        removed
    };
    if _guard.is_some() { vault_fs::revoke(removed); }
}

// ---------------------------------------------------------------------------------------------
// The bundle and the store
// ---------------------------------------------------------------------------------------------

static STD_ONCE: Racy<c_int> = Racy::new(0);
static STD_BUNDLE: Racy<Option<Bundle<'static>>> = Racy::new(None);

/// Writes one byte of every page of a fresh (zero) buffer, so each page has its frame before
/// the kernel is handed the buffer.
unsafe fn touch(buffer: *mut u8, len: usize) {
    let mut at = 0;
    while at < len {
        buffer.add(at).write_volatile(0);
        at += PAGE;
    }
}

/// Reads the bundle from its extent into memory of its own. A store without one, or one that
/// does not check out, leaves `/std` absent.
extern "C" fn load_std_bundle() {
    let table = pal();
    let (mut lba, mut blocks, mut bytes) = (0u64, 0u64, 0u64);
    if (table.store_find_extent)(STORE_EXTENT_ID_STD_BUNDLE, &mut lba, &mut blocks, &mut bytes) != 0 {
        return;
    }
    let len = blocks as usize * STORE_BLOCK_SIZE;
    if len == 0 || bytes as usize > len {
        return;
    }
    let base = (table.vm_map_anon)(0, len, PAL_PROT_READ | PAL_PROT_WRITE, 0) as *mut u8;
    if base.is_null() {
        return;
    }
    unsafe { touch(base, len) };
    let mut at = 0;
    while at < len {
        let piece = (len - at).min(1 << 20);
        let read = (table.store_read_ext)(lba + (at / STORE_BLOCK_SIZE) as u64, unsafe { base.add(at) }, piece);
        if read != 0 {
            let _ = writeln!(crate::Console, "makepad-jit: the standard-library bundle was not read (block {}, error {})", lba + (at / STORE_BLOCK_SIZE) as u64, -read);
            (table.vm_unmap)(base as u64, len);
            return;
        }
        at += piece;
    }
    match Bundle::parse(unsafe { core::slice::from_raw_parts(base, bytes as usize) }) {
        Ok(bundle) => {
            (table.vm_protect)(base as u64, len, PAL_PROT_READ);
            unsafe { *STD_BUNDLE.get() = Some(bundle) };
        }
        Err(_) => {
            let _ = writeln!(crate::Console, "makepad-jit: the standard-library bundle in the store is damaged");
            (table.vm_unmap)(base as u64, len);
        }
    }
}

fn std_bundle() -> Option<Bundle<'static>> {
    unsafe {
        pthread_once(STD_ONCE.get(), load_std_bundle);
        *STD_BUNDLE.get()
    }
}

/// `path`'s place below `/std`: empty for `/std` itself; `None` when it is elsewhere.
fn std_relative(path: &[u8]) -> Option<&[u8]> {
    let rest = path.strip_prefix(STD_ROOT)?;
    match rest.first() {
        None => Some(rest),
        Some(b'/') => Some(&rest[1..]),
        Some(_) => None,
    }
}

/// The byte length of the store's value under `key`.
fn stored_len(key: &[u8]) -> Option<usize> {
    usize::try_from((pal().store_get)(key.as_ptr(), key.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0)).ok()
}

struct IoCount {
    calls: AtomicU64,
    bytes: AtomicU64,
}

impl IoCount {
    const fn new() -> Self { Self { calls: AtomicU64::new(0), bytes: AtomicU64::new(0) } }

    fn note(&self, bytes: usize) -> bool {
        if IO_MAIN.load(Ordering::Relaxed) == IO_INACTIVE { return false; }
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        true
    }
}

struct StoreReads {
    io: IoCount,
    ns: AtomicU64,
}

const IO_CLASSES: [&str; 5] = ["front_run", "collected_graph", ".rcs", "shader", "other"];
static STORED_READS: [[StoreReads; 2]; IO_CLASSES.len()] =
    [const { [const { StoreReads { io: IoCount::new(), ns: AtomicU64::new(0) } }; 2] }; IO_CLASSES.len()];
const IO_INACTIVE: u64 = u64::MAX;
static IO_MAIN: AtomicU64 = AtomicU64::new(IO_INACTIVE);
static WRITABLE_OPEN_COPIES: IoCount = IoCount::new();
static WRITE_BACKS: IoCount = IoCount::new();
static FALLBACK_MMAP_COPIES: IoCount = IoCount::new();

/// The boot coordinator is the foreground reader until it hands off to app-main.
pub fn set_boot_io_main() { IO_MAIN.store((pal().thread_current)(), Ordering::Relaxed); }

pub fn end_boot_io_prof() { IO_MAIN.store(IO_INACTIVE, Ordering::Relaxed); }

pub(crate) fn note_fallback_mmap_copy(bytes: usize) { FALLBACK_MMAP_COPIES.note(bytes); }

pub fn format_boot_io_prof(tag: &str) -> String {
    let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
    let mut line = alloc::format!("[boot-prof] shim-io({tag}): stored_value main|other=calls/bytes/ns");
    for (name, readers) in IO_CLASSES.iter().zip(&STORED_READS) {
        let _ = write!(line, " {name}=");
        for (i, r) in readers.iter().enumerate() {
            if i != 0 { line.push('|'); }
            let _ = write!(line, "{}/{}/{}", count(&r.io.calls), count(&r.io.bytes), count(&r.ns));
        }
    }
    for (name, io) in [("writable_open_copies", &WRITABLE_OPEN_COPIES), ("write_back", &WRITE_BACKS),
                       ("fallback_mmap_copies", &FALLBACK_MMAP_COPIES)] {
        let _ = write!(line, " {name}={}/{}B", count(&io.calls), count(&io.bytes));
    }
    line
}

fn stored_value(key: &[u8]) -> Option<Vec<u8>> {
    let main = IO_MAIN.load(Ordering::Relaxed);
    let profile = (main != IO_INACTIVE).then(|| {
        let name = key.rsplit(|&b| b == b'/').next().unwrap_or(key);
        let class = if name.starts_with(b"front_run-") { 0 }
            else if name.starts_with(b"collected_graph-") { 1 }
            else if name.ends_with(b".rcs") || name.windows(5).any(|s| s == b".rcs.") { 2 }
            else if name.ends_with(b"_shaders.bin") { 3 }
            else { 4 };
        let other = (pal().thread_current)() != main;
        (&STORED_READS[class][usize::from(other)], (pal().monotonic_ns)())
    });
    let mut copied = 0;
    let value = (|| loop {
        let len = stored_len(key)?;
        let mut value = alloc::vec![0u8; len];
        unsafe { touch(value.as_mut_ptr(), len) };
        let got = usize::try_from((pal().store_get)(key.as_ptr(), key.len(), value.as_mut_ptr(), len)).ok()?;
        copied += got.min(len);
        // Rewritten with another length in between: once more.
        if got == len {
            return Some(value);
        }
    })();
    if let Some((reads, start)) = profile {
        if reads.io.note(copied) {
            reads.ns.fetch_add((pal().monotonic_ns)().saturating_sub(start), Ordering::Relaxed);
        }
    }
    value
}

/// The store's keys that start with `prefix`.
fn stored_keys(prefix: &[u8]) -> Vec<Vec<u8>> {
    try_stored_keys(prefix).unwrap_or_default()
}

fn try_stored_keys(prefix: &[u8]) -> Option<Vec<Vec<u8>>> {
    let table = pal();
    loop {
        let need = usize::try_from((table.store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0)).ok()?;
        if need == 0 {
            return Some(Vec::new());
        }
        let mut names = alloc::vec![0u8; need];
        unsafe { touch(names.as_mut_ptr(), need) };
        let got = usize::try_from((table.store_list)(prefix.as_ptr(), prefix.len(), names.as_mut_ptr(), need)).ok()?;
        if got <= need {
            return Some(names[..got].split(|&b| b == 0).filter(|key| !key.is_empty()).map(<[u8]>::to_vec).collect());
        }
    }
}

struct KeyMirror {
    seq: u64,
    keys: BTreeSet<Vec<u8>>,
    // On a list error this caller falls back to individual probes. Only complete
    // snapshots are shared with other readers.
    complete: bool,
}

impl KeyMirror {
    fn has(&self, key: &[u8]) -> bool {
        if self.complete { self.keys.contains(key) } else { stored_len(key).is_some() }
    }

    fn below<'a>(&'a self, prefix: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        use core::ops::Bound::{Included, Unbounded};
        self.keys.range::<[u8], _>((Included(prefix), Unbounded))
            .map(Vec::as_slice).take_while(move |key| key.starts_with(prefix))
    }

    fn has_below(&self, prefix: &[u8]) -> bool {
        if self.complete { return self.below(prefix).next().is_some(); }
        (pal().store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0) > 0
    }
}

static MIRROR: FutexRwLock<Option<Arc<KeyMirror>>> = FutexRwLock::new(None);

fn mirror() -> Arc<KeyMirror> {
    loop {
        let seq = {
            let current = MIRROR.read();
            let seq = (pal().store_seq)();
            if let Some(m) = current.as_ref().filter(|m| m.seq == seq) { return m.clone(); }
            seq
        };
        let overlay = try_stored_keys(b"/overlay/");
        let src = try_stored_keys(b"/src/");
        let (keys, complete) = match (overlay, src) {
            (Some(overlay), Some(src)) => (overlay.into_iter().chain(src).collect(), true),
            _ => (BTreeSet::new(), false),
        };
        let snapshot = Arc::new(KeyMirror { seq, keys, complete });
        let mut current = MIRROR.write();
        if (pal().store_seq)() != seq { continue; }
        if let Some(m) = current.as_ref().filter(|m| m.seq == seq) { return m.clone(); }
        // A transient list failure must not cache a negative result until the next commit.
        if complete {
            let old = current.replace(snapshot.clone());
            drop(current);
            drop(old);
        }
        return snapshot;
    }
}

fn visit_stored_keys(m: Option<&KeyMirror>, prefix: &[u8], mut visit: impl FnMut(&[u8])) {
    if let Some(m) = m.filter(|m| m.complete) {
        m.below(prefix).for_each(visit);
    } else {
        for key in stored_keys(prefix) { visit(&key); }
    }
}

// ---------------------------------------------------------------------------------------------
// Sparse Git-Pack / Content-Addressed Blob Store mount (`MKPGIT01` + overlay packs)
// ---------------------------------------------------------------------------------------------

/// Pure `#![no_std]` SHA-1 for verifying Git object OIDs and pack index checksums.
struct GitSha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl GitSha1 {
    fn new() -> Self {
        Self { state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0], buf: [0; 64], buf_len: 0, total_len: 0 }
    }

    fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let block: [u8; 64] = chunk.try_into().unwrap();
            Self::compress(&mut self.state, &block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len * 8;
        let pad_len = if self.buf_len < 56 { 56 - self.buf_len } else { 120 - self.buf_len };
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        pad[pad_len..pad_len + 8].copy_from_slice(&bit_len.to_be_bytes());
        self.update(&pad[..pad_len + 8]);
        let mut out = [0u8; 20];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_be_bytes());
        }
        out
    }
}

fn sha1_git_object(kind: &str, data: &[u8]) -> [u8; 20] {
    let mut h = GitSha1::new();
    h.update(kind.as_bytes());
    h.update(b" ");
    let mut dec = [0u8; 20];
    let mut pos = dec.len();
    let mut n = data.len();
    loop {
        pos -= 1;
        dec[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    h.update(&dec[pos..]);
    h.update(&[0]);
    h.update(data);
    h.finalize()
}

fn parse_oid_hex(bytes: &[u8]) -> Option<[u8; 20]> {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let hex = &bytes[start..end];
    if hex.len() != 40 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = (nib(hex[i * 2])? << 4) | nib(hex[i * 2 + 1])?;
    }
    Some(out)
}

fn adler32_git(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut s1, mut s2) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

/// Pure `#![no_std]` RFC 1950 / 1951 zlib inflater for Git pack objects.
fn zlib_inflate_git(input: &[u8], size_hint: usize) -> Result<Vec<u8>, i32> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];
    const PRECODE_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
        buf: u64,
        nbits: u32,
    }
    impl<'a> Bits<'a> {
        fn read(&mut self, n: u32) -> Result<u32, i32> {
            while self.nbits < n {
                if self.pos >= self.data.len() {
                    return Err(EIO);
                }
                self.buf |= u64::from(self.data[self.pos]) << self.nbits;
                self.pos += 1;
                self.nbits += 8;
            }
            let v = (self.buf & ((1u64 << n) - 1)) as u32;
            self.buf >>= n;
            self.nbits -= n;
            Ok(v)
        }
        fn align(&mut self) {
            let d = self.nbits & 7;
            self.buf >>= d;
            self.nbits -= d;
        }
        fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>, i32> {
            self.align();
            let mut out = Vec::with_capacity(n);
            while self.nbits >= 8 && out.len() < n {
                out.push((self.buf & 0xff) as u8);
                self.buf >>= 8;
                self.nbits -= 8;
            }
            let rem = n - out.len();
            if self.pos + rem > self.data.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&self.data[self.pos..self.pos + rem]);
            self.pos += rem;
            Ok(out)
        }
    }

    struct Tree {
        counts: [u16; 16],
        syms: Vec<u16>,
        max_bits: u8,
    }
    impl Tree {
        fn build(lens: &[u8]) -> Result<Self, i32> {
            let mut counts = [0u16; 16];
            let mut max_bits = 0u8;
            for &l in lens {
                if l > 15 {
                    return Err(EIO);
                }
                if l > 0 {
                    counts[usize::from(l)] += 1;
                    max_bits = max_bits.max(l);
                }
            }
            let mut off = [0u16; 16];
            let mut total = 0u16;
            for b in 1..=15 {
                off[b] = total;
                total += counts[b];
            }
            let mut syms = alloc::vec![0u16; usize::from(total)];
            for (s, &l) in lens.iter().enumerate() {
                if l > 0 {
                    let i = usize::from(off[usize::from(l)]);
                    off[usize::from(l)] += 1;
                    syms[i] = s as u16;
                }
            }
            Ok(Self { counts, syms, max_bits })
        }
        fn decode(&self, br: &mut Bits<'_>) -> Result<u16, i32> {
            let (mut code, mut first, mut idx) = (0i32, 0i32, 0usize);
            for len in 1..=usize::from(self.max_bits) {
                code |= br.read(1)? as i32;
                let count = i32::from(self.counts[len]);
                if code - count < first {
                    return Ok(self.syms[idx + (code - first) as usize]);
                }
                idx += count as usize;
                first = (first + count) << 1;
                code <<= 1;
            }
            Err(EIO)
        }
    }

    if input.len() < 6 {
        return Err(EIO);
    }
    let (cmf, flg) = (input[0], input[1]);
    if (cmf & 0x0f) != 8 || ((u16::from(cmf) << 8 | u16::from(flg)) % 31) != 0 {
        return Err(EIO);
    }
    let start = if flg & 0x20 != 0 { 6 } else { 2 };
    if start >= input.len() {
        return Err(EIO);
    }
    let mut br = Bits { data: &input[start..], pos: 0, buf: 0, nbits: 0 };
    let mut out = Vec::with_capacity(size_hint.min(16 * 1024 * 1024));
    let mut fixed_lit_lens = [0u8; 288];
    fixed_lit_lens[0..144].fill(8);
    fixed_lit_lens[144..256].fill(9);
    fixed_lit_lens[256..280].fill(7);
    fixed_lit_lens[280..288].fill(8);
    let fixed_lit = Tree::build(&fixed_lit_lens)?;
    let fixed_dist = Tree::build(&[5u8; 32])?;

    loop {
        let bfinal = br.read(1)?;
        let btype = br.read(2)?;
        match btype {
            0 => {
                let hdr = br.read_bytes(4)?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if (len as u16) != !nlen {
                    return Err(EIO);
                }
                let raw = br.read_bytes(len)?;
                out.extend_from_slice(&raw);
            }
            1 | 2 => {
                let dyn_pair;
                let (lt, dt) = if btype == 1 {
                    (&fixed_lit, &fixed_dist)
                } else {
                    let hlit = br.read(5)? as usize + 257;
                    let hdist = br.read(5)? as usize + 1;
                    let hclen = br.read(4)? as usize + 4;
                    if hlit > 286 || hdist > 30 {
                        return Err(EIO);
                    }
                    let mut pl = [0u8; 19];
                    for i in 0..hclen {
                        pl[PRECODE_ORDER[i]] = br.read(3)? as u8;
                    }
                    let pt = Tree::build(&pl)?;
                    let total = hlit + hdist;
                    let mut lens = Vec::with_capacity(total);
                    while lens.len() < total {
                        let sym = pt.decode(&mut br)?;
                        match sym {
                            0..=15 => lens.push(sym as u8),
                            16 => {
                                let prev = *lens.last().ok_or(EIO)?;
                                let rep = br.read(2)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), prev);
                            }
                            17 => {
                                let rep = br.read(3)? as usize + 3;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            18 => {
                                let rep = br.read(7)? as usize + 11;
                                lens.resize((lens.len() + rep).min(total), 0);
                            }
                            _ => return Err(EIO),
                        }
                    }
                    dyn_pair = (Tree::build(&lens[..hlit])?, Tree::build(&lens[hlit..])?);
                    (&dyn_pair.0, &dyn_pair.1)
                };
                loop {
                    let sym = lt.decode(&mut br)?;
                    if sym < 256 {
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let li = usize::from(sym - 257);
                        let length = usize::from(LEN_BASE[li]) + br.read(u32::from(LEN_EXTRA[li]))? as usize;
                        let di = usize::from(dt.decode(&mut br)?);
                        if di >= 30 {
                            return Err(EIO);
                        }
                        let dist = usize::from(DIST_BASE[di]) + br.read(u32::from(DIST_EXTRA[di]))? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(EIO);
                        }
                        let mut rem = length;
                        while rem > 0 {
                            let cur = out.len();
                            let chunk = rem.min(dist);
                            out.extend_from_within(cur - dist..cur - dist + chunk);
                            rem -= chunk;
                        }
                    } else {
                        return Err(EIO);
                    }
                }
            }
            _ => return Err(EIO),
        }
        if bfinal != 0 {
            break;
        }
    }
    let adler_b = br.read_bytes(4)?;
    let expected = u32::from_be_bytes([adler_b[0], adler_b[1], adler_b[2], adler_b[3]]);
    if adler32_git(&out) != expected {
        return Err(EIO);
    }
    Ok(out)
}

fn read_delta_varint_git(delta: &[u8], pos: &mut usize) -> Result<usize, i32> {
    let mut val = 0usize;
    let mut shift = 0usize;
    loop {
        let b = *delta.get(*pos).ok_or(EIO)?;
        *pos += 1;
        if shift >= usize::BITS as usize {
            return Err(EIO);
        }
        val |= usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(val);
        }
    }
}

fn apply_git_delta_no_std(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, i32> {
    let mut pos = 0usize;
    let base_len = read_delta_varint_git(delta, &mut pos)?;
    if base_len != base.len() {
        return Err(EIO);
    }
    let res_len = read_delta_varint_git(delta, &mut pos)?;
    let mut out = Vec::with_capacity(res_len.min(32 * 1024 * 1024));
    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;
        if cmd & 0x80 != 0 {
            let (mut off, mut sz) = (0u32, 0u32);
            for i in 0..4 {
                if cmd & (1 << i) != 0 {
                    off |= u32::from(*delta.get(pos).ok_or(EIO)?) << (i * 8);
                    pos += 1;
                }
            }
            for i in 0..3 {
                if cmd & (0x10 << i) != 0 {
                    sz |= u32::from(*delta.get(pos).ok_or(EIO)?) << (i * 8);
                    pos += 1;
                }
            }
            if sz == 0 {
                sz = 0x10000;
            }
            let start = off as usize;
            let end = start.checked_add(sz as usize).ok_or(EIO)?;
            if end > base.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&base[start..end]);
        } else if cmd > 0 {
            let n = usize::from(cmd);
            if pos + n > delta.len() {
                return Err(EIO);
            }
            out.extend_from_slice(&delta[pos..pos + n]);
            pos += n;
        } else {
            return Err(EIO);
        }
    }
    if out.len() != res_len {
        return Err(EIO);
    }
    Ok(out)
}

/// Parsed `.idx` v2 fanout + OID + offset tables kept in RAM (~32 bytes/object).
pub struct CompactPackIndex {
    pub fanout: [u32; 256],
    pub oids: Vec<[u8; 20]>,
    pub offsets: Vec<u64>,
    pub sorted_offsets: Vec<u64>,
    pub pack_sha1: [u8; 20],
}

impl CompactPackIndex {
    pub fn parse(data: &[u8]) -> Result<Self, i32> {
        if data.len() < 1072 || data[0..4] != [0xff, 0x74, 0x4f, 0x63] {
            return Err(EIO);
        }
        let ver = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        if ver != 2 {
            return Err(EIO);
        }
        // Verify trailing idx SHA-1.
        let mut h = GitSha1::new();
        h.update(&data[..data.len() - 20]);
        if h.finalize() != data[data.len() - 20..] {
            return Err(EIO);
        }
        let mut fanout = [0u32; 256];
        let mut prev = 0u32;
        for i in 0..256 {
            let at = 8 + i * 4;
            let v = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            if v < prev {
                return Err(EIO);
            }
            fanout[i] = v;
            prev = v;
        }
        let count = fanout[255] as usize;
        let oid_start: usize = 8 + 1024;
        let crc_start = oid_start.checked_add(count.checked_mul(20).ok_or(EIO)?).ok_or(EIO)?;
        let off_start = crc_start.checked_add(count.checked_mul(4).ok_or(EIO)?).ok_or(EIO)?;
        let large_start = off_start.checked_add(count.checked_mul(4).ok_or(EIO)?).ok_or(EIO)?;
        if large_start + 40 > data.len() {
            return Err(EIO);
        }
        let mut oids = Vec::with_capacity(count);
        for chunk in data[oid_start..crc_start].chunks_exact(20) {
            oids.push(chunk.try_into().unwrap());
        }
        let mut offsets = Vec::with_capacity(count);
        for i in 0..count {
            let at = off_start + i * 4;
            let raw = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            if raw & 0x8000_0000 != 0 {
                let li = (raw & 0x7fff_ffff) as usize;
                let lat = large_start.checked_add(li.checked_mul(8).ok_or(EIO)?).ok_or(EIO)?;
                if lat + 8 > data.len() - 40 {
                    return Err(EIO);
                }
                offsets.push(u64::from_be_bytes(data[lat..lat + 8].try_into().unwrap()));
            } else {
                offsets.push(u64::from(raw));
            }
        }
        let mut sorted_offsets = offsets.clone();
        sorted_offsets.sort_unstable();
        let pack_sha1: [u8; 20] = data[data.len() - 40..data.len() - 20].try_into().unwrap();
        Ok(Self { fanout, oids, offsets, sorted_offsets, pack_sha1 })
    }

    pub fn find_offset(&self, oid: &[u8; 20]) -> Option<u64> {
        let b0 = usize::from(oid[0]);
        let start = if b0 == 0 { 0 } else { self.fanout[b0 - 1] as usize };
        let end = self.fanout[b0] as usize;
        self.oids[start..end].binary_search(oid).ok().map(|i| self.offsets[start + i])
    }

    pub fn entry_end(&self, offset: u64, pack_len: u64) -> Option<u64> {
        let next = self.sorted_offsets.partition_point(|&o| o <= offset);
        Some(self.sorted_offsets.get(next).copied().unwrap_or_else(|| pack_len.saturating_sub(20)))
    }
}

/// Bounded LRU cache of inflated, OID-verified blobs (default 8 MiB cap).
pub struct BlobLruCache {
    cap_bytes: usize,
    used_bytes: usize,
    tick: u64,
    map: BTreeMap<[u8; 20], (Arc<[u8]>, u64)>,
}

impl BlobLruCache {
    pub fn new(cap_bytes: usize) -> Self {
        Self { cap_bytes, used_bytes: 0, tick: 0, map: BTreeMap::new() }
    }

    pub fn get(&mut self, oid: &[u8; 20]) -> Option<Arc<[u8]>> {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        self.map.get_mut(oid).map(|(data, last)| {
            *last = t;
            data.clone()
        })
    }

    pub fn insert(&mut self, oid: [u8; 20], data: Arc<[u8]>) {
        let len = data.len();
        if len > self.cap_bytes {
            return;
        }
        if let Some((old, _)) = self.map.remove(&oid) {
            self.used_bytes = self.used_bytes.saturating_sub(old.len());
        }
        while self.used_bytes + len > self.cap_bytes {
            let oldest = self.map.iter().min_by_key(|(_, (_, ts))| *ts).map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    if let Some((evicted, _)) = self.map.remove(&k) {
                        self.used_bytes = self.used_bytes.saturating_sub(evicted.len());
                    }
                }
                None => break,
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.used_bytes += len;
        self.map.insert(oid, (data, self.tick));
    }
}

pub struct MountedPack {
    pub extent_id: u64,
    pub start_lba: u64,
    pub pack_offset: u64,
    pub pack_len: u64,
    pub idx: CompactPackIndex,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitMountEntry {
    pub path: String,
    pub oid: [u8; 20],
    pub mode: u32,
    pub pack_hint: u16,
    pub pack_off: u64,
}

/// Active read-only snapshot of the Git HEAD tree mounted at `/src` (and `/std` alias).
pub struct GitTreeMount {
    pub generation: u64,
    pub head_commit: [u8; 20],
    pub root_tree: [u8; 20],
    pub entries: Vec<GitMountEntry>,
    pub packs: Vec<MountedPack>,
    pub blob_lru: Lock<BlobLruCache>,
    delta_lru: Lock<BlobLruCache>,
    pub has_std: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitMountStatus {
    pub generation: u64,
    pub head_commit: [u8; 20],
    pub root_tree: [u8; 20],
    pub file_count: usize,
    pub pack_count: usize,
    pub changed_paths: Vec<String>,
}

/// Reads an arbitrary byte slice `[byte_off..byte_off+byte_len]` from a store extent at `start_lba`.
fn read_extent_slice(start_lba: u64, byte_off: u64, byte_len: usize) -> Result<Vec<u8>, i32> {
    if byte_len == 0 {
        return Ok(Vec::new());
    }
    let table = pal();
    let blk_sz = STORE_BLOCK_SIZE as u64;
    let first_blk = byte_off / blk_sz;
    let within = (byte_off % blk_sz) as usize;
    let total_bytes = within.checked_add(byte_len).ok_or(EIO)?;
    let num_blks = total_bytes.div_ceil(STORE_BLOCK_SIZE);
    let read_len = num_blks * STORE_BLOCK_SIZE;
    let mut raw = alloc::vec![0u8; read_len];
    unsafe { touch(raw.as_mut_ptr(), read_len) };
    let mut at = 0usize;
    while at < read_len {
        let piece = (read_len - at).min(1 << 20);
        let lba = start_lba + first_blk + (at / STORE_BLOCK_SIZE) as u64;
        if (table.store_read_ext)(lba, unsafe { raw.as_mut_ptr().add(at) }, piece) != 0 {
            return Err(EIO);
        }
        at += piece;
    }
    Ok(raw[within..within + byte_len].to_vec())
}

fn parse_pack_hdr_no_std(raw: &[u8]) -> Result<(u8, usize, usize), i32> {
    let first = *raw.first().ok_or(EIO)?;
    let kind = (first >> 4) & 7;
    let mut size = usize::from(first & 0x0f);
    let mut pos = 1usize;
    let mut byte = first;
    let mut shift = 4usize;
    while byte & 0x80 != 0 {
        byte = *raw.get(pos).ok_or(EIO)?;
        pos += 1;
        if shift >= usize::BITS as usize {
            return Err(EIO);
        }
        size |= usize::from(byte & 0x7f) << shift;
        shift += 7;
    }
    Ok((kind, size, pos))
}

fn parse_ofs_dist_no_std(raw: &[u8], pos: &mut usize) -> Result<u64, i32> {
    let mut b = *raw.get(*pos).ok_or(EIO)?;
    *pos += 1;
    let mut dist = u64::from(b & 0x7f);
    while b & 0x80 != 0 {
        b = *raw.get(*pos).ok_or(EIO)?;
        *pos += 1;
        dist = dist.checked_add(1).and_then(|v| v.checked_shl(7)).ok_or(EIO)? | u64::from(b & 0x7f);
    }
    Ok(dist)
}

fn pack_kind_str(kind: u8) -> Result<&'static str, i32> {
    match kind {
        1 => Ok("commit"),
        2 => Ok("tree"),
        3 => Ok("blob"),
        4 => Ok("tag"),
        _ => Err(EIO),
    }
}

impl GitTreeMount {
    fn find_in_packs(&self, oid: &[u8; 20]) -> Option<(u16, u64)> {
        for (i, pack) in self.packs.iter().enumerate() {
            if let Some(off) = pack.idx.find_offset(oid) {
                return Some((i as u16, off));
            }
        }
        None
    }

    fn read_raw_entry(&self, pack_hint: u16, pack_off: u64) -> Result<Vec<u8>, i32> {
        let pack = self.packs.get(usize::from(pack_hint)).ok_or(EIO)?;
        let end = pack.idx.entry_end(pack_off, pack.pack_len).ok_or(EIO)?;
        let len = usize::try_from(end.checked_sub(pack_off).ok_or(EIO)?).map_err(|_| EIO)?;
        read_extent_slice(pack.start_lba, pack.pack_offset + pack_off, len)
    }

    /// Reads and iteratively resolves an object at `(pack_hint, pack_off)` across `self.packs`
    /// (`OFS_DELTA` and cross-pack `REF_DELTA`), verifying `expected_kind` and `expected_oid`.
    fn read_object_at(&self, pack_hint: u16, pack_off: u64, expected_oid: Option<[u8; 20]>, expected_kind: Option<u8>) -> Result<(u8, Vec<u8>), i32> {
        const MAX_DELTA_DEPTH: usize = 256;
        let mut chain: Vec<(u16, u64, Option<[u8; 20]>)> = Vec::new();
        let mut cur = (pack_hint, pack_off);

        let (kind, mut data) = loop {
            if chain.len() >= MAX_DELTA_DEPTH {
                return Err(EIO);
            }
            let raw = self.read_raw_entry(cur.0, cur.1)?;
            let (kind, size, mut pos) = parse_pack_hdr_no_std(&raw)?;
            match kind {
                1..=4 => {
                    let inflated = zlib_inflate_git(&raw[pos..], size)?;
                    if inflated.len() != size {
                        return Err(EIO);
                    }
                    break (kind, inflated);
                }
                6 => {
                    let dist = parse_ofs_dist_no_std(&raw, &mut pos)?;
                    let base_off = cur.1.checked_sub(dist).ok_or(EIO)?;
                    chain.push((cur.0, cur.1, None));
                    cur = (cur.0, base_off);
                }
                7 => {
                    if pos + 20 > raw.len() {
                        return Err(EIO);
                    }
                    let base_oid: [u8; 20] = raw[pos..pos + 20].try_into().unwrap();
                    chain.push((cur.0, cur.1, Some(base_oid)));
                    if let Some(hit) = self.delta_lru.lock().get(&base_oid) {
                        if let Some((&k, body)) = hit.split_first() {
                            break (k, body.to_vec());
                        }
                    }
                    cur = self.find_in_packs(&base_oid).ok_or(EIO)?;
                }
                _ => return Err(EIO),
            }
        };

        while let Some((pi, off, ref_base_oid)) = chain.pop() {
            if let Some(base_oid) = ref_base_oid {
                // Cache ref-delta base keyed by its OID (with 1-byte kind tag prefix).
                let mut tagged = Vec::with_capacity(1 + data.len());
                tagged.push(kind);
                tagged.extend_from_slice(&data);
                self.delta_lru.lock().insert(base_oid, Arc::from(tagged));
            }
            let raw = self.read_raw_entry(pi, off)?;
            let (dkind, size, mut pos) = parse_pack_hdr_no_std(&raw)?;
            if dkind == 6 {
                let _ = parse_ofs_dist_no_std(&raw, &mut pos)?;
            } else if dkind == 7 {
                pos += 20;
            }
            let delta = zlib_inflate_git(&raw[pos..], size)?;
            if delta.len() != size {
                return Err(EIO);
            }
            data = apply_git_delta_no_std(&data, &delta)?;
        }

        if let Some(want_kind) = expected_kind {
            if kind != want_kind {
                return Err(EIO);
            }
        }
        if let Some(want_oid) = expected_oid {
            let kind_str = pack_kind_str(kind)?;
            if sha1_git_object(kind_str, &data) != want_oid {
                return Err(EIO);
            }
        }
        Ok((kind, data))
    }

    pub fn find_entry(&self, rel: &str) -> Option<usize> {
        self.entries.binary_search_by(|e| e.path.as_bytes().cmp(rel.as_bytes())).ok()
    }

    pub fn lower_bound(&self, prefix: &str) -> usize {
        self.entries.partition_point(|e| e.path.as_bytes() < prefix.as_bytes())
    }

    fn lookup(self: Arc<Self>, rel: &str) -> Option<Found> {
        if rel.is_empty() {
            return Some(Found::Dir);
        }
        let idx = self.find_entry(rel)?;
        Some(if self.entries[idx].mode == 0o040000 { Found::Dir } else { Found::GitBlob(self, idx) })
    }

    fn list_entries(&self, rel: &str, add: &mut impl FnMut(&[u8], bool)) {
        let mut prefix = String::from(rel);
        if !prefix.is_empty() {
            prefix.push('/');
        }
        for entry in &self.entries[self.lower_bound(&prefix)..] {
            let Some(rest) = entry.path.strip_prefix(prefix.as_str()) else { break };
            add(rest.as_bytes(), entry.mode == 0o040000);
        }
    }

    /// Reads, inflates, SHA-1-verifies, and LRU-caches the blob at `entry_idx`.
    /// Returns `Err(EIO)` if the underlying pack bytes were tampered or corrupt.
    pub fn read_blob(&self, entry_idx: usize) -> Result<Arc<[u8]>, i32> {
        let entry = self.entries.get(entry_idx).ok_or(ENOENT)?;
        if entry.mode == 0o040000 {
            return Err(EISDIR);
        }
        if let Some(cached) = self.blob_lru.lock().get(&entry.oid) {
            return Ok(cached);
        }
        let (_, bytes) = self.read_object_at(entry.pack_hint, entry.pack_off, Some(entry.oid), Some(3))?;
        let arc: Arc<[u8]> = Arc::from(bytes);
        self.blob_lru.lock().insert(entry.oid, arc.clone());
        Ok(arc)
    }

    /// Returns the uncompressed byte length of the blob at `entry_idx`.
    pub fn blob_size(&self, entry_idx: usize) -> Result<u64, i32> {
        let entry = self.entries.get(entry_idx).ok_or(ENOENT)?;
        if let Some(cached) = self.blob_lru.lock().get(&entry.oid) {
            return Ok(cached.len() as u64);
        }
        let pack = self.packs.get(usize::from(entry.pack_hint)).ok_or(EIO)?;
        let end = pack.idx.entry_end(entry.pack_off, pack.pack_len).ok_or(EIO)?;
        let span = usize::try_from(end.checked_sub(entry.pack_off).ok_or(EIO)?).map_err(|_| EIO)?;
        let head = read_extent_slice(pack.start_lba, pack.pack_offset + entry.pack_off, span.min(32))?;
        let (kind, size, _) = parse_pack_hdr_no_std(&head)?;
        if kind == 3 {
            return Ok(size as u64);
        }
        // Delta object: read delta header's second varint (result size) without touching base chain.
        let raw = self.read_raw_entry(entry.pack_hint, entry.pack_off)?;
        let (dkind, dsize, mut pos) = parse_pack_hdr_no_std(&raw)?;
        if dkind == 6 {
            let _ = parse_ofs_dist_no_std(&raw, &mut pos)?;
        } else if dkind == 7 {
            pos += 20;
        } else {
            return Err(EIO);
        }
        let delta = zlib_inflate_git(&raw[pos..], dsize)?;
        let mut dp = 0usize;
        let _ = read_delta_varint_git(&delta, &mut dp)?;
        let res_len = read_delta_varint_git(&delta, &mut dp)?;
        Ok(res_len as u64)
    }
}

static GIT_MOUNT: FutexRwLock<Option<Arc<GitTreeMount>>> = FutexRwLock::new(None);
static GIT_COMMERCIAL_MOUNT: FutexRwLock<Option<Arc<GitTreeMount>>> = FutexRwLock::new(None);
static GIT_MOUNT_TRIED: AtomicBool = AtomicBool::new(false);
static GIT_MOUNT_GEN: AtomicU64 = AtomicU64::new(0);

fn load_mounted_pack(extent_id: u64) -> Result<(MountedPack, GitPackExtentHeader), i32> {
    let table = pal();
    let (mut lba, mut blocks, mut byte_len) = (0u64, 0u64, 0u64);
    let rc = (table.store_find_extent)(extent_id, &mut lba, &mut blocks, &mut byte_len);
    if rc != 0 {
        return Err(if -rc == ENOENT { ENOENT } else { EIO });
    }
    let ext_bytes = blocks.checked_mul(STORE_BLOCK_SIZE as u64).ok_or(EIO)?;
    if byte_len < GIT_PACK_HEADER_LEN as u64 || byte_len > ext_bytes {
        return Err(EIO);
    }
    let head = read_extent_slice(lba, 0, GIT_PACK_HEADER_LEN)?;
    let hdr = GitPackExtentHeader::decode(&head, byte_len).map_err(|_| EIO)?;
    let idx_bytes = read_extent_slice(lba, hdr.idx_offset, usize::try_from(hdr.idx_len).map_err(|_| EIO)?)?;
    let idx = CompactPackIndex::parse(&idx_bytes)?;
    Ok((
        MountedPack {
            extent_id,
            start_lba: lba,
            pack_offset: hdr.pack_offset,
            pack_len: hdr.pack_len,
            idx,
        },
        hdr,
    ))
}

fn resolve_head_oid_from_store(fallback_head: [u8; 20]) -> [u8; 20] {
    let Some(head_bytes) = stored_value(GIT_HEAD_KEY) else {
        return fallback_head;
    };
    if let Some(oid) = parse_oid_hex(&head_bytes) {
        return oid;
    }
    if let Ok(text) = core::str::from_utf8(&head_bytes) {
        if let Some(sym) = text.trim().strip_prefix("ref:") {
            let mut key = Vec::with_capacity(5 + sym.trim().len());
            key.extend_from_slice(b"/git/");
            key.extend_from_slice(sym.trim().as_bytes());
            if let Some(ref_val) = stored_value(&key) {
                if let Some(oid) = parse_oid_hex(&ref_val) {
                    return oid;
                }
            }
        }
    }
    fallback_head
}

fn parse_commit_tree_no_std(commit_bytes: &[u8]) -> Result<[u8; 20], i32> {
    let text = core::str::from_utf8(commit_bytes).map_err(|_| EIO)?;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(hex) = line.strip_prefix("tree ") {
            return parse_oid_hex(hex.as_bytes()).ok_or(EIO);
        }
    }
    Err(EIO)
}

fn walk_sparse_tree(
    mount: &GitTreeMount,
    tree_oid: [u8; 20],
    prefix: &str,
    entries: &mut Vec<GitMountEntry>,
) -> Result<bool, i32> {
    let Some((pack_hint, pack_off)) = mount.find_in_packs(&tree_oid) else {
        return Ok(false);
    };
    let (_, raw) = mount.read_object_at(pack_hint, pack_off, Some(tree_oid), Some(2))?;
    let mut pos = 0usize;
    let mut materialized_any = false;

    while pos < raw.len() {
        let sp = raw[pos..].iter().position(|&b| b == b' ').ok_or(EIO)? + pos;
        let mode_str = core::str::from_utf8(&raw[pos..sp]).map_err(|_| EIO)?;
        let mode = u32::from_str_radix(mode_str, 8).map_err(|_| EIO)?;
        let nul = raw[sp + 1..].iter().position(|&b| b == 0).ok_or(EIO)? + sp + 1;
        let name = core::str::from_utf8(&raw[sp + 1..nul]).map_err(|_| EIO)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return Err(EIO);
        }
        let sha_start = nul + 1;
        let sha_end = sha_start + 20;
        if sha_end > raw.len() {
            return Err(EIO);
        }
        let oid: [u8; 20] = raw[sha_start..sha_end].try_into().unwrap();
        pos = sha_end;

        let mut full = String::with_capacity(prefix.len() + name.len() + 1);
        if !prefix.is_empty() {
            full.push_str(prefix);
            full.push('/');
        }
        full.push_str(name);

        if mode == 0o040000 {
            if let Some((sub_hint, sub_off)) = mount.find_in_packs(&oid) {
                if walk_sparse_tree(mount, oid, &full, entries)? {
                    entries.push(GitMountEntry {
                        path: full,
                        oid,
                        mode: 0o040000,
                        pack_hint: sub_hint,
                        pack_off: sub_off,
                    });
                    materialized_any = true;
                }
            }
        } else if (mode & 0o170000) == 0o100000 {
            if let Some((b_hint, b_off)) = mount.find_in_packs(&oid) {
                entries.push(GitMountEntry {
                    path: full,
                    oid,
                    mode,
                    pack_hint: b_hint,
                    pack_off: b_off,
                });
                materialized_any = true;
            }
        }
    }
    Ok(materialized_any)
}

fn diff_mount_entries(old: &[GitMountEntry], new: &[GitMountEntry]) -> Vec<String> {
    let mut changed = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < old.len() && j < new.len() {
        match old[i].path.as_bytes().cmp(new[j].path.as_bytes()) {
            core::cmp::Ordering::Less => {
                if old[i].mode != 0o040000 {
                    changed.push(old[i].path.clone());
                }
                i += 1;
            }
            core::cmp::Ordering::Greater => {
                if new[j].mode != 0o040000 {
                    changed.push(new[j].path.clone());
                }
                j += 1;
            }
            core::cmp::Ordering::Equal => {
                if old[i].mode != 0o040000 && new[j].mode != 0o040000 && old[i].oid != new[j].oid {
                    changed.push(new[j].path.clone());
                }
                i += 1;
                j += 1;
            }
        }
    }
    while i < old.len() {
        if old[i].mode != 0o040000 {
            changed.push(old[i].path.clone());
        }
        i += 1;
    }
    while j < new.len() {
        if new[j].mode != 0o040000 {
            changed.push(new[j].path.clone());
        }
        j += 1;
    }
    changed
}

fn build_git_mount(
    packs: Vec<MountedPack>,
    base_hdr: &GitPackExtentHeader,
    head_commit: [u8; 20],
) -> Result<GitTreeMount, i32> {
    let mut mount = GitTreeMount {
        generation: 0,
        head_commit,
        root_tree: [0u8; 20],
        entries: Vec::new(),
        packs,
        blob_lru: Lock::new(BlobLruCache::new(GIT_BLOB_LRU_CAP)),
        delta_lru: Lock::new(BlobLruCache::new(GIT_DELTA_LRU_CAP)),
        has_std: false,
    };

    let (commit_hint, commit_off) = mount.find_in_packs(&head_commit).ok_or(ENOENT)?;
    let (_, commit_bytes) = mount.read_object_at(commit_hint, commit_off, Some(head_commit), Some(1))?;
    let root_tree = parse_commit_tree_no_std(&commit_bytes)?;
    if head_commit == base_hdr.head_commit_oid && root_tree != base_hdr.root_tree_oid {
        return Err(EIO);
    }
    mount.root_tree = root_tree;

    let mut entries = Vec::new();
    let _ = walk_sparse_tree(&mount, root_tree, "", &mut entries)?;
    entries.sort_unstable_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    mount.has_std = entries
        .iter()
        .any(|e| e.path == STD_IN_GIT_PREFIX || e.path.starts_with("libs/relax/compiler/std/"));
    mount.entries = entries;
    Ok(mount)
}

fn load_commercial_mount() -> Result<Option<GitTreeMount>, i32> {
    let (pack, hdr) = match load_mounted_pack(STORE_EXTENT_ID_GIT_PACK_COMMERCIAL) {
        Err(ENOENT) => return Ok(None),
        result => result?,
    };
    build_git_mount(alloc::vec![pack], &hdr, hdr.head_commit_oid).map(Some)
}

/// Reloads the base repo at its active `/git/HEAD` and the optional commercial repo at its
/// packed HEAD. The status describes changes to the base repo for Git sync.
/// Already-open file descriptors keep their own blob snapshots.
pub fn reload_git_mount() -> Result<GitMountStatus, i32> {
    let (base_pack, base_hdr) = load_mounted_pack(STORE_EXTENT_ID_GIT_PACK)?;
    let mut packs: Vec<MountedPack> = Vec::new();

    // Load overlay packs listed in `/git/packs/manifest.bin` (newest first so newly fetched
    // objects are found on the first probe).
    if let Some(manifest_bytes) = stored_value(GIT_MANIFEST_KEY) {
        if !manifest_bytes.is_empty() {
            let count = decode_overlay_manifest_count(&manifest_bytes).map_err(|_| EIO)?;
            for i in (0..count).rev() {
                let rec = decode_overlay_manifest_entry(&manifest_bytes, i).map_err(|_| EIO)?;
                let (ov_pack, _) = load_mounted_pack(rec.extent_id)?;
                if ov_pack.idx.pack_sha1 != rec.pack_sha1 {
                    return Err(EIO);
                }
                packs.push(ov_pack);
            }
        }
    }
    packs.push(base_pack);

    let head_commit = resolve_head_oid_from_store(base_hdr.head_commit_oid);
    let mut mount = build_git_mount(packs, &base_hdr, head_commit)?;
    let commercial = load_commercial_mount().unwrap_or_else(|err| {
        let _ = writeln!(crate::Console, "makepad-jit: could not mount MKPGIT02 (errno {err})");
        None
    });
    let root_tree = mount.root_tree;
    let file_count = mount.entries.iter().filter(|e| e.mode != 0o040000).count();
    let pack_count = mount.packs.len();
    let mut slot = GIT_MOUNT.write();
    let generation = GIT_MOUNT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    mount.generation = generation;
    let changed_paths = match slot.as_ref() {
        Some(prev) => diff_mount_entries(&prev.entries, &mount.entries),
        None => mount.entries.iter().filter(|e| e.mode != 0o040000).map(|e| e.path.clone()).collect(),
    };
    *slot = Some(Arc::new(mount));
    let mut commercial_slot = GIT_COMMERCIAL_MOUNT.write();
    *commercial_slot = commercial.map(|mut m| {
        m.generation = generation;
        Arc::new(m)
    });
    source_changed();
    GIT_MOUNT_TRIED.store(true, Ordering::Release);

    Ok(GitMountStatus {
        generation,
        head_commit,
        root_tree,
        file_count,
        pack_count,
        changed_paths,
    })
}

/// C-ABI trigger callable from `jit_host` after `git fetch` commits a new ref.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_reload_git_mount() -> c_int {
    match reload_git_mount() {
        Ok(st) => {
            let _ = (st.generation, st.head_commit, st.root_tree, st.file_count, st.pack_count, st.changed_paths.len());
            0
        }
        Err(e) => fail(e),
    }
}

/// Writes the active `GitTreeMount` HEAD commit OID (20 bytes) into `out_20`; returns 0 or `-1` (`ENOENT`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_git_head_oid(out_20: *mut u8) -> c_int {
    if out_20.is_null() {
        return fail(EINVAL);
    }
    let Some(oid) = git_head_oid() else {
        return fail(ENOENT);
    };
    core::ptr::copy_nonoverlapping(oid.as_ptr(), out_20, 20);
    0
}

/// Active `GitTreeMount` HEAD commit OID (SHA-1), if `MKPGIT01` is mounted.
pub fn git_head_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_MOUNT).map(|m| {
        let _ = m.packs.first().map(|p| p.extent_id);
        m.head_commit
    })
}

/// Active `GitTreeMount` root tree OID (SHA-1), if `MKPGIT01` is mounted.
pub fn git_tree_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_MOUNT).map(|m| m.root_tree)
}

/// Packed commercial HEAD commit OID (SHA-1), if `MKPGIT02` is mounted.
pub fn git_commercial_head_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_COMMERCIAL_MOUNT).map(|m| m.head_commit)
}

/// Packed commercial root tree OID (SHA-1), if `MKPGIT02` is mounted.
pub fn git_commercial_tree_oid() -> Option<[u8; 20]> {
    git_mount(&GIT_COMMERCIAL_MOUNT).map(|m| m.root_tree)
}

/// Writes the active `GitTreeMount` root tree OID (20 bytes) into `out_20`; returns 0 or `-1` (`ENOENT`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_git_tree_oid(out_20: *mut u8) -> c_int {
    if out_20.is_null() {
        return fail(EINVAL);
    }
    let Some(oid) = git_tree_oid() else {
        return fail(ENOENT);
    };
    core::ptr::copy_nonoverlapping(oid.as_ptr(), out_20, 20);
    0
}

pub fn ensure_git_mount() {
    let _ = git_mount(&GIT_MOUNT);
}

pub fn git_mount_has_std() -> bool {
    git_mount(&GIT_MOUNT).is_some_and(|m| m.has_std)
}

/// Hash effective overlay contents in path order, with distinct directory, file and tombstone tags.
pub fn overlay_diff_sha256() -> [u8; 32] {
    let mut entries = BTreeMap::new();
    for key in stored_keys(OVERLAY_SRC_PREFIX) {
        if let Some(val) = stored_value(&key) {
            entries.insert((false, key), (b'F', val));
        }
    }
    for key in stored_keys(OVERLAY_DELETED_PREFIX) { entries.insert((false, key), (b'T', Vec::new())); }

    let ram = {
        use core::ops::Bound::{Included, Unbounded};
        let fs = FS.lock();
        let mut ram = Vec::new();
        for prefix in [b"/src/".as_slice(), b"/std/", b"/overlay/"] {
            let below = fs.ram.range::<[u8], _>((Included(prefix), Unbounded)).take_while(|(k, _)| k.starts_with(prefix));
            for (k, node) in fs.ram.get_key_value(&prefix[..prefix.len() - 1]).into_iter().chain(below) {
                let (tag, file) = match node {
                    RamNode::File(f) => (b'F', Some(f.clone())),
                    RamNode::Dir => (b'D', None),
                    RamNode::Tombstone => (b'T', None),
                };
                ram.push((k.clone(), tag, file));
            }
        }
        ram
    };
    for (path, tag, file) in ram {
        let key = if let Some(rel) = src_relative(&path) {
            let src = (false, overlay_src_key(rel));
            let deleted = (false, overlay_deleted_key(rel));
            if tag == b'T' { entries.remove(&src); deleted } else { entries.remove(&deleted); src }
        } else { (true, path) };
        let value = file.map_or_else(Vec::new, |f| f.bytes.lock().clone());
        entries.insert(key, (tag, value));
    }
    let mut h = Sha256::new();
    h.update(b"MKPOVLY2");
    for ((raw, key), (tag, value)) in entries {
        h.update(&[u8::from(raw), tag]);
        h.update(&(key.len() as u64).to_le_bytes());
        h.update(&key);
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(&value);
    }
    h.finalize()
}

/// Writes `overlay_diff_sha256()` (32 bytes) into `out_32`; returns 0 or `-1` (`EINVAL`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_overlay_digest(out_32: *mut u8) -> c_int {
    if out_32.is_null() {
        return fail(EINVAL);
    }
    let digest = overlay_diff_sha256();
    core::ptr::copy_nonoverlapping(digest.as_ptr(), out_32, 32);
    0
}

/// Returns `(free_bytes, total_bytes)` of the underlying `makepad-store` volume by reading the
/// active superblock and free-block bitmap when exposed by `store_read_ext`, or `None` if the
/// kernel PAL does not expose raw superblock/bitmap reads yet.
pub fn store_free_bytes() -> Option<(u64, u64)> {
    let table = pal();
    let mut block = alloc::vec![0u8; STORE_BLOCK_SIZE];
    unsafe { touch(block.as_mut_ptr(), STORE_BLOCK_SIZE) };
    let mut best: Option<StoreSuperblock> = None;
    for slot in [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B] {
        if (table.store_read_ext)(slot, block.as_mut_ptr(), STORE_BLOCK_SIZE) != 0 {
            continue;
        }
        if let Some(sb) = StoreSuperblock::decode(&block, slot, u64::MAX) {
            if best.is_none_or(|b| sb.generation > b.generation) {
                best = Some(sb);
            }
        }
    }
    let sb = best?;
    let map_len = (sb.bitmap_blocks as usize).checked_mul(STORE_BLOCK_SIZE)?;
    if map_len == 0 {
        return None;
    }
    let mut bitmap = alloc::vec![0u8; map_len];
    unsafe { touch(bitmap.as_mut_ptr(), map_len) };
    let mut at = 0usize;
    while at < map_len {
        let piece = (map_len - at).min(1 << 20);
        let lba = sb.bitmap_block + (at / STORE_BLOCK_SIZE) as u64;
        if (table.store_read_ext)(lba, unsafe { bitmap.as_mut_ptr().add(at) }, piece) != 0 {
            return None;
        }
        at += piece;
    }
    let free_blocks: u64 = bitmap.iter().map(|b| u64::from(b.count_zeros())).sum();
    let total_bytes = sb.total_blocks.checked_mul(STORE_BLOCK_SIZE as u64)?;
    let free_bytes = free_blocks.min(sb.total_blocks).checked_mul(STORE_BLOCK_SIZE as u64)?;
    Some((free_bytes, total_bytes))
}

fn git_mount(slot: &FutexRwLock<Option<Arc<GitTreeMount>>>) -> Option<Arc<GitTreeMount>> {
    if !GIT_MOUNT_TRIED.load(Ordering::Acquire) {
        if reload_git_mount().is_err() {
            GIT_MOUNT_TRIED.store(true, Ordering::Release);
        }
    }
    slot.read().clone()
}

fn commercial_relative(rel: &str) -> Option<&str> {
    let rest = rel.strip_prefix("apps/commercial")?;
    if rest.is_empty() { Some(rest) } else { rest.strip_prefix('/') }
}

fn lookup_src_git(rel: &[u8]) -> Option<Found> {
    let rel = core::str::from_utf8(rel).ok()?;
    if rel == "apps" && git_mount(&GIT_COMMERCIAL_MOUNT).is_some() {
        return Some(Found::Dir);
    }
    if let Some(inner) = commercial_relative(rel) {
        if let Some(found) = git_mount(&GIT_COMMERCIAL_MOUNT).and_then(|mount| mount.lookup(inner)) {
            return Some(found);
        }
    }
    git_mount(&GIT_MOUNT)?.lookup(rel)
}

fn std_git_path(rel: &[u8]) -> Option<String> {
    let rel_str = core::str::from_utf8(rel).ok()?;
    if rel_str.is_empty() {
        return Some(String::from(STD_IN_GIT_PREFIX));
    }
    let mut s = String::with_capacity(STD_IN_GIT_PREFIX.len() + 1 + rel_str.len());
    s.push_str(STD_IN_GIT_PREFIX);
    s.push('/');
    s.push_str(rel_str);
    Some(s)
}

enum Found {
    Dir,
    Null,
    UsbSerial(u32),
    UsbBlk(UsbBlkDeviceInfo),
    /// Virtual read-only `/proc/sys/kernel/random/boot_id`.
    BootId,
    Fixed(&'static [u8]),
    Ram(Arc<RamFile>),
    /// Layer 2: persistent `/overlay/src/<rel>` KV override for `/src/<rel>`.
    Overlay(Vec<u8>, usize),
    /// Layer 3: content-addressed blob in `GitTreeMount` (`/src` or `/std` alias).
    GitBlob(Arc<GitTreeMount>, usize),
    /// Layer 4: a key of the store, with its value's length.
    Stored(usize),
    /// A mounted external volume entry under `/mnt/<name>[/<rel>]`.
    Mounted { slot: Arc<mnt::MountSlot>, stat: mnt::VfsStat },
}

fn lookup_with_follow(path: &[u8], follow: bool) -> Result<Option<Found>, i32> {
    if vault_fs::contains(path) { return vault_fs::lookup_record(path); }
    if path == MNT_ROOT {
        return Ok(Some(Found::Dir));
    }
    if let Some((mount_name, rel)) = mnt_split(path) {
        let Some(slot) = mnt::lookup_mount(mount_name) else {
            return Ok(None);
        };
        return match slot.resolve(rel, follow) {
            Ok(stat) => Ok(Some(Found::Mounted { slot, stat })),
            Err(ENOENT) => Ok(None),
            Err(e) => Err(e),
        };
    }
    Ok(lookup(path))
}

const USB_NODE_COUNT: usize = 8;
const USB_BLOCK_TRANSFER: usize = 64 * 1024;
const SERIAL_PREFIX: &[u8] = b"ttyACM";
const BLOCK_PREFIX: &[u8] = b"usb-blk";

fn usb_node_name(name: &[u8]) -> Option<(&[u8], usize)> {
    let (&digit, prefix) = name.split_last()?;
    let index = digit.checked_sub(b'0')? as usize;
    (index < USB_NODE_COUNT && matches!(prefix, SERIAL_PREFIX | BLOCK_PREFIX)).then_some((prefix, index))
}

// Each list returns the total device count, even if only a prefix fits in the buffer.
fn usb_record<T: Default + Copy>(list: extern "C" fn(*mut T, usize) -> usize, index: usize) -> Option<T> {
    let mut records = [T::default(); USB_NODE_COUNT];
    (list(records.as_mut_ptr(), index + 1) > index).then_some(records[index])
}

fn list_usb_nodes(entries: &mut Vec<(Vec<u8>, u8)>) {
    entries.retain(|(name, _)| usb_node_name(name).is_none());
    for (prefix, kind, count) in [
        (SERIAL_PREFIX, DT_CHR, (pal().usb_serial_list)(core::ptr::NonNull::dangling().as_ptr(), 0)),
        (BLOCK_PREFIX, DT_BLK, (pal().usb_blk_list)(core::ptr::NonNull::dangling().as_ptr(), 0)),
    ] {
        for index in 0..count.min(USB_NODE_COUNT) {
            let mut name = prefix.to_vec();
            name.push(b'0' + index as u8);
            entries.push((name, kind));
        }
    }
}

fn usb_blk_mode(writable: bool) -> u32 {
    S_IFBLK | if writable { 0o660 } else { 0o440 }
}

// File offsets and stat sizes in this shim are signed 64-bit byte counts.
fn usb_blk_size(info: &UsbBlkDeviceInfo) -> Result<u64, i32> {
    info.blocks.checked_mul(u64::from(info.block_size)).filter(|&n| n <= i64::MAX as u64).ok_or(EINVAL)
}

// Two opens of the same disk must not read-modify-write the same block at once. Key the
// locks by stable device id so unplugging a disk cannot change its lock. Colliding ids
// just take turns. Waiters sleep while the owner is in the driver.
static USB_BLOCK_LOCKS: [RawFutexMutex; USB_NODE_COUNT] = [const { RawFutexMutex::new() }; USB_NODE_COUNT];
struct UsbBlockGuard(#[allow(dead_code)] RawFutexMutexGuard<'static>);

impl UsbBlockGuard {
    fn lock(id: u32) -> Self {
        Self(USB_BLOCK_LOCKS[id as usize % USB_NODE_COUNT].lock())
    }
}

enum UsbBuffer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

fn usb_io(file: &OpenFile, offset: Option<u64>, mut buf: UsbBuffer<'_>) -> isize {
    let flags = file.flags();
    let len = match &buf {
        UsbBuffer::Read(_) if flags & O_ACCMODE == 1 => return fail_long(EBADF),
        UsbBuffer::Write(_) if flags & O_ACCMODE == 0 => return fail_long(EBADF),
        UsbBuffer::Read(out) => out.len(),
        UsbBuffer::Write(data) => data.len(),
    };
    if let Node::UsbSerial { port_id } = file.node {
        if offset.is_some() {
            return fail_long(ESPIPE);
        }
        if len == 0 {
            return 0;
        }
        let (ptr, direction) = match buf {
            UsbBuffer::Read(out) => (out.as_mut_ptr(), 0),
            UsbBuffer::Write(data) => (data.as_ptr().cast_mut(), USB_SERIAL_IO_WRITE),
        };
        let timeout = if flags & O_NONBLOCK != 0 { 0 } else { -1 };
        let rc = (pal().usb_serial_io)(port_id, ptr, len, direction, timeout);
        // An unplugged port reads as EOF, as a tty does after a hangup (the kernel answers
        // ENODEV once the port is gone). Other negative results carry the kernel's errno.
        if rc == -i64::from(ENODEV) && direction == 0 {
            return 0;
        }
        return if rc < 0 { fail_long(-rc as i32) } else { rc as isize };
    }

    let Node::UsbBlk { dev_id, block_size, .. } = file.node else { unreachable!() };
    let _guard = UsbBlockGuard::lock(dev_id);
    let at = offset.unwrap_or_else(|| *file.pos.lock());
    let available = node_len(&file.node).saturating_sub(at);
    if len != 0 && available == 0 && matches!(buf, UsbBuffer::Write(_)) {
        return fail_long(ENOSPC);
    }
    let len = len.min(available as usize);
    if len == 0 {
        return 0;
    }
    let size = block_size as usize;
    let window = USB_BLOCK_TRANSFER / size * size;
    let mut skip = (at % u64::from(block_size)) as usize;
    let mut block = at / u64::from(block_size);
    let mut scratch = Vec::new();
    let mut done = 0;
    while done < len {
        let n = (len - done).min(window - skip);
        let whole = (skip + n).next_multiple_of(size);
        // Preserve the bytes on either side of a partial write. A whole-block write can
        // go straight from the caller's buffer to the disk.
        let mut rc = 0;
        if matches!(buf, UsbBuffer::Read(_)) || n != whole {
            scratch.resize(whole, 0);
            rc = (pal().usb_blk_read)(dev_id, block, scratch.as_mut_ptr(), whole);
        }
        if rc == 0 {
            match &mut buf {
                UsbBuffer::Read(out) => out[done..done + n].copy_from_slice(&scratch[skip..skip + n]),
                UsbBuffer::Write(data) => {
                    let src = &data[done..done + n];
                    let ptr = if n == whole { src.as_ptr() } else {
                        scratch[skip..skip + n].copy_from_slice(src);
                        scratch.as_ptr()
                    };
                    rc = (pal().usb_blk_write)(dev_id, block, ptr, whole, USB_BLK_WRITE_ALLOW);
                }
            }
        }
        if rc < 0 {
            if done == 0 { return fail_long(-rc); }
            break;
        }
        done += n;
        block += (whole / size) as u64;
        skip = 0;
    }
    if offset.is_none() {
        *file.pos.lock() = at + done as u64;
    }
    done as isize
}

fn usb_serial_poll(port_id: u32, events: i16) -> i16 {
    const POLLERR: i16 = 8;
    const POLLHUP: i16 = 0x10;
    let ready = (pal().usb_serial_io)(port_id, core::ptr::null_mut(), 0, USB_SERIAL_IO_POLL, 0);
    if ready < 0 {
        return match -ready as i32 {
            EAGAIN => 0,
            ENODEV => POLLERR | POLLHUP,
            _ => POLLERR,
        };
    }
    let mut revents = 0;
    if ready & USB_SERIAL_READY_READ != 0 { revents |= events & POLLIN; }
    if ready & USB_SERIAL_READY_WRITE != 0 { revents |= events & POLLOUT; }
    if ready & USB_SERIAL_READY_HANGUP != 0 { revents |= POLLHUP; }
    revents
}

fn lookup(path: &[u8]) -> Option<Found> {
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
        return if prefix == SERIAL_PREFIX {
            usb_record(pal().usb_serial_list, index).map(|p| Found::UsbSerial(p.port_id))
        } else {
            usb_record(pal().usb_blk_list, index).map(Found::UsbBlk)
        };
    }
    if path == PROC_BOOT_ID_PATH {
        return Some(Found::BootId);
    }
    // Layer 1: in-memory RAM edits and tombstones.
    {
        let fs = FS.lock();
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
fn list_dir(path: &[u8]) -> Option<Vec<(Vec<u8>, u8)>> {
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
    let gm = git_mount(&GIT_MOUNT);
    if path == b"/" {
        add(b"cache", true);
        add(b"dev", true);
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
    if path == MNT_ROOT {
        for name in mnt::mount_names() {
            add(&name, true);
        }
    }
    if path == b"/dev" {
        add(b"null", false);
    }
    if path == b"/proc" {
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
            if let Some(commercial) = git_mount(&GIT_COMMERCIAL_MOUNT) {
                match rel {
                    "" => add(b"apps", true),
                    "apps" => add(b"commercial", true),
                    _ => {
                        if let Some(inner) = commercial_relative(rel) {
                            commercial.list_entries(inner, &mut add);
                        }
                    }
                }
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
    {
        let fs = FS.lock();
        for (key, node) in fs.ram.range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded)) {
            if !key.starts_with(&prefix) {
                break;
            }
            if !matches!(node, RamNode::Tombstone) {
                add(&key[prefix.len()..], matches!(node, RamNode::Dir));
            }
        }
    }
    visit_stored_keys(m.as_deref(), &prefix, |key| {
        if !vault_fs::hidden(key) { add(&key[prefix.len()..], false); }
    });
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
    if let Some(m) = m.as_ref().filter(|_| src_relative(path).is_some()) {
        entries.retain(|(name, _)| {
            let mut child = prefix.clone();
            child.extend_from_slice(name);
            if matches!(FS.lock().ram.get(&child), Some(RamNode::Tombstone)) {
                return false;
            }
            if let Some(rel) = src_relative(&child) {
                if !rel.is_empty() && m.has(&overlay_deleted_key(rel)) {
                    return false;
                }
            }
            true
        });
    }
    Some(entries)
}

// ---------------------------------------------------------------------------------------------
// Standard output's ring
// ---------------------------------------------------------------------------------------------

const RING: usize = 16 << 10;

struct Capture {
    total: u64,
    ring: [u8; RING],
}

static STDOUT: Lock<Capture> = Lock::new(Capture { total: 0, ring: [0; RING] });

pub(crate) fn stdout_total() -> u64 {
    STDOUT.lock().total
}

pub(crate) fn stdout_tail(since: u64, out: &mut [u8]) -> usize {
    let capture = STDOUT.lock();
    let len = ((capture.total - since.min(capture.total)) as usize).min(RING).min(out.len());
    let start = capture.total - len as u64;
    for (i, byte) in out[..len].iter_mut().enumerate() {
        *byte = capture.ring[((start + i as u64) % RING as u64) as usize];
    }
    len
}

fn write_console(bytes: &[u8], capture: bool) {
    if capture {
        let mut kept = STDOUT.lock();
        for &byte in bytes {
            let at = (kept.total % RING as u64) as usize;
            kept.ring[at] = byte;
            kept.total += 1;
        }
    }
    console(bytes);
}

// ---------------------------------------------------------------------------------------------
// Opening and closing
// ---------------------------------------------------------------------------------------------

unsafe fn open_path(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
    let (path, _guard) = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    let writes = flags & O_ACCMODE != 0 || flags & (O_TRUNC | O_APPEND) != 0;
    if is_mnt_path(&path) && (writes || flags & O_CREAT != 0) {
        return fail(EROFS);
    }
    let found = match lookup_with_follow(&path, true) {
        Ok(found) => found,
        Err(e) => return fail(e),
    };
    if vault_fs::contains(&path) && (writes || flags & O_CREAT != 0) {
        if let Err(e) = vault_fs::prepare_write() { return fail(e); }
    }
    let node = match found {
        Some(Found::Dir) if writes || flags & O_CREAT != 0 => return fail(EISDIR),
        Some(Found::Dir) => Node::Dir,
        Some(Found::Mounted { slot, stat }) => {
            if stat.kind == mnt::VFS_KIND_DIR {
                Node::MountedDir { slot, ino: stat.ino, mtime: stat.mtime_sec }
            } else if stat.kind == mnt::VFS_KIND_REGULAR {
                if flags & O_DIRECTORY != 0 {
                    return fail(ENOTDIR);
                }
                let handle = match slot.open_file(stat.ino) {
                    Ok(h) => h,
                    Err(e) => return fail(e),
                };
                Node::MountedFile(MountedOpenFile {
                    slot,
                    handle,
                    ino: stat.ino,
                    size: stat.size,
                    mode: stat.mode,
                    mtime: stat.mtime_sec,
                })
            } else {
                return fail(EOPNOTSUPP);
            }
        }
        Some(Found::Null) => Node::Null,
        Some(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return fail(EEXIST),
        Some(Found::UsbSerial(port_id)) => Node::UsbSerial { port_id },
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
        Some(Found::BootId) if writes => return fail(EROFS),
        Some(Found::BootId) => Node::StoredSnapshot(Arc::from(&boot_id_bytes()[..])),
        Some(Found::Stored(_)) if is_persistent(&path) && !writes && !vault_fs::contains(&path) => {
            match fs_store_lazy::open(&path) {
                Ok(snapshot) => Node::StoredLazy(Arc::new(snapshot)),
                Err(ENOMEM) => {
                    let Some(bytes) = stored_value(&path) else { return fail(ENOENT) };
                    Node::StoredSnapshot(Arc::from(bytes))
                }
                Err(e) => return fail(e),
            }
        }
        Some(Found::Stored(_)) if is_persistent(&path) && !writes => {
            let Some(value) = stored_value(&path) else { return fail(ENOENT) };
            Node::StoredSnapshot(Arc::from(value))
        }
        // Writable open of a stored file below `/cache` is read into RAM, where every descriptor
        // shares it and writes go; its bytes go back to the store at a close, an fsync or a rename.
        // Serialize promotion with persistent rename/unlink under `PERSIST_NS`.
        Some(Found::Stored(_)) if is_persistent(&path) => {
            let _ns = PERSIST_NS.lock();
            let existing = match FS.lock().ram.get(&path) {
                Some(RamNode::File(f)) => Some(Ok(f.clone())),
                Some(RamNode::Dir) => Some(Err(EISDIR)),
                Some(RamNode::Tombstone) => Some(Err(ENOENT)),
                None => None,
            };
            if let Some(existing) = existing {
                let file = match existing { Ok(f) => f, Err(e) => return fail(e) };
                if flags & O_TRUNC != 0 && writes {
                    let mut bytes = file.bytes.lock();
                    bytes.clear();
                    file.mark_written();
                }
                Node::Ram(file)
            } else {
                let Some(value) = stored_value(&path) else { return fail(ENOENT) };
                WRITABLE_OPEN_COPIES.note(value.len());
                let file = RamFile::new(value, true, false);
                let file = match FS.lock().ram_file(&path, file) { Ok(f) => f, Err(e) => return fail(e) };
                if flags & O_TRUNC != 0 && writes {
                    let mut bytes = file.bytes.lock();
                    bytes.clear();
                    file.mark_written();
                }
                Node::Ram(file)
            }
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
            let _ns = PERSIST_NS.lock();
            let existing = match FS.lock().ram.get(&path) {
                Some(RamNode::File(f)) => Some(Ok(f.clone())),
                Some(RamNode::Dir) => Some(Err(EISDIR)),
                Some(RamNode::Tombstone) => Some(Err(ENOENT)),
                None => None,
            };
            if let Some(existing) = existing {
                let file = match existing { Ok(f) => f, Err(e) => return fail(e) };
                if flags & O_EXCL != 0 { return fail(EEXIST); }
                if flags & O_TRUNC != 0 && writes {
                    let mut bytes = file.bytes.lock();
                    bytes.clear();
                    file.mark_written();
                }
                Node::Ram(file)
            } else if let Some(value) = stored_value(&path) {
                if flags & O_EXCL != 0 { return fail(EEXIST); }
                if !writes && !vault_fs::contains(&path) {
                    match fs_store_lazy::open(&path) {
                        Ok(snapshot) => Node::StoredLazy(Arc::new(snapshot)),
                        Err(ENOMEM) => Node::StoredSnapshot(Arc::from(value)),
                        Err(e) => return fail(e),
                    }
                } else if !writes {
                    Node::StoredSnapshot(Arc::from(value))
                } else {
                    WRITABLE_OPEN_COPIES.note(value.len());
                    let file = RamFile::new(value, true, false);
                    let file = match FS.lock().ram_file(&path, file) { Ok(f) => f, Err(e) => return fail(e) };
                    if flags & O_TRUNC != 0 {
                        let mut bytes = file.bytes.lock();
                        bytes.clear();
                        file.mark_written();
                    }
                    Node::Ram(file)
                }
            } else {
                let file = RamFile::new(Vec::new(), true, true);
                match FS.lock().ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
            }
        }
        None => {
            let file = RamFile::new(Vec::new(), false, false);
            // Two threads may create the same name at once: the first one's file is the file.
            match FS.lock().ram_file(&path, file) { Ok(f) => Node::Ram(f), Err(e) => return fail(e) }
        }
    };
    if flags & O_DIRECTORY != 0 && !matches!(node, Node::Dir | Node::MountedDir { .. }) {
        return fail(ENOTDIR);
    }
    FS.lock().install(open_file(node, flags, &path), 0)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn openat(dirfd: c_int, path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(dirfd, path, flags)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn openat64(dirfd: c_int, path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(dirfd, path, flags)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn creat(path: *const c_char, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, O_CREAT | O_TRUNC | 1)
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
        let fd = open_path(AT_FDCWD, template, O_CREAT | O_EXCL | O_RDWR);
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
        Some(file) => match sync_persistent(&file, false) {
            Ok(()) => 0,
            Err(e) => fail(e),
        },
        None => fail(EBADF),
    }
}

/// The write-back of a close (`fsync`: also a reader's, and a transient file's) of `file`.
fn sync_persistent(file: &OpenFile, fsync: bool) -> Result<(), i32> {
    let _guard = match vault_fs::fd_access(file) {
        Ok(g) => g,
        Err(e) if fsync => return Err(e),
        Err(_) => return Ok(()), // a revoked descriptor can still be closed
    };
    let Node::Ram(ram) = &file.node else { return Ok(()) };
    if !ram.persist.load(Ordering::Acquire) {
        return Ok(());
    }
    if !fsync && file.flags() & O_ACCMODE == 0 {
        return Ok(());
    }
    let _ns = (!vault_fs::contains(&file.path)).then(|| PERSIST_NS.lock());
    if !ram.dirty.load(Ordering::Acquire) {
        return Ok(());
    }
    // Renamed while open: what it is called now.
    let path = if matches!(FS.lock().ram.get(&file.path), Some(RamNode::File(f)) if Arc::ptr_eq(f, ram)) { Some(file.path.clone()) } else { current_path(ram) };
    let Some(path) = path else { return Ok(()) }; // unlinked: nothing to keep
    if (!is_persistent(&path) && !is_src_overlay_file(&path)) || (!fsync && is_transient(&path)) {
        return Ok(());
    }
    write_back(ram, &path).map(|_| ())
}

fn duplicate(fd: c_int, from: usize) -> c_int {
    let mut fs = FS.lock();
    match fs.get(fd) {
        Some(file) => fs.install(file, from),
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
        replaced = table[at].replace(file);
    }
    drop(replaced);
    to
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fcntl(fd: c_int, command: c_int, arg: usize) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    match command {
        0 | 1030 => duplicate(fd, arg), // F_DUPFD, F_DUPFD_CLOEXEC
        3 => file.flags(),              // F_GETFL
        4 => {
            // F_SETFL: of the status flags only `O_NONBLOCK` changes on an open file.
            file.set_nonblock(arg as c_int & O_NONBLOCK != 0);
            0
        }
        // Descriptor flags and locks: one process, nothing to keep apart.
        1 | 2 | 5 | 6 | 7 | 36 | 37 | 38 => 0,
        _ => fail(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn ioctl(fd: c_int, request: u64, arg: usize) -> c_int {
    if file(fd).is_none() {
        return fail(EBADF);
    }
    match request {
        0x5450 | 0x5451 => 0, // FIONCLEX, FIOCLEX
        // FIONBIO: `arg` points at an int, non-zero for non-blocking.
        0x5421 if arg == 0 => fail(crate::EFAULT),
        0x5421 => {
            set_socket_nonblock(fd, (arg as *const c_int).read() != 0);
            0
        }
        _ => fail(ENOTTY),
    }
}

/// The console is a serial line with a log behind it, not a terminal anybody types at.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn isatty(fd: c_int) -> c_int {
    set_errno(if file(fd).is_some() { ENOTTY } else { EBADF });
    0
}

// ---------------------------------------------------------------------------------------------
// Reading and writing
// ---------------------------------------------------------------------------------------------

fn copy_out(bytes: &[u8], offset: u64, out: &mut [u8]) -> usize {
    let Ok(offset) = usize::try_from(offset) else { return 0 };
    if offset >= bytes.len() {
        return 0;
    }
    let len = out.len().min(bytes.len() - offset);
    out[..len].copy_from_slice(&bytes[offset..offset + len]);
    len
}

/// Reads at `offset` (`None`: at the file's position, which moves on).
fn read_file(file: &OpenFile, offset: Option<u64>, out: &mut [u8]) -> isize {
    let _guard = match vault_fs::fd_access(file) { Ok(g) => g, Err(e) => return fail_long(e) };
    if matches!(file.node, Node::UsbSerial { .. } | Node::UsbBlk { .. }) {
        return usb_io(file, offset, UsbBuffer::Read(out));
    }
    // A socket has no position: it is read without the position's lock, so one thread can
    // wait in a read while another writes to the same socket.
    if let Some((id, nonblock)) = file.socket() {
        return match offset {
            Some(_) => fail_long(ESPIPE),
            None => crate::net_sock::recv_from_fd(id, nonblock, out, 0),
        };
    }
    if let Node::MountedFile(mf) = &file.node {
        return match offset {
            Some(at) => match mf.slot.read_file(mf.handle, at, out) {
                Ok(n) => n as isize,
                Err(e) => fail_long(e),
            },
            None => {
                let mut pos = file.pos.lock();
                let at = *pos;
                match mf.slot.read_file(mf.handle, at, out) {
                    Ok(n) => {
                        *pos = at.saturating_add(n as u64);
                        n as isize
                    }
                    Err(e) => fail_long(e),
                }
            }
        };
    }
    let mut pos = file.pos.lock();
    let at = offset.unwrap_or(*pos);
    let len = match &file.node {
        Node::Stdin | Node::Null => 0,
        Node::Console { .. } => return fail_long(EBADF),
        Node::Dir | Node::MountedDir { .. } => return fail_long(EISDIR),
        Node::Fixed(bytes) => copy_out(bytes, at, out),
        Node::GitBlob(bytes) => copy_out(bytes, at, out),
        Node::StoredLazy(snapshot) => match fs_store_lazy::read_at(snapshot, at, out) {
            Ok(n) => n,
            Err(e) => return fail_long(e),
        },
        Node::StoredSnapshot(bytes) => copy_out(bytes, at, out),
        Node::Ram(ram) => copy_out(&ram.bytes.lock(), at, out),
        Node::MountedFile(_) | Node::Socket(_) | Node::UsbSerial { .. } | Node::UsbBlk { .. } => unreachable!(), // answered above
    };
    if offset.is_none() {
        *pos = at + len as u64;
    }
    len as isize
}

fn write_file(file: &OpenFile, offset: Option<u64>, data: &[u8]) -> isize {
    let _guard = match vault_fs::fd_access(file) { Ok(g) => g, Err(e) => return fail_long(e) };
    let flags = file.flags();
    match &file.node {
        Node::Console { capture } => write_console(data, *capture),
        Node::Null => {}
        Node::UsbSerial { .. } | Node::UsbBlk { .. } => return usb_io(file, offset, UsbBuffer::Write(data)),
        Node::Socket(handle) => {
            return match offset {
                Some(_) => fail_long(ESPIPE),
                None => crate::net_sock::send_from_fd(handle.0, flags & O_NONBLOCK != 0, data, 0),
            };
        }
        Node::Ram(ram) if flags & O_ACCMODE != 0 => {
            let mut pos = file.pos.lock();
            let mut bytes = ram.bytes.lock();
            let at = match offset {
                Some(at) => at as usize,
                None if flags & O_APPEND != 0 => bytes.len(),
                None => *pos as usize,
            };
            let Some(end) = at.checked_add(data.len()) else { return fail_long(EINVAL) };
            if bytes.len() < end {
                if let Err(e) = vault_fs::resize(&file.path, &mut bytes, end) { return fail_long(e); }
            }
            bytes[at..end].copy_from_slice(data);
            ram.mark_written();
            if offset.is_none() {
                *pos = end as u64;
            }
        }
        _ => return fail_long(EBADF),
    }
    data.len() as isize
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn read(fd: c_int, out: *mut c_void, len: usize) -> isize {
    match file(fd) {
        Some(file) => read_file(&file, None, core::slice::from_raw_parts_mut(out as *mut u8, len)),
        None => fail_long(EBADF),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pread64(fd: c_int, out: *mut c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => read_file(&file, Some(offset), core::slice::from_raw_parts_mut(out as *mut u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, data: *const c_void, len: usize) -> isize {
    match file(fd) {
        Some(file) => write_file(&file, None, core::slice::from_raw_parts(data as *const u8, len)),
        None => fail_long(EBADF),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn pwrite64(fd: c_int, data: *const c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => write_file(&file, Some(offset), core::slice::from_raw_parts(data as *const u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

use crate::syscall::IoVec;

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn readv(fd: c_int, pieces: *const IoVec, count: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if file.socket().is_some() {
        return crate::net_sock::recvmsg_pieces(fd, pieces, count.max(0) as usize, 0);
    }
    let mut total = 0;
    for i in 0..count.max(0) as usize {
        let piece = &*pieces.add(i);
        let got = read_file(&file, None, core::slice::from_raw_parts_mut(piece.base, piece.len));
        if got < 0 {
            return if total != 0 { total } else { got };
        }
        total += got;
        if (got as usize) < piece.len {
            break;
        }
    }
    total
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn writev(fd: c_int, pieces: *const IoVec, count: c_int) -> isize {
    let Some(file) = file(fd) else { return fail_long(EBADF) };
    if file.socket().is_some() {
        return crate::net_sock::sendmsg_pieces(fd, pieces, count.max(0) as usize, 0, None);
    }
    let mut total = 0;
    for i in 0..count.max(0) as usize {
        let piece = &*pieces.add(i);
        let put = write_file(&file, None, core::slice::from_raw_parts(piece.base, piece.len));
        if put < 0 {
            return if total != 0 { total } else { put };
        }
        total += put;
        if (put as usize) < piece.len {
            break;
        }
    }
    total
}

fn node_len(node: &Node) -> u64 {
    match node {
        Node::Fixed(bytes) => bytes.len() as u64,
        Node::GitBlob(bytes) => bytes.len() as u64,
        Node::StoredSnapshot(bytes) => bytes.len() as u64,
        Node::StoredLazy(snapshot) => snapshot.len,
        Node::Ram(ram) => ram.bytes.lock().len() as u64,
        Node::MountedFile(mf) => mf.size,
        Node::UsbBlk { block_size, blocks, .. } => u64::from(*block_size) * blocks,
        _ => 0,
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn lseek64(fd: c_int, offset: i64, whence: c_int) -> i64 {
    let Some(file) = file(fd) else { return fail_long(EBADF) as i64 };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail_long(e) as i64 };
    if !matches!(
        file.node,
        Node::Fixed(_) | Node::GitBlob(_) | Node::StoredSnapshot(_) | Node::StoredLazy(_) | Node::Ram(_) | Node::MountedFile(_) | Node::Null | Node::UsbBlk { .. }
    ) {
        return fail_long(ESPIPE) as i64;
    }
    // A seek on a duplicated block descriptor shares its position with in-flight I/O.
    let _usb_guard = match file.node {
        Node::UsbBlk { dev_id, .. } => Some(UsbBlockGuard::lock(dev_id)),
        _ => None,
    };
    let mut pos = file.pos.lock();
    let base = match whence {
        0 => 0,
        1 => *pos as i64,
        2 => node_len(&file.node) as i64,
        _ => return fail_long(EINVAL) as i64,
    };
    match base.checked_add(offset).filter(|&at| at >= 0) {
        Some(at) => {
            *pos = at as u64;
            at
        }
        None => fail_long(EINVAL) as i64,
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn ftruncate64(fd: c_int, len: i64) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    match (&file.node, usize::try_from(len)) {
        (Node::Ram(ram), Ok(len)) if file.flags() & O_ACCMODE != 0 => {
            let mut bytes = ram.bytes.lock();
            if let Err(e) = vault_fs::resize(&file.path, &mut bytes, len) { return fail(e); }
            ram.mark_written();
            0
        }
        _ => fail(EINVAL),
    }
}

/// Hold the open file through a mapping attempt even if another thread reuses the fd.
pub(crate) fn mmap_file(fd: c_int) -> Option<Arc<OpenFile>> {
    file(fd).filter(|f| matches!(f.node, Node::Fixed(_) | Node::GitBlob(_) | Node::StoredSnapshot(_) |
        Node::StoredLazy(_) | Node::Ram(_) | Node::MountedFile(_)))
}

impl OpenFile {
    pub(crate) fn is_snapshot(&self) -> bool { matches!(self.node, Node::StoredLazy(_) | Node::StoredSnapshot(_)) }
    pub(crate) fn is_secret(&self) -> bool { vault_fs::contains(&self.path) }

    pub(crate) fn map_lazy(&self, off: u64, len: usize, flags: u32, hint: u64) -> Option<u64> {
        let Node::StoredLazy(snap) = &self.node else { return None };
        fs_store_lazy::map(snap, off, len, flags, hint)
    }
    pub(crate) fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        let _guard = vault_fs::fd_access(self)?;
        match &self.node {
            Node::Fixed(bytes) => Ok(copy_out(bytes, offset, out)),
            Node::GitBlob(bytes) | Node::StoredSnapshot(bytes) => Ok(copy_out(bytes, offset, out)),
            Node::StoredLazy(snapshot) => fs_store_lazy::read_at(snapshot, offset, out),
            Node::Ram(ram) => Ok(copy_out(&ram.bytes.lock(), offset, out)),
            Node::MountedFile(mf) => {
                let mut pos = 0usize;
                while pos < out.len() {
                    let at = offset.checked_add(pos as u64).ok_or(EINVAL)?;
                    let got = mf.slot.read_file(mf.handle, at, &mut out[pos..])?;
                    if got == 0 {
                        break;
                    }
                    pos += got;
                }
                if out.is_empty() && !mf.slot.is_mounted() {
                    return Err(ENODEV);
                }
                Ok(pos)
            }
            _ => Err(EINVAL),
        }
    }
}

#[cfg(test)]
fn lazy_backing(fd: c_int) -> Option<Arc<LazyStored>> {
    match &file(fd)?.node { Node::StoredLazy(s) => Some(s.clone()), _ => None }
}

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;

#[repr(C)]
pub struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

enum PollWait {
    Socket(u32, i16),
    Serial,
}

/// One pass sets each entry's readiness and chooses how to wait for a change.
unsafe fn poll_once(fds: *mut PollFd, count: usize) -> (c_int, Option<PollWait>) {
    const POLLNVAL: i16 = 0x20;
    let mut ready = 0;
    let mut sleep_on = None;
    for i in 0..count {
        let entry = &mut *fds.add(i);
        entry.revents = match file(entry.fd) {
            None if entry.fd >= 0 => POLLNVAL,
            None => 0,
            Some(file) => match &file.node {
                Node::Stdin | Node::Dir | Node::MountedDir { .. } => 0,
                Node::Console { .. } => entry.events & POLLOUT,
                Node::UsbSerial { port_id } => {
                    sleep_on.get_or_insert(PollWait::Serial);
                    usb_serial_poll(*port_id, entry.events)
                }
                Node::Socket(handle) => {
                    let revents = crate::net_sock::poll_events(handle.0, entry.events);
                    if revents == 0 && !matches!(sleep_on, Some(PollWait::Socket(..))) {
                        sleep_on = Some(PollWait::Socket(handle.0, entry.events));
                    }
                    revents
                }
                _ => entry.events & (POLLIN | POLLOUT),
            },
        };
        ready += c_int::from(entry.revents != 0);
    }
    (ready, sleep_on)
}

/// A socket can wait for particular events. Serial POLL returns all ready bits, so an
/// idle but writable port needs a timed recheck when the caller wants only input.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn poll(fds: *mut PollFd, count: u64, timeout_ms: c_int) -> c_int {
    let count = count as usize;
    let deadline = (timeout_ms > 0).then(|| (pal().monotonic_ns)().saturating_add(timeout_ms as u64 * 1_000_000));
    loop {
        let (ready, sleep_on) = poll_once(fds, count);
        if ready != 0 || timeout_ms == 0 {
            return ready;
        }
        let left_ms = match deadline {
            None => -1,
            Some(deadline) => match deadline.checked_sub((pal().monotonic_ns)()) {
                Some(left) if left > 0 => left.div_ceil(1_000_000).min(i32::MAX as u64) as i32,
                _ => return 0,
            },
        };
        let slice = if left_ms < 0 { 50 } else { left_ms.min(50) };
        match sleep_on {
            Some(PollWait::Socket(id, events)) => {
                crate::net_sock::wait(id, events, if count > 1 { slice } else { left_ms });
            }
            Some(PollWait::Serial) => crate::pthread::sleep_ns(slice as u64 * 1_000_000),
            None if left_ms > 0 => {
                crate::pthread::sleep_ns(left_ms as u64 * 1_000_000);
                return 0;
            }
            None => return crate::pthread::pause(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// stat
// ---------------------------------------------------------------------------------------------

/// glibc's `struct stat64` on x86-64 (144 bytes).
#[cfg(target_arch = "x86_64")]
#[repr(C)]
pub struct Stat64 {
    dev: u64,
    ino: u64,
    nlink: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    _pad: i32,
    rdev: u64,
    size: i64,
    blksize: i64,
    blocks: i64,
    atime: [i64; 2],
    mtime: [i64; 2],
    ctime: [i64; 2],
    _unused: [i64; 3],
}
#[cfg(target_arch = "x86_64")]
const _: () = assert!(core::mem::size_of::<Stat64>() == 144);

/// glibc's `struct stat64` on Linux AArch64 (`asm-generic/stat.h`, 128 bytes).
#[cfg(target_arch = "aarch64")]
#[repr(C)]
pub struct Stat64 {
    dev: u64,
    ino: u64,
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    rdev: u64,
    _pad1: u64,
    size: i64,
    blksize: i32,
    _pad2: i32,
    blocks: i64,
    atime: [i64; 2],
    mtime: [i64; 2],
    ctime: [i64; 2],
    _unused: [i32; 2],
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

unsafe fn fill_dir_stat(out: *mut Stat64, path: &[u8]) -> c_int {
    let ns = FS.lock().dir_mtimes.get(path).copied().unwrap_or(FILE_TIME * NS_PER_SEC);
    fill_ram_stat(out, fs_store_lazy::ino(path, 0), S_IFDIR, 0, ns)
}

unsafe fn fill_stat_vfs(out: *mut Stat64, mount_id: u32, st: &mnt::VfsStat) -> c_int {
    let dev = u64::from(mount_id).saturating_add(0x100);
    #[cfg(target_arch = "x86_64")]
    out.write(Stat64 {
        dev,
        ino: st.ino,
        nlink: u64::from(st.nlink.max(1)),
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
        nlink: st.nlink.max(1),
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

unsafe fn stat_path(dirfd: c_int, path: *const c_char, out: *mut Stat64, follow: bool) -> c_int {
    let (path, _guard) = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup_with_follow(&path, follow) {
        Ok(Some(Found::Dir)) => fill_dir_stat(out, &path),
        Ok(Some(Found::Null | Found::UsbSerial(_))) => fill_stat(out, &path, S_IFCHR, 0),
        Ok(Some(Found::UsbBlk(info))) => match usb_blk_size(&info) {
            Ok(size) => fill_stat(out, &path, usb_blk_mode(info.flags & USB_BLK_WRITE_PROTECTED == 0), size),
            Err(e) => fail(e),
        },
        Ok(Some(Found::BootId)) => fill_stat(out, &path, S_IFREG_READ_ONLY, 37),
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
        Ok(Some(Found::Ram(file))) => fill_ram_stat(out, file.ino(&path), S_IFREG, file.bytes.lock().len() as u64, file.mtime()),
        Ok(Some(Found::Mounted { slot, stat })) => fill_stat_vfs(out, slot.id(), &stat),
        Ok(None) => fail(ENOENT),
        Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn stat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out, true)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn lstat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out, false)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fstat64(fd: c_int, out: *mut Stat64) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    match &file.node {
        Node::Stdin | Node::Console { .. } | Node::Null | Node::UsbSerial { .. } => fill_stat(out, &file.path, S_IFCHR, 0),
        Node::UsbBlk { writable, .. } => fill_stat(out, &file.path, usb_blk_mode(*writable), node_len(&file.node)),
        Node::Dir => fill_dir_stat(out, &file.path),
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
        Node::Ram(ram) => fill_ram_stat(out, ram.ino(&file.path), S_IFREG, ram.bytes.lock().len() as u64, ram.mtime()),
        Node::MountedFile(mf) => {
            let _ = (mf.mode, mf.mtime);
            match mf.slot.stat_ino(mf.ino) {
                Ok(st) => fill_stat_vfs(out, mf.slot.id(), &st),
                Err(e) => fail(e),
            }
        }
        Node::MountedDir { slot, ino, mtime } => {
            let _ = mtime;
            match slot.stat_ino(*ino) {
                Ok(st) => fill_stat_vfs(out, slot.id(), &st),
                Err(e) => fail(e),
            }
        }
        Node::Socket(_) => fill_stat(out, &file.path, S_IFSOCK, 0),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn fstatat64(dirfd: c_int, path: *const c_char, out: *mut Stat64, flags: c_int) -> c_int {
    if flags & AT_EMPTY_PATH != 0 && cstr(path).is_empty() {
        return fstat64(dirfd, out);
    }
    stat_path(dirfd, path, out, flags & AT_SYMLINK_NOFOLLOW == 0)
}

/// Not offered: the callers fall back to `stat64`, which says all there is to say.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn statx(_dirfd: c_int, _path: *const c_char, _flags: c_int, _mask: u32, _out: *mut c_void) -> c_int {
    fail(ENOSYS)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn access(path: *const c_char, _mode: c_int) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path) {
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
    bsize: u64,
    frsize: u64,
    blocks: u64,
    bfree: u64,
    bavail: u64,
    files: u64,
    ffree: u64,
    favail: u64,
    fsid: u64,
    flag: u64,
    namemax: u64,
    _spare: [c_int; 6],
}

/// Volume statistics: mounted `/mnt/<name>` delegates to the driver's `statfs` with `ST_RDONLY`;
/// everything else reports the machine's RAM filesystem.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn statvfs(path: *const c_char, out: *mut StatVfs) -> c_int {
    if !path.is_null() {
        if let Ok(resolved) = resolve_path(AT_FDCWD, path) {
            let _guard = match vault_fs::access(&resolved) { Ok(g) => g, Err(e) => return fail(e) };
            if let Some((mount_name, _)) = mnt_split(&resolved) {
                let Some(slot) = mnt::lookup_mount(mount_name) else {
                    return fail(ENOENT);
                };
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
        }
    }
    let pages = pal().total_ram_bytes / PAGE as u64;
    out.write(StatVfs { bsize: PAGE as u64, frsize: PAGE as u64, blocks: pages, bfree: pages / 2, bavail: pages / 2, files: 1 << 20, ffree: 1 << 19, favail: 1 << 19, fsid: 1, flag: 0, namemax: 255, _spare: [0; 6] });
    0
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

/// Copies `path` and a terminator to `out` (`cap` bytes), or to a new block when `out` is null.
unsafe fn path_out(path: &[u8], out: *mut c_char, cap: usize) -> *mut c_char {
    let fresh = out.is_null();
    let out = if fresh { heap::malloc(path.len() + 1) as *mut c_char } else { out };
    if out.is_null() {
        return out;
    }
    if cap <= path.len() {
        if fresh {
            heap::free(out as *mut c_void);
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
    let (path, _guard) = match resolve(AT_FDCWD, path) {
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
    let resolved = match resolve(AT_FDCWD, path) {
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
    let (path, _guard) = match resolve(AT_FDCWD, path) {
        Ok(path) => path,
        Err(e) => return fail_long(e),
    };
    if mnt_split(&path).is_some() {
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
    match lookup(&path) {
        Some(_) => fail_long(EINVAL),
        None => fail_long(ENOENT),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn linkat(_old_dir: c_int, _old: *const c_char, _new_dir: c_int, _new: *const c_char, _flags: c_int) -> c_int {
    fail(EPERM)
}

/// The store has no symbolic links of its own (a mounted volume's are read through `readlink`):
/// a program that makes one (Relax's archive extraction, reached from its resolver) is refused.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn symlink(_target: *const c_char, _link: *const c_char) -> c_int {
    fail(EPERM)
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, _mode: u32) -> c_int {
    let (path, _guard) = match resolve(AT_FDCWD, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    if is_mnt_path(&path) {
        return fail(EROFS);
    }
    if lookup(&path).is_some() {
        return fail(EEXIST);
    }
    if std_relative(&path).is_some() || is_proc_path(&path) {
        return fail(EROFS);
    }
    let mut fs = FS.lock();
    fs.namespace_changed(&path);
    fs.dir_mtimes.insert(path.clone(), next_ram_mtime());
    fs.ram.insert(path, RamNode::Dir);
    0
}

/// Serializes persistent namespace mutations (rename/unlink/rmdir) across the store I/O window.
/// Lock order: `PERSIST_NS` -> `FS` -> `RamFile::bytes`.
static PERSIST_NS: Lock<()> = Lock::new(());

unsafe fn remove(dirfd: c_int, path: *const c_char, folder: bool) -> c_int {
    let (path, _guard) = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    if is_mnt_path(&path) {
        return fail(EROFS);
    }
    if vault_fs::contains(&path) {
        return vault_fs::remove(&path, folder).map_or_else(fail, |_| { FS.lock().namespace_changed(&path); 0 });
    }
    let _ns = (is_persistent(&path) || is_src_overlay_file(&path)).then(|| PERSIST_NS.lock());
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
    if is_persistent(&path) && !folder {
        // Below `/cache` the store's key goes too (a RAM-only file has none: no error).
        let stored = stored_len(&path).is_some();
        if stored {
            if let Err(e) = persist_delete(&path) {
                return fail(e);
            }
            if removed.is_none() { FS.lock().namespace_changed(&path); }
        }
        return if removed.is_some() || stored { 0 } else { fail(ENOENT) };
    }
    if removed.is_some() {
        return 0;
    }
    if is_persistent(&path) && folder && lookup(&path).is_some() {
        // A folder below `/cache` the store has keys below.
        return fail(ENOTEMPTY);
    }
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

/// Renames a file or a folder in RAM, with everything below it.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn rename(old: *const c_char, new: *const c_char) -> c_int {
    let (old, new) = match (resolve_path(AT_FDCWD, old), resolve_path(AT_FDCWD, new)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(e), _) | (_, Err(e)) => return fail(e),
    };
    if vault_fs::contains(&old) || vault_fs::contains(&new) {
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
        return match rename_persistent(&old, &new) {
            Ok(()) => 0,
            Err(e) => fail(e),
        };
    }
    let replaced;
    {
        let mut fs = FS.lock();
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

/// A rename from or to a path below `/cache`. A file's bytes go to the store under the new
/// name before the old key is deleted: a cut in between leaves both, never neither.
fn rename_persistent(old: &[u8], new: &[u8]) -> Result<(), i32> {
    let _ns = PERSIST_NS.lock();
    if old == new {
        return if lookup(old).is_some() { Ok(()) } else { Err(ENOENT) };
    }
    if is_persistent(new) && new.len() > STORE_MAX_KEY_LEN {
        return Err(ENAMETOOLONG);
    }
    let in_ram = FS.lock().ram.get(old).and_then(|node| match node {
        RamNode::File(f) => Some(Some(f.clone())),
        RamNode::Dir => Some(None),
        RamNode::Tombstone => None,
    });
    let (file, old_was_ram) = match in_ram {
        Some(Some(file)) => (file, true),
        Some(None) => {
            // A folder: one the image made, with nothing below it in the store.
            if is_persistent(old) && !stored_keys(&dir_prefix(old)).is_empty() {
                return Err(EXDEV);
            }
            let mut fs = FS.lock();
            if !matches!(fs.ram.get(old), Some(RamNode::Dir)) {
                return Err(ENOENT);
            }
            if fs.ram.contains_key(new) {
                return Err(EEXIST);
            }
            let below = dir_prefix(old);
            let moved: Vec<Vec<u8>> = fs.ram.range::<[u8], _>((core::ops::Bound::Included(&below[..]), core::ops::Bound::Unbounded)).map(|(key, _)| key).take_while(|key| key.starts_with(&below)).cloned().collect();
            if moved.iter().any(|key| matches!(fs.ram.get(key), Some(RamNode::File(f)) if f.persist.load(Ordering::Relaxed))) {
                return Err(EXDEV);
            }
            let Some(node) = fs.ram.remove(old) else { return Err(ENOENT); };
            for key in moved {
                if let Some(child) = fs.ram.remove(&key) {
                    let mut to = dir_prefix(new);
                    to.extend_from_slice(&key[below.len()..]);
                    fs.moved_node(&key, &to, &child);
                    fs.ram.insert(to, child);
                }
            }
            fs.moved_node(old, new, &node);
            fs.ram.insert(new.to_vec(), node);
            return Ok(());
        }
        None if is_persistent(old) => match lookup(old) {
            Some(Found::Stored(_)) => (RamFile::new(stored_value(old).ok_or(ENOENT)?, true, false), false),
            Some(Found::Dir) => return Err(EXDEV),
            Some(_) => return Err(EROFS),
            None => return Err(ENOENT),
        },
        None => return Err(if lookup(old).is_some() { EROFS } else { ENOENT }),
    };
    if matches!(lookup(new), Some(Found::Dir)) {
        return Err(EISDIR);
    }
    // PERSIST_NS covers promotion, rename, unlink and write-back through the old
    // name until deletion. Resolve all store metadata before replacing the destination.
    let old_stored = is_persistent(old) && fs_store_lazy::stat_ident_result(old)?.is_some();
    let committed = if is_persistent(new) {
        let (snapshot, generation) = {
            let bytes = file.bytes.lock();
            (bytes.clone(), file.write_gen.load(Ordering::Acquire))
        };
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
        file.mtime.store(next_ram_mtime(), Ordering::Relaxed);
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
    Ok(())
}

fn fd_exists(fd: c_int) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    vault_fs::fd_access(&file).map_or_else(|e| fail(e), |_| 0)
}

/// Modes, times, locks and syncing: one user, one process, and RAM.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn chmod(path: *const c_char, _mode: u32) -> c_int {
    access(path, 0)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fchmod(fd: c_int, _mode: u32) -> c_int {
    fd_exists(fd)
}

/// A `/cache` file takes the modification time it is given (a cache stamps the files it used);
/// other files keep theirs.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn futimens(fd: c_int, times: *const c_void) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    let _guard = match vault_fs::fd_access(&file) { Ok(g) => g, Err(e) => return fail(e) };
    if let Node::Ram(ram) = &file.node {
        if ram.persist.load(Ordering::Relaxed) {
            // (a null `times` and UTIME_NOW are now; UTIME_OMIT leaves the time as it is)
            let (sec, nsec) = if times.is_null() { (0, UTIME_NOW) } else { let t = times as *const [i64; 2]; ((*t.add(1))[0], (*t.add(1))[1]) };
            let stamp = match nsec {
                UTIME_OMIT => return 0,
                UTIME_NOW => next_ram_mtime(),
                _ if sec <= 0 => return fail(EINVAL),
                _ => sec.saturating_mul(NS_PER_SEC).saturating_add(nsec),
            };
            let _bytes = ram.bytes.lock();
            ram.mtime.store(stamp, Ordering::Relaxed);
            if ram.source.load(Ordering::Acquire) { source_changed(); }
        }
    }
    0
}

/// A writer flushes the USB disk's cache explicitly, even after a positioned write.
fn sync_fd(fd: c_int) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    if let Node::UsbBlk { dev_id, .. } = file.node {
        if file.flags() & O_ACCMODE == 0 { return 0; }
        let _guard = UsbBlockGuard::lock(dev_id);
        let rc = (pal().usb_blk_write)(dev_id, 0, [].as_ptr(), 0, USB_BLK_WRITE_ALLOW | USB_BLK_WRITE_FLUSH);
        return if rc < 0 { fail(-rc) } else { 0 };
    }
    match sync_persistent(&file, true) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    sync_fd(fd)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fdatasync(fd: c_int) -> c_int {
    sync_fd(fd)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn flock(fd: c_int, _operation: c_int) -> c_int {
    fd_exists(fd)
}

/// The kernel has no copy between descriptors; the callers copy through a buffer instead.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn copy_file_range(_fd_in: c_int, _off_in: *mut i64, _fd_out: c_int, _off_out: *mut i64, _len: usize, _flags: u32) -> isize {
    fail_long(ENOSYS)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn sendfile64(_out: c_int, _in: c_int, _offset: *mut i64, _count: usize) -> isize {
    fail_long(ENOSYS)
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn splice(_fd_in: c_int, _off_in: *mut i64, _fd_out: c_int, _off_out: *mut i64, _len: usize, _flags: u32) -> isize {
    fail_long(ENOSYS)
}

/// C streams are not offered; the one caller treats a null stream as "no report".
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fopen(_path: *const c_char, _mode: *const c_char) -> *mut c_void {
    set_errno(ENOSYS);
    core::ptr::null_mut()
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fclose(_stream: *mut c_void) -> c_int {
    0
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn fflush(_stream: *mut c_void) -> c_int {
    0
}

// ---------------------------------------------------------------------------------------------
// Folder streams
// ---------------------------------------------------------------------------------------------

/// glibc's `struct dirent64`.
#[repr(C)]
pub struct Dirent64 {
    ino: u64,
    off: i64,
    reclen: u16,
    kind: u8,
    name: [u8; 256],
}

enum DirSource {
    Memory {
        entries: Vec<(Vec<u8>, u8)>,
        next: usize,
    },
    Mounted {
        slot: Arc<mnt::MountSlot>,
        dir_ino: u64,
        cursor: u64,
        done: bool,
        batch: Vec<(u64, u8, Vec<u8>)>,
        idx: usize,
        emitted: i64,
    },
}

/// A `DIR`.
pub struct DirStream {
    vault_epoch: Option<u64>,
    fd: c_int,
    source: DirSource,
    entry: Dirent64,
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
    let fd = open_path(AT_FDCWD, path, O_DIRECTORY);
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
        Node::Dir => open_stream(fd, &dir.path),
        Node::MountedDir { slot, ino, .. } => Box::into_raw(Box::new(DirStream {
            fd,
            vault_epoch: None,
            source: DirSource::Mounted {
                slot: slot.clone(),
                dir_ino: *ino,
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
        DirSource::Mounted { slot, dir_ino, cursor, done, batch, idx, emitted } => {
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
                    Ok((new_batch, next_cursor)) => {
                        *batch = new_batch;
                        *idx = 0;
                        *cursor = next_cursor;
                        if next_cursor == u64::MAX || batch.is_empty() {
                            *done = true;
                        }
                        if batch.is_empty() {
                            return core::ptr::null_mut();
                        }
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

#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod test_env {
    use core::cell::UnsafeCell;
    use core::ffi::{c_char, c_int};
    use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use makepad_os_core::abi::{
        CpuTopoEntry, FramebufferInfo, KernelPalTable, PalFaultHandler, PciDeviceDesc, RtThreadConfig, VirtioInputEvent, KERNEL_PAL_MAGIC, KERNEL_PAL_VERSION,
        UsbAudioStreamCfg, UsbBlkDeviceInfo, UsbMidiEvent, UsbSerialConfig, UsbSerialPortInfo,
        UsbVideoFrameMeta, UsbVideoStreamCfg, UsbXferReq, StoreKvSnap, PAL_MAP_DECOMMIT, PAL_MAP_FIXED, PAL_MAP_FIXED_NOREPLACE,
    };
    use makepad_os_core::ota::OtaPatchMeta;
    use makepad_os_core::hal::HalError;
    use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE};
    use std::alloc::Layout;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread::ThreadId;
    use std::time::Duration;

    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EINTR: i32 = 4;
    pub const EIO: i32 = 5;
    pub const EBADF: i32 = 9;
    pub const EAGAIN: i32 = 11;
    pub const ENOMEM: i32 = 12;
    pub const EACCES: i32 = 13;
    pub const EFAULT: i32 = 14;
    pub const EEXIST: i32 = 17;
    pub const EXDEV: i32 = 18;
    pub const ENODEV: i32 = 19;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const EMFILE: i32 = 24;
    pub const ENOTTY: i32 = 25;
    pub const ENOSPC: i32 = 28;
    pub const ESPIPE: i32 = 29;
    pub const EROFS: i32 = 30;
    pub const ERANGE: i32 = 34;
    pub const ENAMETOOLONG: i32 = 36;
    pub const ENOSYS: i32 = 38;
    pub const ENOTEMPTY: i32 = 39;
    pub const ELOOP: i32 = 40;
    pub const ENOTSOCK: i32 = 88;
    pub const EOPNOTSUPP: i32 = 95;

    pub struct Racy<T>(pub UnsafeCell<T>);
    unsafe impl<T> Sync for Racy<T> {}
    impl<T> Racy<T> {
        pub const fn new(value: T) -> Self {
            Self(UnsafeCell::new(value))
        }
        pub fn get(&self) -> *mut T {
            self.0.get()
        }
    }

    std::thread_local! {
        static TEST_ERRNO: UnsafeCell<c_int> = const { UnsafeCell::new(0) };
        static TEST_MONOTONIC_NS: core::cell::Cell<u64> = const { core::cell::Cell::new(1_000_000) };
    }

    pub fn set_errno(val: i32) {
        TEST_ERRNO.with(|e| unsafe { *e.get() = val });
    }
    pub fn last_errno() -> i32 {
        TEST_ERRNO.with(|e| unsafe { *e.get() })
    }
    pub extern "C" fn __errno_location() -> *mut c_int {
        TEST_ERRNO.with(|e| e.get())
    }
    pub fn fail(errno: i32) -> c_int {
        set_errno(errno);
        -1
    }
    pub fn fail_long(errno: i32) -> isize {
        set_errno(errno);
        -1
    }
    pub unsafe fn cstr<'a>(text: *const c_char) -> &'a [u8] {
        if text.is_null() {
            return &[];
        }
        let mut len = 0usize;
        while *text.add(len) != 0 {
            len += 1;
        }
        core::slice::from_raw_parts(text as *const u8, len)
    }
    pub fn console(_bytes: &[u8]) {}
    pub struct Console;
    impl core::fmt::Write for Console {
        fn write_str(&mut self, _s: &str) -> core::fmt::Result {
            Ok(())
        }
    }

    pub mod heap {
        use core::ffi::c_void;
        pub unsafe fn malloc(len: usize) -> *mut c_void {
            let mut v = Vec::<u8>::with_capacity(len.max(1));
            v.resize(len.max(1), 0);
            let b = v.into_boxed_slice();
            Box::into_raw(b) as *mut u8 as *mut c_void
        }
        pub unsafe fn free(_ptr: *mut c_void) {}
    }

    pub mod pthread {
        use crate::heap::TlsAllocCache;
        use core::cell::{Cell, UnsafeCell};
        use core::ffi::c_int;
        pub const FS_CAP_MAX: usize = 256;
        pub unsafe fn pthread_once(flag: *mut c_int, f: extern "C" fn()) {
            if *flag == 0 {
                *flag = 1;
                f();
            }
        }
        pub fn current_domain_fs_cap(_buf: &mut [u8]) -> Option<&str> {
            None
        }
        // The resident `pthread`'s signal bookkeeping, per host thread: how many of the
        // library's locks the thread holds, and a kick put off until it holds none.
        std::thread_local! {
            static LOCK_DEPTH: Cell<u32> = const { Cell::new(0) };
            static KICK_DEFERRED: Cell<bool> = const { Cell::new(false) };
            /// The thread's `malloc` magazines, as in its resident record; off until a test
            /// turns them on, so the other tests see the shared lists only.
            static TLS_ALLOC_CACHE: UnsafeCell<TlsAllocCache> = const { UnsafeCell::new(TlsAllocCache::new()) };
            /// A test's signal handler (`signal_hook`), and whether it is running: it is not
            /// entered again from inside itself, as `SA_NODEFER` clear keeps it.
            static SIGNAL_HANDLER: Cell<Option<fn()>> = const { Cell::new(None) };
            static IN_SIGNAL_HANDLER: Cell<bool> = const { Cell::new(false) };
            /// How many of the next `hold_signals` take an asynchronous kick, with a signal
            /// raised, while they hold: one each, put off until the holds are released.
            static INJECT_KICKS_ON_HOLD: Cell<usize> = const { Cell::new(0) };
            static INJECTED_PENDING: Cell<usize> = const { Cell::new(0) };
        }

        pub fn current_alloc_cache() -> Option<*mut TlsAllocCache> {
            Some(TLS_ALLOC_CACHE.with(UnsafeCell::get))
        }

        /// Turns the calling thread's magazines on or off, leaving what they hold in them.
        pub fn set_tls_cache_enabled(enabled: bool) {
            unsafe { (*TLS_ALLOC_CACHE.with(UnsafeCell::get)).enabled = enabled };
        }

        /// The calling thread's end, for its magazines: `heap::flush_thread_cache`.
        pub unsafe fn flush_current_thread_cache() -> usize {
            crate::heap::flush_thread_cache(TLS_ALLOC_CACHE.with(UnsafeCell::get))
        }

        /// Puts the calling thread's signal hook back to none when it goes, panics included,
        /// and forgets the kicks and signals raised for the thread that nothing took.
        pub struct SignalHook(core::marker::PhantomData<*const ()>);

        impl Drop for SignalHook {
            fn drop(&mut self) {
                SIGNAL_HANDLER.with(|handler| handler.set(None));
                IN_SIGNAL_HANDLER.with(|running| running.set(false));
                INJECT_KICKS_ON_HOLD.with(|left| left.set(0));
                INJECTED_PENDING.with(|pending| pending.set(0));
                super::forget_signals(std::thread::current().id());
            }
        }

        /// Runs `handler` for every signal the calling thread takes (a `kick` for it, or one
        /// injected by `inject_kicks_on_hold`), until the returned hook goes.
        pub fn signal_hook(handler: fn(), inject_kicks_on_hold: usize) -> SignalHook {
            SIGNAL_HANDLER.with(|slot| slot.set(Some(handler)));
            INJECT_KICKS_ON_HOLD.with(|left| left.set(inject_kicks_on_hold));
            SignalHook(core::marker::PhantomData)
        }

        /// The calling thread's next `count` holds each take a kick with a signal raised.
        pub fn inject_kicks_on_hold(count: usize) {
            INJECT_KICKS_ON_HOLD.with(|left| left.set(left.get() + count));
        }

        pub fn hold_signals() {
            LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
            let inject = INJECT_KICKS_ON_HOLD.with(Cell::get);
            if inject != 0 && !IN_SIGNAL_HANDLER.with(Cell::get) {
                // What an asynchronous `FAULT_VEC_KICK` does mid-hold: the signal is raised
                // and its handler put off until the thread holds no lock.
                INJECT_KICKS_ON_HOLD.with(|left| left.set(inject - 1));
                assert!(lock_depth() > 0);
                INJECTED_PENDING.with(|pending| pending.set(pending.get() + 1));
                KICK_DEFERRED.with(|kick| kick.set(true));
            }
        }

        pub fn release_signals() {
            let depth = LOCK_DEPTH.with(|depth| {
                let now = depth.get() - 1;
                depth.set(now);
                now
            });
            if depth == 0 && KICK_DEFERRED.with(|kick| kick.replace(false)) {
                run_pending_now();
            }
        }

        pub fn lock_depth() -> u32 {
            LOCK_DEPTH.with(|depth| depth.get())
        }

        /// A kick's handlers: run now when the thread holds no lock, else put off. Inside a
        /// handler nothing runs: what is raised meanwhile waits for the loop below, one level
        /// up, as a signal blocked during its own handler waits for the handler's return.
        fn run_pending_now() {
            if lock_depth() != 0 {
                KICK_DEFERRED.with(|kick| kick.set(true));
                return;
            }
            if IN_SIGNAL_HANDLER.with(Cell::get) {
                return;
            }
            loop {
                let raised = super::deliver_pending_signal();
                let injected = INJECTED_PENDING.with(|pending| {
                    let count = pending.get();
                    pending.set(count.saturating_sub(1));
                    count != 0
                });
                if !raised && !injected {
                    return;
                }
                for _ in 0..usize::from(raised) + usize::from(injected) {
                    if let Some(handler) = SIGNAL_HANDLER.with(Cell::get) {
                        IN_SIGNAL_HANDLER.with(|running| running.set(true));
                        handler();
                        IN_SIGNAL_HANDLER.with(|running| running.set(false));
                    }
                }
            }
        }

        pub fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
            let rc = (super::pal().futex_wait)(word, expected, timeout_ns);
            if rc == -super::EINTR {
                run_pending_now();
            }
            rc
        }
        pub fn futex_wake(word: *const u32, count: u32) -> u32 {
            (super::pal().futex_wake)(word, count)
        }
        pub fn sleep_ns(ns: u64) {
            super::TEST_MONOTONIC_NS.with(|clock| clock.set(clock.get() + ns));
        }
        pub fn pause() -> c_int {
            0
        }
    }

    pub mod net_sock {
        use core::ffi::c_int;
        pub fn on_close(_id: u32) {}
        pub fn recv_from_fd(_id: u32, _nonblock: bool, _out: &mut [u8], _flags: c_int) -> isize {
            -1
        }
        pub fn send_from_fd(_id: u32, _nonblock: bool, _data: &[u8], _flags: c_int) -> isize {
            -1
        }
        pub unsafe fn recvmsg_pieces(_fd: c_int, _pieces: *const super::syscall::IoVec, _count: usize, _flags: c_int) -> isize {
            -1
        }
        pub unsafe fn sendmsg_pieces(_fd: c_int, _pieces: *const super::syscall::IoVec, _count: usize, _flags: c_int, _to: Option<()>) -> isize {
            -1
        }
        pub fn poll_events(_id: u32, _events: i16) -> i16 {
            0
        }
        pub fn wait(_id: u32, _events: i16, _ms: i32) -> i16 { 0 }
    }

    pub mod syscall {
        #[repr(C)]
        pub struct IoVec {
            pub base: *mut u8,
            pub len: usize,
        }
    }

    /// In-memory 4 KiB block device backing `makepad_os_core::store::Store` for host VFS tests.
    pub struct MemDisk {
        pub bytes: Vec<u8>,
    }

    impl MemDisk {
        pub fn new(blocks: usize) -> Self {
            Self { bytes: vec![0u8; blocks * STORE_BLOCK_SIZE] }
        }
    }

    impl BlockDevice for MemDisk {
        fn block_count(&self) -> u64 {
            (self.bytes.len() / STORE_BLOCK_SIZE) as u64
        }
        fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
            let off = start_block as usize * STORE_BLOCK_SIZE;
            if buf.len() % STORE_BLOCK_SIZE != 0 || off + buf.len() > self.bytes.len() {
                return Err(HalError::Io);
            }
            buf.copy_from_slice(&self.bytes[off..off + buf.len()]);
            Ok(())
        }
        fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
            let off = start_block as usize * STORE_BLOCK_SIZE;
            if buf.len() % STORE_BLOCK_SIZE != 0 || off + buf.len() > self.bytes.len() {
                return Err(HalError::Io);
            }
            self.bytes[off..off + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), HalError> {
            Ok(())
        }
    }

    pub struct TestStoreState {
        pub disk: MemDisk,
        pub ws: Vec<u8>,
        next_handle: u64,
        pub direct_maps: bool,
        snapshots: BTreeMap<u64, (Vec<u8>, u64)>,
        pub counts: StoreCounts,
    }

    #[derive(Copy, Clone, Default)]
    pub struct StoreCounts {
        pub gets: usize,
        pub lists: usize,
        pub gets_with_buffer: usize,
        pub opens: usize,
        pub range_calls: usize,
        pub range_bytes: usize,
        pub last_range_len: usize,
        pub map_calls: usize,
    }

    pub fn store_counts() -> StoreCounts { TEST_STORE.lock().unwrap().as_ref().unwrap().counts }

    pub fn open_handles() -> usize { TEST_STORE.lock().unwrap().as_ref().unwrap().snapshots.len() }

    pub static TEST_STORE: Mutex<Option<TestStoreState>> = Mutex::new(None);
    static STORE_SEQ: AtomicU64 = AtomicU64::new(1);
    static STORE_SOURCE_SEQ: AtomicU64 = AtomicU64::new(1);
    extern "C" fn pal_store_seq() -> u64 { STORE_SEQ.load(Ordering::Acquire) }
    extern "C" fn pal_store_source_seq() -> u64 { STORE_SOURCE_SEQ.load(Ordering::Acquire) }
    pub static TEST_SERIAL: Mutex<()> = Mutex::new(());

    pub fn install_fresh_store(blocks: usize) {
        crate::heap::clear_file_maps_for_test();
        let mut disk = MemDisk::new(blocks);
        let mut ws = vec![0u8; workspace_len(blocks as u64)];
        Store::format(&mut disk, &mut ws).unwrap();
        // Reset global VFS state cleanly for the test.
        {
            let mut fs = super::FS.lock();
            fs.fds.clear();
            fs.ram.clear();
            fs.dir_mtimes.clear();
            fs.cwd.clear();
        }
        let mut slot = TEST_STORE.lock().unwrap();
        *slot = Some(TestStoreState {
            disk, ws, next_handle: 1,
            direct_maps: false, snapshots: BTreeMap::new(), counts: StoreCounts::default(),
        });
        STORE_SEQ.fetch_add(1, Ordering::Release);
        STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release);
        drop(slot);
        *super::MIRROR.write() = None;
        *super::GIT_MOUNT.write() = None;
        *super::GIT_COMMERCIAL_MOUNT.write() = None;
        super::GIT_MOUNT_TRIED.store(false, Ordering::Release);
        super::GIT_MOUNT_GEN.store(0, Ordering::Release);
        *super::BOOT_ID_CACHE.lock() = None;
        super::mnt::clear_all_mounts();
        unsafe {
            *super::STD_ONCE.get() = 0;
            *super::STD_BUNDLE.get() = None;
        }
        set_errno(0);
    }

    pub fn with_store<R>(f: impl FnOnce(&mut Store<'_, &mut MemDisk>) -> R) -> R {
        let mut guard = TEST_STORE.lock().unwrap();
        let st = guard.as_mut().expect("test store installed");
        let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
        let before = (store.superblock().generation, store.source_generation());
        let result = f(&mut store);
        let after = (store.superblock().generation, store.source_generation());
        if after.0 != before.0 { STORE_SEQ.fetch_add(after.0 - before.0, Ordering::Release); }
        if after.1 != before.1 { STORE_SOURCE_SEQ.fetch_add(after.1 - before.1, Ordering::Release); }
        result
    }

    pub fn tamper_disk_byte(byte_offset: usize) {
        let mut guard = TEST_STORE.lock().unwrap();
        let st = guard.as_mut().expect("test store installed");
        st.disk.bytes[byte_offset] ^= 0x55;
    }

    extern "C" fn pal_store_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i64 {
        let k = unsafe { core::slice::from_raw_parts(key, key_len) };
        {
            let mut slot = TEST_STORE.lock().unwrap();
            let counts = &mut slot.as_mut().unwrap().counts;
            counts.gets += 1;
            counts.gets_with_buffer += usize::from(cap > 0);
        }
        with_store(|store| match store.stat_kv(k) {
            Ok(Some(rec)) => {
                let len = rec.byte_len as usize;
                if cap == 0 || cap < len {
                    return len as i64;
                }
                let dst = unsafe { core::slice::from_raw_parts_mut(out, len) };
                match store.get_kv(k, dst) {
                    Ok(n) => n as i64,
                    Err(_) => -i64::from(EIO),
                }
            }
            Ok(None) => -i64::from(ENOENT),
            Err(_) => -i64::from(EIO),
        })
    }

    std::thread_local! {
        pub static PUT_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
        pub static LIST_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
        pub static BEFORE_PUT: core::cell::Cell<Option<Box<dyn FnOnce()>>> = const { core::cell::Cell::new(None) };
        pub static RANGE_ERRNO: core::cell::Cell<i32> = const { core::cell::Cell::new(0) };
        pub static BEFORE_SRC_LIST: core::cell::Cell<Option<fn()>> = const { core::cell::Cell::new(None) };
    }

    extern "C" fn pal_store_put(key: *const u8, key_len: usize, data: *const u8, data_len: usize) -> i32 {
        pal_store_put_ident(key, key_len, data, data_len, core::ptr::null_mut())
    }

    extern "C" fn pal_store_put_ident(key: *const u8, key_len: usize, data: *const u8, data_len: usize, out: *mut u64) -> i32 {
        let k = unsafe { core::slice::from_raw_parts(key, key_len) };
        if let Some(hook) = BEFORE_PUT.take() { hook(); }
        let err = PUT_ERRNO.with(|e| e.replace(0));
        if err != 0 { return -err; }
        let v = unsafe { core::slice::from_raw_parts(data, data_len) };
        let mut guard = TEST_STORE.lock().unwrap();
        let st = guard.as_mut().unwrap();
        let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
        match store.put_kv_ident(k, v) {
            Ok(ident) => {
                STORE_SEQ.fetch_add(1, Ordering::Release);
                if !k.starts_with(b"/cache/") { STORE_SOURCE_SEQ.fetch_add(1, Ordering::Release); }
                if !out.is_null() { unsafe { out.write(ident); } }
                0
            }
            Err(HalError::NoSpace) => -ENOSPC,
            Err(_) => -EIO,
        }
    }

    extern "C" fn pal_store_kv_stat(key: *const u8, key_len: usize, len: *mut u64, ident: *mut u64) -> i32 {
        let key = unsafe { core::slice::from_raw_parts(key, key_len) };
        with_store(|s| match s.snapshot_kv(key) {
            Ok(snap) => {
                if !len.is_null() { unsafe { len.write(u64::from(snap.byte_len)); } }
                if !ident.is_null() { unsafe { ident.write(snap.ident()); } }
                0
            }
            Err(HalError::NotFound) => -ENOENT,
            Err(_) => -EIO,
        })
    }

    extern "C" fn pal_store_kv_open(key: *const u8, key_len: usize, out: *mut StoreKvSnap) -> i32 {
        let key = unsafe { core::slice::from_raw_parts(key, key_len) };
        let mut guard = TEST_STORE.lock().unwrap();
        let st = guard.as_mut().unwrap();
        st.counts.opens += 1;
        let mut store = Store::mount(&mut st.disk, &mut st.ws).unwrap();
        let snap = match store.snapshot_kv(key) {
            Ok(snap) => snap,
            Err(HalError::NotFound) => return -ENOENT,
            Err(_) => return -EIO,
        };
        if st.snapshots.len() == 64 { return -ENOMEM; }
        let mut bytes = vec![0; snap.byte_len as usize];
        if store.get_kv(key, &mut bytes).is_err() { return -EIO; }
        let ident = snap.ident();
        let handle = st.next_handle;
        st.next_handle += 1;
        unsafe { out.write(StoreKvSnap { handle, ident, byte_len: bytes.len() as u64 }); }
        st.snapshots.insert(handle, (bytes, ident));
        0
    }

    extern "C" fn pal_store_read_kv_range(handle: u64, off: u64, out: *mut u8, len: usize) -> i64 {
        let err = RANGE_ERRNO.replace(0);
        if err != 0 { return -i64::from(err); }
        let mut guard = TEST_STORE.lock().unwrap();
        let st = guard.as_mut().unwrap();
        st.counts.range_calls += 1;
        st.counts.last_range_len = len;
        let Some((bytes, _)) = st.snapshots.get(&handle) else { return -i64::from(EBADF) };
        let start = off.min(bytes.len() as u64) as usize;
        let n = len.min(bytes.len() - start);
        if n != 0 { unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr().add(start), out, n) }; }
        st.counts.range_bytes += n;
        n as i64
    }

    extern "C" fn pal_vm_map_store_kv(handle: u64, off: u64, len: usize, prot: u32, flags: u32, hint: u64) -> u64 {
        let data = {
            let mut store = TEST_STORE.lock().unwrap();
            let st = store.as_mut().unwrap();
            st.counts.map_calls += 1;
            if !st.direct_maps { return 0; }
            let Some((bytes, _)) = st.snapshots.get(&handle) else { return 0 };
            bytes.get(off as usize..).unwrap_or_default().to_vec()
        };
        let va = stub_vm_map(hint, len, prot, flags);
        if va != 0 {
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), va as *mut u8, len.min(data.len())) };
        }
        va
    }

    extern "C" fn pal_store_kv_close(handle: u64) -> i32 {
        if TEST_STORE.lock().unwrap().as_mut().unwrap().snapshots.remove(&handle).is_some() { 0 } else { -EBADF }
    }

    extern "C" fn pal_store_delete(key: *const u8, key_len: usize) -> i32 {
        let k = unsafe { core::slice::from_raw_parts(key, key_len) };
        with_store(|store| match store.delete_kv(k) {
            Ok(()) => 0,
            Err(HalError::NotFound) => -ENOENT,
            Err(_) => -EIO,
        })
    }

    extern "C" fn pal_store_list(prefix: *const u8, prefix_len: usize, out: *mut u8, cap: usize) -> i64 {
        TEST_STORE.lock().unwrap().as_mut().unwrap().counts.lists += 1;
        let p = unsafe { core::slice::from_raw_parts(prefix, prefix_len) };
        let err = LIST_ERRNO.take();
        if err != 0 { return -i64::from(err); }
        if p == b"/src/" {
            if let Some(commit) = BEFORE_SRC_LIST.take() { commit(); }
        }
        with_store(|store| {
            let mut buf = Vec::new();
            if store.for_each_kv(p, |rec| {
                buf.extend_from_slice(rec.key());
                buf.push(0);
            }).is_err() {
                return -i64::from(EIO);
            }
            if cap >= buf.len() && !buf.is_empty() {
                unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), out, buf.len()) };
            }
            buf.len() as i64
        })
    }

    extern "C" fn pal_store_alloc_ext(id: u64, bytes: u64, align_2m: u32, kind: u8, out_lba: *mut u64) -> i32 {
        with_store(|store| match store.alloc_extent(id, bytes, align_2m != 0, kind) {
            Ok(e) => {
                unsafe { *out_lba = e.start_block };
                0
            }
            Err(HalError::NoSpace) => -ENOSPC,
            Err(_) => -EIO,
        })
    }

    extern "C" fn pal_store_read_ext(start_lba: u64, dst: *mut u8, bytes: usize) -> i32 {
        let mut guard = TEST_STORE.lock().unwrap();
        let Some(st) = guard.as_mut() else { return -EIO };
        let out = unsafe { core::slice::from_raw_parts_mut(dst, bytes) };
        match st.disk.read_blocks(start_lba, out) {
            Ok(()) => 0,
            Err(_) => -EIO,
        }
    }

    extern "C" fn pal_store_find_extent(id: u64, out_lba: *mut u64, out_blocks: *mut u64, out_byte_len: *mut u64) -> i32 {
        with_store(|store| match store.find_extent(id) {
            Ok(Some(e)) => {
                unsafe {
                    *out_lba = e.start_block;
                    *out_blocks = e.block_count;
                    *out_byte_len = e.byte_len;
                }
                0
            }
            Ok(None) => -ENOENT,
            Err(_) => -EIO,
        })
    }

    extern "C" fn stub_wx_reserve(_: u64, _: usize, _: usize, _: *mut u64) -> u64 { 0 }
    extern "C" fn stub_wx_protect(_: u64, _: usize, _: u8) -> i32 { 0 }
    extern "C" fn stub_wx_retire(_: u64, _: usize, _: usize) {}
    extern "C" fn stub_icache(_: u64, _: usize) {}
    /// What `vm_map_anon` handed out: page-aligned zeroed memory, by start and length, so a
    /// `vm_unmap` of the same range gives it back.
    static VM_REGIONS: Mutex<Vec<(u64, usize, Layout)>> = Mutex::new(Vec::new());
    /// A test's calls in `vm_map_anon` and in `vm_unmap` (`set_vm_hooks`).
    static VM_HOOKS: Mutex<(Option<fn()>, Option<fn()>)> = Mutex::new((None, None));
    static VM_MAP_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VM_UNMAP_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VM_UNMAP_RELEASED: AtomicUsize = AtomicUsize::new(0);
    pub static LAST_PROTECT: Mutex<(u64, usize, u32)> = Mutex::new((0, 0, 0));

    /// `vm_map_anon` calls, `vm_unmap` calls, and the unmaps that gave a whole mapping back.
    pub fn vm_counts() -> [usize; 3] {
        [&VM_MAP_CALLS, &VM_UNMAP_CALLS, &VM_UNMAP_RELEASED].map(|n| n.load(Ordering::Relaxed))
    }

    /// Takes the hooks out again when it goes, panics included.
    pub struct VmHooks(());

    impl Drop for VmHooks {
        fn drop(&mut self) {
            *VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner) = (None, None);
        }
    }

    /// Runs `map` in every `vm_map_anon` and `unmap` in every `vm_unmap`, with no lock of the
    /// stubs held, until the returned guard goes.
    pub fn set_vm_hooks(map: Option<fn()>, unmap: Option<fn()>) -> VmHooks {
        *VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner) = (map, unmap);
        VmHooks(())
    }

    extern "C" fn stub_vm_map(hint: u64, len: usize, _: u32, flags: u32) -> u64 {
        VM_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
        let hook = VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).0;
        if let Some(hook) = hook {
            hook();
        }
        stub_map_bytes(hint, len, flags, &[])
    }

    pub static LAST_COPY: Mutex<(u64, usize, u32)> = Mutex::new((0, 0, 0));

    extern "C" fn stub_vm_map_copy(hint: u64, len: usize, prot: u32, flags: u32, src: *const u8, src_len: usize) -> u64 {
        if !makepad_os_core::abi::valid_map_copy(len, prot, flags, src, src_len) { return 0; }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(src_len).is_err() { return 0; }
        if src_len != 0 { bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(src, src_len) }); }
        let va = stub_map_bytes(hint, len, flags, &bytes);
        if va != 0 { *LAST_COPY.lock().unwrap() = (va, len, prot); }
        va
    }

    fn stub_map_bytes(hint: u64, len: usize, flags: u32, bytes: &[u8]) -> u64 {
        let page = pal().page_size as usize;
        let Some(layout) = len.max(1).checked_next_multiple_of(page).and_then(|size| Layout::from_size_align(size, page).ok()) else { return 0 };
        let mut regions = VM_REGIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let fixed = flags & (PAL_MAP_FIXED | PAL_MAP_FIXED_NOREPLACE | PAL_MAP_DECOMMIT) != 0;
        let mut within_backing = false;
        if fixed {
            let Some(end) = hint.checked_add(layout.size() as u64) else { return 0 };
            if hint == 0 || hint % page as u64 != 0 { return 0; }
            for (base, mapped, backing) in &mut *regions {
                let live_end = *base + *mapped as u64;
                let backing_end = *base + backing.size() as u64;
                if hint >= backing_end || end <= *base { continue; }
                if hint < *base || hint > live_end || end > backing_end { return 0; }
                if hint < live_end && flags == PAL_MAP_FIXED_NOREPLACE { return 0; }
                if end > live_end && flags & PAL_MAP_DECOMMIT != 0 { return 0; }
                // A shrink retains the host allocation. Its vacant suffix can be
                // mapped again, including with NOREPLACE.
                *mapped = (*mapped).max((end - *base) as usize);
                within_backing = true;
                break;
            }
        }
        let base = if within_backing { hint } else {
            if flags & PAL_MAP_DECOMMIT != 0 { return 0; }
            let base = unsafe { std::alloc::alloc_zeroed(layout) } as u64;
            if base == 0 { return 0; }
            if fixed && base != hint {
                unsafe { std::alloc::dealloc(base as *mut u8, layout); }
                return 0;
            }
            regions.push((base, layout.size(), layout));
            base
        };
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), base as *mut u8, bytes.len());
            if within_backing {
                core::ptr::write_bytes((base as *mut u8).add(bytes.len()), 0, layout.size() - bytes.len());
            }
        }
        base
    }
    extern "C" fn stub_vm_unmap(addr: u64, len: usize) -> i32 {
        VM_UNMAP_CALLS.fetch_add(1, Ordering::Relaxed);
        let hook = VM_HOOKS.lock().unwrap_or_else(PoisonError::into_inner).1;
        if let Some(hook) = hook {
            hook();
        }
        let Some(len) = len.checked_next_multiple_of(pal().page_size as usize) else { return -EINVAL };
        let region = {
            let mut regions = VM_REGIONS.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(at) = regions.iter().position(|&(base, mapped, _)| base == addr && mapped == len) {
                Some(regions.swap_remove(at))
            } else {
                // A shrink releases the tail logically; deallocate the original Layout
                // when the remaining prefix is unmapped.
                for (base, mapped, _) in regions.iter_mut() {
                    if addr > *base && addr.checked_add(len as u64) == base.checked_add(*mapped as u64) {
                        *mapped = (addr - *base) as usize;
                        break;
                    }
                }
                None
            }
        };
        if let Some((base, _, layout)) = region {
            VM_UNMAP_RELEASED.fetch_add(1, Ordering::Relaxed);
            unsafe { std::alloc::dealloc(base as *mut u8, layout) };
        }
        0
    }
    extern "C" fn stub_vm_protect(addr: u64, len: usize, prot: u32) -> i32 {
        *LAST_PROTECT.lock().unwrap() = (addr, len, prot);
        0
    }
    extern "C" fn stub_vm_arena() -> u64 { 0 }
    extern "C" fn stub_heap_alloc(_: usize, _: usize) -> *mut u8 { core::ptr::null_mut() }
    extern "C" fn stub_heap_dealloc(_: *mut u8, _: usize, _: usize) {}
    extern "C" fn stub_heap_realloc(_: *mut u8, _: usize, _: usize, _: usize) -> *mut u8 { core::ptr::null_mut() }
    extern "C" fn stub_thread_spawn(_: extern "C" fn(*mut u8), _: *mut u8, _: usize, _: u32) -> u64 { 0 }
    extern "C" fn stub_thread_join(_: u64) -> i32 { 0 }
    extern "C" fn stub_thread_detach(_: u64) -> i32 { 0 }
    extern "C" fn stub_thread_cur() -> u64 { 1 }
    extern "C" fn stub_thread_yield() {
        THREAD_YIELDS.fetch_add(1, Ordering::Relaxed);
        std::thread::yield_now();
    }
    extern "C" fn stub_thread_set_name(_: *const u8, _: usize) {}
    extern "C" fn stub_thread_get_name(_: u64, _: *mut u8, _: usize) -> usize { 0 }
    extern "C" fn stub_thread_kick(_: u64) -> i32 { 0 }
    extern "C" fn stub_thread_is_rt() -> u32 { 0 }
    static FUTEX_WAITS: AtomicUsize = AtomicUsize::new(0);
    static FUTEX_WAKES: AtomicUsize = AtomicUsize::new(0);
    static THREAD_YIELDS: AtomicUsize = AtomicUsize::new(0);
    static FUTEX_EINTRS: AtomicUsize = AtomicUsize::new(0);
    static SIGNALS_DELIVERED: AtomicUsize = AtomicUsize::new(0);

    /// The kernel's futex queue and kick flags, behind one lock as the kernel's are.
    struct Parking {
        /// `(word, its sleeper's wake-up, the sleeper)`.
        waiters: Vec<(usize, Arc<Condvar>, ThreadId)>,
        /// Kicked threads whose kick no `futex_wait` has taken yet (`kick.swap(false)`).
        kicked: Vec<ThreadId>,
        /// Threads with a signal raised and not yet handled.
        signals: Vec<ThreadId>,
    }

    static WAITERS: Mutex<Parking> = Mutex::new(Parking { waiters: Vec::new(), kicked: Vec::new(), signals: Vec::new() });
    static PARKED: Condvar = Condvar::new();

    pub fn pal_counts() -> [usize; 3] {
        [&FUTEX_WAITS, &FUTEX_WAKES, &THREAD_YIELDS].map(|n| n.load(Ordering::Relaxed))
    }

    /// How many `futex_wait`s a kick ended with `EINTR`.
    pub fn futex_eintrs() -> usize {
        FUTEX_EINTRS.load(Ordering::Relaxed)
    }

    /// How many raised signals had their handler run.
    pub fn signals_delivered() -> usize {
        SIGNALS_DELIVERED.load(Ordering::Relaxed)
    }

    /// `pthread_kill`: raises a signal for `thread` and kicks it. A sleeper wakes at once
    /// with `EINTR`; a thread that is not asleep takes the kick at its next `futex_wait`.
    pub fn kick(thread: ThreadId) {
        let mut parking = WAITERS.lock().unwrap();
        parking.signals.push(thread);
        parking.kicked.push(thread);
        if let Some(at) = parking.waiters.iter().position(|(_, _, t)| *t == thread) {
            parking.waiters.remove(at).1.notify_one();
        }
    }

    /// Takes one signal raised for the calling thread (`run_pending`): whether there was one.
    /// The kernel's lock is released before its handler runs.
    fn deliver_pending_signal() -> bool {
        let me = std::thread::current().id();
        let mut parking = WAITERS.lock().unwrap();
        let Some(at) = parking.signals.iter().position(|t| *t == me) else { return false };
        parking.signals.remove(at);
        drop(parking);
        SIGNALS_DELIVERED.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Drops the signals raised for `thread` and the kicks it has not taken.
    fn forget_signals(thread: ThreadId) {
        let mut parking = WAITERS.lock().unwrap_or_else(PoisonError::into_inner);
        parking.signals.retain(|t| *t != thread);
        parking.kicked.retain(|t| *t != thread);
    }

    pub fn await_parked(count: usize) {
        let (parking, _) = PARKED.wait_timeout_while(WAITERS.lock().unwrap(), Duration::from_secs(5),
            |p| p.waiters.len() < count).unwrap();
        let parked = parking.waiters.len();
        drop(parking);
        assert!(parked >= count, "expected {count} parked futex waiters, found {parked}");
    }

    /// Takes the calling thread's kick, as the kernel's `kick.swap(false)` does.
    fn take_kick(parking: &mut Parking, me: ThreadId) -> bool {
        match parking.kicked.iter().position(|t| *t == me) {
            Some(at) => {
                parking.kicked.remove(at);
                FUTEX_EINTRS.fetch_add(1, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    extern "C" fn stub_futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
        let me = std::thread::current().id();
        let mut parking = WAITERS.lock().unwrap();
        FUTEX_WAITS.fetch_add(1, Ordering::Relaxed);
        if take_kick(&mut parking, me) { return -EINTR; }
        if unsafe { &*word.cast::<AtomicU32>() }.load(Ordering::Acquire) != expected { return -EAGAIN; }
        let cv = Arc::new(Condvar::new());
        parking.waiters.push((word as usize, cv.clone(), me));
        PARKED.notify_all();
        let queued = |p: &mut Parking| p.waiters.iter().any(|(_, v, _)| Arc::ptr_eq(v, &cv));
        let mut parking = if timeout_ns < 0 {
            cv.wait_while(parking, queued).unwrap()
        } else {
            let (mut parking, timeout) = cv.wait_timeout_while(parking, Duration::from_nanos(timeout_ns as u64), queued).unwrap();
            if timeout.timed_out() {
                parking.waiters.retain(|(_, v, _)| !Arc::ptr_eq(v, &cv));
                return -110; // ETIMEDOUT
            }
            parking
        };
        if take_kick(&mut parking, me) { -EINTR } else { 0 }
    }

    extern "C" fn stub_futex_wake(word: *const u32, count: u32) -> u32 {
        let mut parking = WAITERS.lock().unwrap();
        FUTEX_WAKES.fetch_add(1, Ordering::Relaxed);
        let mut woke = 0;
        parking.waiters.retain(|(addr, cv, _)| {
            if *addr == word as usize && woke < count {
                woke += 1;
                cv.notify_one();
                false
            } else {
                true
            }
        });
        woke
    }
    extern "C" fn stub_monotonic_ns() -> u64 { TEST_MONOTONIC_NS.with(|clock| clock.get()) }
    extern "C" fn stub_getrandom(dst: *mut u8, len: usize) -> usize {
        unsafe { core::ptr::write_bytes(dst, 0x42, len) };
        len
    }
    extern "C" fn stub_sample_drain(_: u64, _: *mut [u64; 2], _: usize) -> usize { 0 }
    extern "C" fn stub_install_fault(_: PalFaultHandler) {}
    extern "C" fn stub_console_write(_: *const u8, _: usize) {}
    extern "C" fn stub_kernel_exit(_: i32) -> ! { panic!("kernel_exit in test") }
    extern "C" fn stub_ota_poll(_: *mut OtaPatchMeta, _: *mut u8, _: usize) -> i64 { 0 }
    extern "C" fn stub_ota_ack(_: *const OtaPatchMeta, _: u16, _: u32) -> i32 { 0 }
    extern "C" fn stub_net_rx(_: *mut u8, _: usize, _: i64) -> i64 { 0 }
    extern "C" fn stub_net_tx(_: *const u8, _: usize) -> i32 { 0 }
    extern "C" fn stub_rt_ipi() -> u64 { 0 }
    extern "C" fn stub_free_frames() -> u64 { 1024 }
    extern "C" fn stub_ota_wait(_: u32, _: i64) -> u32 { 0 }
    extern "C" fn stub_input_poll(_: *mut VirtioInputEvent, _: usize, _: i64) -> i64 { 0 }
    extern "C" fn stub_net_mac(_: *mut u8) -> i32 { -ENOENT }
    extern "C" fn stub_wall_secs() -> u64 { 1_767_225_600 }
    extern "C" fn stub_pci_count() -> u32 { 0 }
    extern "C" fn stub_pci_info(_: u32, _: *mut PciDeviceDesc) -> i32 { -ENOENT }
    extern "C" fn stub_pci_r32(_: u32, _: u16, _: *mut u32) -> i32 { -ENOENT }
    extern "C" fn stub_pci_w32(_: u32, _: u16, _: u32) -> i32 { -ENOENT }
    extern "C" fn stub_pci_map(_: u32, _: u8, _: u32, _: *mut u64, _: *mut u64) -> i32 { -ENOENT }
    extern "C" fn stub_pci_irq(_: u32, _: u16, _: *mut u32) -> i32 { -ENOENT }
    extern "C" fn stub_pci_wait(_: u32, _: u32, _: i64) -> i64 { -i64::from(ENOENT) }
    extern "C" fn stub_dma_alloc(_: usize, _: u32, _: *mut u64, _: *mut u64) -> i32 { -ENOENT }
    extern "C" fn stub_dma_free(_: u64) -> i32 { 0 }
    extern "C" fn stub_rt_spawn(_: *const RtThreadConfig, _: extern "C" fn(*mut u8), _: *mut u8) -> u64 { 0 }
    extern "C" fn stub_rt_pair(_: *const RtThreadConfig, _: extern "C" fn(*mut u8), _: *mut u8, _: extern "C" fn(*mut u8), _: *mut u8, _: *mut [u64; 2]) -> i32 { -ENOENT }
    extern "C" fn stub_rt_stop(_: u64) -> i32 { 0 }
    extern "C" fn stub_rt_join(_: u64, _: i64) -> i32 { 0 }
    extern "C" fn stub_rt_destroy(_: u64) -> i32 { 0 }
    extern "C" fn stub_rt_watchdog() {}
    extern "C" fn stub_cpu_topo(_: *mut CpuTopoEntry, _: usize) -> usize { 0 }
    extern "C" fn stub_vm_create(_: u32, _: *mut u32) -> i32 { -ENOSYS }
    extern "C" fn stub_vm_map_mem(_: u32, _: u64, _: u64, _: u32, _: *mut u64) -> i32 { -ENOSYS }
    extern "C" fn stub_vm_vcpu_ctl(_: u32, _: u32, _: u32, _: *mut u8, _: usize) -> i32 { -ENOSYS }
    extern "C" fn stub_vm_vcpu_run(_: u32, _: u32, _: *mut makepad_os_core::hv::VcpuRunState) -> i32 { -ENOSYS }
    extern "C" fn stub_vm_inject_irq(_: u32, _: u32, _: *const makepad_os_core::hv::IrqInject) -> i32 { -ENOSYS }
    extern "C" fn stub_vm_destroy(_: u32) -> i32 { -ENOSYS }
    extern "C" fn stub_store_write_ext(_: u64, _: *const u8, _: usize, _: u32) -> i32 { -ENOSYS }

    extern "C" fn stub_wall_ns() -> u64 { stub_wall_secs() * 1_000_000_000 + 123_456_789 }
    extern "C" fn stub_wall_adjust(_: i64, _: u64, _: u32) -> i32 { -ENOSYS }
    extern "C" fn stub_wall_info(out: *mut makepad_os_core::abi::WallClockInfo) -> i32 {
        if out.is_null() || !out.is_aligned() { return -EINVAL; }
        unsafe { out.write(makepad_os_core::abi::WallClockInfo {
            utc_ns: stub_wall_ns(), mono_ns: stub_monotonic_ns(), ..Default::default()
        }) };
        0
    }
    extern "C" fn stub_tpm(_: *const u8, _: usize, _: *mut u8, _: usize) -> i32 { -ENODEV }

    extern "C" fn stub_usb_list<T>(_: *mut T, _: usize) -> usize { 0 }
    extern "C" fn stub_usb_audio_open(_: u32, _: *const UsbAudioStreamCfg) -> i32 { -ENODEV }
    extern "C" fn stub_usb_audio_io(_: u32, _: *mut f32, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
    extern "C" fn stub_usb_close(_: u32) -> i32 { -ENODEV }
    extern "C" fn stub_usb_midi_recv(_: *mut UsbMidiEvent, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
    extern "C" fn stub_usb_midi_send(_: u32, _: *const [u8; 4], _: usize) -> i64 { -i64::from(ENODEV) }
    extern "C" fn stub_usb_video_open(_: u32, _: *const UsbVideoStreamCfg) -> i32 { -ENODEV }
    extern "C" fn stub_usb_video_read(_: u32, _: *mut UsbVideoFrameMeta, _: *mut u8, _: usize, _: i64) -> i64 { -i64::from(ENODEV) }
    extern "C" fn stub_usb_serial_config(_: u32, _: *const UsbSerialConfig) -> i32 { -ENODEV }
    extern "C" fn stub_usb_xfer(_: u32, _: *mut UsbXferReq) -> i32 { -ENODEV }

    pub struct UsbDevices {
        pub serial: Vec<u8>,
        pub serial_timeout: i64,
        pub disk: [u8; 16 * 512],
        pub protected: bool,
        pub flushed: bool,
        pub hangup: bool,
    }

    pub static TEST_USB: Mutex<Option<UsbDevices>> = Mutex::new(None);

    extern "C" fn fake_serial_list(out: *mut UsbSerialPortInfo, cap: usize) -> usize {
        if TEST_USB.lock().unwrap().is_none() { return 0; }
        if cap > 0 { unsafe { out.write(UsbSerialPortInfo { port_id: 23, ..Default::default() }) }; }
        1
    }

    extern "C" fn fake_serial_io(id: u32, buf: *mut u8, len: usize, flags: u32, timeout: i64) -> i64 {
        use super::{USB_SERIAL_IO_POLL, USB_SERIAL_IO_WRITE, USB_SERIAL_READY_HANGUP, USB_SERIAL_READY_READ, USB_SERIAL_READY_WRITE};
        let mut state = TEST_USB.lock().unwrap();
        let Some(usb) = state.as_mut().filter(|_| id == 23) else { return -i64::from(ENODEV) };
        usb.serial_timeout = timeout;
        match flags {
            USB_SERIAL_IO_POLL if timeout == 0 => {
                if usb.hangup { USB_SERIAL_READY_HANGUP } else if usb.serial.is_empty() {
                    USB_SERIAL_READY_WRITE
                } else {
                    USB_SERIAL_READY_READ | USB_SERIAL_READY_WRITE
                }
            }
            USB_SERIAL_IO_WRITE => {
                usb.serial.extend_from_slice(unsafe { core::slice::from_raw_parts(buf, len) });
                len as i64
            }
            0 if usb.serial.is_empty() && usb.hangup => 0,
            0 if usb.serial.is_empty() && timeout == 0 => -i64::from(EAGAIN),
            0 if !usb.serial.is_empty() => {
                let n = len.min(usb.serial.len());
                unsafe { core::ptr::copy_nonoverlapping(usb.serial.as_ptr(), buf, n) };
                usb.serial.drain(..n);
                n as i64
            }
            _ => -i64::from(EINVAL),
        }
    }

    extern "C" fn fake_blk_list(out: *mut UsbBlkDeviceInfo, cap: usize) -> usize {
        let state = TEST_USB.lock().unwrap();
        let Some(usb) = state.as_ref() else { return 0 };
        if cap > 0 {
            let flags = if usb.protected { super::USB_BLK_WRITE_PROTECTED } else { 0 };
            unsafe { out.write(UsbBlkDeviceInfo { dev_id: 42, block_size: 512, blocks: 16, flags, ..Default::default() }) };
        }
        1
    }

    impl UsbDevices {
        fn blocks(&mut self, start: u64, len: usize) -> Option<&mut [u8]> {
            if len % 512 != 0 { return None; }
            self.disk.get_mut(usize::try_from(start).ok()?.checked_mul(512)?..)?.get_mut(..len)
        }
    }

    extern "C" fn fake_blk_read(id: u32, start: u64, dst: *mut u8, len: usize) -> i32 {
        let mut state = TEST_USB.lock().unwrap();
        let Some(usb) = state.as_mut().filter(|_| id == 42) else { return -ENODEV };
        let Some(blocks) = usb.blocks(start, len) else { return -EINVAL };
        unsafe { core::ptr::copy_nonoverlapping(blocks.as_ptr(), dst, len) };
        0
    }

    extern "C" fn fake_blk_write(id: u32, start: u64, src: *const u8, len: usize, flags: u32) -> i32 {
        let mut state = TEST_USB.lock().unwrap();
        let Some(usb) = state.as_mut().filter(|_| id == 42) else { return -ENODEV };
        if usb.protected || flags & super::USB_BLK_WRITE_ALLOW == 0 { return -EROFS; }
        let Some(blocks) = usb.blocks(start, len) else { return -EINVAL };
        if len != 0 { blocks.copy_from_slice(unsafe { core::slice::from_raw_parts(src, len) }); }
        usb.flushed = flags & super::USB_BLK_WRITE_FLUSH != 0;
        0
    }

    extern "C" fn stub_update_stage(_: *const u8, _: usize, _: *const u8, _: *const u8) -> i32 { -ENOSYS }
    extern "C" fn stub_update_kexec(_: u32) -> i32 { -ENOSYS }
    extern "C" fn stub_update_commit() -> i32 { -ENOSYS }
    extern "C" fn stub_update_status(_: *mut makepad_os_core::abi::SelfUpdateStatus) -> i32 { -ENOSYS }
    extern "C" fn stub_thread_set_sched(class: u32, pref: u32) -> i32 {
        use makepad_os_core::abi::{SCHED_CLASS_IDLE, CORE_PREF_LITTLE_ONLY};
        if class <= SCHED_CLASS_IDLE && pref <= CORE_PREF_LITTLE_ONLY { 0 } else { -EINVAL }
    }
    extern "C" fn stub_thread_current_cpu() -> u32 { 0 }
    extern "C" fn reboot_mode(mode: u32) -> i32 {
        if mode > makepad_os_core::abi::REBOOT_SAFE_MODE { -EINVAL } else { -ENOSYS }
    }

    extern "C" fn boot_notify(event: u32) -> i32 {
        use makepad_os_core::abi::{BOOT_NOTIFY_APP_FIRST_FRAME, BOOT_NOTIFY_APP_EXITED, BOOT_NOTIFY_APP_FAILED, BOOT_NOTIFY_APP_VERIFIED};
        match event {
            BOOT_NOTIFY_APP_FIRST_FRAME | BOOT_NOTIFY_APP_EXITED | BOOT_NOTIFY_APP_FAILED | BOOT_NOTIFY_APP_VERIFIED => 0,
            _ => -EINVAL,
        }
    }

    extern "C" fn stub_thread_cpu_ns() -> u64 { stub_monotonic_ns() }

    static MOCK_PAL: KernelPalTable = KernelPalTable {
        magic: KERNEL_PAL_MAGIC,
        version: KERNEL_PAL_VERSION,
        cpu_count: 4,
        page_size: 4096,
        total_ram_bytes: 256 << 20,
        jit_eh_frame_hdr_va: 0,
        jit_eh_frame_hdr_len: 0,
        jit_image_base: 0,
        jit_image_len: 0,
        fb: FramebufferInfo { present: 0, format: 0, phys_base: 0, size: 0, width: 0, height: 0, stride_pixels: 0, bpp: 0 },
        fb_va: 0,
        jit_phdrs_va: 0,
        jit_phdrs_count: 0,
        jit_phdrs_entsize: 0,
        boot_slot: 0,
        boot_flags: 0,
        boot_epoch: 1,
        wx_reserve_unit: stub_wx_reserve,
        wx_protect_rx: stub_wx_protect,
        wx_retire_unit: stub_wx_retire,
        icache_sync: stub_icache,
        vm_map_anon: stub_vm_map,
        vm_unmap: stub_vm_unmap,
        vm_protect: stub_vm_protect,
        vm_reserve_arena_4g: stub_vm_arena,
        heap_alloc: stub_heap_alloc,
        heap_dealloc: stub_heap_dealloc,
        heap_realloc: stub_heap_realloc,
        thread_spawn: stub_thread_spawn,
        thread_join: stub_thread_join,
        thread_detach: stub_thread_detach,
        thread_current: stub_thread_cur,
        thread_yield: stub_thread_yield,
        thread_set_name: stub_thread_set_name,
        thread_get_name: stub_thread_get_name,
        thread_kick: stub_thread_kick,
        thread_is_rt: stub_thread_is_rt,
        futex_wait: stub_futex_wait,
        futex_wake: stub_futex_wake,
        monotonic_ns: stub_monotonic_ns,
        getrandom: stub_getrandom,
        sample_drain: stub_sample_drain,
        install_fault_hook: stub_install_fault,
        console_write: stub_console_write,
        kernel_exit: stub_kernel_exit,
        store_get: pal_store_get,
        store_put: pal_store_put,
        store_delete: pal_store_delete,
        store_list: pal_store_list,
        store_alloc_ext: pal_store_alloc_ext,
        store_read_ext: pal_store_read_ext,
        store_find_extent: pal_store_find_extent,
        ota_patch_poll: stub_ota_poll,
        ota_patch_ack: stub_ota_ack,
        net_rx_frame: stub_net_rx,
        net_tx_frame: stub_net_tx,
        rt_core_ipi_count: stub_rt_ipi,
        free_frames: stub_free_frames,
        ota_patch_wait: stub_ota_wait,
        input_poll_events: stub_input_poll,
        net_mac: stub_net_mac,
        wall_clock_secs: stub_wall_secs,
        pci_device_count: stub_pci_count,
        pci_device_info: stub_pci_info,
        pci_config_read32: stub_pci_r32,
        pci_config_write32: stub_pci_w32,
        pci_map_bar: stub_pci_map,
        pci_enable_irq: stub_pci_irq,
        pci_irq_wait: stub_pci_wait,
        dma_alloc: stub_dma_alloc,
        dma_free: stub_dma_free,
        rt_thread_spawn: stub_rt_spawn,
        rt_thread_spawn_pair: stub_rt_pair,
        rt_thread_stop: stub_rt_stop,
        rt_thread_join: stub_rt_join,
        rt_thread_destroy: stub_rt_destroy,
        rt_kick_watchdog: stub_rt_watchdog,
        cpu_topology: stub_cpu_topo,
        vm_create: stub_vm_create,
        vm_map_mem: stub_vm_map_mem,
        vm_vcpu_ctl: stub_vm_vcpu_ctl,
        vm_vcpu_run: stub_vm_vcpu_run,
        vm_inject_irq: stub_vm_inject_irq,
        vm_destroy: stub_vm_destroy,
        store_write_ext: stub_store_write_ext,
        wall_clock_ns: stub_wall_ns,
        wall_clock_adjust: stub_wall_adjust,
        wall_clock_info: stub_wall_info,
        tpm_transceive: stub_tpm,
        usb_audio_list: stub_usb_list,
        usb_audio_open: stub_usb_audio_open,
        usb_audio_io: stub_usb_audio_io,
        usb_audio_close: stub_usb_close,
        usb_midi_list: stub_usb_list,
        usb_midi_recv: stub_usb_midi_recv,
        usb_midi_send: stub_usb_midi_send,
        usb_video_list: stub_usb_list,
        usb_video_open: stub_usb_video_open,
        usb_video_read_frame: stub_usb_video_read,
        usb_video_close: stub_usb_close,
        usb_blk_list: fake_blk_list,
        usb_blk_read: fake_blk_read,
        usb_blk_write: fake_blk_write,
        usb_serial_list: fake_serial_list,
        usb_serial_config: stub_usb_serial_config,
        usb_serial_io: fake_serial_io,
        usb_device_list: stub_usb_list,
        usb_device_xfer: stub_usb_xfer,
        kernel_self_update_stage: stub_update_stage,
        kernel_self_update_kexec: stub_update_kexec,
        kernel_self_update_commit: stub_update_commit,
        kernel_self_update_status: stub_update_status,
        thread_set_sched: stub_thread_set_sched,
        thread_current_cpu: stub_thread_current_cpu,
        thread_cpu_ns: stub_thread_cpu_ns,
        reboot_mode,
        boot_notify,
        store_kv_open: pal_store_kv_open,
        store_read_kv_range: pal_store_read_kv_range,
        vm_map_store_kv: pal_vm_map_store_kv,
        store_kv_close: pal_store_kv_close,
        store_seq: pal_store_seq,
        store_source_seq: pal_store_source_seq,
        store_put_ident: pal_store_put_ident,
        store_kv_stat: pal_store_kv_stat,
        vm_map_copy: stub_vm_map_copy,
    };

    static MOCK_PAL_16K: KernelPalTable = KernelPalTable { page_size: 16384, ..MOCK_PAL };
    std::thread_local! { pub static USE_16K: core::cell::Cell<bool> = const { core::cell::Cell::new(false) }; }
    pub fn pal() -> &'static KernelPalTable {
        if USE_16K.get() { &MOCK_PAL_16K } else { &MOCK_PAL }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_git::{
        build_pack_and_index, build_pack_index_v2, make_delta_bytes, verify_and_index_thin_pack,
        ObjectId, ObjectKind, PackBuildOptions, PackInputObject,
    };
    use makepad_os_core::store::{
        encode_overlay_manifest, git_delta_extent_id, git_pack_extent_layout, overlay_manifest_len,
        OverlayPackEntry, EXTENT_KIND_GIT_PACK, GIT_EXTENT_FLAG_CONTAINS_STD,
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
            serial: Vec::new(), serial_timeout: 0, disk: core::array::from_fn(|i| (i % 251) as u8),
            protected: false, flushed: false, hangup: false,
        });
        let entries = list_dir_via_c_api("/dev");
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
    fn fs_store_git_mount_reads_src_and_std_without_mkpstd() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(256);

        let std_core_src = b"#![no_std]\npub mod option;\npub fn std_core_marker() -> u32 { 0xCAFE }\n";
        let kernel_main_src = b"#![no_std]\n// MakepadOS kernel entry\npub extern \"C\" fn _start() -> ! { loop {} }\n";
        let core_store_src = b"pub const STORE_MAGIC: [u8; 8] = *b\"MKPSTR01\";\n";

        let (commit1, tree1, objs1) = make_git_commit(
            &[
                ("libs/relax/compiler/std/core/src/lib.rs", std_core_src),
                ("os/makepad_os/kernel/src/main.rs", kernel_main_src),
                ("os/makepad_os/core/src/store.rs", core_store_src),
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
        //    /src/os/makepad_os/kernel/src/main.rs.
        assert_eq!(read_all_via_c_api("/std/core/src/lib.rs"), Ok(std_core_src.to_vec()));
        assert_eq!(read_all_via_c_api("/src/os/makepad_os/kernel/src/main.rs"), Ok(kernel_main_src.to_vec()));
        assert_eq!(read_all_via_c_api("/src/os/makepad_os/core/src/store.rs"), Ok(core_store_src.to_vec()));

        // 2. Verify stat64 on both /std and /src files and directories.
        let mut st = unsafe { core::mem::zeroed::<Stat64>() };
        let c_std = CString::new("/std/core/src/lib.rs").unwrap();
        assert_eq!(unsafe { stat64(c_std.as_ptr(), &mut st) }, 0);
        assert_eq!(st.size as usize, std_core_src.len());
        assert_eq!(st.mode, S_IFREG_READ_ONLY);

        let c_kern = CString::new("/src/os/makepad_os/kernel/src/main.rs").unwrap();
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
        let kern_ents = list_dir_via_c_api("/src/os/makepad_os/kernel/src");
        assert_eq!(kern_ents, vec![("main.rs".to_string(), DT_REG)]);

        // 5. Tamper with a packed blob's bytes on disk, clear LRU by reloading mount, and verify
        //    OID verification returns EIO!
        let mount = git_mount(&GIT_MOUNT).unwrap();
        let entry_idx = mount.find_entry("os/makepad_os/kernel/src/main.rs").unwrap();
        let blob_pack_off = mount.entries[entry_idx].pack_off;
        // Flip a byte inside the compressed blob payload (after the 2-byte header + 2-byte zlib hdr).
        let disk_byte = start_lba as usize * STORE_BLOCK_SIZE + pack_off as usize + blob_pack_off as usize + 6;
        test_env::tamper_disk_byte(disk_byte);
        // Clear blob LRU so next open re-reads from block device and checks SHA-1 / zlib.
        mount.blob_lru.lock().map.clear();
        mount.blob_lru.lock().used_bytes = 0;

        assert_eq!(
            read_all_via_c_api("/src/os/makepad_os/kernel/src/main.rs"),
            Err(EIO),
            "tampered blob must be caught by inflate/SHA-1 verification and return EIO"
        );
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

        // A damaged commercial header must clear the old mount and leave the base readable.
        test_env::tamper_disk_byte(lba as usize * STORE_BLOCK_SIZE);
        reload_git_mount().unwrap();
        assert_eq!(git_commercial_head_oid(), None);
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
        assert_eq!(read_all_via_c_api("/src/bar.rs"), Ok(bar_v2.clone()));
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
        assert_eq!(rename_persistent(old, new), Ok(()));
        assert_eq!(stored_value(new).unwrap(), b"source");
        assert_eq!(fs_store_lazy::stat_ident_result(old), Ok(None));
        assert_eq!(test_env::store_counts().opens, opens);
        drop(held);
        assert_eq!(test_env::open_handles(), 0);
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
                rename_persistent(old.to_bytes(), new)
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
            set_boot_io_main();
            let p = mmap_impl(core::ptr::null_mut(), bytes.len(), PAL_PROT_READ as i32, 2, fd, 0);
            end_boot_io_prof();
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
        let c_sub = CString::new("/mnt/usb0p1/sub").unwrap();
        let open_dir = unsafe { opendir(c_sub.as_ptr()) };
        assert!(!open_dir.is_null());

        // Trigger sudden unmount while handles are live!
        mnt::unmount_vfs(mount_id).expect("unmount_vfs succeeds cleanly");
        assert_eq!(unmount_calls.load(Ordering::SeqCst), 1, "unmount callback must run exactly once");
        assert!(mnt::list_mounts().is_empty());

        // Subsequent operations on already-open FD and DIR* MUST fail cleanly with ENODEV!
        let mut after_buf = [0u8; 16];
        assert_eq!(unsafe { read(open_fd, after_buf.as_mut_ptr() as *mut c_void, after_buf.len()) }, -1);
        assert_eq!(test_env::last_errno(), ENODEV);
        assert_eq!(unsafe { fstat64(open_fd, &mut st) }, -1);
        assert_eq!(test_env::last_errno(), ENODEV);
        assert_eq!(file(open_fd).unwrap().read_at(0, &mut after_buf), Err(ENODEV));
        test_env::set_errno(0);
        assert!(unsafe { readdir64(open_dir) }.is_null());
        assert_eq!(test_env::last_errno(), ENODEV);

        // Closing detached handles succeeds cleanly without calling into freed ctx!
        assert_eq!(close(open_fd), 0);
        assert_eq!(unsafe { closedir(open_dir) }, 0);
        assert_eq!(close_calls.load(Ordering::SeqCst), 1, "detached close must not call freed ops.close_file");
    }
}
