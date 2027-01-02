//! Concurrent memo tables for the front end: a map split into lock shards by key hash, so
//! bodies type-checked on several threads read and fill the same process-wide caches
//! (rustc's sharded query caches, rustc_data_structures::sharded). Values are small and Clone.

use crate::fxhash::{FxHasher, HashMap, HashSet};
use crate::CachePadded;
use std::cell::UnsafeCell;
use std::hash::{Hash, Hasher};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

const SHARDS: usize = 64;

pub struct ShardMap<K, V> {
    shards: Box<[CachePadded<RwLock<HashMap<K, V>>>]>,
}

impl<K: Hash + Eq, V: Clone> Default for ShardMap<K, V> {
    fn default() -> Self {
        ShardMap { shards: (0..SHARDS).map(|_| CachePadded::new(RwLock::new(HashMap::default()))).collect() }
    }
}

impl<K: Hash + Eq, V: Clone> ShardMap<K, V> {
    #[inline]
    fn shard<Q: Hash + ?Sized>(&self, k: &Q) -> &RwLock<HashMap<K, V>> {
        let mut h = FxHasher::default();
        k.hash(&mut h);
        // the high bits: the low ones also pick the bucket inside the shard's table
        &self.shards[(h.finish() >> 40) as usize % SHARDS]
    }

    #[inline]
    pub fn get(&self, k: &K) -> Option<V> {
        self.shard(k).read().unwrap_or_else(|e| e.into_inner()).get(k).cloned()
    }

    /// `get` by a borrowed form of the key (`&[T]` for an `Arc<[T]>` key: no allocation).
    #[inline]
    pub fn get_by<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> Option<V> where K: std::borrow::Borrow<Q> {
        self.shard(k).read().unwrap_or_else(|e| e.into_inner()).get(k).cloned()
    }

    #[inline]
    pub fn insert(&self, k: K, v: V) {
        self.shard(&k).write().unwrap_or_else(|e| e.into_inner()).insert(k, v);
    }

    /// Concurrent publishers of a single identity agree on its first value.
    pub fn insert_first(&self, k: K, v: V) -> V {
        self.shard(&k).write().unwrap_or_else(|e| e.into_inner()).entry(k).or_insert(v).clone()
    }

    pub fn clear(&self) {
        for s in self.shards.iter() {
            s.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    /// set membership (a ShardMap<K, ()> used as a set)
    pub fn contains(&self, k: &K) -> bool {
        self.contains_key(k)
    }

    pub fn contains_key(&self, k: &K) -> bool {
        self.shard(k).read().unwrap_or_else(|e| e.into_inner()).contains_key(k)
    }

    pub fn remove(&self, k: &K) -> Option<V> {
        self.shard(k).write().unwrap_or_else(|e| e.into_inner()).remove(k)
    }

    pub fn retain(&self, mut f: impl FnMut(&K, &mut V) -> bool) {
        for s in self.shards.iter() {
            s.write().unwrap_or_else(|e| e.into_inner()).retain(|k, v| f(k, v));
        }
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().unwrap_or_else(|e| e.into_inner()).len()).sum()
    }

    /// Memory report: (entries, bytes): the shards' tables at capacity plus `deep` per entry.
    pub fn mem_stats(&self, deep: impl Fn(&K, &V) -> usize) -> (usize, usize) {
        let (mut n, mut b) = (0usize, 0usize);
        for s in self.shards.iter() {
            let m = s.read().unwrap_or_else(|e| e.into_inner());
            n += m.len();
            b += m.capacity() * (std::mem::size_of::<(K, V)>() + 1) * 8 / 7;
            b += m.iter().map(|(k, v)| deep(k, v)).sum::<usize>();
        }
        (n, b)
    }

    /// Copies the published entries. A coherent graph checkpoint excludes writers.
    pub fn snapshot(&self) -> HashMap<K, V> where K: Clone {
        self.shards.iter().flat_map(|s| {
            s.read().unwrap_or_else(|e| e.into_inner()).iter()
                .map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>()
        }).collect()
    }
}

/// A small dense id for the current thread (for per-thread entries in shared tables: a query's
/// in-progress marker is visible to its own thread only, so cycle cuts never leak to others).
pub fn thread_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    // no destructor (const-initialised Cell): usable during thread teardown
    thread_local! {
        static ID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    ID.with(|x| {
        if x.get() == 0 {
            x.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        x.get()
    })
}

/// A memo table read without locks: a fixed array of hash buckets whose chains are immutable
/// once published (a node is complete before the bucket head points at it, Release/Acquire);
/// inserts take one of a few stripe locks and prepend, so the newest value of a key wins.
/// `clear` swaps in a fresh table; the old one stays allocated (readers may still walk it)
/// until the map is dropped. A walk reads only the bucket runs an insert marked, so a large
/// table costs its untouched pages nothing. For caches filled once and read many times from many threads,
/// where an RwLock's shared counter would bounce between cores.
pub struct MemoMap<K, V> {
    table: std::sync::atomic::AtomicPtr<MemoTable<K, V>>,
    graveyard: relax_session::sync::Mutex<Vec<*mut MemoTable<K, V>>>,
    locks: Box<[CachePadded<relax_session::sync::Mutex<()>>]>,
    bits: u32,
    /// the table, its nodes and keys live in the kept heap (zone_alloc::kept), not the compiler arena
    kept: bool,
}

struct MemoTable<K, V> {
    buckets: Box<[std::sync::atomic::AtomicPtr<MemoNode<K, V>>]>,
    /// Bit r marks a used run of 2^MEMO_RUN buckets for snapshot, mem_stats and retain.
    runs: Box<[std::sync::atomic::AtomicU64]>,
    /// Created on first insert. Only the writer holding locks[s] may bump stripe s.
    slabs: OnceLock<Box<[CachePadded<UnsafeCell<StripeSlab<K, V>>>]>>,
}

#[repr(align(8))]
struct MemoNode<K, V> {
    hash: u64,
    key: K,
    val: V,
    next: *mut MemoNode<K, V>,
}

const _: () = assert!(std::mem::align_of::<MemoNode<u8, u8>>() >= 8);

/// An unlinked slot whose key and value have already been dropped. Live links are aligned or null.
#[inline(always)]
fn memo_tombstone<K, V>() -> *mut MemoNode<K, V> {
    std::ptr::without_provenance_mut(1)
}

const MEMO_SLAB_MIN_NODES: usize = 16;
const MEMO_SLAB_MAX_NODES: usize = 4096;
const MEMO_SLAB_MAX_BYTES: usize = 128 * 1024;

struct SlabChunk<K, V> {
    // The backing allocation stays put when the stripe's chunk descriptors move.
    data: Box<[MaybeUninit<MemoNode<K, V>>]>,
    len: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<SlabChunk<u64, u64>>() == 24);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<SlabChunk<u64, u64>>() == 12);

struct StripeSlab<K, V> {
    chunks: Vec<SlabChunk<K, V>>,
}

impl<K, V> StripeSlab<K, V> {
    const fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    #[inline]
    fn cap_limit() -> usize {
        (MEMO_SLAB_MAX_BYTES / std::mem::size_of::<MemoNode<K, V>>())
            .clamp(MEMO_SLAB_MIN_NODES, MEMO_SLAB_MAX_NODES)
    }

