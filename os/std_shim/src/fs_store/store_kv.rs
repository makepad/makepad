//! The store's keys: reads, writes, the key mirror and boot I/O counts.

use super::*;
use makepad_os_core::abi::{store_pool_namespace, StoreHold, PAL_POOL_ROOT};

/// Writes one byte of every page of a fresh (zero) buffer, so each page has its frame before
/// the kernel is handed the buffer.
pub(super) unsafe fn touch(buffer: *mut u8, len: usize) {
    let mut at = 0;
    while at < len {
        buffer.add(at).write_volatile(0);
        at += PAGE;
    }
}

/// Puts `bytes` in the store under `path` (one committed transaction).
pub(super) fn persist_put(path: &[u8], bytes: &[u8]) -> Result<(), i32> {
    persist_put_inner(path, bytes, None)
}

pub(super) fn persist_put_ident(path: &[u8], bytes: &[u8]) -> Result<u64, i32> {
    let mut ident = 0;
    persist_put_inner(path, bytes, Some(&mut ident))?;
    Ok(ident)
}

fn persist_put_inner(path: &[u8], bytes: &[u8], ident: Option<&mut u64>) -> Result<(), i32> {
    if path.len() > STORE_MAX_KEY_LEN {
        return Err(ENAMETOOLONG);
    }
    PERSIST_NS.settle(|key| key == path);
    let put = match ident {
        Some(out) => (pal().store_put_ident)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len(), out),
        None => (pal().store_put)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len()),
    };
    if put >= 0 {
        content_changed(path);
        return Ok(());
    }
    let raw = -put;
    let _ = writeln!(crate::Console, "[fs] store put {} ({} bytes) failed: errno {}", String::from_utf8_lossy(path), bytes.len(), raw);
    Err(persist_errno(raw))
}

fn persist_errno(raw: i32) -> i32 {
    match raw {
        // EACCES and EEXIST: a code pool's protected namespace refused the change.
        ENOSPC | ENOMEM | EINVAL | EFAULT | ENAMETOOLONG | EACCES | EEXIST => raw,
        _ => EIO,
    }
}

/// The caller's `len` bytes at `ptr`; none when `len` is 0 (where `ptr` may be null).
pub(super) unsafe fn caller_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 { &[] } else { core::slice::from_raw_parts(ptr, len) }
}

/// The namespaces of the code pools this image named through the PAL. The kernel protects each
/// until reboot, so a rename that would delete a key in one is refused before it writes.
pub(super) static POOL_NAMESPACES: Lock<Vec<Vec<u8>>> = Lock::new(Vec::new());

/// Notes the pool whose selector is at `selector_key`, before the kernel protects it.
pub(super) fn note_pool(selector_key: &[u8]) {
    let Ok(ns) = store_pool_namespace(selector_key) else { return };
    let mut pools = POOL_NAMESPACES.lock();
    if !pools.iter().any(|known| known == ns) { pools.push(ns.to_vec()); }
}

/// Whether `path` (with `tree`, also every key below it) touches a protected code pool.
pub(super) fn in_pool_namespace(path: &[u8], tree: bool) -> bool {
    if !tree && !path.starts_with(PAL_POOL_ROOT) { return false; }
    let below = tree.then(|| dir_prefix(path));
    POOL_NAMESPACES.lock().iter().any(|ns| path.starts_with(ns) || below.as_ref().is_some_and(|p| ns.starts_with(p)))
}

/// Ordinary writers may create a fresh key. A claim authorizes only the
/// publisher to replace bytes. A lookup miss alone is no proof of absence
/// because the directory lookup also treats store errors as misses.
pub(super) fn check_pool_write(path: &[u8], found: Option<&Found>, exclusive: bool) -> Result<(), i32> {
    if in_pool_namespace(path, false) && (found.is_some() || fs_store_lazy::stat_ident_result(path)?.is_some()) {
        return Err(if exclusive { EEXIST } else { EACCES });
    }
    Ok(())
}

