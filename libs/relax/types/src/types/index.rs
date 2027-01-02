//! The interners' hash index (types, lists, regions, solver inputs and results): open
//! addressing with linear probing over a power-of-two table of slots, 0 being empty. Lookups
//! read it without locks; claims and growth hold its lock. It doubles when a claim would make
//! it more than 5/8 full (linear probes lengthen steeply past that), so its size follows the number of entries: a small app's few 10^5
//! types take a table of a few MB, a check of a large app's dependencies (~10^7 types) a
//! proportionally larger one. A replaced table stays allocated until the interner is dropped or
//! mutably borrowed, since a lookup may still be probing it; every replaced table together is
//! smaller than the current one. A large one's pages go back to the OS as it is replaced
//! (`discard`): a probe still in it reads each slot as it was or as empty, and whoever misses
//! asks again under the lock, where the current table answers. A snapshot read off the lock
//! pins its table (`pin`): nothing is given back while one is held.
use relax_session::sync::{Mutex, MutexGuard};
use std::sync::atomic::{fence, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use crate::CachePadded;

/// A slot: a nonzero value names an entry (how is the interner's business).
pub(crate) trait Slot: Copy + Eq + 'static {
    type Atomic: Send + Sync;
    const EMPTY: Self;
    fn atomic(v: Self) -> Self::Atomic;
    /// Acquire: what the slot names is complete.
    fn load(a: &Self::Atomic) -> Self;
    /// The slot's value alone: an Acquire fence goes before reading what it names.
    fn load_relaxed(a: &Self::Atomic) -> Self;
    fn store(a: &Self::Atomic, v: Self);
}
impl Slot for u32 {
    type Atomic = AtomicU32;
    const EMPTY: Self = 0;
    fn atomic(v: Self) -> AtomicU32 { AtomicU32::new(v) }
    // Acquire: a slot is stored (Release) after the entry it names is complete
    #[inline(always)]
    fn load(a: &AtomicU32) -> Self { a.load(Ordering::Acquire) }
    #[inline(always)]
    fn load_relaxed(a: &AtomicU32) -> Self { a.load(Ordering::Relaxed) }
    fn store(a: &AtomicU32, v: Self) { a.store(v, Ordering::Release) }
}
impl Slot for u64 {
    type Atomic = AtomicU64;
    const EMPTY: Self = 0;
    fn atomic(v: Self) -> AtomicU64 { AtomicU64::new(v) }
    #[inline(always)]
    fn load(a: &AtomicU64) -> Self { a.load(Ordering::Acquire) }
    #[inline(always)]
    fn load_relaxed(a: &AtomicU64) -> Self { a.load(Ordering::Relaxed) }
    fn store(a: &AtomicU64, v: Self) { a.store(v, Ordering::Release) }
}

/// The first table's size (log2).
const MIN_BITS: u32 = 10;

pub(crate) struct Table<S: Slot> {
    bits: u32,
    slots: Box<[S::Atomic]>,
    /// a mapped index's delta: the hash each slot was claimed under (else empty). Its growth
    /// re-homes its own entries from here (`Index::claim`): asking the interner for every entry
    /// would read all of the mapped image's rows at each doubling of a table that holds none of
    /// them. Written and read under the lock only.
    hashes: Box<[AtomicU32]>,
}

impl<S: Slot> Table<S> {
    fn new(bits: u32) -> Box<Self> {
        Box::new(Table { bits, slots: (0..1usize << bits).map(|_| S::atomic(S::EMPTY)).collect(), hashes: Box::default() })
    }

    /// `new` for a mapped index's delta: with its slots' hashes.
    fn new_delta(bits: u32) -> Box<Self> {
        let mut t = Self::new(bits);
        t.hashes = (0..1usize << bits).map(|_| AtomicU32::new(0)).collect();
        t
    }