    #[inline]
    fn alloc(&mut self, node: MemoNode<K, V>) -> *mut MemoNode<K, V> {
        let chunk = match self.chunks.last_mut() {
            Some(c) if c.len < (&raw const *c.data).len() => c,
            last => {
                let cap = last.map_or(MEMO_SLAB_MIN_NODES, |c| (c.len * 4).min(Self::cap_limit()));
                let data = Box::<[MemoNode<K, V>]>::new_uninit_slice(cap);
                self.chunks.push_mut(SlabChunk { data, len: 0 })
            }
        };
        // Borrow only the fresh slot. Readers can hold references to earlier slots in this box.
        let base = (&raw mut *chunk.data).cast::<MemoNode<K, V>>();
        let slot = unsafe { base.add(chunk.len) };
        unsafe { slot.write(node) };
        chunk.len += 1;
        slot
    }
}

unsafe impl<K: Send + Sync, V: Send + Sync> Send for MemoMap<K, V> {}
unsafe impl<K: Send + Sync, V: Send + Sync> Sync for MemoMap<K, V> {}

const MEMO_LOCKS: usize = 64;
/// Log2 of MEMO_LOCKS: a stripe is a contiguous range of 2^(bits - 6) buckets, so writers on
/// different stripes never share a cache line or a page of the bucket array.
const MEMO_LOCK_BITS: u32 = 6;
const _: () = assert!(1 << MEMO_LOCK_BITS == MEMO_LOCKS);
/// Log2 of the buckets one bit of `runs` stands for: 16 KB of buckets, a page.
const MEMO_RUN: u32 = 11;

impl<K, V> MemoTable<K, V> {
    fn new(bits: u32) -> *mut MemoTable<K, V> {
        // All-zero bytes are null pointers: a large fresh zeroed allocation's pages stay
        // untouched until a bucket is used (a Program/Tcx holds dozens of 2^16-bucket tables).
        let buckets = unsafe { Box::<[std::sync::atomic::AtomicPtr<MemoNode<K, V>>]>::new_zeroed_slice(1usize << bits).assume_init() };
        let runs = unsafe { Box::<[std::sync::atomic::AtomicU64]>::new_zeroed_slice(((1usize << bits) >> MEMO_RUN).max(1).div_ceil(64)).assume_init() };
        Box::into_raw(Box::new(MemoTable { buckets, runs, slabs: OnceLock::new() }))
    }

    /// Safety: the caller holds locks[stripe] and has entered the map's allocation phase.
    #[inline]
    unsafe fn alloc_node(&self, stripe: usize, node: MemoNode<K, V>) -> *mut MemoNode<K, V> {
        let slabs = self.slabs.get_or_init(|| {
            (0..MEMO_LOCKS).map(|_| CachePadded::new(UnsafeCell::new(StripeSlab::new()))).collect()
        });
        (*slabs[stripe].get()).alloc(node)
    }

    /// Marks bucket run `r` used. A bucket of that run may be published after this.
    #[inline]
    fn mark_run(&self, r: usize) {
        use std::sync::atomic::Ordering;
        let bit = 1u64 << (r % 64);
        let word = &self.runs[r / 64];
        if word.load(Ordering::Acquire) & bit == 0 {
            word.fetch_or(bit, Ordering::AcqRel);
        }
    }

    /// Bucket b gets node n as its head; the run is marked before the bucket points at it.
    #[inline]
    fn publish(&self, b: usize, n: *mut MemoNode<K, V>) {
        self.mark_run(b >> MEMO_RUN);
        self.buckets[b].store(n, std::sync::atomic::Ordering::Release);
    }

    /// Buckets in runs that have been used, leaving untouched runs unread.
    fn used(&self) -> impl Iterator<Item = &std::sync::atomic::AtomicPtr<MemoNode<K, V>>> {
        self.runs.iter().enumerate().flat_map(move |(i, word)| {
            let mut bits = word.load(std::sync::atomic::Ordering::Acquire);
            std::iter::from_fn(move || {
                if bits == 0 { return None; }
                let r = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let start = r << MEMO_RUN;
                Some(&self.buckets[start..(start + (1usize << MEMO_RUN)).min(self.buckets.len())])
            })
        }).flatten()
    }

    /// No bucket run has been marked as used.
    fn unused(&self) -> bool {
        self.runs.iter().all(|word| word.load(std::sync::atomic::Ordering::Acquire) == 0)
    }

    unsafe fn free(t: *mut MemoTable<K, V>) {
        let mut t = Box::from_raw(t);
        if !std::mem::needs_drop::<K>() && !std::mem::needs_drop::<V>() { return; }
        let Some(slabs) = t.slabs.get_mut() else { return };
        for stripe in slabs.iter_mut() {
            for chunk in &mut stripe.get_mut().chunks {
                for slot in &mut chunk.data[..chunk.len] {
                    let node = slot.as_mut_ptr();
                    // A removed slot still has a valid link, but its payload is gone.
                    if (*node).next != memo_tombstone() {
                        std::ptr::drop_in_place(node);
                    }
                }
            }
        }
    }
}

impl<K, V> Drop for MemoMap<K, V> {
    fn drop(&mut self) {
        unsafe {
            MemoTable::free(*self.table.get_mut());
            for t in self.graveyard.get_mut().unwrap_or_else(|e| e.into_inner()).drain(..) {
                MemoTable::free(t);
            }
        }
    }
}

impl<K: Hash + Eq, V: Clone> Default for MemoMap<K, V> {
    fn default() -> Self {
        Self::with_bits(16)
    }
}

impl<K: Hash + Eq, V: Clone> MemoMap<K, V> {
    /// A table of 2^bits buckets (chains grow past that, gracefully).
    pub fn with_bits(bits: u32) -> Self {
        Self::build(bits, false)
    }

    /// `with_bits` for state that must outlive the compiler arena: every allocation the map
    /// makes itself (table, nodes) is in the kept heap. Keys and values the caller built before
    /// `insert` are the caller's to build in the kept phase.
    pub fn new_kept(bits: u32) -> Self {
        Self::build(bits, true)
    }

    fn build(bits: u32, kept: bool) -> Self {
        let _k = if kept { Some(crate::zone_alloc::kept()) } else { None };
        MemoMap {
            table: std::sync::atomic::AtomicPtr::new(MemoTable::new(bits)),
            graveyard: relax_session::sync::Mutex::new(Vec::new()),
            locks: (0..MEMO_LOCKS).map(|_| CachePadded::new(relax_session::sync::Mutex::new(()))).collect(),
            bits,
            kept,
        }
    }

    /// An empty map of the same size and heap.
    pub fn empty_like(&self) -> Self {
        Self::build(self.bits, self.kept)
    }

    #[inline]
    fn phase(&self) -> Option<crate::zone_alloc::PhaseGuard> {
        if self.kept { Some(crate::zone_alloc::kept()) } else { None }
    }

    #[inline]
    fn hash_of<Q: Hash + ?Sized>(k: &Q) -> u64 {
        let mut h = FxHasher::default();
        k.hash(&mut h);
        h.finish()
    }

    #[inline]
    fn bucket(&self, h: u64) -> usize {
        (h >> (64 - self.bits)) as usize
    }

    pub fn hash_key(k: &K) -> u64 { Self::hash_of(k) }

    /// The stripe (lock and node slab) of bucket `b`: its top bits, so each stripe owns one
    /// contiguous range of buckets (for bits = 17: 2,048 buckets, 16 KB, one run of `runs`).
    #[inline]
    fn stripe_of_bucket(&self, b: usize) -> usize {
        b >> self.bits.saturating_sub(MEMO_LOCK_BITS)
    }

    /// How many stripes hold buckets (`stripe_of` is below this).
    pub fn stripe_count(&self) -> usize {
        MEMO_LOCKS.min(1usize << self.bits)
    }

    pub fn stripe_of(&self, hash: u64) -> usize { self.stripe_of_bucket(self.bucket(hash)) }

