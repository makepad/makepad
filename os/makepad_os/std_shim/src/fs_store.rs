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

use crate::heap;
use crate::pthread::pthread_once;
use crate::{
    console, cstr, fail, fail_long, pal, set_errno, Lock, Racy, EACCES, EBADF, EEXIST, EINVAL, EISDIR, EMFILE, ENAMETOOLONG, ENOENT, ENOSYS, ENOTDIR, ENOTEMPTY, ENOTTY, EPERM, ERANGE,
    EROFS, ESPIPE,
};
use crate::{EIO, ENOSPC, EXDEV};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use makepad_os_core::abi::{PAL_PROT_READ, PAL_PROT_WRITE};
use makepad_os_core::store::{Bundle, STORE_BLOCK_SIZE, STORE_EXTENT_ID_STD_BUNDLE, STORE_MAX_KEY_LEN};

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
const AT_REMOVEDIR: c_int = 0x200;
const AT_EMPTY_PATH: c_int = 0x1000;
const S_IFDIR: u32 = 0o040755;
const S_IFREG: u32 = 0o100644;
const S_IFREG_READ_ONLY: u32 = 0o100444;
const S_IFCHR: u32 = 0o020620;
const S_IFSOCK: u32 = 0o140666;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const STD_ROOT: &[u8] = b"/std";
/// The folder whose files are kept in the store across boots.
const PERSIST_PREFIX: &[u8] = b"/cache";
/// The date every file outside `/cache` carries: the image's own files do not change while it runs.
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

/// A file in RAM.
struct RamFile {
    bytes: Lock<Vec<u8>>,
    /// Below `/cache`: its bytes are the store's value under its path.
    persist: AtomicBool,
    /// Written since its bytes last went to the store.
    dirty: AtomicBool,
    /// Below `/cache`: when it was last written or stamped this boot (0: not since the boot).
    mtime: AtomicI64,
}

impl RamFile {
    fn new(bytes: Vec<u8>, persist: bool, dirty: bool) -> Arc<RamFile> {
        let mtime = if persist && dirty { wall_secs() } else { 0 };
        Arc::new(RamFile { bytes: Lock::new(bytes), persist: AtomicBool::new(persist), dirty: AtomicBool::new(dirty), mtime: AtomicI64::new(mtime) })
    }

    fn mark_written(&self) {
        if self.persist.load(Ordering::Relaxed) {
            self.dirty.store(true, Ordering::Release);
            self.mtime.store(wall_secs(), Ordering::Relaxed);
        }
    }

    /// The modification time it shows.
    fn mtime(&self) -> i64 {
        if !self.persist.load(Ordering::Relaxed) {
            return FILE_TIME;
        }
        match self.mtime.load(Ordering::Relaxed) {
            0 => boot_secs(),
            t => t,
        }
    }
}

/// Whether `path` (absolute, normalized) is kept in the store across boots.
fn is_persistent(path: &[u8]) -> bool {
    path == PERSIST_PREFIX || (path.starts_with(PERSIST_PREFIX) && path.get(PERSIST_PREFIX.len()) == Some(&b'/'))
}

/// A file written by an atomic write before its rename: written back by the rename alone.
fn is_transient(path: &[u8]) -> bool {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    name.starts_with(b".tmp")
}

/// Puts `bytes` in the store under `path` (one committed transaction).
fn persist_put(path: &[u8], bytes: &[u8]) -> Result<(), i32> {
    if path.len() > STORE_MAX_KEY_LEN {
        return Err(ENAMETOOLONG);
    }
    let put = (pal().store_put)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len());
    if put < 0 {
        Err(if -put == ENOSPC { ENOSPC } else { EIO })
    } else {
        Ok(())
    }
}

/// Deletes the store's key `path`; one that is not there is no error.
fn persist_delete(path: &[u8]) -> Result<(), i32> {
    let deleted = (pal().store_delete)(path.as_ptr(), path.len());
    if deleted < 0 && -deleted != ENOENT {
        Err(EIO)
    } else {
        Ok(())
    }
}

/// Writes `file`'s bytes to the store under its current path when it changed since.
fn write_back(file: &Arc<RamFile>, path: &[u8]) -> Result<bool, i32> {
    if !file.persist.load(Ordering::Acquire) || !file.dirty.swap(false, Ordering::AcqRel) {
        return Ok(false);
    }
    let bytes = file.bytes.lock().clone();
    persist_put(path, &bytes).map(|_| true).inspect_err(|_| file.dirty.store(true, Ordering::Release))
}

