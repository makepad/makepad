//! The interners' hash index (types, lists, regions, solver inputs and results): open
//! addressing with linear probing over a power-of-two table of slots, 0 being empty. Lookups
//! read it without locks; claims and growth hold its lock. It doubles when a claim would make
//! it more than 3/4 full, so its size follows the number of entries: a small app's few 10^5
//! types take a table of a few MB, a check of a large app's dependencies (~10^7 types) a
//! proportionally larger one. A replaced table stays allocated until the interner is dropped or
//! mutably borrowed, since a lookup may still be probing it; every replaced table together is
//! smaller than the current one. A large one's pages go back to the OS as it is replaced
//! (`discard`): a probe still in it reads each slot as it was or as empty, and whoever misses
//! asks again under the lock, where the current table answers. A snapshot read off the lock
//! pins its table (`pin`): nothing is given back while one is held.
use relax_session::sync::{Mutex, MutexGuard};
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

/// A slot: a nonzero value names an entry (how is the interner's business).
pub(crate) trait Slot: Copy + Eq + 'static {
    type Atomic: Send + Sync;
    const EMPTY: Self;
    fn atomic(v: Self) -> Self::Atomic;
    fn load(a: &Self::Atomic) -> Self;
    fn store(a: &Self::Atomic, v: Self);
}
impl Slot for u32 {
    type Atomic = AtomicU32;
    const EMPTY: Self = 0;
    fn atomic(v: Self) -> AtomicU32 { AtomicU32::new(v) }
    // Acquire: a slot is stored (Release) after the entry it names is complete
    #[inline(always)]
    fn load(a: &AtomicU32) -> Self { a.load(Ordering::Acquire) }
    fn store(a: &AtomicU32, v: Self) { a.store(v, Ordering::Release) }
}
impl Slot for u64 {
    type Atomic = AtomicU64;
    const EMPTY: Self = 0;
    fn atomic(v: Self) -> AtomicU64 { AtomicU64::new(v) }
    #[inline(always)]
    fn load(a: &AtomicU64) -> Self { a.load(Ordering::Acquire) }
    fn store(a: &AtomicU64, v: Self) { a.store(v, Ordering::Release) }
}

/// The first table's size (log2).
const MIN_BITS: u32 = 10;

pub(crate) struct Table<S: Slot> {
    bits: u32,
    slots: Box<[S::Atomic]>,
}

impl<S: Slot> Table<S> {
    fn new(bits: u32) -> Box<Self> {
        Box::new(Table { bits, slots: (0..1usize << bits).map(|_| S::atomic(S::EMPTY)).collect() })
    }

    /// Where the probe for hash `h` starts: its high bits.
    #[inline(always)]
    fn home(&self, h: u32) -> usize {
        (h >> (32 - self.bits)) as usize
    }

    /// Stores `s` in the first empty slot from `h`'s home (the caller holds the lock).
    fn put(&self, h: u32, s: S) {
        let mask = self.slots.len() - 1;
        let mut i = self.home(h);
        while S::load(&self.slots[i]) != S::EMPTY {
            i = (i + 1) & mask;
        }
        S::store(&self.slots[i], s);
    }

    /// The slots as they are, `keep` deciding which stay (the others read as empty). `stop` is
    /// asked every 64Ki slots (None: it said yes): a large app's table has millions, and a mid-run
    /// image is taken on the owner thread, which must give way to a waiting request.
    pub(crate) fn snapshot(&self, keep: impl Fn(S) -> bool, stop: &dyn Fn() -> bool) -> Option<Vec<S>> {
        let mut out = Vec::with_capacity(self.slots.len());
        for part in self.slots.chunks(1 << 16) {
            if stop() { return None; }
            out.extend(part.iter().map(|a| S::load(a)).map(|s| if s != S::EMPTY && keep(s) { s } else { S::EMPTY }));
        }
        Some(out)
    }

    /// The whole pages inside the slots of a table large enough to give back.
    fn whole_pages(&self) -> Option<(*mut u8, usize)> {
        let bytes = std::mem::size_of_val(&*self.slots);
        if bytes < DISCARD_MIN { return None; }
        let start = self.slots.as_ptr() as usize;
        let (lo, hi) = (start.next_multiple_of(pages::ALIGN), (start + bytes) & !(pages::ALIGN - 1));
        // (the slots are atomics: shared references may write them)
        (hi > lo).then(|| (lo as *mut u8, hi - lo))
    }

    /// The filled slots.
    pub(crate) fn filled(&self) -> impl Iterator<Item = S> + '_ {
        self.slots.iter().map(|a| S::load(a)).filter(|&s| s != S::EMPTY)
    }
}

/// What the lock guards: the entry count (the load), the replaced tables and the pins.
pub(crate) struct Claims<S: Slot> {
    count: usize,
    retired: Vec<Retired<S>>,
    pins: usize,
}