    /// `insert_if_absent_hashed` for many entries of one stripe (`stripe_of(hash) == stripe`
    /// for each): the stripe lock and allocation phase are taken once, the run marks once per
    /// run. Entries are inserted in iteration order, so the first of equal keys wins. Returns
    /// how many entries were dropped as duplicates.
    pub fn insert_batch_stripe_hashed(&self, stripe: usize, entries: impl IntoIterator<Item = (u64, K, V)>) -> usize {
        assert!(stripe < MEMO_LOCKS);
        let _lock = self.locks[stripe].lock().unwrap_or_else(|e| e.into_inner());
        let _phase = self.phase();
        let t = unsafe { &*self.table.load(Ordering::Acquire) };
        let mut last_run = usize::MAX;
        let mut dup = 0;
        'entries: for (hash, k, v) in entries {
            let b = self.bucket(hash);
            debug_assert_eq!(self.stripe_of_bucket(b), stripe);
            let head = t.buckets[b].load(Ordering::Acquire);
            let mut p = head;
            while let Some(node) = unsafe { p.as_ref() } {
                if node.hash == hash && node.key == k { dup += 1; continue 'entries; }
                p = node.next;
            }
            let n = unsafe { t.alloc_node(stripe, MemoNode { hash, key: k, val: v, next: head }) };
            let r = b >> MEMO_RUN;
            if r != last_run {
                t.mark_run(r);
                last_run = r;
            }
            t.buckets[b].store(n, Ordering::Release);
        }
        dup
    }

    /// The caller computed `hash` with `hash_key(&k)`. Keep the first published value.
    pub fn insert_if_absent_hashed(&self, hash: u64, k: K, v: V) -> bool {
        let b = self.bucket(hash);
        let s = self.stripe_of_bucket(b);
        let _lock = self.locks[s].lock().unwrap_or_else(|e| e.into_inner());
        let t = unsafe { &*self.table.load(Ordering::Acquire) };
        let head = t.buckets[b].load(Ordering::Acquire);
        let mut p = head;
        while let Some(node) = unsafe { p.as_ref() } {
            if node.hash == hash && node.key == k { return false; }
            p = node.next;
        }
        let _phase = self.phase();
        let n = unsafe { t.alloc_node(s, MemoNode { hash, key: k, val: v, next: head }) };
        t.publish(b, n);
        true
    }

    #[inline]
    fn find<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> Option<&V> where K: std::borrow::Borrow<Q> {
        self.find_hashed(k, Self::hash_of(k))
    }

    #[inline]
    fn find_hashed<Q: Eq + ?Sized>(&self, k: &Q, h: u64) -> Option<&V> where K: std::borrow::Borrow<Q> {
        let t = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        let mut p = t.buckets[self.bucket(h)].load(std::sync::atomic::Ordering::Acquire);
        while !p.is_null() {
            let n = unsafe { &*p };
            if n.hash == h && n.key.borrow() == k {
                return Some(&n.val);
            }
            p = n.next;
        }
        None
    }

    #[inline]
    pub fn get(&self, k: &K) -> Option<V> {
        self.get_by(k)
    }

    /// Probe with the same hash and equality as the owned key, without allocating a key.
    #[inline]
    pub fn get_by<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> Option<V> where K: std::borrow::Borrow<Q> {
        self.find(k).cloned()
    }

    /// `f` of the value for `k`, read in place (`get` without its clone).
    #[inline]
    pub fn with<R>(&self, k: &K, f: impl FnOnce(&V) -> R) -> Option<R> {
        self.find(k).map(f)
    }

    #[inline]
    pub fn contains(&self, k: &K) -> bool {
        self.find(k).is_some()
    }

    #[inline]
    pub fn contains_key(&self, k: &K) -> bool {
        self.find(k).is_some()
    }

    /// Copies the current table, keeping the newest value for each key. Retired tables
    /// remain alive for readers; a coherent checkpoint additionally excludes writers.
    pub fn snapshot(&self) -> HashMap<K, V> where K: Clone {
        let mut out = HashMap::default();
        let table = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        for bucket in table.used() {
            let mut ptr = bucket.load(std::sync::atomic::Ordering::Acquire);
            while !ptr.is_null() {
                let node = unsafe { &*ptr };
                out.entry(node.key.clone()).or_insert_with(|| node.val.clone());
                ptr = node.next;
            }
        }
        out
    }

    /// The keys of the current table, as `snapshot` reads them.
    pub fn keys(&self) -> HashSet<K> where K: Clone {
        let mut out = HashSet::default();
        let table = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        for bucket in table.used() {
            let mut ptr = bucket.load(std::sync::atomic::Ordering::Acquire);
            while !ptr.is_null() {
                let node = unsafe { &*ptr };
                out.insert(node.key.clone());
                ptr = node.next;
            }
        }
        out
    }

    pub fn insert(&self, k: K, v: V) {
        let h = Self::hash_of(&k);
        let b = self.bucket(h);
        let s = self.stripe_of_bucket(b);
        let _l = self.locks[s].lock().unwrap_or_else(|e| e.into_inner());
        let t = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        let head = t.buckets[b].load(std::sync::atomic::Ordering::Acquire);
        let _phase = self.phase();
        let n = unsafe { t.alloc_node(s, MemoNode { hash: h, key: k, val: v, next: head }) };
        t.publish(b, n);
    }

    /// Inserts `v` unless the key is already there; returns the value the map holds for it (the
    /// first one inserted: racing builders of one memo entry all get the same value).
    pub fn insert_first(&self, k: K, v: V) -> V {
        let h = Self::hash_of(&k);
        let b = self.bucket(h);
        let s = self.stripe_of_bucket(b);
        let _l = self.locks[s].lock().unwrap_or_else(|e| e.into_inner());
        if let Some(x) = self.find_hashed(&k, h) {
            return x.clone();
        }
        let t = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        let head = t.buckets[b].load(std::sync::atomic::Ordering::Acquire);
        let _phase = self.phase();
        let n = unsafe { t.alloc_node(s, MemoNode { hash: h, key: k, val: v.clone(), next: head }) };
        t.publish(b, n);
        v
    }

    /// Inserts `v` unless the map holds a value for `k` that `keep` keeps; a new value stands
    /// before the one it replaces (`find` takes the newest). One walk of the chain, and `v` is
    /// moved in, not cloned.
    pub fn put_unless(&self, k: K, v: V, keep: impl FnOnce(&V) -> bool) {
        let h = Self::hash_of(&k);
        let b = self.bucket(h);
        let s = self.stripe_of_bucket(b);
        let _l = self.locks[s].lock().unwrap_or_else(|e| e.into_inner());
        if self.find_hashed(&k, h).is_some_and(keep) {
            return;
        }
        let t = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        let head = t.buckets[b].load(std::sync::atomic::Ordering::Acquire);
        let _phase = self.phase();
        let n = unsafe { t.alloc_node(s, MemoNode { hash: h, key: k, val: v, next: head }) };
        t.publish(b, n);
    }

    /// Memory report: (entries, bytes) of the current table, `deep` adding each entry's own heap
    /// (nodes and buckets counted here). Reads like `get`: nodes are freed only under exclusion.
    pub fn mem_stats(&self, deep: impl Fn(&K, &V) -> usize) -> (usize, usize) {
        let t = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        let (mut n, mut b) = (0usize, t.buckets.len() * 8);
        for bucket in t.used() {
            let mut p = bucket.load(std::sync::atomic::Ordering::Acquire);
            while !p.is_null() {
                let node = unsafe { &*p };
                n += 1;
                b += std::mem::size_of::<MemoNode<K, V>>() + deep(&node.key, &node.val);
                p = node.next;
            }
        }
        (n, b)
    }