/// The path `file` has in RAM now (a rename since its open moved it), if it has one.
fn current_path(file: &Arc<RamFile>) -> Option<Vec<u8>> {
    let fs = FS.lock();
    fs.ram.iter().find(|(_, node)| matches!(node, RamNode::File(f) if Arc::ptr_eq(f, file))).map(|(path, _)| path.clone())
}

/// Writes every file below `/cache` that changed since it was last written back to the store.
/// The number written back; `Err` with the first error (the others are still tried).
pub fn flush_persistent_cache() -> Result<usize, i32> {
    let dirty: Vec<(Vec<u8>, Arc<RamFile>)> = {
        let fs = FS.lock();
        let below = dir_prefix(PERSIST_PREFIX);
        fs.ram
            .range::<[u8], _>((core::ops::Bound::Included(&below[..]), core::ops::Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(&below))
            .filter_map(|(path, node)| match node {
                RamNode::File(f) if f.dirty.load(Ordering::Acquire) => Some((path.clone(), f.clone())),
                _ => None,
            })
            .collect()
    };
    let mut written = 0;
    let mut first_err = None;
    for (path, file) in dirty {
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
    /// A file of the bundle.
    Fixed(&'static [u8]),
    Ram(Arc<RamFile>),
    Dir,
    /// A socket of the network domain (`net_sock`).
    Socket(SocketHandle),
}

/// A socket's id in the network domain. The socket is closed when the last descriptor that
/// names it goes: `dup` and `close` move descriptors, the last `Arc<OpenFile>` drops this.
struct SocketHandle(u32);

impl Drop for SocketHandle {
    fn drop(&mut self) {
        crate::net_sock::on_close(self.0);
    }
}

struct OpenFile {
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
}

struct Fs {
    fds: Vec<Option<Arc<OpenFile>>>,
    ram: BTreeMap<Vec<u8>, RamNode>,
    cwd: Vec<u8>,
}

static FS: Lock<Fs> = Lock::new(Fs { fds: Vec::new(), ram: BTreeMap::new(), cwd: Vec::new() });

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

    /// Whether some file or folder in RAM lies below `path`.
    fn ram_has_below(&self, path: &[u8]) -> bool {
        let prefix = dir_prefix(path);
        self.ram.range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded)).next().is_some_and(|(key, _)| key.starts_with(&prefix))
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
unsafe fn resolve(dirfd: c_int, path: *const c_char) -> Result<Vec<u8>, i32> {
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
                Some(dir) if matches!(dir.node, Node::Dir) => normalize(&dir.path, path),
                Some(_) => return Err(ENOTDIR),
                None => return Err(EBADF),
            }
        }
    };
    check_fs_cap(&normalized)?;
    Ok(normalized)
}

