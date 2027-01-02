//! The caches of a Git mount: its inflated objects and its raw pack bytes.

use super::*;

type GitCacheScope = fn(&dyn Fn() -> Arc<[u8]>) -> Arc<[u8]>;
pub(super) static GIT_CACHE_SCOPE: Lock<Option<GitCacheScope>> = Lock::new(None);

/// The resident JIT host runs the insertion once on its long-lived heap.
/// A mount can outlive the compiler job or app that first reads a blob.
pub fn set_git_cache_scope(scope: GitCacheScope) {
    *GIT_CACHE_SCOPE.lock() = Some(scope);
}

/// Runs `insert` in the cache scope: both the Arc and any new B-tree nodes escape. Pack I/O
/// and inflation stay in the caller's allocation scope.
fn in_git_cache_scope(insert: &dyn Fn() -> Arc<[u8]>) -> Arc<[u8]> {
    let scope = *GIT_CACHE_SCOPE.lock();
    match scope {
        Some(scope) => scope(insert),
        None => insert(),
    }
}

pub(super) fn cache_git_object(cache: &Lock<ObjectLruCache>, oid: [u8; 20], kind: u8, verified: bool, bytes: &[u8]) -> Arc<[u8]> {
    in_git_cache_scope(&|| {
        let data: Arc<[u8]> = Arc::from(bytes);
        cache.lock().insert(oid, CachedObject { kind, verified, data: data.clone() });
        data
    })
}

pub(super) fn cache_pack_chunk(cache: &Lock<PackChunkCache>, key: ChunkKey, bytes: &[u8]) -> Arc<[u8]> {
    in_git_cache_scope(&|| {
        let chunk: Arc<[u8]> = Arc::from(bytes);
        cache.lock().insert(key, chunk.clone());
        chunk
    })
}

/// One inflated pack object.
#[derive(Clone)]
pub(super) struct CachedObject {
    pub(super) kind: u8,
    /// The data hashed to its OID. A delta base goes in unchecked: the object built on it
    /// is what gets checked.
    pub(super) verified: bool,
    pub(super) data: Arc<[u8]>,
}

/// The bytes a mount may keep in each of its caches, whatever the RAM. Every mounted repo has
/// its own two, and what they drop is one store read away.
const GIT_CACHE_MOST: u64 = 32 << 20;

/// The bytes a mount may keep inflated: a 32nd of RAM up to `GIT_CACHE_MOST`.
pub(super) fn git_object_cap() -> usize {
    (pal().total_ram_bytes / 32).clamp(GIT_OBJECT_LRU_CAP as u64, GIT_CACHE_MOST) as usize
}

/// Raw pack bytes are read and kept in aligned chunks of this size. The pack builder keeps
/// objects of one kind and file name together (every `Cargo.toml`, then every `lib.rs`, ...),
/// and a delta's base sits near it, so one chunk read serves the many small objects a launch
/// reads side by side. Dense regions cost about the same per byte as 1 MiB reads; a lone small
/// object over-reads 4x less. Either is past the 64 KiB a store block cache keeps per read, so
/// pack bytes never displace store metadata there.
pub(super) const PACK_CHUNK_BYTES: usize = 256 << 10;

/// A chunk: the index of its pack in the mount, and its index within the pack's extent.
pub(super) type ChunkKey = (u16, u64);

/// The raw pack bytes a mount may keep: a 16th of RAM up to `GIT_CACHE_MOST`. A pack that
/// fits is read from the device once; a larger one cycles its oldest chunks.
pub(super) fn pack_chunk_cap() -> usize {
    (pal().total_ram_bytes / 16).min(GIT_CACHE_MOST) as usize
}

/// What one mounted repo's caches hold now, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitCacheUsage {
    pub objects: usize,
    pub object_cap: usize,
    pub chunks: usize,
    pub chunk_cap: usize,
}

