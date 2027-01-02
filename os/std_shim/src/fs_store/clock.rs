//! File times, the source generation and the fence a producer holds against it.

use super::*;
use makepad_os_core::abi::{
    StorePublishResult, PAL_NO_SOURCE_FENCE, PAL_SELECTOR_LEN, STORE_PUBLISH_COMMITTED, STORE_PUBLISH_INDETERMINATE, STORE_PUBLISH_MISMATCH,
};

/// Timestamp of unchanged files supplied by the image.
pub(super) const FILE_TIME: i64 = 1_767_225_600;
/// `futimens`' "now" and "leave it" times.
pub(super) const UTIME_NOW: i64 = (1 << 30) - 1;
pub(super) const UTIME_OMIT: i64 = (1 << 30) - 2;
/// The wall clock's second at the first look at a `/cache` file's time (0: not yet).
pub(super) static BOOT_SECS: AtomicI64 = AtomicI64::new(0);

/// The wall clock's second.
fn wall_secs() -> i64 {
    (pal().wall_clock_secs)() as i64
}

/// The time a `/cache` file shows that was neither written nor stamped this boot: the store keeps
/// no file times, so it counts as used when the machine started. (A cache's rule that drops what
/// no run used for days then sees only this boot's age; its rule for a full volume still holds.)
pub(super) fn boot_secs() -> i64 {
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
pub(super) const PAGE: usize = 4096;
pub(super) const NS_PER_SEC: i64 = 1_000_000_000;
static RAM_MTIME_SEQ: AtomicU64 = AtomicU64::new(1);
static SOURCE_OVERLAY_GEN: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_ram_mtime() -> i64 {
    let wall = (pal().wall_clock_ns)();
    let now = if wall == 0 { (pal().monotonic_ns)() } else { wall };
    let prev = RAM_MTIME_SEQ.try_update(Ordering::Relaxed, Ordering::Relaxed,
        |v| Some(now.max(v + 1))).unwrap();
    now.max(prev + 1) as i64
}

pub fn source_overlay_gen() -> u64 { SOURCE_OVERLAY_GEN.load(Ordering::Acquire) }

#[derive(Clone, Copy)]
pub(super) struct RenameFence {
    pub(super) tid: u64,
    pub(super) versions: (u64, u64),
    pub(super) destination_prefix: &'static [u8],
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

pub(super) fn check_rename_fence(new: &[u8]) -> Result<(), i32> {
    let tid = (pal().thread_current)();
    let active = RENAME_FENCES.lock();
    let stale = active.iter().any(|f| {
        f.tid == tid
            && new.starts_with(f.destination_prefix)
            && ((pal().store_source_seq)(), source_overlay_gen()) != f.versions
    });
    if stale { Err(EAGAIN) } else { Ok(()) }
}

/// `KernelPalTable::store_compare_publish` on a code pool, fenced on the sources its producer
/// pinned: `source_seq` and `overlay_gen` are the `store_source_seq` and `source_overlay_gen` it
/// read together (`PAL_NO_SOURCE_FENCE`: no fence). A source edit since, stored or still in RAM,
/// is a mismatch. A write that began leaves no RAM copy of the selector.
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn __mkp_store_compare_publish(key: *const u8, key_len: usize, expected: *const u8, candidate: *const u8,
    source_seq: u64, overlay_gen: u64, out: *mut StorePublishResult) -> i32 {
    let name = caller_bytes(key, key_len);
    note_pool(name);
    if source_seq != PAL_NO_SOURCE_FENCE && overlay_gen != source_overlay_gen() {
        if !out.is_null() {
            let mut found = StorePublishResult { store_seq: (pal().store_seq)(), source_seq: (pal().store_source_seq)(), ..StorePublishResult::ZERO };
            if (pal().store_get)(key, key_len, found.observed.as_mut_ptr(), PAL_SELECTOR_LEN) == PAL_SELECTOR_LEN as i64 {
                found.observed_len = PAL_SELECTOR_LEN as u32;
            }
            out.write_unaligned(found);
        }
        return STORE_PUBLISH_MISMATCH;
    }
    let status = (pal().store_compare_publish)(key, key_len, expected, candidate, source_seq, out);
    if matches!(status, STORE_PUBLISH_COMMITTED | STORE_PUBLISH_INDETERMINATE) { forget_stored_copy(name); }
    status
}

/// Trees whose RAM writes advance `source_overlay_gen` as well as being
/// covered by the store's source generation.
pub const SOURCE_ROOTS: [&str; 3] = ["/src", "/std", "/overlay"];

pub(super) fn source_path(path: &[u8]) -> bool {
    SOURCE_ROOTS.iter().any(|root| {
        let root = root.as_bytes();
        path == root || path.strip_prefix(root).is_some_and(|tail| tail.starts_with(b"/"))
    })
}

pub(super) fn source_changed() { SOURCE_OVERLAY_GEN.fetch_add(1, Ordering::Release); }

static TIME_ZONE_GEN: AtomicU64 = AtomicU64::new(1);

/// Advances with each change to the time zone file made through this layer.
pub fn time_zone_gen() -> u64 { TIME_ZONE_GEN.load(Ordering::Acquire) }

/// Notes that what `path` names has changed, for those who cache what they read from it.
pub(super) fn content_changed(path: &[u8]) {
    if source_path(path) { source_changed(); }
    if path == TIME_ZONE_PATH.as_bytes() { TIME_ZONE_GEN.fetch_add(1, Ordering::Release); }
}