/// A replaced table, and the bytes of it given back to the OS.
struct Retired<S: Slot> {
    table: Box<Table<S>>,
    discarded: usize,
}

impl<S: Slot> Drop for Retired<S> {
    fn drop(&mut self) {
        if self.discarded > 0 { if let Some((at, len)) = self.table.whole_pages() { pages::reuse(at, len); } }
    }
}

/// A table below this keeps its pages: little to gain.
const DISCARD_MIN: usize = if cfg!(test) { 1 << 18 } else { 1 << 20 };

/// The pages of a replaced table, given back and taken again. The range holds slots only: whole
/// pages inside the table's allocation.
mod pages {
    /// Aligned to this, a range is whole pages on every target (4, 16 and 64 KB pages).
    pub(super) const ALIGN: usize = 1 << 16;
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    extern "C" { fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: i32) -> i32; }
    /// The pages' contents are dropped (a later read sees them as they were or zero). False:
    /// kept as they are.
    pub(super) fn discard(at: *mut u8, len: usize) -> bool {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        { const MADV_DONTNEED: i32 = 4; return unsafe { madvise(at.cast(), len, MADV_DONTNEED) } == 0; }
        #[cfg(target_vendor = "apple")]
        { const MADV_FREE_REUSABLE: i32 = 7; return unsafe { madvise(at.cast(), len, MADV_FREE_REUSABLE) } == 0; }
        #[allow(unreachable_code)]
        { let _ = (at, len); false }
    }
    /// Before discarded pages go back to the allocator (Apple's accounting pairs the two).
    pub(super) fn reuse(at: *mut u8, len: usize) {
        #[cfg(target_vendor = "apple")]
        { const MADV_FREE_REUSE: i32 = 8; unsafe { madvise(at.cast(), len, MADV_FREE_REUSE) }; }
        let _ = (at, len);
    }
}

/// A table held for a read off the lock (`Index::pin`).
pub(crate) struct Pinned<'a, S: Slot> {
    index: &'a Index<S>,
    table: &'a Table<S>,
}
impl<S: Slot> std::ops::Deref for Pinned<'_, S> {
    type Target = Table<S>;
    fn deref(&self) -> &Table<S> { self.table }
}
impl<S: Slot> Drop for Pinned<'_, S> {
    fn drop(&mut self) {
        let mut g = self.index.lock();
        g.pins -= 1;
        if g.pins == 0 { g.discard_retired(); }
    }
}

impl<S: Slot> Claims<S> {
    fn discard_retired(&mut self) {
        for r in self.retired.iter_mut().filter(|r| r.discarded == 0) {
            if let Some((at, len)) = r.table.whole_pages() { if pages::discard(at, len) { r.discarded = len; } }
        }
    }
}

pub(crate) struct Index<S: Slot> {
    table: AtomicPtr<Table<S>>,
    lock: Mutex<Claims<S>>,
}

impl<S: Slot> Drop for Index<S> {
    fn drop(&mut self) {
        drop(unsafe { Box::from_raw(*self.table.get_mut()) });
    }
}

impl<S: Slot> Index<S> {
    pub(crate) fn new() -> Self {
        Self::of(Table::new(MIN_BITS), 0)
    }

    fn of(t: Box<Table<S>>, count: usize) -> Self {
        Index { table: AtomicPtr::new(Box::into_raw(t)), lock: Mutex::new(Claims { count, retired: Vec::new(), pins: 0 }) }
    }

    /// The current table. It lives while `self` is shared (a replaced one is retired, not freed;
    /// off the lock its slots may read as empty once it is replaced: `pin` for a whole read).
    #[inline(always)]
    pub(crate) fn table(&self) -> &Table<S> {
        // Acquire: a table is complete before its pointer is published
        unsafe { &*self.table.load(Ordering::Acquire) }
    }