/// Forgets the file in RAM at `path`, if there is one, so that the store's value under that
/// key is what the path names: after a `store_put` the next open reads what was put.
pub fn invalidate_ram_path(path: &str) {
    FS.lock().ram.remove(path.as_bytes());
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

fn stored_value(key: &[u8]) -> Option<Vec<u8>> {
    loop {
        let len = stored_len(key)?;
        let mut value = alloc::vec![0u8; len];
        unsafe { touch(value.as_mut_ptr(), len) };
        let got = usize::try_from((pal().store_get)(key.as_ptr(), key.len(), value.as_mut_ptr(), len)).ok()?;
        // Rewritten with another length in between: once more.
        if got == len {
            return Some(value);
        }
    }
}

/// The store's keys that start with `prefix`.
fn stored_keys(prefix: &[u8]) -> Vec<Vec<u8>> {
    let table = pal();
    loop {
        let Ok(need) = usize::try_from((table.store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0)) else { return Vec::new() };
        if need == 0 {
            return Vec::new();
        }
        let mut names = alloc::vec![0u8; need];
        unsafe { touch(names.as_mut_ptr(), need) };
        let Ok(got) = usize::try_from((table.store_list)(prefix.as_ptr(), prefix.len(), names.as_mut_ptr(), need)) else { return Vec::new() };
        if got <= need {
            return names[..got].split(|&b| b == 0).filter(|key| !key.is_empty()).map(<[u8]>::to_vec).collect();
        }
    }
}

enum Found {
    Dir,
    Null,
    Fixed(&'static [u8]),
    Ram(Arc<RamFile>),
    /// A key of the store, with its value's length.
    Stored(usize),
}

fn lookup(path: &[u8]) -> Option<Found> {
    if matches!(path, b"/" | b"/tmp" | b"/dev" | b"/cache") {
        return Some(Found::Dir);
    }
    if path == b"/dev/null" {
        return Some(Found::Null);
    }
    {
        let fs = FS.lock();
        match fs.ram.get(path) {
            Some(RamNode::File(file)) => return Some(Found::Ram(file.clone())),
            Some(RamNode::Dir) => return Some(Found::Dir),
            None if fs.ram_has_below(path) => return Some(Found::Dir),
            None => {}
        }
    }
    if let Some(relative) = std_relative(path) {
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
    if path == b"/" {
        add(b"cache", true);
        add(b"dev", true);
        add(b"tmp", true);
        if std_bundle().is_some() {
            add(b"std", true);
        }
    }
    if path == b"/dev" {
        add(b"null", false);
    }
    let prefix = dir_prefix(path);
    if let (Some(relative), Some(bundle)) = (std_relative(path), std_bundle()) {
        let inner = if relative.is_empty() { Vec::new() } else { dir_prefix(relative) };
        let mut i = bundle.lower_bound(&inner);
        while i < bundle.len() && bundle.path(i).starts_with(&inner) {
            add(&bundle.path(i)[inner.len()..], false);
            i += 1;
        }
    }
    {
        let fs = FS.lock();
        for (key, node) in fs.ram.range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded)) {
            if !key.starts_with(&prefix) {
                break;
            }
            add(&key[prefix.len()..], matches!(node, RamNode::Dir));
        }
    }
    for key in stored_keys(&prefix) {
        add(&key[prefix.len()..], false);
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
    let path = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    let writes = flags & O_ACCMODE != 0 || flags & (O_TRUNC | O_APPEND) != 0;
    let node = match lookup(&path) {
        Some(Found::Dir) if writes || flags & O_CREAT != 0 => return fail(EISDIR),
        Some(Found::Dir) => Node::Dir,
        Some(Found::Null) => Node::Null,
        Some(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return fail(EEXIST),
        // A stored file below `/cache` is read into RAM, where every descriptor shares it and
        // writes go; its bytes go back to the store at a close, an fsync or a rename.
        Some(Found::Stored(_)) if is_persistent(&path) => {
            let Some(value) = stored_value(&path) else { return fail(ENOENT) };
            let file = RamFile::new(value, true, false);
            let file = match FS.lock().ram.entry(path.clone()).or_insert_with(|| RamNode::File(file)) {
                RamNode::File(file) => file.clone(),
                RamNode::Dir => return fail(EISDIR),
            };
            if flags & O_TRUNC != 0 && writes {
                file.bytes.lock().clear();
                file.mark_written();
            }
            Node::Ram(file)
        }
        Some(Found::Fixed(_) | Found::Stored(_)) if writes => return fail(EROFS),
        Some(Found::Fixed(bytes)) => Node::Fixed(bytes),
        Some(Found::Stored(_)) => match stored_value(&path) {
            Some(value) => Node::Ram(RamFile::new(value, false, false)),
            None => return fail(ENOENT),
        },
        Some(Found::Ram(file)) => {
            if flags & O_TRUNC != 0 {
                file.bytes.lock().clear();
                file.mark_written();
            }
            Node::Ram(file)
        }
        None if flags & O_CREAT == 0 => return fail(ENOENT),
        None if std_relative(&path).is_some() => return fail(EROFS),
        None if is_persistent(&path) && path.len() > STORE_MAX_KEY_LEN => return fail(ENAMETOOLONG),
        None => {
            let persist = is_persistent(&path);
            let file = RamFile::new(Vec::new(), persist, persist);
            // Two threads may create the same name at once: the first one's file is the file.
            match FS.lock().ram.entry(path.clone()).or_insert_with(|| RamNode::File(file)) {
                RamNode::File(file) => Node::Ram(file.clone()),
                RamNode::Dir => return fail(EISDIR),
            }
        }
    };
    if flags & O_DIRECTORY != 0 && !matches!(node, Node::Dir) {
        return fail(ENOTDIR);
    }
    FS.lock().install(open_file(node, flags, &path), 0)
}

#[no_mangle]
pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags)
}

#[no_mangle]
pub unsafe extern "C" fn open64(path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, flags)
}

#[no_mangle]
pub unsafe extern "C" fn openat(dirfd: c_int, path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(dirfd, path, flags)
}

#[no_mangle]
pub unsafe extern "C" fn openat64(dirfd: c_int, path: *const c_char, flags: c_int, _mode: u32) -> c_int {
    open_path(dirfd, path, flags)
}

#[no_mangle]
pub unsafe extern "C" fn creat(path: *const c_char, _mode: u32) -> c_int {
    open_path(AT_FDCWD, path, O_CREAT | O_TRUNC | 1)
}