impl GitTreeMount {
    /// For diagnostics (`base_git` gives the mount of a repo).
    pub fn cache_usage(&self) -> GitCacheUsage {
        let (objects, object_cap) = { let c = self.objects.lock(); (c.used_bytes, c.cap_bytes) };
        let (chunks, chunk_cap) = { let c = self.chunks.lock(); (c.used_bytes, c.cap_bytes) };
        GitCacheUsage { objects, object_cap, chunks, chunk_cap }
    }
}

const NIL: u32 = u32::MAX;

/// One entry and its neighbours in recency order, by slot number.
struct Slot<K, V> {
    key: K,
    value: Option<V>,
    newer: u32,
    older: u32,
}

/// Entries by key, also linked from newest to oldest: a hit, a replacement and an eviction
/// each relink a constant number of slots.
pub(super) struct RecencyMap<K, V> {
    index: BTreeMap<K, u32>,
    slots: Vec<Slot<K, V>>,
    free: Vec<u32>,
    newest: u32,
    oldest: u32,
}

impl<K: Ord + Copy, V> RecencyMap<K, V> {
    const fn new() -> Self {
        Self { index: BTreeMap::new(), slots: Vec::new(), free: Vec::new(), newest: NIL, oldest: NIL }
    }

    fn unlink(&mut self, at: u32) {
        let Slot { newer, older, .. } = self.slots[at as usize];
        match newer { NIL => self.newest = older, n => self.slots[n as usize].older = older }
        match older { NIL => self.oldest = newer, o => self.slots[o as usize].newer = newer }
    }

    fn link_newest(&mut self, at: u32) {
        let older = core::mem::replace(&mut self.newest, at);
        let slot = &mut self.slots[at as usize];
        (slot.newer, slot.older) = (NIL, older);
        match older { NIL => self.oldest = at, o => self.slots[o as usize].newer = at }
    }

    /// The value, without counting as a use.
    fn peek(&self, key: &K) -> Option<&V> {
        self.slots[*self.index.get(key)? as usize].value.as_ref()
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let at = *self.index.get(key)?;
        if self.newest != at {
            self.unlink(at);
            self.link_newest(at);
        }
        self.slots[at as usize].value.as_ref()
    }

    /// Makes `value` the newest and returns the one it replaces, whose slot it keeps.
    fn put(&mut self, key: K, value: V) -> Option<V> {
        if let Some(&at) = self.index.get(&key) {
            self.unlink(at);
            self.link_newest(at);
            return self.slots[at as usize].value.replace(value);
        }
        let slot = Slot { key, value: Some(value), newer: NIL, older: NIL };
        let at = match self.free.pop() {
            Some(at) => { self.slots[at as usize] = slot; at }
            None => { self.slots.push(slot); (self.slots.len() - 1) as u32 }
        };
        self.link_newest(at);
        self.index.insert(key, at);
        None
    }

    fn pop_oldest(&mut self) -> Option<V> {
        let at = self.oldest;
        if at == NIL { return None; }
        self.unlink(at);
        let slot = &mut self.slots[at as usize];
        self.index.remove(&slot.key);
        self.free.push(at);
        slot.value.take()
    }

    pub(super) fn clear(&mut self) { *self = Self::new(); }
}

/// Bounded LRU cache of inflated objects, one copy per OID.
pub(super) struct ObjectLruCache {
    pub(super) cap_bytes: usize,
    pub(super) used_bytes: usize,
    pub(super) map: RecencyMap<[u8; 20], CachedObject>,
}

impl ObjectLruCache {
    pub(super) fn new(cap_bytes: usize) -> Self {
        Self { cap_bytes, used_bytes: 0, map: RecencyMap::new() }
    }

    pub(super) fn get(&mut self, oid: &[u8; 20]) -> Option<CachedObject> {
        self.map.get(oid).cloned()
    }

