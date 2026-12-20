use crate::{Config, Page, PageId, Result, PAGE_SIZE};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

const SHARDS: usize = 16;

struct Budget {
    limit: usize,
    used: AtomicUsize,
    peak: AtomicUsize,
}

impl Budget {
    fn new(limit: usize) -> Self { Self { limit, used: AtomicUsize::new(0), peak: AtomicUsize::new(0) } }

    // Admission orders only the counter. Each owner publishes its own page.
    fn reserve(&self) -> bool {
        self.used.try_update(Ordering::Relaxed, Ordering::Relaxed, |used|
            used.checked_add(PAGE_SIZE).filter(|&n| n <= self.limit))
            .inspect(|used| { self.peak.fetch_max(*used + PAGE_SIZE, Ordering::Relaxed); }).is_ok()
    }

    fn release(&self, pages: usize) {
        if pages > 0 { self.used.fetch_sub(pages * PAGE_SIZE, Ordering::Relaxed); }
    }
}

/// Shared admission for resident page images. Scratch buffers, metadata and
/// pages in use by callers after eviction are outside these two limits.
/// Each database incarnation owns its CLOCKs. Only admission charges move
/// between them. Dirty pages spill when the shared allowance is exhausted.
pub struct ProfilePageBudget {
    cache: Budget,
    dirty: Budget,
    evictions: AtomicUsize,
    hand: AtomicUsize,
    // Weak eviction candidates only. No page or page ID crosses databases.
    clocks: [Mutex<VecDeque<Weak<Shard>>>; SHARDS],
}

impl Default for ProfilePageBudget {
    fn default() -> Self {
        let config = Config::default();
        Self::new(config.cache_bytes, config.tx_dirty_budget)
    }
}

impl ProfilePageBudget {
    pub fn new(max_profile_cache_bytes: usize, max_profile_dirty_bytes: usize) -> Self {
        Self {
            cache: Budget::new(max_profile_cache_bytes),
            dirty: Budget::new(max_profile_dirty_bytes),
            evictions: AtomicUsize::new(0),
            hand: AtomicUsize::new(0),
            clocks: std::array::from_fn(|_| Mutex::default()),
        }
    }
    pub fn evictions(&self) -> usize { self.evictions.load(Ordering::Relaxed) }
    pub fn peak_cache_bytes(&self) -> usize { self.cache.peak.load(Ordering::Relaxed) }
    pub fn peak_dirty_bytes(&self) -> usize { self.dirty.peak.load(Ordering::Relaxed) }
    pub fn cache_bytes(&self) -> usize { self.cache.used.load(Ordering::Relaxed) }
    pub fn dirty_bytes(&self) -> usize { self.dirty.used.load(Ordering::Relaxed) }
    pub(crate) fn reserve_dirty(&self) -> bool { self.dirty.reserve() }
    pub(crate) fn release_dirty(&self, pages: usize) { self.dirty.release(pages) }

    // Rotate across shard numbers even when all misses target the same one.
    // Queue locks only guard weak candidates. Never wait on another CLOCK
    // while holding our own. A victim transfers its charge directly.
    fn reclaim(&self) -> bool {
        let start = self.hand.fetch_add(1, Ordering::Relaxed) % SHARDS;
        for i in start..start + SHARDS {
            let mut clocks = self.clocks[i % SHARDS].lock().unwrap();
            for _ in 0..clocks.len() {
                let weak = clocks.pop_front().unwrap();
                let Some(shard) = weak.upgrade() else { continue };
                clocks.push_back(weak);
                let Ok(mut clock) = shard.try_lock() else { continue };
                if !clock.slots.is_empty() {
                    drop(clocks);
                    let at = clock.victim();
                    clock.remove(at);
                    return true
                }
            }
        }
        // A concurrent invalidation or close may have freed a charge.
        self.cache.reserve()
    }
}

struct Entry {
    id: PageId,
    recent: bool,
    bytes: Arc<Page>,
}

type Shard = Mutex<Clock>;

struct Clock {
    budget: Arc<ProfilePageBudget>,
    capacity: usize,
    generation: u64,
    hand: usize,
    slots: Vec<Entry>,
    index: HashMap<PageId, usize>,
}

impl Clock {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.index.clear();
        self.release_pages();
        self.hand = 0;
    }

    fn release_pages(&mut self) {
        let pages = self.slots.len();
        self.slots.clear();
        self.budget.cache.release(pages);
    }

    fn victim(&mut self) -> usize {
        self.budget.evictions.fetch_add(1, Ordering::Relaxed);
        loop {
            let at = self.hand;
            self.hand = (at + 1) % self.slots.len();
            let old = &mut self.slots[at];
            if !old.recent { return at }
            old.recent = false;
        }
    }

    fn remove(&mut self, at: usize) {
        let old = self.slots.swap_remove(at);
        self.index.remove(&old.id);
        if at < self.slots.len() { self.index.insert(self.slots[at].id, at); }
        if self.hand >= self.slots.len() { self.hand = 0; }
    }

    fn insert(&mut self, id: PageId, bytes: Arc<Page>) {
        if self.capacity == 0 || self.index.contains_key(&id) { return }
        let entry = Entry { id, recent: true, bytes };
        if self.slots.len() < self.capacity && (self.budget.cache.reserve() || self.budget.reclaim()) {
            self.index.insert(id, self.slots.len());
            self.slots.push(entry);
        } else if !self.slots.is_empty() {
            let at = self.victim();
            self.index.remove(&self.slots[at].id);
            self.slots[at] = entry;
            self.index.insert(id, at);
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) { self.release_pages(); }
}