/// A file in RAM that has no name (`memfd_create`).
pub(crate) fn open_anonymous() -> c_int {
    let node = Node::Ram(RamFile::new(Vec::new(), false, false));
    FS.lock().install(open_file(node, O_RDWR, b""), 0)
}

/// A new file in RAM named by `template`, whose last six bytes (`XXXXXX`) are replaced.
#[no_mangle]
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

#[no_mangle]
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
    let Node::Ram(ram) = &file.node else { return Ok(()) };
    if !ram.persist.load(Ordering::Acquire) || !ram.dirty.load(Ordering::Acquire) {
        return Ok(());
    }
    if !fsync && file.flags() & O_ACCMODE == 0 {
        return Ok(());
    }
    // Renamed while open: what it is called now.
    let path = if matches!(FS.lock().ram.get(&file.path), Some(RamNode::File(f)) if Arc::ptr_eq(f, ram)) { Some(file.path.clone()) } else { current_path(ram) };
    let Some(path) = path else { return Ok(()) }; // unlinked: nothing to keep
    if !is_persistent(&path) || (!fsync && is_transient(&path)) {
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

#[no_mangle]
pub extern "C" fn dup(fd: c_int) -> c_int {
    duplicate(fd, 0)
}

#[no_mangle]
pub extern "C" fn dup2(fd: c_int, to: c_int) -> c_int {
    dup3(fd, to, 0)
}

#[no_mangle]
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

#[no_mangle]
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

#[no_mangle]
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
#[no_mangle]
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
    // A socket has no position: it is read without the position's lock, so one thread can
    // wait in a read while another writes to the same socket.
    if let Some((id, nonblock)) = file.socket() {
        return match offset {
            Some(_) => fail_long(ESPIPE),
            None => crate::net_sock::recv_from_fd(id, nonblock, out, 0),
        };
    }
    let mut pos = file.pos.lock();
    let at = offset.unwrap_or(*pos);
    let len = match &file.node {
        Node::Stdin | Node::Null => 0,
        Node::Console { .. } => return fail_long(EBADF),
        Node::Dir => return fail_long(EISDIR),
        Node::Fixed(bytes) => copy_out(bytes, at, out),
        Node::Ram(ram) => copy_out(&ram.bytes.lock(), at, out),
        Node::Socket(_) => 0, // answered above
    };
    if offset.is_none() {
        *pos = at + len as u64;
    }
    len as isize
}