    /// An unchecked object never replaces a checked one.
    pub(super) fn insert(&mut self, oid: [u8; 20], object: CachedObject) {
        let len = object.data.len();
        if len > self.cap_bytes || (!object.verified && self.map.peek(&oid).is_some_and(|old| old.verified)) {
            return;
        }
        self.used_bytes += len;
        if let Some(old) = self.map.put(oid, object) { self.used_bytes -= old.data.len(); }
        while self.used_bytes > self.cap_bytes {
            let Some(old) = self.map.pop_oldest() else { break };
            self.used_bytes -= old.data.len();
        }
    }
}

/// Bounded LRU cache of raw pack chunks, as read from the store. Every object inflated from
/// them is still checked against its OID.
pub(super) struct PackChunkCache {
    pub(super) cap_bytes: usize,
    pub(super) used_bytes: usize,
    map: RecencyMap<ChunkKey, Arc<[u8]>>,
}

impl PackChunkCache {
    pub(super) fn new(cap_bytes: usize) -> Self {
        Self { cap_bytes, used_bytes: 0, map: RecencyMap::new() }
    }

    pub(super) fn get(&mut self, key: &ChunkKey) -> Option<Arc<[u8]>> {
        self.map.get(key).cloned()
    }

    pub(super) fn insert(&mut self, key: ChunkKey, chunk: Arc<[u8]>) {
        if chunk.len() > self.cap_bytes { return; }
        self.used_bytes += chunk.len();
        if let Some(old) = self.map.put(key, chunk) { self.used_bytes -= old.len(); }
        while self.used_bytes > self.cap_bytes {
            let Some(old) = self.map.pop_oldest() else { break };
            self.used_bytes -= old.len();
        }
    }

    /// Forgets every chunk, so the next read of each goes to the device again.
    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.used_bytes = 0;
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    fn object(byte: u8, len: usize) -> CachedObject {
        CachedObject { kind: 3, verified: true, data: alloc::vec![byte; len].into() }
    }

    /// OIDs from newest to oldest, with every back link and the byte count checked.
    fn order(cache: &ObjectLruCache) -> Vec<u8> {
        let map = &cache.map;
        let (mut at, mut newer, mut bytes, mut out) = (map.newest, NIL, 0, Vec::new());
        while at != NIL {
            let slot = &map.slots[at as usize];
            assert_eq!((slot.newer, map.index[&slot.key]), (newer, at));
            bytes += slot.value.as_ref().unwrap().data.len();
            out.push(slot.key[0]);
            (newer, at) = (at, slot.older);
        }
        assert_eq!((map.oldest, out.len(), bytes), (newer, map.index.len(), cache.used_bytes));
        assert_eq!(map.slots.len(), map.index.len() + map.free.len());
        out
    }