/// Forgets RAM's copy of a store key a PAL call changed beneath the files.
pub(super) fn forget_stored_copy(key: &[u8]) {
    let mut fs = FS.lock();
    fs.ram.remove(key);
    fs.namespace_changed(key);
}

/// `KernelPalTable::store_hold` on a code pool.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_hold(kind: u32, pool: *const u8, pool_len: usize, key: *const u8, key_len: usize, out: *mut StoreHold) -> i32 {
    note_pool(caller_bytes(pool, pool_len));
    (pal().store_hold)(kind, pool, pool_len, key, key_len, out)
}

/// `KernelPalTable::store_release`.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_release(handle: u64) -> i32 {
    (pal().store_release)(handle)
}

/// `KernelPalTable::store_list_holds`: a pool's leases and claims, for its collector.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_list_holds(pool: *const u8, pool_len: usize, out: *mut u8, cap: usize) -> i64 {
    (pal().store_list_holds)(pool, pool_len, out, cap)
}

/// Creates a claimed pool file in one store transaction. A normal writable
/// open would copy the whole pack into RAM, clone it at fsync and retain the
/// RAM file in the namespace, hiding the store's read-only pager.
///
/// # Safety
/// Both input slices are valid for this call. The caller holds a claim on the
/// key until it publishes or abandons its staged generation.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_stage_immutable(key: *const u8, key_len: usize, bytes: *const u8, len: usize) -> i32 {
    // SAFETY: the caller keeps the two slices live throughout staging.
    let (key, bytes) = unsafe { (caller_bytes(key, key_len), caller_bytes(bytes, len)) };
    let names = match stage_guards(key) { Ok(names) => names, Err(e) => return -e };
    // Serialize only writers of this key across the store commit.
    let Some(_writing) = PERSIST_NS.begin_write(names, key) else { return -EAGAIN };
    WRITE_BACKS.note(len);
    if let Err(e) = persist_put(key, bytes) { return -e; }
    FS.lock().namespace_changed(key);
    0
}

/// What creating the claimed pool file `key` waits for and needs: a known pool's namespace, no
/// write-back of the key running, and neither a RAM file nor a stored value under it. Holds the
/// names until dropped.
fn stage_guards(key: &[u8]) -> Result<NamespaceGuard, i32> {
    if !in_pool_namespace(key, false) { return Err(EACCES); }
    let names = namespace(key)?.ok_or(EACCES)?;
    PERSIST_NS.settle(|other| other == key);
    if FS.lock().ram.contains_key(key) { return Err(EACCES); }
    match fs_store_lazy::stat_ident_result(key)? {
        None => Ok(names),
        Some(_) => Err(EEXIST),
    }
}

/// The key and length of each open `__mkp_store_stage_open` stream, by kernel handle: its close
/// takes the same guards as `__mkp_store_stage_immutable` before the key appears.
static STAGED: Lock<Vec<(u64, Vec<u8>, u64)>> = Lock::new(Vec::new());

/// `KernelPalTable::store_stage_open`: begins a claimed pool file streamed into the store a
/// chunk at a time, so no side holds it whole. -EEXIST when the key is present.
///
/// # Safety
/// The key is valid for this call and `out_handle` is writable.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_stage_open(key: *const u8, key_len: usize, total_len: u64, out_handle: *mut u64) -> i32 {
    // SAFETY: the caller keeps the key live for this call.
    let key = unsafe { caller_bytes(key, key_len) };
    if out_handle.is_null() { return -EFAULT; }
    let names = match stage_guards(key) { Ok(names) => names, Err(e) => return -e };
    let mut handle = 0;
    let opened = (pal().store_stage_open)(key.as_ptr(), key.len(), total_len, &mut handle);
    drop(names);
    if opened != 0 { return opened; }
    STAGED.lock().push((handle, key.to_vec(), total_len));
    // SAFETY: the caller passed a writable handle slot.
    unsafe { out_handle.write_unaligned(handle) };
    0
}