    /// Retires the table for a fresh one, unless no insert ever marked one of its bucket runs:
    /// an empty table is kept as it is, so clearing a map that holds nothing allocates nothing
    /// and leaves nothing for the drop to free.
    pub fn clear(&self) {
        let table = unsafe { &*self.table.load(std::sync::atomic::Ordering::Acquire) };
        if table.unused() {
            // Keep an unused table instead of allocating and retiring one.
            return;
        }
        let _k = self.phase();
        let fresh = MemoTable::new(self.bits);
        let old = self.table.swap(fresh, std::sync::atomic::Ordering::AcqRel);
        self.graveyard.lock().unwrap_or_else(|e| e.into_inner()).push(old);
    }

    /// Removes memo entries and frees retired tables at a quiescent point.
    /// Safety: exclude ALL readers and writers (including suspended queries holding references).
    pub unsafe fn retain_exclusive(&self, mut keep: impl FnMut(&K, &V) -> bool) {
        let table = &*self.table.load(std::sync::atomic::Ordering::Relaxed);
        for bucket in table.used() {
            let mut prev: *mut MemoNode<K, V> = std::ptr::null_mut();
            let mut node = bucket.load(std::sync::atomic::Ordering::Relaxed);
            while !node.is_null() {
                let next = (*node).next;
                if keep(&(*node).key, &(*node).val) {
                    prev = node;
                } else {
                    if prev.is_null() {
                        bucket.store(next, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        (*prev).next = next;
                    }
                    // Mark first in case a destructor unwinds. Node drop glue drops both fields.
                    (*node).next = memo_tombstone();
                    std::ptr::drop_in_place(node);
                }
                node = next;
            }
        }
        self.reclaim();
    }

    /// `clear`, and the retired tables with it, handed back instead of freed: the entries are
    /// freed when the returned value drops (outside the caller's locks). Same safety as `reclaim`.
    pub unsafe fn detach(&self) -> Detached<K, V> {
        let _k = self.phase();
        let fresh = MemoTable::new(self.bits);
        let mut all = vec![self.table.swap(fresh, std::sync::atomic::Ordering::AcqRel)];
        all.extend(self.graveyard.lock().unwrap_or_else(|e| e.into_inner()).drain(..));
        Detached(all)
    }

    /// Frees the tables earlier clears retired. Safety: no reader may still be inside one of
    /// them (the caller excludes readers, e.g. holds the front-end write lock for a table only
    /// front-end code reads).
    pub unsafe fn reclaim(&self) {
        for t in self.graveyard.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            MemoTable::free(t);
        }
    }
}

/// Tables a `MemoMap` gave up (`detach`): their entries are freed when this drops.
pub struct Detached<K, V>(Vec<*mut MemoTable<K, V>>);
unsafe impl<K: Send, V: Send> Send for Detached<K, V> {}
impl<K, V> Drop for Detached<K, V> {
    fn drop(&mut self) {
        for t in self.0.drain(..) { unsafe { MemoTable::free(t) } }
    }
}

const SK_CHUNK_BITS: usize = 12;
const SK_L2_BITS: usize = 10;
const SK_CHUNK_LEN: usize = 1 << SK_CHUNK_BITS;
const SK_L2_LEN: usize = 1 << SK_L2_BITS;
const SK_L1_LEN: usize = 1 << (32 - SK_CHUNK_BITS - SK_L2_BITS);
const SK_EMPTY: u8 = 0;
const SK_WRITING: u8 = 1;
const SK_READY: u8 = 2;

struct SlotKeyCell<V> {
    state: AtomicU8,
    val: UnsafeCell<MaybeUninit<V>>,
}
type SlotKeyChunk<V> = [SlotKeyCell<V>; SK_CHUNK_LEN];
type SlotKeyTable<V> = [AtomicPtr<SlotKeyChunk<V>>; SK_L2_LEN];

/// A dense u32-to-key directory. Published values and their addresses stay fixed
/// until exclusive drop. The two levels keep an empty directory small on all hosts.
pub struct SlotKeys<V> {
    l1: Box<[AtomicPtr<SlotKeyTable<V>>; SK_L1_LEN]>,
    /// Number of contiguous leaves published under this lock.
    grow: relax_session::sync::Mutex<usize>,
}

unsafe impl<V: Send> Send for SlotKeys<V> {}
unsafe impl<V: Send + Sync> Sync for SlotKeys<V> {}

impl<V> SlotKeys<V> {
    pub fn new() -> Self {
        Self { l1: Box::new(std::array::from_fn(|_| AtomicPtr::default())), grow: Default::default() }
    }

    pub fn reserve_for(&self, len: usize) {
        let end = len.div_ceil(SK_CHUNK_LEN).min(SK_L1_LEN * SK_L2_LEN);
        let mut count = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        while *count < end {
            let root = &self.l1[*count >> SK_L2_BITS];
            let mut table = root.load(Ordering::Relaxed);
            if table.is_null() {
                table = Box::into_raw(Box::new(std::array::from_fn(|_| AtomicPtr::default())));
                root.store(table, Ordering::Release);
            }
            // Zero represents SK_EMPTY. The value is MaybeUninit, valid for any bytes.
            let chunk = unsafe { Box::<SlotKeyChunk<V>>::new_zeroed().assume_init() };
            (unsafe { &*table })[*count % SK_L2_LEN].store(Box::into_raw(chunk), Ordering::Release);
            *count += 1;
        }
    }