    #[test]
    fn object_lru_evicts_by_recency_and_reuses_slots() {
        let mut cache = ObjectLruCache::new(40);
        for i in 0..4 { cache.insert([i; 20], object(i, 10)); }
        assert!(cache.get(&[0; 20]).is_some());
        assert_eq!(order(&cache), [0, 3, 2, 1]);
        cache.insert([4; 20], object(4, 10));
        assert_eq!(order(&cache), [4, 0, 3, 2], "the hit saved the first object");
        cache.insert([5; 20], object(5, 25));
        assert_eq!(order(&cache), [5, 4], "a large object evicts as many as it needs");
        cache.insert([4; 20], object(4, 12));
        assert_eq!(order(&cache), [4, 5], "a replacement is a use");
        cache.insert([6; 20], object(6, 41));
        assert_eq!(order(&cache), [4, 5], "an object over the cap is not kept");

        // Against a plain list, over a fixed mix of hits, replacements and evictions.
        let mut model: Vec<(u8, usize)> = alloc::vec![(4, 12), (5, 25)];
        let mut seed = 7u32;
        for _ in 0..4000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let (key, len) = ((seed >> 16) as u8 % 16, (seed >> 24) as usize % 14);
            let held = model.iter().position(|&(k, _)| k == key);
            if seed & 0x8000 != 0 {
                assert_eq!(cache.get(&[key; 20]).map(|o| o.data.len()), held.map(|i| model[i].1));
                if let Some(i) = held { let hit = model.remove(i); model.insert(0, hit); }
            } else {
                cache.insert([key; 20], object(key, len));
                if let Some(i) = held { model.remove(i); }
                model.insert(0, (key, len));
                while model.iter().map(|&(_, n)| n).sum::<usize>() > 40 { model.pop(); }
            }
            assert_eq!(order(&cache), model.iter().map(|&(k, _)| k).collect::<Vec<_>>());
        }
        assert!(cache.map.slots.len() <= 17, "slots are reused");
    }

    #[test]
    fn git_cache_caps_follow_ram_up_to_their_bound() {
        let _guard = test_env::TEST_SERIAL.lock().unwrap();
        test_env::install_fresh_store(64);
        let (ram, most) = (pal().total_ram_bytes as usize, GIT_CACHE_MOST as usize);
        assert_eq!(git_object_cap(), (ram / 32).clamp(GIT_OBJECT_LRU_CAP, most));
        assert_eq!(pack_chunk_cap(), (ram / 16).min(most));
    }

    #[test]
    fn git_caches_hold_their_default_caps_under_a_sweep() {
        let cap = GIT_CACHE_MOST as usize;
        let (mut objects, mut chunks) = (ObjectLruCache::new(cap), PackChunkCache::new(cap));
        // Shared bytes: the sweep of a pack four times the cap costs no memory of its own.
        let chunk: Arc<[u8]> = alloc::vec![0; PACK_CHUNK_BYTES].into();
        let sweep = 4 * cap / PACK_CHUNK_BYTES;
        for i in 0..sweep {
            let mut oid = [0; 20];
            oid[..8].copy_from_slice(&(i as u64).to_le_bytes());
            objects.insert(oid, CachedObject { kind: 3, verified: true, data: chunk.clone() });
            chunks.insert((0, i as u64), chunk.clone());
            assert!(objects.used_bytes <= cap && chunks.used_bytes <= cap);
        }
        assert_eq!((objects.used_bytes, chunks.used_bytes), (cap, cap));
        let kept = cap / PACK_CHUNK_BYTES;
        assert_eq!(Arc::strong_count(&chunk), 1 + 2 * kept, "what was evicted is let go");
        assert!(chunks.get(&(0, (sweep - kept) as u64)).is_some() && chunks.get(&(0, (sweep - kept - 1) as u64)).is_none());
    }

    #[test]
    fn pack_chunks_stay_within_their_budget() {
        let chunk = |byte: u8, len: usize| -> Arc<[u8]> { alloc::vec![byte; len].into() };
        let keys = |cache: &PackChunkCache| {
            let (mut at, mut out) = (cache.map.newest, Vec::new());
            while at != NIL { let slot = &cache.map.slots[at as usize]; out.push(slot.key.1); at = slot.older; }
            out
        };
        let mut cache = PackChunkCache::new(30);
        for i in 0..3 { cache.insert((0, i), chunk(i as u8, 10)); }
        assert_eq!(cache.get(&(0, 0)).as_deref(), Some(&[0u8; 10][..]));
        cache.insert((1, 0), chunk(9, 10));
        assert_eq!((keys(&cache), cache.used_bytes), (alloc::vec![0, 0, 2], 30), "the oldest chunk left, the hit stayed");
        assert!(cache.get(&(0, 1)).is_none());
        cache.insert((0, 5), chunk(5, 31));
        assert_eq!((keys(&cache).len(), cache.used_bytes), (3, 30), "a chunk over the budget is not kept");
        cache.insert((0, 2), chunk(2, 25));
        assert_eq!((keys(&cache), cache.used_bytes), (alloc::vec![2], 25), "a replacement evicts down to the budget");
        cache.clear();
        assert_eq!((keys(&cache).len(), cache.used_bytes), (0, 0));
        assert!(cache.get(&(0, 2)).is_none());
    }
}