    /// The first slot from `h`'s home that `hit` accepts, before an empty one.
    #[inline]
    pub(crate) fn find(&self, h: u32, mut hit: impl FnMut(S) -> bool) -> Option<S> {
        let t = self.table();
        let mask = t.slots.len() - 1;
        let mut i = t.home(h);
        loop {
            let s = S::load(unsafe { t.slots.get_unchecked(i) });
            if s == S::EMPTY {
                return None;
            }
            if hit(s) {
                return Some(s);
            }
            i = (i + 1) & mask;
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Claims<S>> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `with` under the lock and the table current then, whose slots stay as they are while the
    /// guard lives, whatever grows meanwhile.
    pub(crate) fn pin<R>(&self, with: impl FnOnce() -> R) -> (R, Pinned<'_, S>) {
        let mut g = self.lock();
        let r = with();
        g.pins += 1;
        (r, Pinned { index: self, table: self.table() })
    }

    /// Claims a slot for `s` (hash `h`), the caller holding the lock (`g`). When that would make
    /// the table more than 3/4 full, the table doubles instead: `all` yields every (hash, slot)
    /// the doubled table holds, `s` included.
    pub(crate) fn claim<I: Iterator<Item = (u32, S)>>(&self, g: &mut Claims<S>, h: u32, s: S, all: impl FnOnce() -> I) {
        g.count += 1;
        let t = self.table();
        if g.count <= (t.slots.len() >> 2) * 3 {
            t.put(h, s);
            return;
        }
        let new = Table::new(t.bits + 1);
        for (h, s) in all() {
            new.put(h, s);
        }
        let old = self.table.swap(Box::into_raw(new), Ordering::AcqRel);
        g.retired.push(Retired { table: unsafe { Box::from_raw(old) }, discarded: 0 });
        if g.pins == 0 { g.discard_retired(); }
    }

    /// Entries claimed.
    pub(crate) fn count(&self) -> usize {
        self.lock().count
    }

    /// Bytes held: the current table, and what the replaced ones keep.
    pub(crate) fn bytes(&self) -> usize {
        let g = self.lock();
        let size = |t: &Table<S>| t.slots.len() * std::mem::size_of::<S>();
        size(self.table()) + g.retired.iter().map(|r| size(&r.table) - r.discarded).sum::<usize>()
    }

    /// Frees the replaced tables (no lookup can be probing them: `self` is not shared).
    pub(crate) fn free_retired(&mut self) {
        self.lock.get_mut().unwrap_or_else(|e| e.into_inner()).retired.clear();
    }

    /// A table from an image's slots (`ok` checks each nonzero slot); None: not a table.
    pub(crate) fn restored(slots: &[S], ok: impl Fn(S) -> bool) -> Option<Self> {
        let bits = slots.len().trailing_zeros();
        if !slots.len().is_power_of_two() || bits < MIN_BITS || bits > 31 {
            return None;
        }
        let mut count = 0;
        for &s in slots {
            if s != S::EMPTY {
                if !ok(s) {
                    return None;
                }
                count += 1;
            }
        }
        Some(Self::of(Box::new(Table { bits, slots: slots.iter().map(|&s| S::atomic(s)).collect() }), count))
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot naming entry `i`, and its hash.
    fn entry(i: u32) -> (u32, u32) { (i.wrapping_mul(0x9E37_79B1), i + 1) }

    fn add(t: &Index<u32>, i: u32) {
        let (h, s) = entry(i);
        let mut g = t.lock();
        t.claim(&mut g, h, s, || (0..=i).map(entry));
    }

    /// An interner's lookup: off the lock, and again under it after a miss.
    fn found(t: &Index<u32>, i: u32) -> bool {
        let (h, s) = entry(i);
        t.find(h, |x| x == s).is_some() || { let _g = t.lock(); t.find(h, |x| x == s).is_some() }
    }

    /// Large replaced tables give their pages back as the index grows, while lookups run: every
    /// entry stays found, a pinned table reads whole until its pin drops, and the bytes held
    /// follow.
    #[test]
    fn replaced_tables_are_given_back_and_every_entry_stays_found() {
        const N: u32 = 400_000;
        let t: Index<u32> = Index::new();
        let size = |t: &Index<u32>| t.table().slots.len() * 4;
        // (the table of 2^17 slots, 512 KB: large enough in a test to be given back)
        for i in 0..60_000 { add(&t, i); }
        let (_, pinned) = t.pin(|| ());
        let held = pinned.snapshot(|_| true, &|| false).unwrap();
        let published = std::sync::atomic::AtomicU32::new(60_000);
        std::thread::scope(|s| {
            let (t, published) = (&t, &published);
            let readers: Vec<_> = (0..3u32).map(|r| s.spawn(move || {
                let mut k = r;
                loop {
                    let n = published.load(Ordering::Acquire);
                    k = k.wrapping_mul(48_271).wrapping_add(r + 1);
                    assert!(found(t, k % n), "an entry claimed is found: {} of {n}", k % n);
                    if n == N { break; }
                }
            })).collect();
            for i in 60_000..N { add(t, i); published.store(i + 1, Ordering::Release); }
            for r in readers { r.join().unwrap(); }
        });
        let after = pinned.snapshot(|_| true, &|| false).unwrap();
        assert!(held.iter().zip(&after).all(|(a, b)| *a == 0 || a == b), "a pinned table keeps every slot it had");
        let kept = t.bytes();
        drop(pinned);
        let given = t.bytes();
        if cfg!(any(target_os = "linux", target_vendor = "apple")) {
            assert!(given < kept && given - size(&t) < size(&t) / 2, "the replaced tables were given back: {kept} then {given} of a {} B table", size(&t));
        }
        for i in 0..N { assert!(found(&t, i), "{i}"); }
    }
}