    /// `reserve_for` with the leaves allocated on up to `workers` threads (in the caller's
    /// allocation phase), published in order under the grow lock.
    pub fn reserve_for_par(&self, len: usize, workers: usize) {
        let end = len.div_ceil(SK_CHUNK_LEN).min(SK_L1_LEN * SK_L2_LEN);
        let mut count = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        let start = *count;
        let phase = WorkerPhase::of_caller();
        let workers = workers.min(end.saturating_sub(start));
        if workers < 2 || phase.is_none() {
            drop(count);
            return self.reserve_for(len);
        }
        for t in (start >> SK_L2_BITS)..=((end - 1) >> SK_L2_BITS) {
            let root = &self.l1[t];
            if root.load(Ordering::Relaxed).is_null() {
                let table: Box<SlotKeyTable<V>> = Box::new(std::array::from_fn(|_| AtomicPtr::default()));
                root.store(Box::into_raw(table), Ordering::Release);
            }
        }
        let per = (end - start).div_ceil(workers);
        let chunks: Vec<usize> = std::thread::scope(|scope| {
            let handles: Vec<_> = (start..end).step_by(per).map(|from| scope.spawn(move || {
                let _p = phase.and_then(WorkerPhase::enter);
                (from..(from + per).min(end)).map(|_| {
                    // Zero represents SK_EMPTY. The value is MaybeUninit, valid for any bytes.
                    let chunk = unsafe { Box::<SlotKeyChunk<V>>::new_zeroed().assume_init() };
                    Box::into_raw(chunk) as usize
                }).collect::<Vec<_>>()
            })).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        for (leaf, chunk) in (start..end).zip(chunks) {
            let table = self.l1[leaf >> SK_L2_BITS].load(Ordering::Relaxed);
            (unsafe { &*table })[leaf % SK_L2_LEN].store(chunk as *mut SlotKeyChunk<V>, Ordering::Release);
        }
        *count = end;
    }

    fn cell(&self, id: u32) -> Option<&SlotKeyCell<V>> {
        let leaf = (id as usize) >> SK_CHUNK_BITS;
        let table = unsafe { self.l1[leaf >> SK_L2_BITS].load(Ordering::Acquire).as_ref()? };
        let chunk = unsafe { table[leaf % SK_L2_LEN].load(Ordering::Acquire).as_ref()? };
        Some(&chunk[id as usize % SK_CHUNK_LEN])
    }

    pub fn insert(&self, id: u32, val: V) {
        let cell = self.cell(id).unwrap_or_else(|| {
            self.reserve_for((id as usize).saturating_add(1));
            self.cell(id).unwrap()
        });
        match cell.state.compare_exchange(SK_EMPTY, SK_WRITING, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                unsafe { (*cell.val.get()).write(val); }
                cell.state.store(SK_READY, Ordering::Release);
            }
            Err(SK_WRITING) => {
                #[cfg(test)]
                tests::notify_contended();
                while cell.state.load(Ordering::Acquire) != SK_READY { std::hint::spin_loop(); }
            }
            Err(_) => {}
        }
    }

    /// # Safety
    /// The caller reserved through `id` before this call, and exclusively owns its
    /// still-empty cell against every other insertion (including general `insert`).
    pub unsafe fn insert_disjoint(&self, id: u32, val: V) {
        let cell = self.cell(id).unwrap();
        debug_assert_eq!(cell.state.load(Ordering::Relaxed), SK_EMPTY);
        (*cell.val.get()).write(val);
        cell.state.store(SK_READY, Ordering::Release);
    }

    pub fn get(&self, id: &u32) -> Option<V> where V: Clone {
        let cell = self.cell(*id)?;
        (cell.state.load(Ordering::Acquire) == SK_READY).then(|| unsafe { (*cell.val.get()).assume_init_ref().clone() })
    }

    pub fn mem_stats(&self, deep: impl Fn(&u32, &V) -> usize) -> (usize, usize) {
        let mut bytes = std::mem::size_of_val(&*self.l1);
        let mut entries = 0;
        for (i, root) in self.l1.iter().enumerate() {
            let Some(table) = (unsafe { root.load(Ordering::Acquire).as_ref() }) else { continue };
            bytes += std::mem::size_of_val(table);
            for (j, leaf) in table.iter().enumerate() {
                let Some(chunk) = (unsafe { leaf.load(Ordering::Acquire).as_ref() }) else { continue };
                bytes += std::mem::size_of_val(chunk);
                for (k, cell) in chunk.iter().enumerate() {
                    if cell.state.load(Ordering::Acquire) == SK_READY {
                        let id = ((i * SK_L2_LEN + j) * SK_CHUNK_LEN + k) as u32;
                        bytes += deep(&id, unsafe { (*cell.val.get()).assume_init_ref() });
                        entries += 1;
                    }
                }
            }
        }
        (entries, bytes)
    }
}

impl<V> Drop for SlotKeys<V> {
    fn drop(&mut self) {
        for root in self.l1.iter_mut() {
            let p = *root.get_mut();
            if p.is_null() { continue; }
            let mut table = unsafe { Box::from_raw(p) };
            for leaf in table.iter_mut() {
                let p = *leaf.get_mut();
                if p.is_null() { continue; }
                let mut chunk = unsafe { Box::from_raw(p) };
                for cell in chunk.iter_mut() {
                    if *cell.state.get_mut() == SK_READY {
                        unsafe { cell.val.get_mut().assume_init_drop(); }
                    }
                }
            }
        }
    }
}

/// An append-only vector whose entries never move: `push` takes `&self` (one short lock), reads
/// of published entries need no lock; `IndexMut` / `iter_mut` need `&mut self` (the jit's slot
/// table: entries are created by lowering on any thread, their build state is changed under the
/// unit lock).
pub struct AppendVec<T> {
    chunks: Box<[std::sync::atomic::AtomicPtr<T>]>,
    len: std::sync::atomic::AtomicUsize,
    grow: relax_session::sync::Mutex<()>,
    /// Allocation lifetime of the chunk table and every chunk.
    heap: AppendHeap,
}

#[derive(Clone, Copy)]
enum AppendHeap {
    Current,
    Kept,
    Slots,
}

impl AppendHeap {
    #[inline]
    fn enter(self) -> Option<crate::zone_alloc::PhaseGuard> {
        match self {
            Self::Current => None,
            Self::Kept => Some(crate::zone_alloc::kept()),
            Self::Slots => Some(crate::zone_alloc::slots()),
        }
    }
}

/// The calling thread's allocation phase, for helper threads to enter: a fresh thread starts
/// in the kept phase whatever its spawner was in.
#[derive(Clone, Copy)]
enum WorkerPhase {
    Kept,
    Compiler,
    Slots,
}

impl WorkerPhase {
    /// None in a program's run phase: its allocations belong to the caller's domain, which a
    /// helper thread cannot join, so the caller does the work itself.
    fn of_caller() -> Option<Self> {
        if relax_session::phase::in_run() {
            None
        } else if crate::zone_alloc::in_slots() {
            Some(Self::Slots)
        } else if crate::zone_alloc::in_compiler() {
            Some(Self::Compiler)
        } else {
            Some(Self::Kept)
        }
    }

    fn enter(self) -> Option<crate::zone_alloc::PhaseGuard> {
        match self {
            Self::Kept => None,
            Self::Compiler => Some(crate::zone_alloc::compiler()),
            Self::Slots => Some(crate::zone_alloc::slots()),
        }
    }
}

const AV_BITS: u32 = 12;
const AV_CHUNK: usize = 1 << AV_BITS;

unsafe impl<T: Send> Send for AppendVec<T> {}
unsafe impl<T: Send + Sync> Sync for AppendVec<T> {}

impl<T> AppendVec<T> {
    /// Room for `cap` entries (rounded up to whole chunks).
    pub fn with_capacity(cap: usize) -> Self {
        Self::build(cap, AppendHeap::Current)
    }

    /// `with_capacity` for state that must outlive the compiler arena: the chunk table and
    /// every chunk are allocated in the kept heap. Heap data the entries own is the pusher's to
    /// build in the kept phase.
    pub fn new_kept(cap: usize) -> Self {
        Self::build(cap, AppendHeap::Kept)
    }

    /// Unit-lifetime entries: the chunk table and growth share the slot arena.
    pub fn new_slots(cap: usize) -> Self {
        Self::build(cap, AppendHeap::Slots)
    }

    fn build(cap: usize, heap: AppendHeap) -> Self {
        let _k = heap.enter();
        let n = (cap + AV_CHUNK - 1) / AV_CHUNK;
        // zeroed pages (null pointers) straight from the allocator: a table for every u32 index stays virtual until chunks are used
        AppendVec { chunks: unsafe { Box::<[std::sync::atomic::AtomicPtr<T>]>::new_zeroed_slice(n).assume_init() }, len: Default::default(), grow: Default::default(), heap }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len.load(std::sync::atomic::Ordering::Acquire)
    }

    /// With `grow` held, publish only the next chunk in the contiguous prefix.
    /// The box still owns the allocation if the reservation callback panics.
    fn alloc_chunk(&self, ci: usize, fresh: impl FnOnce(*mut u8, usize)) -> *mut T {
        debug_assert!(ci == 0 || !self.chunks[ci - 1].load(Ordering::Relaxed).is_null());
        let mut chunk = Box::<[T]>::new_uninit_slice(AV_CHUNK);
        fresh(chunk.as_mut_ptr().cast(), AV_CHUNK * std::mem::size_of::<T>());
        let ptr = Box::into_raw(chunk) as *mut T;
        self.chunks[ci].store(ptr, Ordering::Release);
        ptr
    }