/// `KernelPalTable::store_stage_write`: the stream's next chunk.
///
/// # Safety
/// `data` is valid for `len` bytes for this call.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_stage_write(handle: u64, data: *const u8, len: usize) -> i32 {
    (pal().store_stage_write)(handle, data, len)
}

/// `KernelPalTable::store_stage_close`: always ends the stream. With `commit != 0` the key
/// appears in one commit once it passes the guards of `__mkp_store_stage_immutable` again.
///
/// # Safety
/// `out_ident` is null or writable.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_stage_close(handle: u64, commit: u32, out_ident: *mut u64) -> i32 {
    let staged = {
        let mut staged = STAGED.lock();
        staged.iter().position(|(h, ..)| *h == handle).map(|i| staged.swap_remove(i))
    };
    let Some((_, key, len)) = staged else { return -EBADF };
    if commit == 0 { return (pal().store_stage_close)(handle, 0, core::ptr::null_mut()); }
    let writing = stage_guards(&key).and_then(|names| PERSIST_NS.begin_write(names, &key).ok_or(EAGAIN));
    let _writing = match writing {
        Ok(writing) => writing,
        Err(e) => {
            (pal().store_stage_close)(handle, 0, core::ptr::null_mut());
            return -e;
        }
    };
    WRITE_BACKS.note(usize::try_from(len).unwrap_or(usize::MAX));
    let closed = (pal().store_stage_close)(handle, 1, out_ident);
    if closed == 0 {
        if source_path(&key) { source_changed(); }
        FS.lock().namespace_changed(&key);
    }
    closed
}

/// `KernelPalTable::store_collect_delete`; a deleted key leaves RAM too.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_collect_delete(handle: u64, key: *const u8, key_len: usize) -> i32 {
    let deleted = (pal().store_collect_delete)(handle, key, key_len);
    if deleted == 0 { forget_stored_copy(caller_bytes(key, key_len)); }
    deleted
}

/// Deletes the store's key `path`; one that is not there is no error.
pub(super) fn persist_delete(path: &[u8]) -> Result<(), i32> {
    PERSIST_NS.settle(|key| key == path);
    let deleted = (pal().store_delete)(path.as_ptr(), path.len());
    if deleted < 0 && -deleted != ENOENT {
        let raw = -deleted;
        let _ = writeln!(crate::Console, "[fs] store delete {} failed: errno {}", String::from_utf8_lossy(path), raw);
        Err(persist_errno(raw))
    } else {
        if deleted >= 0 { content_changed(path); }
        Ok(())
    }
}

/// The byte length of the store's value under `key`.
pub(super) fn stored_len(key: &[u8]) -> Option<usize> {
    usize::try_from((pal().store_get)(key.as_ptr(), key.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0)).ok()
}

pub(super) struct IoCount {
    pub(super) calls: AtomicU64,
    pub(super) bytes: AtomicU64,
}

impl IoCount {
    pub(super) const fn new() -> Self { Self { calls: AtomicU64::new(0), bytes: AtomicU64::new(0) } }

    pub(super) fn note(&self, bytes: usize) -> bool {
        if IO_MAIN.load(Ordering::Relaxed) == IO_INACTIVE { return false; }
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        true
    }
}

pub(super) struct StoreReads {
    pub(super) io: IoCount,
    pub(super) ns: AtomicU64,
}

const IO_CLASSES: [&str; 3] = ["code", "codedb", "other"];
static STORED_READS: [[StoreReads; 2]; IO_CLASSES.len()] =
    [const { [const { StoreReads { io: IoCount::new(), ns: AtomicU64::new(0) } }; 2] }; IO_CLASSES.len()];