    /// A table of no slots (no allocation): a mapped index's delta before its first claim, which
    /// grows it to `bits + 1`.
    fn empty(bits: u32) -> Box<Self> {
        Box::new(Table { bits, slots: Box::default(), hashes: Box::default() })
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
        if let Some(a) = self.hashes.get(i) { a.store(h, Ordering::Relaxed); }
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

/// With a mapped base (`restored_mapped`): the immutable table of a certified collected image,
/// probed in place (no copy, no scan at the restore, no heap), and `table`, the writable delta of
/// the entries interned since, which starts with no slots. An entry is in one of the two: a
/// delta grows without the base's entries (`claim`), and a snapshot merges both (`snapshot`).
pub(crate) struct Index<S: Slot> {
    base: Option<&'static [S]>,
    base_bits: u32,
    base_count: usize,
    table: AtomicPtr<Table<S>>,
    /// on lines of its own: every lookup reads the fields above
    lock: CachePadded<Mutex<Claims<S>>>,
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
        Index { base: None, base_bits: 0, base_count: 0, table: AtomicPtr::new(Box::into_raw(t)), lock: CachePadded::new(Mutex::new(Claims { count, retired: Vec::new(), pins: 0 })) }
    }

    /// The current table. It lives while `self` is shared (a replaced one is retired, not freed;
    /// off the lock its slots may read as empty once it is replaced: `pin` for a whole read).
    #[inline(always)]
    pub(crate) fn table(&self) -> &Table<S> {
        // Acquire: a table is complete before its pointer is published
        unsafe { &*self.table.load(Ordering::Acquire) }
    }

    /// The first slot from `h`'s home that `hit` accepts, before an empty one: in the mapped
    /// base first, then in the delta (when it has slots). `maybe` rules slots out by their value
    /// alone (the hash bits they hold); `hit` may read the entry a slot names.
    #[inline]
    pub(crate) fn find(&self, h: u32, maybe: impl Fn(S) -> bool, mut hit: impl FnMut(S) -> bool) -> Option<S> {
        if let Some(base) = self.base {
            let mask = base.len() - 1;
            let mut i = (h >> (32 - self.base_bits)) as usize;
            loop {
                let s = unsafe { *base.get_unchecked(i) };
                if s == S::EMPTY {
                    break;
                }
                if maybe(s) && hit(s) {
                    return Some(s);
                }
                i = (i + 1) & mask;
            }
            if self.delta_empty() {
                return None;
            }
        }
        self.find_in_table(h, maybe, hit)
    }

    /// Whether the delta has no slots yet (a mapped index before its first claim).
    #[inline(always)]
    fn delta_empty(&self) -> bool {
        self.table().slots.is_empty()
    }

    /// `find` in the current (delta) table alone.
    #[inline]
    fn find_in_table(&self, h: u32, maybe: impl Fn(S) -> bool, mut hit: impl FnMut(S) -> bool) -> Option<S> {
        let t = self.table();
        let mask = t.slots.len() - 1;
        let mut i = t.home(h);
        loop {
            // SAFETY: `i` is masked to the table's power-of-two size.
            let slot = unsafe { t.slots.get_unchecked(i) };
            let s = S::load_relaxed(slot);
            if s == S::EMPTY {
                return None;
            }
            if maybe(s) {
                // Acquire, for a candidate alone: pairs with the claim's Release store of the
                // value read, so `hit` reads a complete entry.
                fence(Ordering::Acquire);
                if hit(s) {
                    return Some(s);
                }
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
    /// the table more than 5/8 full, the table doubles instead: `all` yields every (hash, slot)
    /// the doubled table holds, `s` included. With a mapped base the table is the delta: it
    /// counts and holds the entries claimed since alone, and doubles from its own slots and
    /// their hashes (`all` is not asked: it would yield the base's entries too, each read from
    /// the mapped image).
    pub(crate) fn claim<I: Iterator<Item = (u32, S)>>(&self, g: &mut Claims<S>, h: u32, s: S, all: impl FnOnce() -> I) {
        g.count += 1;
        let t = self.table();
        if g.count <= (t.slots.len() >> 3) * 5 {
            t.put(h, s);
            return;
        }
        let new = if self.base.is_some() {
            let new = Table::new_delta(t.bits + 1);
            for (slot, hash) in t.slots.iter().zip(t.hashes.iter()) {
                let x = S::load(slot);
                if x != S::EMPTY {
                    new.put(hash.load(Ordering::Relaxed), x);
                }
            }
            new.put(h, s);
            new
        } else {
            let new = Table::new(t.bits + 1);
            for (h, s) in all() {
                new.put(h, s);
            }
            new
        };
        let old = self.table.swap(Box::into_raw(new), Ordering::AcqRel);
        g.retired.push(Retired { table: unsafe { Box::from_raw(old) }, discarded: 0 });
        if g.pins == 0 { g.discard_retired(); }
    }

    /// Grows a mapped index's delta at once to the size `min_entries` more claims would grow it
    /// to (each doubling of an empty delta re-homes every entry under the lock while parallel
    /// claimers wait): the same lock, retire and publication as `claim`'s doubling. Nothing
    /// without a mapped base, or when the delta is that large already.
    pub(crate) fn reserve_delta(&self, min_entries: usize) {
        if self.base.is_none() || min_entries == 0 { return; }
        let mut g = self.lock();
        let t = self.table();
        // (a claim doubles past 5/8 full; at least the first table's size, as restored_mapped's)
        let need = (g.count + min_entries).saturating_mul(8).div_ceil(5).next_power_of_two().max(1 << MIN_BITS);
        if t.slots.len() >= need { return; }
        let bits = need.trailing_zeros().min(31);
        let new = Table::new_delta(bits);
        for (slot, hash) in t.slots.iter().zip(t.hashes.iter()) {
            let x = S::load(slot);
            if x != S::EMPTY {
                new.put(hash.load(Ordering::Relaxed), x);
            }
        }
        let old = self.table.swap(Box::into_raw(new), Ordering::AcqRel);
        g.retired.push(Retired { table: unsafe { Box::from_raw(old) }, discarded: 0 });
        if g.pins == 0 { g.discard_retired(); }
    }

    /// Every filled slot in both the mapped base (if any) and the writable delta table.
    /// Caller holds exclusive access or guarantees `self` is private/quiescent for the scan.
    pub(crate) fn all_filled(&self) -> impl Iterator<Item = S> + '_ {
        self.base
            .into_iter()
            .flatten()
            .copied()
            .filter(|&s| s != S::EMPTY)
            .chain(self.table().filled())
    }

    /// Entries claimed (a mapped base's with them).
    pub(crate) fn count(&self) -> usize {
        self.base_count + self.lock().count
    }

    /// The whole index as one table's slots, for an image: `table` (the delta, as `pin` held
    /// it) with `keep` deciding which of its slots stay (Table::snapshot), and the mapped base's
    /// entries (all of them: an image's entries are the interner's). Without a base, the delta's
    /// slots as they are. With one, its table verbatim when the delta's entries fit it (each put
    /// at its home from `hash`, the hash a slot was claimed under), else a table of twice its
    /// size or more that holds both. `stop`: as Table::snapshot.
    pub(crate) fn snapshot(&self, table: &Table<S>, keep: impl Fn(S) -> bool, hash: impl Fn(S) -> u32, stop: &dyn Fn() -> bool) -> Option<Vec<S>> {
        let Some(base) = self.base else { return table.snapshot(keep, stop) };
        let delta: Vec<S> = table.snapshot(keep, stop)?.into_iter().filter(|&s| s != S::EMPTY).collect();
        let total = self.base_count + delta.len();
        let mut bits = self.base_bits;
        while total > ((1usize << bits) >> 3) * 5 {
            bits += 1;
        }
        let put = |out: &mut [S], h: u32, s: S| {
            let mask = out.len() - 1;
            let mut i = (h >> (32 - bits)) as usize;
            while out[i] != S::EMPTY {
                i = (i + 1) & mask;
            }
            out[i] = s;
        };
        let mut out: Vec<S>;
        if bits == self.base_bits {
            out = Vec::with_capacity(base.len());
            for part in base.chunks(1 << 16) {
                if stop() { return None; }
                out.extend_from_slice(part);
            }
        } else {
            out = vec![S::EMPTY; 1 << bits];
            for part in base.chunks(1 << 16) {
                if stop() { return None; }
                for &s in part.iter().filter(|&&s| s != S::EMPTY) {
                    put(&mut out, hash(s), s);
                }
            }
        }
        for part in delta.chunks(1 << 16) {
            if stop() { return None; }
            for &s in part {
                put(&mut out, hash(s), s);
            }
        }
        Some(out)
    }

    /// Bytes held: the current table, and what the replaced ones keep.
    pub(crate) fn bytes(&self) -> usize {
        let g = self.lock();
        let size = |t: &Table<S>| t.slots.len() * std::mem::size_of::<S>() + t.hashes.len() * 4;
        size(self.table()) + g.retired.iter().map(|r| size(&r.table) - r.discarded).sum::<usize>()
    }

    /// Frees the replaced tables (no lookup can be probing them: `self` is not shared).
    pub(crate) fn free_retired(&mut self) {
        self.lock.get_mut().unwrap_or_else(|e| e.into_inner()).retired.clear();
    }

    /// An index over a certified same-build image's table `slots` of `count` entries (the count
    /// its image recorded), probed in place: no copy, no pass over its slots, no heap. New entries
    /// go to a delta that starts with no slots. The image's checksum and build stamp vouch for
    /// its slots as they vouch for the rows they name (a probe's `hit` reads the entry a slot
    /// names). None: not a table (its size), or more entries than a table of its size holds.
    pub(crate) fn restored_mapped(slots: &'static [S], count: usize) -> Option<Self> {
        let bits = slots.len().trailing_zeros();
        if !slots.len().is_power_of_two() || !(MIN_BITS..=31).contains(&bits) || count > (slots.len() >> 2) * 3 {
            return None;
        }
        let mut index = Self::of(Table::empty(MIN_BITS - 1), 0);
        index.base = Some(slots);
        index.base_bits = bits;
        index.base_count = count;
        Some(index)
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

    /// A claim on a mapped index, whose delta never asks for every entry.
    fn add_to(t: &Index<u32>, i: u32) {
        let (h, s) = entry(i);
        let mut g = t.lock();
        t.claim(&mut g, h, s, || -> std::iter::Empty<(u32, u32)> { panic!("a mapped index's delta asked for every entry") });
    }

    /// An interner's lookup: off the lock, and again under it after a miss.
    fn found(t: &Index<u32>, i: u32) -> bool {
        let (h, s) = entry(i);
        t.find(h, |x| x == s, |_| true).is_some() || { let _g = t.lock(); t.find(h, |x| x == s, |_| true).is_some() }
    }

    /// An index's image (its slots, as an image section maps them) restored in place: nothing is
    /// copied or allocated, every entry is found through the mapped table, new entries go to a
    /// delta sized for them alone, and the next image merges both -- the base verbatim while the
    /// delta's entries fit its table, else one table twice its size that holds every entry.
    #[test]
    fn restored_mapped_zero_copy_lookup_and_delta_growth() {
        const N: u32 = 16_384;
        const M: u32 = 4_000;
        let hash = |s: u32| entry(s - 1).0;
        let image = |t: &Index<u32>| -> &'static [u32] {
            let (_, pinned) = t.pin(|| ());
            let slots = t.snapshot(&pinned, |_| true, hash, &|| false).unwrap();
            Box::leak(slots.into_boxed_slice())
        };
        let t: Index<u32> = Index::new();
        for i in 0..N { add(&t, i); }
        let slots = image(&t);
        assert_eq!(slots.len(), 32_768, "16384 entries fill a table of 2^15 slots to half");
        let m = Index::restored_mapped(slots, N as usize).unwrap();
        assert_eq!(m.bytes(), 0, "no heap: the base is probed where it is mapped");
        assert_eq!(m.count(), N as usize);
        for i in 0..N { assert!(found(&m, i), "{i}"); }
        assert!(!found(&m, N));
        // (the delta doubles from its own slots: the interner is never asked for every entry,
        // which for a mapped image would read all of its rows)
        let add_new = |i: u32| {
            let (h, s) = entry(i);
            let mut g = m.lock();
            m.claim(&mut g, h, s, || -> std::iter::Empty<(u32, u32)> { panic!("a mapped index's delta asked for every entry") });
        };
        // reserved up front, the delta takes the same 5000 claims without one doubling, and an
        // index without a mapped base reserves nothing
        let r = Index::restored_mapped(slots, N as usize).unwrap();
        add_to(&r, N);
        r.reserve_delta(M as usize);
        assert_eq!(r.table().slots.len(), 8_192, "reserve_delta sizes the delta as 5000 claims would");
        assert!(found(&r, N), "an entry claimed before the reserve stays found");
        let reserved: *const _ = r.table();
        for i in N + 1..N + M { add_to(&r, i); }
        assert!(std::ptr::eq(reserved, r.table()), "no doubling after the reserve");
        for i in 0..N + M { assert!(found(&r, i), "{i}"); }
        r.reserve_delta(100);
        assert!(std::ptr::eq(reserved, r.table()), "a smaller reserve keeps the table");
        let plain: Index<u32> = Index::new();
        let before: *const _ = plain.table();
        plain.reserve_delta(100_000);
        assert!(std::ptr::eq(before, plain.table()), "no mapped base: nothing reserved");
        for i in N..N + M { add_new(i); }
        assert_eq!(m.table().slots.len(), 8_192, "the delta holds the 5000 new entries alone");
        assert_eq!(m.count(), (N + M) as usize);
        for i in 0..N + M { assert!(found(&m, i), "{i}"); }
        // the delta fits the base's table (<= 5/8): the base's slots stay where they are
        let merged = image(&m);
        assert_eq!(merged.len(), slots.len());
        assert!(slots.iter().zip(merged).all(|(a, b)| *a == 0 || a == b), "the base verbatim");
        assert_eq!(merged.iter().filter(|&&s| s != 0).count(), (N + M) as usize);
        let again = Index::restored_mapped(merged, (N + M) as usize).unwrap();
        for i in 0..N + M { assert!(found(&again, i), "{i}"); }
        // past 5/8 of it (20_480): one larger table of every entry
        for i in N + M..N + M + 1_000 { add_new(i); }
        let grown = image(&m);
        assert_eq!(grown.len(), 65_536);
        assert_eq!(grown.iter().filter(|&&s| s != 0).count(), (N + M + 1_000) as usize);
        let again = Index::restored_mapped(grown, (N + M + 1_000) as usize).unwrap();
        for i in 0..N + M + 1_000 { assert!(found(&again, i), "{i}"); }
        assert!(!found(&again, N + M + 1_000));
        // older images up to 3/4 load remain accepted
        assert!(Index::<u32>::restored_mapped(slots, 24_576).is_some(), "legacy 3/4 load accepted");
        assert!(Index::<u32>::restored_mapped(&slots[..1000], 10).is_none(), "not a table");
        assert!(Index::<u32>::restored_mapped(slots, 30_000).is_none(), "more entries than it holds");
    }

    /// A lookup asks `hit` only about slots `maybe` lets through, in probe order, and a table is
    /// never more than 5/8 full.
    #[test]
    fn find_reads_entries_of_candidates_alone_and_tables_stay_five_eighths_full() {
        let t: Index<u32> = Index::new();
        // one home for all: a single probe run
        for s in 1..=640u32 {
            let mut g = t.lock();
            t.claim(&mut g, 7, s, || -> std::iter::Empty<(u32, u32)> { panic!("doubled at {s} of 1024") });
        }
        let mut asked = Vec::new();
        let found = t.find(7, |s| s % 100 == 0, |s| { asked.push(s); s == 300 });
        assert_eq!((found, asked), (Some(300), vec![100, 200, 300]));
        assert_eq!(t.find(7, |_| false, |_| panic!("not a candidate")), None);
        let mut g = t.lock();
        t.claim(&mut g, 7, 641, || (1..=641).map(|s| (7, s)));
        drop(g);
        assert_eq!(t.table().slots.len(), 2048);
        for s in 1..=641 { assert_eq!(t.find(7, |x| x == s, |_| true), Some(s)); }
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