    /// Makes room for entries up to index `upto` (allocating their chunks now); `fresh(ptr,
    /// bytes)` sees each chunk allocated here (a caller about to fill many: prefault it).
    pub fn reserve(&self, upto: usize, fresh: impl Fn(*mut u8, usize)) {
        use std::sync::atomic::Ordering;
        let _g = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        let _k = self.heap.enter();
        let last = upto.saturating_sub(1) >> AV_BITS;
        for ci in (self.len.load(Ordering::Relaxed) >> AV_BITS)..=last.min(self.chunks.len().saturating_sub(1)) {
            if self.chunks[ci].load(Ordering::Relaxed).is_null() {
                self.alloc_chunk(ci, &fresh);
            }
        }
    }

    /// Appends `v`, returns its index.
    pub fn push(&self, v: T) -> usize {
        use std::sync::atomic::Ordering;
        let _g = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        let i = self.len.load(Ordering::Relaxed);
        let ci = i >> AV_BITS;
        assert!(ci < self.chunks.len(), "AppendVec full");
        let mut c = self.chunks[ci].load(Ordering::Relaxed);
        if c.is_null() {
            let _k = self.heap.enter();
            c = self.alloc_chunk(ci, |_, _| {});
        }
        unsafe { c.add(i & (AV_CHUNK - 1)).write(v) };
        self.len.store(i + 1, Ordering::Release);
        i
    }

    /// Appends `n` entries, entry `first + k` being `init(first + k)`, built on up to `workers`
    /// threads (each in the caller's allocation phase, after the vector's own heap phase),
    /// and published together. Returns `first`. The grow lock is held throughout, so no `push`
    /// interleaves; no reader sees the new entries before they are all written.
    pub fn extend_par<F>(&self, n: usize, workers: usize, init: F) -> usize
    where
        F: Fn(usize) -> T + Sync,
        T: Send,
    {
        use std::sync::atomic::Ordering;
        let _g = self.grow.lock().unwrap_or_else(|e| e.into_inner());
        let first = self.len.load(Ordering::Relaxed);
        if n == 0 {
            return first;
        }
        let last = first + n - 1;
        assert!((last >> AV_BITS) < self.chunks.len(), "AppendVec full");
        {
            let _k = self.heap.enter();
            for ci in (first >> AV_BITS)..=(last >> AV_BITS) {
                if self.chunks[ci].load(Ordering::Relaxed).is_null() {
                    self.alloc_chunk(ci, |_, _| {});
                }
            }
        }
        let phase = WorkerPhase::of_caller();
        let chunks = &self.chunks[..];
        let init = &init;
        let write = move |from: usize, to: usize| {
            for i in from..to {
                let c = chunks[i >> AV_BITS].load(Ordering::Relaxed);
                // Disjoint indices past len: no reader or other writer touches them.
                unsafe { c.add(i & (AV_CHUNK - 1)).write(init(i)) };
            }
        };
        let workers = if phase.is_some() && n >= AV_CHUNK * 2 { workers.max(1) } else { 1 };
        if workers == 1 {
            write(first, first + n);
        } else {
            // Spans of whole chunks, so no two workers write one chunk's lines.
            let span = n.div_ceil(workers).next_multiple_of(AV_CHUNK);
            let (write, heap) = (&write, self.heap);
            std::thread::scope(|scope| {
                let mut from = first;
                while from < first + n {
                    let to = (from + span).min(first + n);
                    scope.spawn(move || {
                        let _p = phase.and_then(WorkerPhase::enter);
                        let _k = heap.enter();
                        write(from, to)
                    });
                    from = to;
                }
            });
        }
        self.len.store(first + n, Ordering::Release);
        first
    }

    #[inline]
    fn ptr(&self, i: usize) -> *mut T {
        let len = self.len();
        assert!(i < len, "AppendVec index {} out of bounds (len {})", i, len);
        let c = self.chunks[i >> AV_BITS].load(std::sync::atomic::Ordering::Acquire);
        unsafe { c.add(i & (AV_CHUNK - 1)) }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> + '_ {
        let n = self.len();
        (0..n).map(move |i| unsafe { &*self.ptr(i) })
    }