const IO_INACTIVE: u64 = u64::MAX;
static IO_MAIN: AtomicU64 = AtomicU64::new(IO_INACTIVE);
pub(super) static WRITABLE_OPEN_COPIES: IoCount = IoCount::new();
pub(super) static WRITE_BACKS: IoCount = IoCount::new();
pub(super) static FALLBACK_MMAP_COPIES: IoCount = IoCount::new();
pub(super) static POOLED_MMAP_READS: IoCount = IoCount::new();
/// What `fallback_mmap_copies` copied: the node a mapping could not map in place.
const COPIED_NODES: [&str; 6] = ["lazy", "snapshot", "ram", "git", "bundle", "other"];
pub(super) static FALLBACK_MMAP_NODES: [IoCount; COPIED_NODES.len()] = [const { IoCount::new() }; COPIED_NODES.len()];
/// Read-only store opens the PAL refused a snapshot handle, read whole instead.
pub(super) static LAZY_OPEN_FALLBACKS: IoCount = IoCount::new();

/// The boot coordinator is the foreground reader until it hands off to app-main.
pub fn set_boot_io_main() { IO_MAIN.store((pal().thread_current)(), Ordering::Relaxed); }

pub fn end_boot_io_prof() { IO_MAIN.store(IO_INACTIVE, Ordering::Relaxed); }

pub(crate) fn note_fallback_mmap_copy(file: &OpenFile, bytes: usize) {
    let node = match file.node {
        Node::StoredLazy(_) => 0,
        Node::StoredSnapshot(_) => 1,
        Node::Ram(_) => 2,
        Node::GitBlob(_) => 3,
        Node::Fixed(_) => 4,
        _ => 5,
    };
    if FALLBACK_MMAP_COPIES.note(bytes) { FALLBACK_MMAP_NODES[node].note(bytes); }
}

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
                       ("pooled_mmap_reads", &POOLED_MMAP_READS), ("fallback_mmap_copies", &FALLBACK_MMAP_COPIES)] {
        let _ = write!(line, " {name}={}/{}B", count(&io.calls), count(&io.bytes));
    }
    for (i, (name, io)) in COPIED_NODES.iter().zip(&FALLBACK_MMAP_NODES).enumerate() {
        let _ = write!(line, "{}{name}:{}/{}B", if i == 0 { " fallback_mmap_from=" } else { "," }, count(&io.calls), count(&io.bytes));
    }
    let _ = write!(line, " lazy_open_fallbacks={}/{}B", count(&LAZY_OPEN_FALLBACKS.calls), count(&LAZY_OPEN_FALLBACKS.bytes));
    line
}

fn io_class(key: &[u8]) -> usize {
    if key.starts_with(b"/cache/code/") || key.starts_with(b"/cache/release/") { 0 }
    else if key.starts_with(b"/cache/codedb/") { 1 }
    else { 2 }
}