/// A cache belongs to one open database incarnation. A shard generation
/// protects even misses without retaining a history of invalidated IDs.
pub(crate) struct Cache {
    shards: Vec<Arc<Shard>>,
}
impl Cache {
    pub fn new(bytes: usize, budget: &Arc<ProfilePageBudget>) -> Self {
        let pages = bytes.min(budget.cache.limit) / PAGE_SIZE;
        let shards = (0..pages.clamp(1, SHARDS)).map(|i| {
            let capacity = pages / SHARDS + usize::from(i < pages % SHARDS);
            let shard = Arc::new(Mutex::new(Clock {
                capacity, budget: budget.clone(), generation: 0, hand: 0,
                slots: Vec::new(), index: HashMap::new(),
            }));
            if capacity > 0 {
                let mut clocks = budget.clocks[i].lock().unwrap();
                // Sweep stale candidates before growing the queue.
                if clocks.len() == clocks.capacity() { clocks.retain(|c| c.strong_count() > 0); }
                clocks.push_back(Arc::downgrade(&shard));
            }
            shard
        }).collect();
        Self { shards }
    }
    pub fn bytes(&self) -> usize {
        self.shards.iter().map(|s| s.lock().unwrap().slots.len() * PAGE_SIZE).sum()
    }
    pub fn clear(&self) {
        for shard in &self.shards { shard.lock().unwrap().clear(); }
    }
    // Existing snapshots can still read the old files after a delete, but
    // neither they nor an in-flight miss should refill a retired cache.
    pub fn retire(&self) {
        for shard in &self.shards {
            let mut c = shard.lock().unwrap();
            c.capacity = 0;
            c.clear();
        }
    }
    pub fn invalidate(&self, id: PageId) {
        let mut c = self.shards[id as usize % self.shards.len()].lock().unwrap();
        c.generation = c.generation.wrapping_add(1);
        if let Some(&i) = c.index.get(&id) {
            c.remove(i);
            c.budget.cache.release(1);
        }
    }
    pub fn read(&self, id: PageId, load: impl FnOnce() -> Result<Page>) -> Result<Arc<Page>> {
        let shard = &self.shards[id as usize % self.shards.len()];
        let generation = {
            let mut c = shard.lock().unwrap();
            if let Some(&i) = c.index.get(&id) {
                c.slots[i].recent = true;
                return Ok(c.slots[i].bytes.clone())
            }
            c.generation
        };
        let page = Arc::new(load()?);
        let mut c = shard.lock().unwrap();
        if c.generation == generation {
            c.insert(id, page.clone());
        }
        Ok(page)
    }
}

#[test]
fn stale_completion_and_clock_budget() {
    let budget = Arc::new(ProfilePageBudget::new(16 * PAGE_SIZE, 0));
    let c = Cache::new(16 * PAGE_SIZE, &budget);
    c.read(2, || {
        c.invalidate(2);
        Ok([1; PAGE_SIZE])
    }).unwrap();
    assert_eq!(c.bytes(), 0);
    for id in 2..400 {
        c.read(id, || Ok([2; PAGE_SIZE])).unwrap();
        assert!(c.bytes() <= 16 * PAGE_SIZE);
    }
    assert_eq!(c.bytes(), 16 * PAGE_SIZE);
    assert_eq!(budget.cache_bytes(), c.bytes());
    c.invalidate(399);
    assert_eq!(budget.cache_bytes(), 15 * PAGE_SIZE);
    c.clear();
    assert_eq!(budget.cache_bytes(), 0);
}

#[test]
fn pressure_on_one_shard_reaches_every_idle_clock() {
    let limit = SHARDS * PAGE_SIZE;
    let budget = Arc::new(ProfilePageBudget::new(limit, 0));
    let idle = Cache::new(limit, &budget);
    for id in 0..SHARDS as u64 {
        idle.read(id, || Ok([0; PAGE_SIZE])).unwrap();
    }
    assert_eq!(idle.bytes(), limit);
    let active: Vec<_> = (0..SHARDS).map(|_| Cache::new(PAGE_SIZE, &budget)).collect();
    for cache in &active {
        cache.read(2, || Ok([1; PAGE_SIZE])).unwrap();
    }
    assert_eq!(idle.bytes(), 0);
    assert_eq!(budget.cache_bytes(), limit);
    assert!(active.iter().all(|c| c.bytes() == PAGE_SIZE));
}

#[test]
fn busy_clock_bypasses_admission_then_transfers_its_charge() {
    let budget = Arc::new(ProfilePageBudget::new(PAGE_SIZE, 0));
    let a = Cache::new(PAGE_SIZE, &budget);
    let b = Cache::new(PAGE_SIZE, &budget);
    let old = a.read(2, || Ok([1; PAGE_SIZE])).unwrap();
    let busy = a.shards[0].lock().unwrap();
    assert_eq!(b.read(2, || Ok([2; PAGE_SIZE])).unwrap()[0], 2);
    assert_eq!(b.bytes(), 0);
    drop(busy);
    b.read(2, || Ok([2; PAGE_SIZE])).unwrap();
    assert_eq!(a.bytes(), 0);
    assert_eq!(b.bytes(), PAGE_SIZE);
    assert_eq!(budget.cache_bytes(), PAGE_SIZE);
    assert_eq!(old[0], 1);
}