    /// Element `i` (published) for a write through a shared reference: the caller makes sure no
    /// other reference to element `i` is used meanwhile (threads writing distinct elements while
    /// their owner holds the vector exclusively).
    pub fn element_ptr(&self, i: usize) -> *mut T {
        self.ptr(i)
    }


    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> + '_ {
        let n = self.len();
        let me: &Self = self;
        (0..n).map(move |i| unsafe { &mut *me.ptr(i) })
    }
}

impl<T> std::ops::Index<usize> for AppendVec<T> {
    type Output = T;
    #[inline]
    fn index(&self, i: usize) -> &T {
        unsafe { &*self.ptr(i) }
    }
}

impl<T> std::ops::IndexMut<usize> for AppendVec<T> {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut T {
        unsafe { &mut *self.ptr(i) }
    }
}

impl<T> Drop for AppendVec<T> {
    fn drop(&mut self) {
        let n = *self.len.get_mut();
        // Reservations can run past len. All growth publishes in order, even
        // on unwind, so the first null ends the prefix of allocated chunks.
        for (ci, c) in self.chunks.iter_mut().enumerate() {
            let p = *c.get_mut();
            if p.is_null() { break; }
            let live = n.saturating_sub(ci * AV_CHUNK).min(AV_CHUNK);
            unsafe {
                for i in 0..live {
                    std::ptr::drop_in_place(p.add(i));
                }
                std::mem::drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(p as *mut std::mem::MaybeUninit<T>, AV_CHUNK)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    thread_local! {
        static CONTENDED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn notify_contended() {
        CONTENDED.with(|signal| {
            if let Some(tx) = signal.take() { tx.send(()).unwrap(); }
        });
    }

    struct Counted {
        key: u32,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn memo_slab_growth_and_multithreaded_lookup() {
        type Map = MemoMap<u32, Arc<Counted>>;
        let map = Map::with_bits(12);
        let drops = Arc::new(AtomicUsize::new(0));
        // Fill every stripe, then concentrate the remaining keys on one stripe to reach its cap.
        let keys: Vec<_> = (0..).filter(|k| *k < 4000 || map.stripe_of(Map::hash_key(k)) == 0)
            .take(10_000).collect();
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let (map, keys, drops) = (&map, &keys, &drops);
                scope.spawn(move || {
                    for &key in keys.iter().skip(worker).step_by(8) {
                        let val = Arc::new(Counted { key, drops: drops.clone() });
                        match worker % 4 {
                            0 => map.insert(key, val),
                            1 => assert_eq!(map.insert_first(key, val).key, key),
                            2 => assert!(map.insert_if_absent_hashed(Map::hash_key(&key), key, val)),
                            _ => map.put_unless(key, val, |_| false),
                        }
                        assert_eq!(map.with(&key, |v| v.key), Some(key));
                    }
                });
            }
        });
        for key in &keys {
            assert_eq!(map.with(key, |v| v.key), Some(*key), "lookup after slab growth");
        }
        assert_eq!(map.mem_stats(|_, _| 0).0, keys.len());
        let table = unsafe { &*map.table.load(Ordering::Acquire) };
        let slabs = table.slabs.get().unwrap();
        // All writers have joined.
        assert!(slabs.iter().all(|s| !unsafe { &*s.get() }.chunks.is_empty()));
        let hot = unsafe { &*slabs[0].get() };
        let capacities: Vec<_> = hot.chunks.iter().map(|c| c.data.len()).collect();
        assert_eq!(capacities, [16, 64, 256, 1024, 4096, 4096]);
        drop(map);
        assert_eq!(Arc::try_unwrap(drops).unwrap().into_inner(), keys.len());
    }

    #[test]
    fn memo_map_contiguous_stripes_and_batch_insert_disjoint() {
        type Map = MemoMap<u32, u32>;
        for bits in [2u32, 6, 11, 17] {
            let map = Map::with_bits(bits);
            let mut last = 0;
            for b in 0..(1usize << bits) {
                let s = map.stripe_of_bucket(b);
                assert!(s < map.stripe_count() && s >= last, "bits {bits}: bucket {b} in stripe {s}, after {last}: not contiguous");
                last = s;
            }
            assert_eq!(last + 1, map.stripe_count(), "bits {bits}: a stripe holds no bucket");
        }
        // 20k keys, and every 10th once more with another value: each stripe's entries go in
        // one batch, 14 threads taking contiguous ranges of stripes; the first value of a key stays
        // (2^18 buckets: each stripe spans two runs of `runs`)
        let map = Map::with_bits(18);
        let mut groups: Vec<Vec<(u64, u32, u32)>> = vec![Vec::new(); map.stripe_count()];
        for k in 0..20_000u32 {
            let h = Map::hash_key(&k);
            groups[map.stripe_of(h)].push((h, k, k));
        }
        let mut dups = 0;
        for k in (0..20_000u32).step_by(10) {
            let h = Map::hash_key(&k);
            groups[map.stripe_of(h)].push((h, k, k + 1));
            dups += 1;
        }
        let per = groups.len().div_ceil(14);
        let mut ranges: Vec<Vec<(usize, Vec<(u64, u32, u32)>)>> = Vec::new();
        for (s, g) in groups.into_iter().enumerate() {
            if s % per == 0 { ranges.push(Vec::new()); }
            ranges.last_mut().unwrap().push((s, g));
        }
        let found: usize = std::thread::scope(|scope| {
            let map = &map;
            let hs: Vec<_> = ranges.into_iter().map(|r| scope.spawn(move || {
                r.into_iter().map(|(s, g)| map.insert_batch_stripe_hashed(s, g)).sum::<usize>()
            })).collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(found, dups, "duplicates reported");
        for k in 0..20_000u32 {
            assert_eq!(map.get(&k), Some(k), "key {k}: not the first value");
        }
        assert_eq!(map.snapshot().len(), 20_000, "snapshot");
        // mem_stats walks only the runs marked used: every inserted entry's run is marked
        assert_eq!(map.mem_stats(|_, _| 0).0, 20_000, "entries in marked runs");
        // single inserts land in the same stripes and see the batch's keys
        assert!(!map.insert_if_absent_hashed(Map::hash_key(&5), 5, 9));
        assert!(map.insert_if_absent_hashed(Map::hash_key(&20_001), 20_001, 1));
    }

    #[test]
    fn append_vec_reservations_keep_a_contiguous_prefix_on_unwind() {
        let drops = Arc::new(AtomicUsize::new(0));
        let v = AppendVec::<Counted>::with_capacity(8 * AV_CHUNK);
        v.push(Counted { key: 0, drops: drops.clone() });
        let calls = AtomicUsize::new(0);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            v.reserve(4 * AV_CHUNK, |_, _| {
                if calls.fetch_add(1, Ordering::Relaxed) == 1 { panic!("interrupted reservation"); }
            });
        }));
        assert!(failed.is_err());
        let prefix = |n| v.chunks.iter().enumerate().all(|(i, c)| c.load(Ordering::Relaxed).is_null() == (i >= n));
        assert!(prefix(2));
        v.reserve(4 * AV_CHUNK, |_, _| {});
        assert!(prefix(4));
        assert_eq!(v.len(), 1);
        drop(v);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn append_vec_extend_par_and_slot_keys_reserve_par() {
        let v = AppendVec::<usize>::with_capacity(1 << 16);
        assert_eq!(v.push(7), 0);
        // across several chunks, the first one shared with the push before
        assert_eq!(v.extend_par(20_000, 8, |i| i * 3 + 1), 1);
        assert_eq!(v.len(), 20_001);
        assert_eq!(v[0], 7);
        for i in 1..20_001 {
            assert_eq!(v[i], i * 3 + 1, "entry {i}");
        }
        assert_eq!(v.push(5), 20_001, "a push after appends at the end");
        assert_eq!(v.extend_par(0, 8, |_| unreachable!()), 20_002, "nothing to append");
        assert_eq!(v.extend_par(3, 8, |i| i), 20_002, "a short run on the caller");
        assert_eq!(v[20_004], 20_004);

        let keys = SlotKeys::<u64>::new();
        keys.reserve_for(5);
        keys.reserve_for_par(20_000, 8);
        std::thread::scope(|scope| {
            for w in 0..8u32 {
                let keys = &keys;
                scope.spawn(move || {
                    for id in (w..20_000).step_by(8) {
                        // reserved, and this thread alone writes these ids
                        unsafe { keys.insert_disjoint(id, u64::from(id) * 2) };
                    }
                });
            }
        });
        for id in 0..20_000u32 {
            assert_eq!(keys.get(&id), Some(u64::from(id) * 2), "slot key {id}");
        }
        assert!(keys.get(&20_480).is_none(), "a leaf past the reservation");
        assert_eq!(keys.mem_stats(|_, _| 0).0, 20_000);
    }

    #[test]
    fn memo_slab_retain_exclusive_no_double_drop_and_immediate_release() {
        let map = MemoMap::with_bits(1);
        let drops = Arc::new(AtomicUsize::new(0));
        let value = |key| Arc::new(Counted { key, drops: drops.clone() });
        let mut observed = Vec::new();
        for key in 0..500 {
            let val = value(key);
            observed.push(Arc::downgrade(&val));
            map.insert(key, val);
        }
        unsafe { map.retain_exclusive(|k, _| k % 2 == 0); }
        assert_eq!(drops.load(Ordering::Relaxed), 250);
        for (i, weak) in observed.iter().enumerate() {
            assert_eq!(weak.strong_count(), usize::from(i % 2 == 0), "retained owners for key {i}");
        }
        for key in 500..700 { map.insert(key, value(key)); }
        assert_eq!(map.mem_stats(|_, _| 0).0, 450);
        drop(map);
        assert_eq!(drops.load(Ordering::Relaxed), 700);
    }

    #[test]
    fn memo_slab_unused_table_allocates_no_slabs() {
        let map = MemoMap::<u32, u32>::with_bits(16);
        let unused = || unsafe { (*map.table.load(Ordering::Acquire)).slabs.get().is_none() };
        assert!(unused());
        map.clear();
        assert!(unused());
        map.insert(1, 1);
        assert!(!unused());
        map.clear();
        assert!(unused());
    }

    #[test]
    fn memo_slab_kept_phase_stays_in_kept_heap() {
        use crate::zone_alloc;
        struct PhaseProbe;
        impl Clone for PhaseProbe {
            fn clone(&self) -> Self {
                assert!(!zone_alloc::in_compiler(), "insert_first cloned its value outside the kept phase");
                PhaseProbe
            }
        }
        fn assert_kept(p: *const u8) {
            assert!(!zone_alloc::burst_owns(p) && !zone_alloc::compiler_owns(p));
        }

        type Map = MemoMap<u32, PhaseProbe>;
        let map = Map::new_kept(8);
        {
            let _compiler = zone_alloc::compiler();
            let _job = zone_alloc::job("memo-slab", true);
            // Give each insertion path its own stripe so each has to allocate and grow a chunk.
            let keys = (0..).map(|k| (k, Map::hash_key(&k)))
                .filter(|&(_, h)| map.stripe_of(h) < 4).take(200);
            for (key, hash) in keys {
                match map.stripe_of(hash) {
                    0 => map.insert(key, PhaseProbe),
                    1 => { map.insert_first(key, PhaseProbe); }
                    2 => assert!(map.insert_if_absent_hashed(hash, key, PhaseProbe)),
                    _ => map.put_unless(key, PhaseProbe, |_| false),
                }
            }
        }
        let table = unsafe { &*map.table.load(Ordering::Acquire) };
        let slabs = table.slabs.get().unwrap();
        assert_kept(slabs.as_ptr().cast());
        for stripe in &slabs[..4] {
            let slab = unsafe { &*stripe.get() };
            assert!(slab.chunks.len() >= 2, "stripe never grew a second chunk");
            assert_kept(slab.chunks.as_ptr().cast());
            for chunk in &slab.chunks {
                assert_kept(chunk.data.as_ptr().cast());
            }
        }
    }

    #[test]
    fn slot_keys_wide_ids_concurrent_insert_and_drop() {
        // A byte value exercises a second L2 table cheaply.
        let wide = (1 << 22) + 1;
        let wide_keys = SlotKeys::new();
        wide_keys.reserve_for(wide as usize + 1);
        unsafe { wide_keys.insert_disjoint(wide, 17u8); }
        wide_keys.insert(wide, 19);
        assert_eq!(wide_keys.get(&wide), Some(17));
        assert!(wide_keys.get(&(wide - 1)).is_none());
        assert_eq!(wide_keys.mem_stats(|&id, _| { assert_eq!(id, wide); 0 }).0, 1);
        drop(wide_keys);

        let keys = SlotKeys::new();
        keys.reserve_for(2);
        let first = Arc::new(1u8);
        let duplicate = Arc::new(2u8);
        unsafe { keys.insert_disjoint(1, first.clone()); }
        // Hold the first writer between its successful claim and publication. A racing
        // insert must return with the winning value already visible.
        let cell = keys.cell(0).unwrap();
        cell.state.compare_exchange(SK_EMPTY, SK_WRITING, Ordering::AcqRel, Ordering::Acquire).unwrap();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let keys = &keys;
            let loser = duplicate.clone();
            scope.spawn(move || {
                CONTENDED.with(|signal| signal.set(Some(tx)));
                keys.insert(0, loser);
                assert_eq!(keys.get(&0).as_deref(), Some(&1));
            });
            rx.recv().unwrap();
            unsafe { (*cell.val.get()).write(first.clone()); }
            cell.state.store(SK_READY, Ordering::Release);
        });
        assert_eq!(keys.mem_stats(|_, _| 0).0, 2);
        assert_eq!(Arc::strong_count(&first), 3);
        drop(keys);
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(Arc::strong_count(&duplicate), 1);
    }
}

#[cfg(test)]
mod settle_tests {
    use super::{MemoMap, MemoTable, MEMO_RUN};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    #[test]
    fn walks_read_the_bucket_runs_in_use() {
        fn used_runs<K, V>(table: &MemoTable<K, V>) -> u32 {
            table.runs.iter().map(|word| word.load(Ordering::Acquire).count_ones()).sum()
        }

        let map = MemoMap::with_bits(14);
        let table = map.table.load(Ordering::Acquire);
        map.clear();
        assert_eq!(map.table.load(Ordering::Acquire), table, "clearing an unused table replaced it");
        assert!(map.graveyard.lock().unwrap_or_else(|e| e.into_inner()).is_empty(), "clearing an unused table retired it");
        assert_eq!(used_runs(unsafe { &*table }), 0, "an unused table has marked runs");

        let values: Vec<_> = (0..600).map(|_| Arc::new(vec![0u8; 16])).collect();
        map.insert(1, values[0].clone());
        assert!(Arc::ptr_eq(&map.insert_first(2, values[1].clone()), &values[1]), "insert first returned a different value");
        map.put_unless(3, values[2].clone(), |_| false);
        assert!((1..=3).contains(&used_runs(unsafe { &*table })), "three entries should mark one to three runs");
        assert_eq!(map.snapshot().len(), 3, "snapshot missed the first three entries");
        assert_eq!(map.mem_stats(|_, _| 0).0, 3, "memory stats missed the first three entries");

        for k in 4..=600 { map.insert(k, values[k - 1].clone()); }
        for (b, bucket) in unsafe { &*table }.buckets.iter().enumerate() {
            if !bucket.load(Ordering::Acquire).is_null() {
                let r = b >> MEMO_RUN;
                assert_ne!(unsafe { &*table }.runs[r / 64].load(Ordering::Acquire) & (1u64 << (r % 64)), 0, "a bucket with entries is in an unmarked run");
            }
        }
        assert_eq!(map.snapshot().len(), 600, "snapshot missed entries in used runs");
        assert_eq!(map.mem_stats(|_, _| 0).0, 600, "memory stats missed entries in used runs");

        unsafe { map.retain_exclusive(|k, _| k % 3 == 0); }
        assert_eq!(map.snapshot().len(), 200, "retain kept the wrong number of entries");
        for (i, v) in values.iter().enumerate() {
            assert_eq!(Arc::strong_count(v), if (i + 1) % 3 == 0 { 2 } else { 1 }, "retain did not keep or free the value for key {}", i + 1);
        }

        map.clear();
        let fresh = map.table.load(Ordering::Acquire);
        assert_ne!(fresh, table, "clearing a used table did not replace it");
        assert_eq!(map.graveyard.lock().unwrap_or_else(|e| e.into_inner()).as_slice(), &[table], "clearing a used table did not retire it");
        assert!(!map.contains(&3), "clear left a retained key in the map");
        assert_eq!(used_runs(unsafe { &*fresh }), 0, "the fresh table has marked runs");
        unsafe { map.reclaim(); }
        for (i, v) in values.iter().enumerate() {
            assert_eq!(Arc::strong_count(v), 1, "reclaim did not free the value for key {}", i + 1);
        }
    }