pub(super) fn stored_value(key: &[u8]) -> Option<Vec<u8>> {
    let main = IO_MAIN.load(Ordering::Relaxed);
    let profile = (main != IO_INACTIVE).then(|| {
        let other = (pal().thread_current)() != main;
        (&STORED_READS[io_class(key)][usize::from(other)], (pal().monotonic_ns)())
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
pub(super) fn stored_keys(prefix: &[u8]) -> Vec<Vec<u8>> {
    try_stored_keys(prefix).unwrap_or_default()
}

pub(super) fn try_stored_keys(prefix: &[u8]) -> Option<Vec<Vec<u8>>> {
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

pub(super) struct KeyMirror {
    pub(super) seq: u64,
    pub(super) keys: BTreeSet<Vec<u8>>,
    // On a list error this caller falls back to individual probes. Only complete
    // snapshots are shared with other readers.
    pub(super) complete: bool,
    /// Taken while the source edits were hidden: it has none of them.
    pub(super) hidden: bool,
}

impl KeyMirror {
    pub(super) fn has(&self, key: &[u8]) -> bool {
        if self.complete { self.keys.contains(key) } else { !hidden_edit(key) && stored_len(key).is_some() }
    }

    pub(super) fn below<'a>(&'a self, prefix: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        use core::ops::Bound::{Included, Unbounded};
        self.keys.range::<[u8], _>((Included(prefix), Unbounded))
            .map(Vec::as_slice).take_while(move |key| key.starts_with(prefix))
    }

    pub(super) fn has_below(&self, prefix: &[u8]) -> bool {
        if self.complete { return self.below(prefix).next().is_some(); }
        if hidden_edit(prefix) { return false; }
        (pal().store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::<u8>::dangling().as_ptr(), 0) > 0
    }
}

/// Both mirrored prefixes are sources, so commits of other keys keep the snapshot.
pub(super) static MIRROR: FutexRwLock<Option<Arc<KeyMirror>>> = FutexRwLock::new(None);

pub(super) fn mirror() -> Arc<KeyMirror> {
    loop {
        let (seq, hidden) = {
            let current = MIRROR.read();
            let seq = (pal().store_source_seq)();
            let hidden = source_edits_hidden();
            if let Some(m) = current.as_ref().filter(|m| m.seq == seq && m.hidden == hidden) { return m.clone(); }
            (seq, hidden)
        };
        let overlay = try_stored_keys(b"/overlay/");
        let src = try_stored_keys(b"/src/");
        let (keys, complete) = match (overlay, src) {
            (Some(overlay), Some(src)) => (overlay.into_iter().filter(|key| !(hidden && edit_key(key))).chain(src).collect(), true),
            _ => (BTreeSet::new(), false),
        };
        let snapshot = Arc::new(KeyMirror { seq, keys, complete, hidden });
        let mut current = MIRROR.write();
        if (pal().store_source_seq)() != seq || source_edits_hidden() != hidden { continue; }
        if let Some(m) = current.as_ref().filter(|m| m.seq == seq && m.hidden == hidden) { return m.clone(); }
        // A transient list failure must not cache a negative result until the next commit.
        if complete {
            let old = current.replace(snapshot.clone());
            drop(current);
            drop(old);
        }
        return snapshot;
    }
}

pub(super) fn visit_stored_keys(m: Option<&KeyMirror>, prefix: &[u8], mut visit: impl FnMut(&[u8])) {
    if let Some(m) = m.filter(|m| m.complete) {
        m.below(prefix).for_each(visit);
    } else {
        for key in stored_keys(prefix) { if !hidden_edit(&key) { visit(&key); } }
    }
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

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    #[test]
    fn boot_reads_are_grouped_by_store_prefix() {
        assert_eq!(IO_CLASSES[io_class(b"/cache/code/selector.bin")], "code");
        assert_eq!(IO_CLASSES[io_class(b"/cache/code/packs/example.pack")], "code");
        assert_eq!(IO_CLASSES[io_class(b"/cache/release/example.v3")], "code");
        assert_eq!(IO_CLASSES[io_class(b"/cache/codedb/example/root")], "codedb");
        assert_eq!(IO_CLASSES[io_class(b"/cache/codedb-extra/root")], "other");
        assert_eq!(IO_CLASSES[io_class(b"/src/cache/code/selector.bin")], "other");
    }

    #[test]
    fn mirror_survives_commits_that_change_no_source() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        persist_put(b"/overlay/src/a.rs", b"one").unwrap();
        let first = mirror();
        let lists = test_env::store_counts().lists;
        let seq = (pal().store_seq)();
        persist_put(b"/cache/index", b"x").unwrap();
        test_env::with_store(|s| s.put_kv(crate::fs_store::tests::home("note").as_bytes(), b"y").unwrap());
        persist_delete(b"/cache/index").unwrap();
        assert!((pal().store_seq)() >= seq + 3);
        assert!(Arc::ptr_eq(&mirror(), &first));
        assert_eq!(test_env::store_counts().lists, lists, "no prefix is listed again");
        persist_put(b"/src/b.rs", b"two").unwrap();
        let next = mirror();
        assert!(next.seq > first.seq && next.has(b"/src/b.rs") && next.has(b"/overlay/src/a.rs"));
    }
}