fn write_file(file: &OpenFile, offset: Option<u64>, data: &[u8]) -> isize {
    let flags = file.flags();
    match &file.node {
        Node::Console { capture } => write_console(data, *capture),
        Node::Null => {}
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
                bytes.resize(end, 0);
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

#[no_mangle]
pub unsafe extern "C" fn read(fd: c_int, out: *mut c_void, len: usize) -> isize {
    match file(fd) {
        Some(file) => read_file(&file, None, core::slice::from_raw_parts_mut(out as *mut u8, len)),
        None => fail_long(EBADF),
    }
}

#[no_mangle]
pub unsafe extern "C" fn pread64(fd: c_int, out: *mut c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => read_file(&file, Some(offset), core::slice::from_raw_parts_mut(out as *mut u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

#[no_mangle]
pub unsafe extern "C" fn write(fd: c_int, data: *const c_void, len: usize) -> isize {
    match file(fd) {
        Some(file) => write_file(&file, None, core::slice::from_raw_parts(data as *const u8, len)),
        None => fail_long(EBADF),
    }
}

#[no_mangle]
pub unsafe extern "C" fn pwrite64(fd: c_int, data: *const c_void, len: usize, offset: i64) -> isize {
    match (file(fd), u64::try_from(offset)) {
        (Some(file), Ok(offset)) => write_file(&file, Some(offset), core::slice::from_raw_parts(data as *const u8, len)),
        (None, _) => fail_long(EBADF),
        (_, Err(_)) => fail_long(EINVAL),
    }
}

use crate::syscall::IoVec;

#[no_mangle]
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

#[no_mangle]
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
    }
    total
}

fn node_len(node: &Node) -> u64 {
    match node {
        Node::Fixed(bytes) => bytes.len() as u64,
        Node::Ram(ram) => ram.bytes.lock().len() as u64,
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn lseek64(fd: c_int, offset: i64, whence: c_int) -> i64 {
    let Some(file) = file(fd) else { return fail_long(EBADF) as i64 };
    if !matches!(file.node, Node::Fixed(_) | Node::Ram(_) | Node::Null) {
        return fail_long(ESPIPE) as i64;
    }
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

#[no_mangle]
pub extern "C" fn ftruncate64(fd: c_int, len: i64) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    match (&file.node, usize::try_from(len)) {
        (Node::Ram(ram), Ok(len)) if file.flags() & O_ACCMODE != 0 => {
            ram.bytes.lock().resize(len, 0);
            ram.mark_written();
            0
        }
        _ => fail(EINVAL),
    }
}

/// Whether `fd` is a file whose bytes can be mapped.
pub(crate) fn is_file(fd: c_int) -> bool {
    file(fd).is_some_and(|file| matches!(file.node, Node::Fixed(_) | Node::Ram(_)))
}

/// Copies the file's bytes from `offset` into `out`; what lies past its end stays as it is.
pub(crate) fn read_at(fd: c_int, offset: u64, out: &mut [u8]) {
    if let Some(file) = file(fd) {
        match &file.node {
            Node::Fixed(bytes) => copy_out(bytes, offset, out),
            Node::Ram(ram) => copy_out(&ram.bytes.lock(), offset, out),
            _ => 0,
        };
    }
}

/// Descriptors that are always ready; everything else never is.
#[repr(C)]
pub struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

/// One pass over the descriptors: sets each `revents`, returns how many are ready, and the
/// socket of the first entry that waits on one (what a wait sleeps on).
unsafe fn poll_once(fds: *mut PollFd, count: usize) -> (c_int, Option<(u32, i16)>) {
    const POLLIN: i16 = 1;
    const POLLOUT: i16 = 4;
    const POLLNVAL: i16 = 0x20;
    let mut ready = 0;
    let mut sleep_on = None;
    for i in 0..count {
        let entry = &mut *fds.add(i);
        entry.revents = match file(entry.fd) {
            None if entry.fd >= 0 => POLLNVAL,
            None => 0,
            Some(file) => match &file.node {
                Node::Stdin | Node::Dir => 0,
                Node::Console { .. } => entry.events & POLLOUT,
                Node::Socket(handle) => {
                    let revents = crate::net_sock::poll_events(handle.0, entry.events);
                    if revents == 0 && sleep_on.is_none() {
                        sleep_on = Some((handle.0, entry.events));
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

/// Sockets are ready by what the network domain says; files always are; the input and
/// folders never are. With nothing ready and a socket among the descriptors, the wait sleeps
/// on that socket in slices, looking at all of them again after each.
#[no_mangle]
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
        match sleep_on {
            // Several sockets: a slice of 50 ms on the first, then all of them again.
            Some((id, events)) => {
                let slice = if count > 1 { if left_ms < 0 { 50 } else { left_ms.min(50) } } else { left_ms };
                crate::net_sock::wait(id, events, slice);
            }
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
    // A file's number is a hash of its path: stable, and never 0.
    let ino = path.iter().fold(0xCBF2_9CE4_8422_2325u64, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3)) | 1;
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

unsafe fn stat_path(dirfd: c_int, path: *const c_char, out: *mut Stat64) -> c_int {
    let path = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup(&path) {
        Some(Found::Dir) => fill_stat(out, &path, S_IFDIR, 0),
        Some(Found::Null) => fill_stat(out, &path, S_IFCHR, 0),
        Some(Found::Fixed(bytes)) => fill_stat(out, &path, S_IFREG_READ_ONLY, bytes.len() as u64),
        Some(Found::Stored(len)) if is_persistent(&path) => fill_stat_at(out, &path, S_IFREG, len as u64, boot_secs()),
        Some(Found::Stored(len)) => fill_stat(out, &path, S_IFREG_READ_ONLY, len as u64),
        Some(Found::Ram(file)) => fill_stat_at(out, &path, S_IFREG, file.bytes.lock().len() as u64, file.mtime()),
        None => fail(ENOENT),
    }
}

#[no_mangle]
pub unsafe extern "C" fn stat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out)
}

/// Nothing here is a link.
#[no_mangle]
pub unsafe extern "C" fn lstat64(path: *const c_char, out: *mut Stat64) -> c_int {
    stat_path(AT_FDCWD, path, out)
}

#[no_mangle]
pub unsafe extern "C" fn fstat64(fd: c_int, out: *mut Stat64) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    match &file.node {
        Node::Stdin | Node::Console { .. } | Node::Null => fill_stat(out, &file.path, S_IFCHR, 0),
        Node::Dir => fill_stat(out, &file.path, S_IFDIR, 0),
        Node::Fixed(bytes) => fill_stat(out, &file.path, S_IFREG_READ_ONLY, bytes.len() as u64),
        Node::Ram(ram) => fill_stat_at(out, &file.path, S_IFREG, ram.bytes.lock().len() as u64, ram.mtime()),
        Node::Socket(_) => fill_stat(out, &file.path, S_IFSOCK, 0),
    }
}

#[no_mangle]
pub unsafe extern "C" fn fstatat64(dirfd: c_int, path: *const c_char, out: *mut Stat64, flags: c_int) -> c_int {
    if flags & AT_EMPTY_PATH != 0 && cstr(path).is_empty() {
        return fstat64(dirfd, out);
    }
    stat_path(dirfd, path, out)
}

/// Not offered: the callers fall back to `stat64`, which says all there is to say.
#[no_mangle]
pub extern "C" fn statx(_dirfd: c_int, _path: *const c_char, _flags: c_int, _mask: u32, _out: *mut c_void) -> c_int {
    fail(ENOSYS)
}

#[no_mangle]
pub unsafe extern "C" fn access(path: *const c_char, _mode: c_int) -> c_int {
    match resolve(AT_FDCWD, path) {
        Ok(path) if lookup(&path).is_some() => 0,
        Ok(_) => fail(ENOENT),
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

/// The files the image writes are in RAM: the machine's memory is the file system's size.
#[no_mangle]
pub unsafe extern "C" fn statvfs(_path: *const c_char, out: *mut StatVfs) -> c_int {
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

#[no_mangle]
pub unsafe extern "C" fn getcwd(out: *mut c_char, cap: usize) -> *mut c_char {
    let cwd = FS.lock().cwd().to_vec();
    path_out(&cwd, out, if out.is_null() { usize::MAX } else { cap })
}

#[no_mangle]
pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    let path = match resolve(AT_FDCWD, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    match lookup(&path) {
        Some(Found::Dir) => {
            FS.lock().cwd = path;
            0
        }
        Some(_) => fail(ENOTDIR),
        None => fail(ENOENT),
    }
}

#[no_mangle]
pub unsafe extern "C" fn realpath(path: *const c_char, out: *mut c_char) -> *mut c_char {
    let resolved = match resolve(AT_FDCWD, path) {
        Ok(path) if lookup(&path).is_some() => path,
        Ok(_) => {
            set_errno(ENOENT);
            return core::ptr::null_mut();
        }
        Err(e) => {
            set_errno(e);
            return core::ptr::null_mut();
        }
    };
    path_out(&resolved, out, 4096)
}

/// Nothing here is a link.
#[no_mangle]
pub extern "C" fn readlink(_path: *const c_char, _out: *mut c_char, _cap: usize) -> isize {
    fail_long(EINVAL)
}

#[no_mangle]
pub extern "C" fn linkat(_old_dir: c_int, _old: *const c_char, _new_dir: c_int, _new: *const c_char, _flags: c_int) -> c_int {
    fail(EPERM)
}

#[no_mangle]
pub unsafe extern "C" fn mkdir(path: *const c_char, _mode: u32) -> c_int {
    let path = match resolve(AT_FDCWD, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    if lookup(&path).is_some() {
        return fail(EEXIST);
    }
    if std_relative(&path).is_some() {
        return fail(EROFS);
    }
    FS.lock().ram.insert(path, RamNode::Dir);
    0
}

unsafe fn remove(dirfd: c_int, path: *const c_char, folder: bool) -> c_int {
    let path = match resolve(dirfd, path) {
        Ok(path) => path,
        Err(e) => return fail(e),
    };
    let removed;
    {
        let mut fs = FS.lock();
        match fs.ram.get(&path) {
            Some(RamNode::File(_)) if folder => return fail(ENOTDIR),
            Some(RamNode::Dir) if !folder => return fail(EISDIR),
            Some(RamNode::Dir) if fs.ram_has_below(&path) => return fail(ENOTEMPTY),
            Some(_) => removed = fs.ram.remove(&path),
            None => removed = None,
        }
    }
    if is_persistent(&path) && !folder {
        // Below `/cache` the store's key goes too (a RAM-only file has none: no error).
        let stored = stored_len(&path).is_some();
        if stored {
            if let Err(e) = persist_delete(&path) {
                return fail(e);
            }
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

#[no_mangle]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    remove(AT_FDCWD, path, false)
}

#[no_mangle]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    remove(AT_FDCWD, path, true)
}

#[no_mangle]
pub unsafe extern "C" fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
    remove(dirfd, path, flags & AT_REMOVEDIR != 0)
}

/// Renames a file or a folder in RAM, with everything below it.
#[no_mangle]
pub unsafe extern "C" fn rename(old: *const c_char, new: *const c_char) -> c_int {
    let (old, new) = match (resolve(AT_FDCWD, old), resolve(AT_FDCWD, new)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(e), _) | (_, Err(e)) => return fail(e),
    };
    if std_relative(&new).is_some() {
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
                fs.ram.insert(to, child);
            }
        }
        replaced = fs.ram.insert(new, node);
    }
    drop(replaced);
    0
}

/// A rename from or to a path below `/cache`. A file's bytes go to the store under the new
/// name before the old key is deleted: a cut in between leaves both, never neither.
fn rename_persistent(old: &[u8], new: &[u8]) -> Result<(), i32> {
    if old == new {
        return if lookup(old).is_some() { Ok(()) } else { Err(ENOENT) };
    }
    if is_persistent(new) && new.len() > STORE_MAX_KEY_LEN {
        return Err(ENAMETOOLONG);
    }
    let in_ram = FS.lock().ram.get(old).map(|node| match node {
        RamNode::File(f) => Some(f.clone()),
        RamNode::Dir => None,
    });
    let file = match in_ram {
        Some(Some(file)) => file,
        Some(None) => {
            // A folder: one the image made, with nothing below it in the store.
            if is_persistent(old) && !stored_keys(&dir_prefix(old)).is_empty() {
                return Err(EXDEV);
            }
            let mut fs = FS.lock();
            if fs.ram.contains_key(new) {
                return Err(EEXIST);
            }
            let below = dir_prefix(old);
            let moved: Vec<Vec<u8>> = fs.ram.range::<[u8], _>((core::ops::Bound::Included(&below[..]), core::ops::Bound::Unbounded)).map(|(key, _)| key).take_while(|key| key.starts_with(&below)).cloned().collect();
            if moved.iter().any(|key| matches!(fs.ram.get(key), Some(RamNode::File(f)) if f.persist.load(Ordering::Relaxed))) {
                return Err(EXDEV);
            }
            let node = fs.ram.remove(old).expect("looked up above");
            for key in moved {
                if let Some(child) = fs.ram.remove(&key) {
                    let mut to = dir_prefix(new);
                    to.extend_from_slice(&key[below.len()..]);
                    fs.ram.insert(to, child);
                }
            }
            fs.ram.insert(new.to_vec(), node);
            return Ok(());
        }
        None if is_persistent(old) => match lookup(old) {
            Some(Found::Stored(_)) => RamFile::new(stored_value(old).ok_or(ENOENT)?, true, false),
            Some(Found::Dir) => return Err(EXDEV),
            Some(_) => return Err(EROFS),
            None => return Err(ENOENT),
        },
        None => return Err(if lookup(old).is_some() { EROFS } else { ENOENT }),
    };
    if matches!(lookup(new), Some(Found::Dir)) {
        return Err(EISDIR);
    }
    let old_stored = is_persistent(old) && stored_len(old).is_some();
    if is_persistent(new) {
        let bytes = file.bytes.lock().clone();
        persist_put(new, &bytes)?;
        file.persist.store(true, Ordering::Release);
        file.dirty.store(false, Ordering::Release);
    } else {
        file.persist.store(false, Ordering::Release);
    }
    let replaced = {
        let mut fs = FS.lock();
        fs.ram.remove(old);
        fs.ram.insert(new.to_vec(), RamNode::File(file))
    };
    drop(replaced);
    if old_stored {
        persist_delete(old)?;
    }
    Ok(())
}

fn fd_exists(fd: c_int) -> c_int {
    if file(fd).is_some() {
        0
    } else {
        fail(EBADF)
    }
}

/// Modes, times, locks and syncing: one user, one process, and RAM.
#[no_mangle]
pub unsafe extern "C" fn chmod(path: *const c_char, _mode: u32) -> c_int {
    access(path, 0)
}

#[no_mangle]
pub extern "C" fn fchmod(fd: c_int, _mode: u32) -> c_int {
    fd_exists(fd)
}

/// A `/cache` file takes the modification time it is given (a cache stamps the files it used);
/// other files keep theirs.
#[no_mangle]
pub unsafe extern "C" fn futimens(fd: c_int, times: *const c_void) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    if let Node::Ram(ram) = &file.node {
        if ram.persist.load(Ordering::Relaxed) {
            // (a null `times` and UTIME_NOW are now; UTIME_OMIT leaves the time as it is)
            let (sec, nsec) = if times.is_null() { (0, UTIME_NOW) } else { let t = times as *const [i64; 2]; ((*t.add(1))[0], (*t.add(1))[1]) };
            match nsec {
                UTIME_OMIT => {}
                UTIME_NOW => ram.mtime.store(wall_secs(), Ordering::Relaxed),
                _ if sec <= 0 => return fail(EINVAL),
                _ => ram.mtime.store(sec, Ordering::Relaxed),
            }
        }
    }
    0
}

/// A file below `/cache` is written back to the store; anything else is in RAM.
fn sync_fd(fd: c_int) -> c_int {
    let Some(file) = file(fd) else { return fail(EBADF) };
    match sync_persistent(&file, true) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub extern "C" fn fsync(fd: c_int) -> c_int {
    sync_fd(fd)
}

#[no_mangle]
pub extern "C" fn fdatasync(fd: c_int) -> c_int {
    sync_fd(fd)
}

#[no_mangle]
pub extern "C" fn flock(fd: c_int, _operation: c_int) -> c_int {
    fd_exists(fd)
}

/// The kernel has no copy between descriptors; the callers copy through a buffer instead.
#[no_mangle]
pub extern "C" fn copy_file_range(_fd_in: c_int, _off_in: *mut i64, _fd_out: c_int, _off_out: *mut i64, _len: usize, _flags: u32) -> isize {
    fail_long(ENOSYS)
}

#[no_mangle]
pub extern "C" fn sendfile64(_out: c_int, _in: c_int, _offset: *mut i64, _count: usize) -> isize {
    fail_long(ENOSYS)
}

#[no_mangle]
pub extern "C" fn splice(_fd_in: c_int, _off_in: *mut i64, _fd_out: c_int, _off_out: *mut i64, _len: usize, _flags: u32) -> isize {
    fail_long(ENOSYS)
}

/// C streams are not offered; the one caller treats a null stream as "no report".
#[no_mangle]
pub extern "C" fn fopen(_path: *const c_char, _mode: *const c_char) -> *mut c_void {
    set_errno(ENOSYS);
    core::ptr::null_mut()
}

#[no_mangle]
pub extern "C" fn fclose(_stream: *mut c_void) -> c_int {
    0
}

#[no_mangle]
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

/// A `DIR`.
pub struct DirStream {
    fd: c_int,
    entries: Vec<(Vec<u8>, u8)>,
    next: usize,
    entry: Dirent64,
}

fn open_stream(fd: c_int, path: &[u8]) -> *mut DirStream {
    match list_dir(path) {
        Some(entries) => Box::into_raw(Box::new(DirStream { fd, entries, next: 0, entry: Dirent64 { ino: 0, off: 0, reclen: 0, kind: 0, name: [0; 256] } })),
        None => {
            set_errno(ENOTDIR);
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut DirStream {
    let fd = open_path(AT_FDCWD, path, O_DIRECTORY);
    if fd < 0 {
        return core::ptr::null_mut();
    }
    fdopendir(fd)
}

#[no_mangle]
pub unsafe extern "C" fn fdopendir(fd: c_int) -> *mut DirStream {
    let Some(dir) = file(fd) else {
        set_errno(EBADF);
        return core::ptr::null_mut();
    };
    let stream = if matches!(dir.node, Node::Dir) {
        open_stream(fd, &dir.path)
    } else {
        set_errno(ENOTDIR);
        core::ptr::null_mut()
    };
    if stream.is_null() {
        let keep = *crate::__errno_location();
        close(fd);
        set_errno(keep);
    }
    stream
}

/// The next entry, or null at the end (with `errno` as it was).
#[no_mangle]
pub unsafe extern "C" fn readdir64(stream: *mut DirStream) -> *mut Dirent64 {
    let stream = &mut *stream;
    let Some((name, kind)) = stream.entries.get(stream.next) else { return core::ptr::null_mut() };
    stream.next += 1;
    let len = name.len().min(255);
    stream.entry.ino = stream.next as u64 + 1;
    stream.entry.off = stream.next as i64;
    stream.entry.reclen = core::mem::size_of::<Dirent64>() as u16;
    stream.entry.kind = *kind;
    stream.entry.name[..len].copy_from_slice(&name[..len]);
    stream.entry.name[len] = 0;
    &mut stream.entry
}

#[no_mangle]
pub unsafe extern "C" fn rewinddir(stream: *mut DirStream) {
    (*stream).next = 0;
}

#[no_mangle]
pub unsafe extern "C" fn dirfd(stream: *mut DirStream) -> c_int {
    (*stream).fd
}

#[no_mangle]
pub unsafe extern "C" fn closedir(stream: *mut DirStream) -> c_int {
    let stream = Box::from_raw(stream);
    close(stream.fd)
}