    #[test]
    fn exclusive_retain_frees_removed_and_retired_values() {
        let map = MemoMap::with_bits(1); // exercise collisions and head/middle/tail removal
        let values: Vec<_> = (0..40).map(|_| Arc::new(vec![0u8; 100])).collect();
        for (i, v) in values.iter().enumerate() { map.insert(i, v.clone()); }
        unsafe { map.retain_exclusive(|k, _| k % 2 == 0); }
        for (i, v) in values.iter().enumerate() {
            assert_eq!(map.contains(&i), i % 2 == 0);
            assert_eq!(Arc::strong_count(v), if i % 2 == 0 { 2 } else { 1 });
        }
        map.clear();
        map.insert(41, values[1].clone());
        unsafe { map.retain_exclusive(|_, _| false); }
        assert!(values.iter().all(|v| Arc::strong_count(v) == 1));
    }

    #[test]
    fn detach_empties_the_map_and_frees_the_entries_when_dropped() {
        let map = MemoMap::with_bits(2);
        let values: Vec<_> = (0..30).map(|_| Arc::new(vec![0u8; 100])).collect();
        for (i, v) in values.iter().enumerate() { map.insert(i, v.clone()); }
        map.clear(); // a retired table too
        map.insert(99, values[0].clone());
        let gone = unsafe { map.detach() };
        assert!((0..30).all(|i| !map.contains(&i)) && !map.contains(&99));
        assert_eq!(Arc::strong_count(&values[0]), 3, "detached, not freed");
        map.insert(5, values[5].clone()); // the map works on
        assert!(map.contains(&5));
        drop(gone);
        assert_eq!(Arc::strong_count(&values[0]), 1);
        assert_eq!(Arc::strong_count(&values[5]), 2);
    }
}
