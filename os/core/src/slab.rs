//! Slab allocator with per-core magazines and two disjoint pools.
//!
//! * `PoolKind::OsJit` grows page by page from a `SlabPageSource` up to a byte cap and gives
//!   empty pages back.
//! * `PoolKind::HardRt` is filled once at boot from its own frame reservation. It never asks the
//!   page source for memory and never shares a page or a magazine with OsJit.
//!
//! The fast path pops or pushes a slot in the calling core's magazine (the kernel does this with
//! local interrupts off: no lock, no atomic). A magazine refills or drains in batches from its
//! pool only when it runs empty or full. Every slab page starts with a `SlabHeader`, so a freed
//! pointer finds its own pool and class by masking, and can only ever go back where it came from.

use crate::hal::{HalError, VirtAddr};
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

pub use crate::abi::SLAB_MAGIC;
pub const SLAB_CLASSES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];
pub const SLAB_CLASS_COUNT: usize = 8;
pub const SLAB_MAX_SIZE: usize = 2048;
pub use makepad_os_abi::rt::MAX_CPUS;
pub const MAG_CAP: usize = 32;
pub const MAG_BATCH: usize = 16;

/// Intrusive return lists. A slot remains charged to its slab while queued.
pub struct RemoteFreeStacks {
    heads: [AtomicPtr<u8>; SLAB_CLASS_COUNT],
}

impl RemoteFreeStacks {
    pub const fn new() -> Self {
        Self { heads: [const { AtomicPtr::new(ptr::null_mut()) }; SLAB_CLASS_COUNT] }
    }

    /// # Safety
    /// `slot` must be a uniquely owned, pointer-aligned freed slot of `class`, large
    /// enough for a pointer, and must remain allocated until detached by a consumer.
    #[inline]
    pub unsafe fn push(&self, class: usize, slot: *mut u8) {
        debug_assert!(!slot.is_null());
        let head = &self.heads[class];
        let mut current = head.load(Ordering::Relaxed);
        loop {
            slot.cast::<*mut u8>().write(current);
            match head.compare_exchange_weak(current, slot, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Detach the entire chain. A producer only compares the address of the old head
    /// and never reads its links, so reuse of a head address cannot lose a node.
    #[inline]
    pub fn drain_all(&self, class: usize) -> *mut u8 {
        self.heads[class].swap(ptr::null_mut(), Ordering::Acquire)
    }

    /// # Safety
    /// `head` must be a uniquely owned chain detached by `drain_all`, or null.
    #[inline]
    pub unsafe fn for_each_drained(mut head: *mut u8, mut f: impl FnMut(*mut u8)) {
        while !head.is_null() {
            let next = head.cast::<*mut u8>().read();
            f(head);
            head = next;
        }
    }
}

impl Default for RemoteFreeStacks {
    fn default() -> Self { Self::new() }
}

/// How many slots of `class` a core's magazine may hold. Classes of 1024 B and up hold at most
/// three slots a page (1024 B: three beside the page's header; `Box<Thread>` is 2048 B: one), so
/// a magazine of them would keep whole pages
/// per core: they bypass the magazines (`0`) and go straight to their pool, so an allocation on
/// one core freed on another never leaves a page cached where no one takes it again. Smaller
/// classes keep `MAG_CAP`.
pub const fn mag_cap(class: usize) -> usize {
    if class < SLAB_CLASS_COUNT && SLAB_CLASSES[class] >= 1024 {
        0
    } else {
        MAG_CAP
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolKind {
    OsJit = 0,
    HardRt = 1,
}

#[repr(C, align(64))]
pub struct SlabHeader {
    pub magic: u64,
    pub pool: PoolKind,
    pub class_idx: u8,
    pub total_slots: u16,
    pub free_count: u16,
    pub owner_core: u16,
    pub free_head: u32,   // byte offset within the page of the first free slot (0 = none)
    pub next_slab: usize, // partial-list links inside the pool
    pub prev_slab: usize,
}
const _: () = assert!(core::mem::size_of::<SlabHeader>() == 64);

/// Smallest class that holds `size` bytes at `align`.
pub fn class_for(size: usize, align: usize) -> Option<usize> {
    let need = size.max(align).max(1);
    SLAB_CLASSES.iter().position(|&c| c >= need)
}

pub trait SlabPageSource {
    /// One page, `PAGE_SIZE` bytes and `PAGE_SIZE`-aligned.
    fn alloc_slab_page(&mut self) -> Option<VirtAddr>;
    fn free_slab_page(&mut self, page: VirtAddr);
}

pub struct Magazine {
    count: usize,
    slots: [usize; MAG_CAP],
}

impl Magazine {
    pub const fn new() -> Self {
        Self { count: 0, slots: [0; MAG_CAP] }
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn is_full(&self) -> bool {
        self.count == MAG_CAP
    }
    pub fn pop(&mut self) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        Some(self.slots[self.count])
    }
    pub fn push(&mut self, slot: usize) -> bool {
        if self.count == MAG_CAP {
            return false;
        }
        self.slots[self.count] = slot;
        self.count += 1;
        true
    }
}

impl Default for Magazine {
    fn default() -> Self {
        Self::new()
    }
}

/// The most bytes one class keeps in one core's magazine of a [`ChunkLists`] heap.
const CHUNK_MAG_BYTES: usize = 16 << 10;

/// How many chunks of `size` bytes a core's magazine may hold in front of a [`ChunkLists`].
pub const fn chunk_mag_cap(size: usize) -> usize {
    let n = CHUNK_MAG_BYTES / size;
    if n < MAG_CAP { n } else { MAG_CAP }
}

/// The shared side of a heap whose chunks carry no slab header and whose pages never go back: a
/// free list per class, threaded through the free chunks. Each core works from its own
/// [`Magazine`]s and comes here, under the heap's lock, for a batch.
pub struct ChunkLists<const CLASSES: usize> {
    heads: [usize; CLASSES],
}

impl<const CLASSES: usize> ChunkLists<CLASSES> {
    pub const fn new() -> Self {
        Self { heads: [0; CLASSES] }
    }

    pub fn is_empty(&self, class: usize) -> bool {
        self.heads[class] == 0
    }

    /// # Safety
    /// `chunk` must be a free, pointer-aligned chunk of `class` that nobody else holds.
    pub unsafe fn push(&mut self, class: usize, chunk: usize) {
        (chunk as *mut usize).write(self.heads[class]);
        self.heads[class] = chunk;
    }

    /// Moves up to `n` chunks into `mag`, as many as there are and it has room for.
    pub fn fill(&mut self, class: usize, mag: &mut Magazine, n: usize) {
        for _ in 0..n {
            let chunk = self.heads[class];
            if chunk == 0 || !mag.push(chunk) {
                break;
            }
            // SAFETY: a chunk on the list is free and starts with the link `push` wrote.
            self.heads[class] = unsafe { (chunk as *const usize).read() };
        }
    }

    /// Takes up to `n` chunks back from `mag`.
    ///
    /// # Safety
    /// The magazine must hold free chunks of `class` only.
    pub unsafe fn drain(&mut self, class: usize, mag: &mut Magazine, n: usize) {
        for _ in 0..n {
            let Some(chunk) = mag.pop() else { break };
            self.push(class, chunk);
        }
    }
}

/// One core's magazines: a set per pool, so the pools never mix even here.
pub struct PerCpuSlabCache {
    mags: [[Magazine; SLAB_CLASS_COUNT]; 2],
}

impl PerCpuSlabCache {
    pub const fn new() -> Self {
        Self { mags: [const { [const { Magazine::new() }; SLAB_CLASS_COUNT] }; 2] }
    }
    pub fn mag_mut(&mut self, pool: PoolKind, class: usize) -> &mut Magazine {
        &mut self.mags[pool as usize][class]
    }
}

impl Default for PerCpuSlabCache {
    fn default() -> Self {
        Self::new()
    }
}

/// The shared part of one pool: its slab pages and its budget.
pub struct SlabPool<const PAGE_SIZE: usize> {
    kind: PoolKind,
    partial: [usize; SLAB_CLASS_COUNT], // slabs with at least one free slot
    free_pages: usize,                  // HardRt: prepopulated pages not yet formatted
    free_page_count: usize,
    committed_bytes: usize,
    cap_bytes: usize,
}

// The raw addresses inside are slab pages the pool owns.
unsafe impl<const PAGE_SIZE: usize> Send for SlabPool<PAGE_SIZE> {}

impl<const PAGE_SIZE: usize> SlabPool<PAGE_SIZE> {
    /// `cap_bytes` bounds an OsJit pool; a HardRt pool is bounded by what it was given.
    pub const fn new(kind: PoolKind, cap_bytes: usize) -> Self {
        Self { kind, partial: [0; SLAB_CLASS_COUNT], free_pages: 0, free_page_count: 0, committed_bytes: 0, cap_bytes }
    }

    pub fn kind(&self) -> PoolKind {
        self.kind
    }
    pub fn committed_bytes(&self) -> usize {
        self.committed_bytes
    }
    pub fn cap_bytes(&self) -> usize {
        self.cap_bytes
    }
    pub fn unformatted_pages(&self) -> usize {
        self.free_page_count
    }

    /// Hands a HardRt pool its pages, once at boot. Each must be `PAGE_SIZE` bytes, aligned and
    /// already mapped and touched; they stay with the pool for good.
    pub fn prepopulate_rt_pool(&mut self, pages: &[VirtAddr]) {
        for page in pages {
            self.push_free_page(page.0 as usize);
            self.committed_bytes += PAGE_SIZE;
        }
        self.cap_bytes = self.committed_bytes;
    }

    fn push_free_page(&mut self, page: usize) {
        unsafe { (page as *mut usize).write(self.free_pages) };
        self.free_pages = page;
        self.free_page_count += 1;
    }

    fn pop_free_page(&mut self) -> Option<usize> {
        if self.free_pages == 0 {
            return None;
        }
        let page = self.free_pages;
        self.free_pages = unsafe { (page as *const usize).read() };
        self.free_page_count -= 1;
        Some(page)
    }

    fn header(page: usize) -> *mut SlabHeader {
        page as *mut SlabHeader
    }

    fn format(&mut self, page: usize, class: usize, owner_core: u16) {
        let size = SLAB_CLASSES[class];
        let first = core::mem::size_of::<SlabHeader>().next_multiple_of(size);
        let total = (PAGE_SIZE - first) / size;
        let mut head = 0u32;
        // Build the free list back to front so slots come out in address order.
        for i in (0..total).rev() {
            let off = first + i * size;
            unsafe { ((page + off) as *mut u32).write(head) };
            head = off as u32;
        }
        unsafe {
            Self::header(page).write(SlabHeader {
                magic: SLAB_MAGIC,
                pool: self.kind,
                class_idx: class as u8,
                total_slots: total as u16,
                free_count: total as u16,
                owner_core,
                free_head: head,
                next_slab: 0,
                prev_slab: 0,
            });
        }
    }

    unsafe fn link(&mut self, page: usize, class: usize) {
        let head = self.partial[class];
        let h = Self::header(page);
        (*h).next_slab = head;
        (*h).prev_slab = 0;
        if head != 0 {
            (*Self::header(head)).prev_slab = page;
        }
        self.partial[class] = page;
    }

    unsafe fn unlink(&mut self, page: usize, class: usize) {
        let h = Self::header(page);
        let (next, prev) = ((*h).next_slab, (*h).prev_slab);
        if prev != 0 {
            (*Self::header(prev)).next_slab = next;
        } else {
            self.partial[class] = next;
        }
        if next != 0 {
            (*Self::header(next)).prev_slab = prev;
        }
        (*h).next_slab = 0;
        (*h).prev_slab = 0;
    }

    /// One fresh slab page of `class`, formatted and on the partial list (HardRt: from the pool's
    /// own pages; OsJit: from `src`, within the cap). `None` when there is none to be had.
    fn grow(&mut self, class: usize, src: &mut impl SlabPageSource, owner_core: u16) -> Option<usize> {
        let fresh = match self.kind {
            PoolKind::HardRt => self.pop_free_page(),
            PoolKind::OsJit => {
                if self.committed_bytes + PAGE_SIZE > self.cap_bytes {
                    None
                } else {
                    let got = src.alloc_slab_page().map(|v| v.0 as usize);
                    if got.is_some() {
                        self.committed_bytes += PAGE_SIZE;
                    }
                    got
                }
            }
        }?;
        self.format(fresh, class, owner_core);
        unsafe { self.link(fresh, class) };
        Some(fresh)
    }

    /// One slot of `class` straight from the pool, no magazine (the classes `mag_cap` gives 0):
    /// from the first partial slab, or from one fresh page when there is none. O(1).
    /// `Err(OutOfMemory)` when the pool cannot grow.
    pub fn alloc_slot(&mut self, class: usize, src: &mut impl SlabPageSource, owner_core: u16) -> Result<usize, HalError> {
        if class >= SLAB_CLASS_COUNT {
            return Err(HalError::InvalidArg);
        }
        let page = match self.partial[class] {
            0 => self.grow(class, src, owner_core).ok_or(HalError::OutOfMemory)?,
            page => page,
        };
        unsafe {
            let h = Self::header(page);
            let off = (*h).free_head as usize;
            (*h).free_head = ((page + off) as *const u32).read();
            (*h).free_count -= 1;
            if (*h).free_count == 0 {
                self.unlink(page, class);
            }
            Ok(page + off)
        }
    }

    /// Moves free slots of `class` into `mag`, up to `MAG_BATCH`, from slabs that have some.
    /// The pool grows by one page, and only when the magazine would otherwise stay empty, so a
    /// class with one slot per page costs one page per refill, not sixteen.
    /// `Err(OutOfMemory)` only when not a single slot could be had.
    pub fn refill(&mut self, class: usize, mag: &mut Magazine, src: &mut impl SlabPageSource, owner_core: u16) -> Result<(), HalError> {
        while mag.len() < MAG_BATCH {
            let mut page = self.partial[class];
            if page == 0 {
                if !mag.is_empty() {
                    break;
                }
                let Some(fresh) = self.grow(class, src, owner_core) else { break };
                page = fresh;
            }
            unsafe {
                let h = Self::header(page);
                while mag.len() < MAG_BATCH && (*h).free_count > 0 {
                    let off = (*h).free_head as usize;
                    (*h).free_head = ((page + off) as *const u32).read();
                    (*h).free_count -= 1;
                    mag.push(page + off);
                }
                if (*h).free_count == 0 {
                    self.unlink(page, class);
                }
            }
        }
        if mag.is_empty() {
            Err(HalError::OutOfMemory)
        } else {
            Ok(())
        }
    }

    /// Returns one slot to its slab. A slab that becomes empty is released (OsJit: back to the
    /// page source; HardRt: back to the pool's own unformatted pages) unless it is the last
    /// partial slab of its class, which stays as the warm spare.
    ///
    /// # Safety
    /// `slot` must be a live allocation from this pool.
    pub unsafe fn free_slot(&mut self, slot: usize, src: &mut impl SlabPageSource) {
        let page = slot & !(PAGE_SIZE - 1);
        let h = Self::header(page);
        debug_assert!((*h).magic == SLAB_MAGIC && (*h).pool == self.kind);
        let class = (*h).class_idx as usize;
        (slot as *mut u32).write((*h).free_head);
        (*h).free_head = (slot - page) as u32;
        (*h).free_count += 1;
        if (*h).free_count == 1 {
            self.link(page, class);
        }
        if (*h).free_count == (*h).total_slots && ((*h).next_slab != 0 || (*h).prev_slab != 0) {
            self.unlink(page, class);
            (*h).magic = 0;
            match self.kind {
                PoolKind::HardRt => self.push_free_page(page),
                PoolKind::OsJit => {
                    self.committed_bytes -= PAGE_SIZE;
                    src.free_slab_page(VirtAddr(page as u64));
                }
            }
        }
    }

    /// Returns up to `n` slots from `mag` to their slabs.
    ///
    /// # Safety
    /// The magazine must hold slots of this pool only.
    pub unsafe fn drain(&mut self, mag: &mut Magazine, n: usize, src: &mut impl SlabPageSource) {
        for _ in 0..n {
            let Some(slot) = mag.pop() else { break };
            self.free_slot(slot, src);
        }
    }
}

/// The pool a live slab pointer belongs to, read from its page header; `None` when the page is
/// not a slab page.
///
/// # Safety
/// The page header must be readable. For a slab allocation the caller must keep
/// the slot live, so its page cannot be freed or reformatted during the lookup.
pub unsafe fn pool_of<const PAGE_SIZE: usize>(ptr: *const u8) -> Option<(PoolKind, usize)> {
    let page = ptr as usize & !(PAGE_SIZE - 1);
    let h = page as *const SlabHeader;
    if ptr::addr_of!((*h).magic).read() == SLAB_MAGIC {
        Some((ptr::addr_of!((*h).pool).read(), ptr::addr_of!((*h).class_idx).read() as usize))
    } else {
        None
    }
}

/// Both pools and every core's magazines behind one `&mut`: the allocator as host code and the
/// loader use it. The kernel wires the same parts with a lock per pool and its per-CPU area.
pub struct SlabAllocator<const PAGE_SIZE: usize> {
    pools: [SlabPool<PAGE_SIZE>; 2],
    caches: [PerCpuSlabCache; MAX_CPUS],
    rt_check: fn() -> bool,
}

impl<const PAGE_SIZE: usize> SlabAllocator<PAGE_SIZE> {
    /// `rt_check` answers "is the calling core in RT mode?"; an OsJit allocation is refused there.
    pub const fn new(osjit_cap_bytes: usize, rt_check: fn() -> bool) -> Self {
        Self {
            pools: [SlabPool::new(PoolKind::OsJit, osjit_cap_bytes), SlabPool::new(PoolKind::HardRt, 0)],
            caches: [const { PerCpuSlabCache::new() }; MAX_CPUS],
            rt_check,
        }
    }

    pub fn prepopulate_rt_pool(&mut self, pages: &[VirtAddr]) {
        self.pools[PoolKind::HardRt as usize].prepopulate_rt_pool(pages);
    }

    pub fn pool(&self, kind: PoolKind) -> &SlabPool<PAGE_SIZE> {
        &self.pools[kind as usize]
    }

    pub fn alloc(&mut self, core_id: usize, pool: PoolKind, size: usize, align: usize, src: &mut impl SlabPageSource) -> Result<*mut u8, HalError> {
        if pool == PoolKind::OsJit && (self.rt_check)() {
            return Err(HalError::Unsupported);
        }
        let class = class_for(size, align).ok_or(HalError::InvalidArg)?;
        if mag_cap(class) == 0 {
            return self.pools[pool as usize].alloc_slot(class, src, core_id as u16).map(|p| p as *mut u8);
        }
        let mag = self.caches[core_id].mag_mut(pool, class);
        if mag.is_empty() {
            self.pools[pool as usize].refill(class, mag, src, core_id as u16)?;
        }
        mag.pop().map(|p| p as *mut u8).ok_or(HalError::OutOfMemory)
    }

    /// Frees a slot into the calling core's magazine of the slot's own pool (a class without
    /// magazines straight into the pool); returns that pool.
    ///
    /// # Safety
    /// `ptr` must be a live allocation of this allocator.
    pub unsafe fn dealloc(&mut self, core_id: usize, ptr: *mut u8, src: &mut impl SlabPageSource) -> Result<PoolKind, HalError> {
        let (pool, class) = pool_of::<PAGE_SIZE>(ptr).ok_or(HalError::InvalidArg)?;
        if mag_cap(class) == 0 {
            self.pools[pool as usize].free_slot(ptr as usize, src);
            return Ok(pool);
        }
        let mag = self.caches[core_id].mag_mut(pool, class);
        if mag.is_full() {
            self.pools[pool as usize].drain(mag, MAG_BATCH, src);
        }
        mag.push(ptr as usize);
        Ok(pool)
    }

    /// Empties one core's magazines back into the pools (a core going offline; tests).
    pub fn flush_core(&mut self, core_id: usize, src: &mut impl SlabPageSource) {
        for pool in [PoolKind::OsJit, PoolKind::HardRt] {
            for class in 0..SLAB_CLASS_COUNT {
                let mag = self.caches[core_id].mag_mut(pool, class);
                unsafe { self.pools[pool as usize].drain(mag, MAG_CAP, src) };
            }
        }
    }
}

/// The list of mapped address ranges, free of kernel state: which range holds an address, and
/// how one is taken down in bounded steps.
///
/// An unmap marks its range dying under one lock hold and then takes the pages back chunk by
/// chunk, a hold each. A dying range answers no lookup, but keeps its addresses from being handed
/// out until the chunk that covers them is gone. It shrinks from the front, so the list itself is
/// the progress: whoever needs the addresses takes the next chunk instead of waiting.
#[cfg(any(test, feature = "alloc"))]
pub mod ranges {
    use crate::dtb::DtbMemRegion;
    use alloc::vec::Vec;
    use core::ops::Range;

    /// What a range is mapped as.
    pub trait RangeKind: Copy {
        /// The tombstone of this kind. A dying kind is its own.
        fn dying(self) -> Self;
        fn is_dying(self) -> bool;
        /// Whether a range of this kind and one of `next` that starts where it ends say the same
        /// as one range over both. Never for a kind whose range has a meaning as a whole.
        fn joins(self, next: Self) -> bool;
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Region<K> {
        pub base: u64,
        pub len: u64,
        pub kind: K,
    }

    impl<K> Region<K> {
        pub fn end(&self) -> u64 {
            self.base.saturating_add(self.len)
        }

        /// Whether the two ranges share an address. An empty range shares none.
        pub fn overlaps(&self, base: u64, len: u64) -> bool {
            len != 0 && self.len != 0 && self.base < base.saturating_add(len) && base < self.end()
        }
    }

    /// Leaves unmapped per lock hold. A translation table holds a whole number of chunks.
    const CHUNK_LEAVES: u64 = 128;

    pub const fn chunk_bytes(leaf: u64) -> u64 {
        CHUNK_LEAVES * leaf
    }

    /// Where the chunk that holds `at` ends, `end` at most. Past `at` whenever `end` is.
    fn chunk_end(at: u64, end: u64, leaf: u64) -> u64 {
        let step = chunk_bytes(leaf);
        end.min((at - at % step).saturating_add(step))
    }

    /// The regions, sorted by address and disjoint: a lookup is a binary search. Every change goes
    /// through a method that keeps the order, so the list hands out no mutable region.
    pub struct RegionList<K> {
        list: Vec<Region<K>>,
    }

    impl<K> core::ops::Deref for RegionList<K> {
        type Target = [Region<K>];
        fn deref(&self) -> &[Region<K>] {
            &self.list
        }
    }

    impl<K: RangeKind> Default for RegionList<K> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<K: RangeKind> RegionList<K> {
        pub const fn new() -> Self {
            Self { list: Vec::new() }
        }

        pub fn try_reserve(&mut self, extra: usize) -> Result<(), alloc::collections::TryReserveError> {
            self.list.try_reserve(extra)
        }

        /// Adds a region at its place, or nothing when it is empty. The caller made room for it and
        /// knows its addresses are free.
        pub fn push(&mut self, region: Region<K>) {
            if region.len == 0 { return; }
            let at = first_past(&self.list, region.base);
            debug_assert!(self.list.get(at).is_none_or(|next| region.end() <= next.base), "two regions overlap");
            self.list.insert(at, region);
        }

        pub fn retain(&mut self, keep: impl FnMut(&Region<K>) -> bool) {
            self.list.retain(keep);
        }

        /// Splits the region at `at` so a range can change on its own.
        pub fn split_at(&mut self, at: u64) {
            let i = first_past(&self.list, at);
            if let Some(&r) = self.list.get(i).filter(|r| r.base < at) {
                self.list[i].len = at - r.base;
                self.list.insert(i + 1, Region { base: at, len: r.end() - at, kind: r.kind });
            }
        }

        /// Makes the edges of `[base, base + len)` region edges and says which regions lie in it.
        fn isolate(&mut self, base: u64, len: u64) -> Range<usize> {
            self.split_at(base);
            self.split_at(base.saturating_add(len));
            overlap(&self.list, base, len)
        }

        /// Reserves both possible splits and `extra` new records before any mapping changes.
        pub fn reserve_edits(&mut self, base: u64, len: u64, extra: usize) -> bool {
            let splits = [base, base.saturating_add(len)].into_iter()
                .filter(|&at| self.list.get(first_past(&self.list, at)).is_some_and(|r| r.base < at))
                .count();
            self.list.try_reserve(splits + extra).is_ok()
        }

        /// Hands each region of `[base, base + len)` to `change`, front to back, until one fails.
        /// The caller reserved the splits, and joins what became alike (`coalesce`).
        pub fn change<E>(&mut self, base: u64, len: u64, mut change: impl FnMut(u64, u64, &mut K) -> Result<(), E>) -> Result<(), E> {
            let part = self.isolate(base, len);
            self.list[part].iter_mut().try_for_each(|r| change(r.base, r.len, &mut r.kind))
        }

        /// Drops the regions of `[base, base + len)`; `gone` gets the kind of each. The caller
        /// reserved the splits.
        pub fn remove(&mut self, base: u64, len: u64, mut gone: impl FnMut(K)) {
            let part = self.isolate(base, len);
            self.list.drain(part).for_each(|r| gone(r.kind));
        }

        /// Joins the regions that meet at an address in `[from, to]` and are alike. One pass over
        /// them, and one move of what follows.
        pub fn coalesce(&mut self, from: u64, to: u64) {
            let start = self.list.partition_point(|r| r.end() < from);
            let stop = start + self.list[start..].partition_point(|r| r.base <= to);
            if stop - start < 2 { return; }
            let mut last = start;
            for i in start + 1..stop {
                let r = self.list[i];
                let left = &mut self.list[last];
                if left.end() == r.base && (from..=to).contains(&r.base) && left.kind.joins(r.kind) {
                    left.len += r.len;
                } else {
                    last += 1;
                    self.list[last] = r;
                }
            }
            self.list.drain(last + 1..stop);
        }
    }

    /// The first region that ends past `at`: the one that holds it, or the next one.
    fn first_past<K>(regions: &[Region<K>], at: u64) -> usize {
        regions.partition_point(|r| r.end() <= at)
    }

    /// Which regions share an address with `[base, base + len)`.
    fn overlap<K>(regions: &[Region<K>], base: u64, len: u64) -> Range<usize> {
        let first = first_past(regions, base);
        let end = base.saturating_add(len);
        first..first + regions[first..].partition_point(|r| r.base < end && len != 0)
    }

    /// The regions of a sorted list that share an address with `[base, base + len)`, in order.
    pub fn overlapping<K>(regions: &[Region<K>], base: u64, len: u64) -> &[Region<K>] {
        &regions[overlap(regions, base, len)]
    }

    /// The first of the slots of `stride` bytes from `from` on that is free, together with the
    /// `lead` bytes before it (as far as `window` goes). None: `window` has no more.
    pub fn free_slot<K>(regions: &[Region<K>], window: Range<u64>, from: u64, stride: u64, lead: u64) -> Option<u64> {
        let mut base = from;
        loop {
            let stop = base.checked_add(stride).filter(|&stop| stop <= window.end)?;
            let start = base.saturating_sub(lead).max(window.start);
            let Some(hit) = overlapping(regions, start, stop - start).last() else { return Some(base) };
            // It ends past `base - lead`, so this is a later slot.
            let past = hit.end().checked_add(lead)? - from;
            base = from.checked_add(past.checked_next_multiple_of(stride)?)?;
        }
    }

    /// The live region of a sorted list that holds `va`.
    pub fn find<K: RangeKind>(regions: &[Region<K>], va: u64) -> Option<Region<K>> {
        regions.get(first_past(regions, va)).copied().filter(|r| va >= r.base && !r.kind.is_dying())
    }

    /// Marks `[base, base + len)` dying; `gone` gets the kind of each live region in it. The
    /// caller reserved the splits.
    pub fn tombstone<K: RangeKind>(regions: &mut RegionList<K>, base: u64, len: u64, mut gone: impl FnMut(K)) {
        if len == 0 { return; }
        let part = regions.isolate(base, len);
        for r in regions.list[part].iter_mut().filter(|r| !r.kind.is_dying()) {
            gone(r.kind);
            r.kind = r.kind.dying();
        }
    }

    /// Takes one chunk off a dying region that overlaps `[base, base + len)`; false when none
    /// does. `release` unmaps the chunk before its addresses are free again. Its flag says that
    /// this was the last of the region in some translation table, so that an empty one can go.
    pub fn retire_chunk<K: RangeKind>(
        regions: &mut RegionList<K>,
        base: u64,
        len: u64,
        leaf: u64,
        release: impl FnOnce(Region<K>, bool),
    ) -> bool {
        let part = overlap(regions, base, len);
        let Some(i) = part.into_iter().find(|&i| regions[i].kind.is_dying()) else { return false };
        let r = regions[i];
        let end = chunk_end(r.base, r.end(), leaf);
        let table = leaf * (leaf / 8);
        release(Region { base: r.base, len: end - r.base, kind: r.kind }, end == r.end() || end % table == 0);
        if end == r.end() {
            regions.list.remove(i);
        } else {
            regions.list[i] = Region { base: end, len: r.end() - end, kind: r.kind };
        }
        true
    }

    /// The first chunk of a live region at or after `from` and below `end`. It is never empty,
    /// so a walk that goes on from its end gets to `end`, inside a larger region too.
    pub fn live_chunk<K: RangeKind>(regions: &[Region<K>], from: u64, end: u64, leaf: u64) -> Option<Region<K>> {
        let len = end.checked_sub(from)?;
        let r = overlapping(regions, from, len).iter().find(|r| r.len != 0 && !r.kind.is_dying())?;
        let base = r.base.max(from);
        Some(Region { base, len: chunk_end(base, end.min(r.end()), leaf) - base, kind: r.kind })
    }

    /// How far the picture at `dma` may be read when it lies in one of a head's scanout
    /// `buffers`: to the end of the size the head shows now. `window` is what the display engine
    /// scans, so a head that is off, or shows memory that is not its own, grants nothing.
    pub fn scanout_picture(buffers: &[DtbMemRegion], window: DtbMemRegion, dma: u64) -> Option<u64> {
        let shown = window.size;
        if !buffers.iter().any(|b| b.base == window.base && shown <= b.size) {
            return None;
        }
        let buffer = buffers.iter().find(|b| dma >= b.base && dma - b.base < b.size)?;
        shown.checked_sub(dma - buffer.base).filter(|&left| left != 0)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::BTreeSet;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        use std::vec;

        const LEAF: u64 = 16384;
        const CHUNK: u64 = chunk_bytes(LEAF);
        const TABLE: u64 = 32 << 20;

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum K {
            Live(u32),
            Dying,
        }
        impl RangeKind for K {
            fn dying(self) -> Self {
                K::Dying
            }
            fn is_dying(self) -> bool {
                self == K::Dying
            }
            fn joins(self, next: Self) -> bool {
                self == next && !matches!(self, K::Dying | K::Live(WHOLE))
            }
        }
        /// A kind whose ranges stay apart.
        const WHOLE: u32 = u32::MAX;

        fn listed<const N: usize>(regions: [Region<K>; N]) -> RegionList<K> {
            let mut list = RegionList::new();
            regions.into_iter().for_each(|r| list.push(r));
            list
        }
        fn live(base: u64, len: u64, id: u32) -> Region<K> {
            Region { base, len, kind: K::Live(id) }
        }

        #[test]
        fn a_dying_range_answers_no_lookup_and_goes_in_bounded_chunks() {
            // It starts and ends inside a chunk, and leaves both ends of its region alone.
            let (lo, hi) = (TABLE + 3 * LEAF, 3 * TABLE - 5 * LEAF);
            let mut regions = listed([live(TABLE, 2 * TABLE, 1)]);
            assert!(regions.reserve_edits(lo, hi - lo, 0));
            let room = regions.list.capacity();
            let mut gone = Vec::new();
            tombstone(&mut regions, lo, hi - lo, |k| gone.push(k));
            tombstone(&mut regions, lo, hi - lo, |_| panic!("it is dying already"));
            assert_eq!((gone, regions.list.capacity()), (vec![K::Live(1)], room), "the splits were reserved");
            assert_eq!(find(&regions, lo), None);
            assert_eq!(live_chunk(&regions, lo, hi, LEAF), None);
            assert_eq!(find(&regions, lo - LEAF), Some(live(TABLE, 3 * LEAF, 1)));
            assert_eq!(find(&regions, hi), Some(live(hi, 5 * LEAF, 1)));

            let (mut at, mut prunes) = (lo, Vec::new());
            while retire_chunk(&mut regions, lo, hi - lo, LEAF, |chunk, prune| {
                assert_eq!(chunk.base, at, "front to back, each page once");
                assert!(chunk.len <= CHUNK && chunk.base / TABLE == (chunk.end() - 1) / TABLE);
                at = chunk.end();
                if prune {
                    prunes.push(at);
                }
            }) {
                assert!(at == hi || regions.iter().any(|r| r.overlaps(at, 1)), "what is still mapped stays taken");
                assert!(!regions.iter().any(|r| r.overlaps(lo, at - lo)), "what is unmapped is free at once");
            }
            assert_eq!((at, prunes), (hi, vec![2 * TABLE, hi]), "once per table");
            assert_eq!(regions.len(), 2);
        }

        #[test]
        fn a_decommit_walks_the_live_regions_alone() {
            let mut regions = listed([live(1 << 40, 3 * LEAF, 2), live(LEAF, 2 * CHUNK, 1)]);
            tombstone(&mut regions, 1 << 40, LEAF, |_| {});
            let (mut at, mut seen) = (0, Vec::new());
            while let Some(c) = live_chunk(&regions, at, 1 << 41, LEAF) {
                seen.push((c.base, c.len));
                at = c.end();
            }
            assert_eq!(seen, [(LEAF, CHUNK - LEAF), (CHUNK, CHUNK), (2 * CHUNK, LEAF), ((1 << 40) + LEAF, 2 * LEAF)]);
            assert_eq!(live_chunk(&regions, 0, 2 * LEAF, LEAF), Some(live(LEAF, LEAF, 1)), "it ends with the range");
        }

        #[test]
        fn a_walk_inside_a_larger_region_ends_with_its_range() {
            let regions = [live(TABLE, 2 * TABLE, 1)];
            let (lo, hi) = (TABLE + 3 * LEAF, TABLE + 2 * CHUNK + 5 * LEAF);
            let (mut at, mut seen) = (lo, Vec::new());
            while let Some(c) = live_chunk(&regions, at, hi, LEAF) {
                assert!(c.base == at && c.len != 0, "{c:?} makes no progress from {at:#x}");
                seen.push((c.base, c.len));
                at = c.end();
            }
            assert_eq!(seen, [(lo, CHUNK - 3 * LEAF), (TABLE + CHUNK, CHUNK), (TABLE + 2 * CHUNK, 5 * LEAF)]);
            assert_eq!(at, hi);
            assert_eq!(live_chunk(&regions, hi, hi, LEAF), None);
            assert_eq!(live_chunk(&regions, hi, lo, LEAF), None, "a range that ends before it starts");
        }

        #[test]
        fn an_empty_range_overlaps_nothing_and_changes_nothing() {
            let mid = TABLE + LEAF;
            let whole = live(TABLE, TABLE, 1);
            assert!(whole.overlaps(mid, 1) && !whole.overlaps(mid, 0) && !whole.overlaps(TABLE, 0));
            assert!(!live(mid, 0, 2).overlaps(TABLE, TABLE));
            assert!(live(u64::MAX - LEAF, LEAF, 3).overlaps(u64::MAX - 1, LEAF), "an end past the address space");
            assert_eq!(live_chunk(&[live(mid, 0, 2)], TABLE, 2 * TABLE, LEAF), None);

            let mut regions = listed([whole, live(3 * TABLE, 0, 2)]);
            tombstone(&mut regions, mid, 0, |_| panic!("nothing is in it"));
            assert_eq!(*regions, [whole], "not split either");
            tombstone(&mut regions, TABLE, TABLE, |_| {});
            assert!(!retire_chunk(&mut regions, mid, 0, LEAF, |_, _| panic!("nothing is in it")));
        }

        /// Threads map, fault, unmap and take the same addresses over again. Pages carry the
        /// mapping they belong to: none may outlive it, and none may be taken from a later one.
        #[test]
        fn racing_unmaps_help_each_other_and_never_touch_a_new_mapping() {
            struct Space {
                regions: RegionList<K>,
                pages: BTreeSet<(u64, u32)>,
            }
            const LEN: u64 = 5 * CHUNK;
            let space = Mutex::new(Space { regions: RegionList::new(), pages: BTreeSet::new() });
            let mapped = AtomicUsize::new(0);
            let drain = |base, len| {
                while {
                    let mut s = space.lock().unwrap();
                    let Space { regions, pages } = &mut *s;
                    retire_chunk(regions, base, len, LEAF, |chunk, _| {
                        pages.retain(|&(va, _)| va < chunk.base || va >= chunk.end());
                    })
                } {
                    std::thread::yield_now();
                }
            };
            std::thread::scope(|scope| {
                for t in 0..4u32 {
                    let (space, mapped, drain) = (&space, &mapped, &drain);
                    scope.spawn(move || {
                        for round in 0..100u32 {
                            let id = t * 1000 + round;
                            // Two of the threads fight over one range, the others over its parts.
                            let (base, len) = match t {
                                0 | 1 => (0, LEN),
                                2 => (0, 2 * CHUNK),
                                _ => (2 * CHUNK, LEN - 2 * CHUNK),
                            };
                            drain(base, len);
                            {
                                let mut s = space.lock().unwrap();
                                if s.regions.iter().any(|r| r.overlaps(base, len)) {
                                    continue;
                                }
                                assert!(!s.pages.iter().any(|&(va, _)| va >= base && va < base + len), "a page outlived its mapping");
                                s.regions.push(live(base, len, id));
                            }
                            mapped.fetch_add(1, Ordering::Relaxed);
                            for va in (base..base + len).step_by((CHUNK / 2) as usize) {
                                let mut s = space.lock().unwrap();
                                assert_eq!(find(&s.regions, va), Some(live(base, len, id)), "someone else took it down");
                                s.pages.insert((va, id));
                            }
                            let pages = space.lock().unwrap().pages.iter().filter(|p| p.1 == id).count() as u64;
                            assert_eq!(pages, 2 * len / CHUNK);
                            tombstone(&mut space.lock().unwrap().regions, base, len, |k| assert_eq!(k, K::Live(id)));
                            drain(base, len);
                        }
                    });
                }
            });
            let s = space.into_inner().unwrap();
            assert!(s.regions.is_empty() && s.pages.is_empty() && mapped.into_inner() >= 1);
        }

        #[test]
        fn alternating_protections_join_again() {
            const PAGES: u64 = 64;
            const RW: u32 = 3;
            let mut regions = listed([live(0, LEAF, 9), live(TABLE, PAGES * LEAF, RW), live(TABLE + PAGES * LEAF, LEAF, WHOLE)]);
            let whole = regions.to_vec();
            let protect = |regions: &mut RegionList<K>, base: u64, len: u64, prot: u32| {
                assert!(regions.reserve_edits(base, len, 0));
                let done: Result<(), ()> = regions.change(base, len, |_, _, kind| { *kind = K::Live(prot); Ok(()) });
                done.unwrap();
                regions.coalesce(base, base + len);
            };
            for i in 0..10_000 {
                // An allocator commits and gives back pages in turn, in no order of address.
                let at = TABLE + i * 37 % PAGES * LEAF;
                protect(&mut regions, at, LEAF, 0);
                assert_eq!(find(&regions, at), Some(live(at, LEAF, 0)));
                assert!(regions.len() <= whole.len() + 2);
                protect(&mut regions, at, LEAF, RW);
                assert_eq!(*regions, whole[..], "round {i}");
            }
            // Every other page, then the rest: from the most pieces back to one.
            for odd in [0, 1] {
                for page in (odd..PAGES).step_by(2) { protect(&mut regions, TABLE + page * LEAF, LEAF, 0); }
                assert_eq!(regions.len() as u64, if odd == 0 { PAGES + 2 } else { 3 });
            }
            protect(&mut regions, TABLE, PAGES * LEAF, RW);
            assert_eq!(*regions, whole[..]);
        }

        #[test]
        fn only_alike_neighbours_at_the_named_seams_join() {
            let row = |kinds: [u32; 4]| {
                let mut at = 0;
                listed(kinds.map(|k| { at += LEAF; live(at, LEAF, k) }))
            };
            let mut regions = row([1; 4]);
            regions.coalesce(2 * LEAF + 1, 4 * LEAF - 1);
            assert_eq!(*regions, [live(LEAF, LEAF, 1), live(2 * LEAF, 2 * LEAF, 1), live(4 * LEAF, LEAF, 1)]);
            let mut regions = row([WHOLE; 4]);
            regions.coalesce(0, u64::MAX);
            assert_eq!(regions.len(), 4, "a kind that stays whole");
            let mut regions = listed([live(LEAF, LEAF, 1), live(3 * LEAF, LEAF, 1)]);
            regions.coalesce(0, u64::MAX);
            assert_eq!(regions.len(), 2, "a hole between them");
            let mut regions = row([1; 4]);
            tombstone(&mut regions, 2 * LEAF, 2 * LEAF, |_| {});
            regions.coalesce(0, u64::MAX);
            assert_eq!(regions.len(), 4, "what is dying goes piece by piece");
        }

        #[test]
        fn a_slot_and_the_room_before_it_are_free() {
            const S: u64 = 8 * LEAF;
            const LEAD: u64 = 4 * LEAF;
            let window = 10 * S..16 * S;
            let slot = |regions: &RegionList<K>, from| free_slot(regions, window.clone(), from, S, LEAD);
            let mut regions = listed([live(10 * S - LEAF, LEAF, 1)]);
            assert_eq!(slot(&regions, 10 * S), Some(10 * S), "what lies before the window is not in the way");
            // Slots in turn: each ends its use `LEAD` before the next.
            for i in 10..12 {
                let base = slot(&regions, i * S).unwrap();
                assert_eq!(base, i * S);
                regions.push(live(base, S - LEAD, 2));
            }
            // In the slot itself, then in its last page, which is the next one's lead too.
            for (at, next) in [(12 * S, 13 * S), (13 * S - LEAF, 14 * S), (14 * S + LEAF, 15 * S)] {
                regions.push(live(at, LEAF, 3));
                assert_eq!(slot(&regions, 12 * S), Some(next));
            }
            // One that is going still holds its addresses.
            regions.push(Region { base: 15 * S, len: LEAF, kind: K::Dying });
            assert_eq!(slot(&regions, 12 * S), None);
            assert_eq!(slot(&regions, 16 * S), None, "the window is used up");
        }

        /// Random edits against one kind per page.
        #[test]
        fn the_sorted_list_matches_a_page_table() {
            const PAGES: u64 = 96;
            let mut model = [None::<u32>; PAGES as usize];
            let mut regions = RegionList::<K>::new();
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let mut below = |n: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % n
            };
            for step in 0..4000 {
                let (page, kind) = (below(PAGES), below(3) as u32);
                let count = 1 + below((PAGES - page).min(12));
                let (base, len) = (page * LEAF, count * LEAF);
                assert!(regions.reserve_edits(base, len, 1));
                let room = regions.list.capacity();
                let mut gone = 0;
                if below(3) == 0 {
                    let done: Result<(), ()> = regions.change(base, len, |_, _, k| { *k = K::Live(kind); Ok(()) });
                    done.unwrap();
                    model[page as usize..][..count as usize].iter_mut().flatten().for_each(|k| *k = kind);
                } else {
                    let parts = overlapping(&regions, base, len).len();
                    regions.remove(base, len, |_| gone += 1);
                    assert_eq!(gone, parts);
                    let mapped = below(4) != 0;
                    if mapped { regions.push(live(base, len, kind)); }
                    model[page as usize..][..count as usize].fill(mapped.then_some(kind));
                }
                assert_eq!(regions.list.capacity(), room, "the edit had its room");
                regions.coalesce(base, base + len);
                for (page, &want) in model.iter().enumerate() {
                    let got = find(&regions, page as u64 * LEAF + 1).map(|r| r.kind);
                    assert_eq!(got, want.map(K::Live), "page {page} after step {step}");
                }
                assert!(regions.windows(2).all(|w| w[0].end() <= w[1].base && !(w[0].end() == w[1].base && w[0].kind == w[1].kind)),
                    "sorted, disjoint and joined after step {step}");
            }
        }

        #[test]
        fn only_the_live_heads_own_buffers_hold_a_picture() {
            let region = |base, size| DtbMemRegion { base, size };
            const ALLOC: u64 = 8 << 20;
            const SHOWN: u64 = 1920 * 1080 * 4;
            let buffers = [region(0x1000_0000, ALLOC), region(0x1100_0000, ALLOC), region(0, 0)];
            let panel = region(0x0800_0000, 1024 * 600 * 4);
            let window = region(buffers[0].base, SHOWN);
            let ask = |dma| scanout_picture(&buffers, window, dma);
            assert_eq!(ask(buffers[0].base), Some(SHOWN), "the one on screen");
            assert_eq!(ask(buffers[1].base), Some(SHOWN), "the one being drawn");
            assert_eq!(ask(buffers[1].base + 4096), Some(SHOWN - 4096));
            assert_eq!(ask(buffers[1].base + SHOWN), None, "past the picture, inside the allocation");
            for dma in [panel.base, 0, 4096, buffers[0].base - 1, buffers[1].base + ALLOC, u64::MAX] {
                assert_eq!(ask(dma), None, "{dma:#x} is not the head's");
            }
            let stale = |window| scanout_picture(&buffers, window, buffers[0].base);
            assert_eq!(stale(region(0, 0)), None, "the head is off");
            assert_eq!(stale(region(0x3000_0000, SHOWN)), None, "the head shows other memory");
            assert_eq!(stale(region(buffers[0].base, ALLOC + 1)), None, "it shows more than the buffer");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::boxed::Box;
    use std::collections::BTreeSet;
    use std::vec::Vec;

    const PAGE: usize = 4096;

    #[test]
    fn test_remote_free_mpsc_no_aba_under_stress() {
        use core::sync::atomic::AtomicUsize;
        use std::{sync::mpsc, thread};

        const PRODUCERS: usize = 8;
        const BATCH: usize = 1000;
        const ROUNDS: usize = 125;
        #[repr(C, align(16))]
        #[derive(Clone, Copy)]
        struct Slot { link: usize, stamp: usize }

        let mut slots = std::vec![Slot { link: 0, stamp: 0 }; PRODUCERS * BATCH];
        let base = slots.as_mut_ptr() as usize;
        let stacks = RemoteFreeStacks::new();
        let finished = AtomicUsize::new(0);
        thread::scope(|scope| {
            let mut start = Vec::new();
            for producer in 0..PRODUCERS {
                let (send, receive) = mpsc::channel();
                start.push(send);
                let (stacks, finished) = (&stacks, &finished);
                scope.spawn(move || {
                    for round in receive {
                        for offset in 0..BATCH {
                            let id = producer * BATCH + offset;
                            unsafe {
                                let slot = (base as *mut Slot).add(id);
                                (*slot).stamp = round * PRODUCERS * BATCH + id;
                                stacks.push(id % SLAB_CLASS_COUNT, slot.cast());
                            }
                        }
                        finished.fetch_add(1, Ordering::Release);
                    }
                });
            }
            // This thread is the RT consumer. Reuse the same addresses each round.
            let mut seen = std::vec![false; PRODUCERS * BATCH];
            for round in 0..ROUNDS {
                seen.fill(false);
                for producer in &start { producer.send(round).unwrap(); }
                loop {
                    let complete = finished.load(Ordering::Acquire) == (round + 1) * PRODUCERS;
                    for class in 0..SLAB_CLASS_COUNT {
                        unsafe {
                            RemoteFreeStacks::for_each_drained(stacks.drain_all(class), |p| {
                                let offset = (p as usize).checked_sub(base).expect("corrupt link");
                                let stride = core::mem::size_of::<Slot>();
                                assert_eq!(offset % stride, 0, "misaligned link");
                                let id = offset / stride;
                                assert!(!core::mem::replace(&mut seen[id], true), "duplicate slot");
                                assert_eq!(id % SLAB_CLASS_COUNT, class, "wrong class");
                                assert_eq!((*p.cast::<Slot>()).stamp, round * PRODUCERS * BATCH + id);
                                p.cast::<usize>().write(usize::MAX);
                            });
                        }
                    }
                    if complete { break; }
                    thread::yield_now();
                }
                assert!(seen.iter().all(|&returned| returned), "lost slot in round {round}");
            }
        });
    }

    struct HostPages {
        live: BTreeSet<usize>,
        handed_out: usize,
    }

    impl HostPages {
        fn layout() -> Layout {
            Layout::from_size_align(PAGE, PAGE).unwrap()
        }
        fn page(&mut self) -> usize {
            let p = unsafe { alloc_zeroed(Self::layout()) } as usize;
            assert!(p != 0 && p % PAGE == 0);
            self.live.insert(p);
            p
        }
    }

    impl SlabPageSource for HostPages {
        fn alloc_slab_page(&mut self) -> Option<VirtAddr> {
            self.handed_out += 1;
            Some(VirtAddr(self.page() as u64))
        }
        fn free_slab_page(&mut self, page: VirtAddr) {
            assert!(self.live.remove(&(page.0 as usize)), "a page is returned once");
            unsafe { dealloc(page.0 as *mut u8, Self::layout()) };
        }
    }

    impl Drop for HostPages {
        fn drop(&mut self) {
            for &p in &self.live {
                unsafe { dealloc(p as *mut u8, Self::layout()) };
            }
        }
    }

    #[test]
    fn chunk_lists_serve_core_magazines_in_batches_and_lose_nothing() {
        const SIZE: usize = 2048;
        const CAP: usize = chunk_mag_cap(SIZE);
        assert_eq!((chunk_mag_cap(16), chunk_mag_cap(512), CAP, chunk_mag_cap(8192)), (MAG_CAP, MAG_CAP, 8, 2));
        let mut store = std::vec![0usize; 20 * SIZE / core::mem::size_of::<usize>()];
        let base = store.as_mut_ptr() as usize;
        let mut lists = ChunkLists::<2>::new();
        assert!(lists.is_empty(1));
        for i in (0..20).rev() { unsafe { lists.push(1, base + i * SIZE) }; }
        assert!(lists.is_empty(0), "a class has its own list");

        let (mut a, mut b) = (Magazine::new(), Magazine::new());
        lists.fill(1, &mut a, CAP);
        lists.fill(1, &mut b, CAP);
        assert_eq!((a.len(), b.len()), (CAP, CAP));
        lists.fill(1, &mut b, CAP);
        assert_eq!((b.len(), lists.is_empty(1)), (12, true), "a short list gives what it has");
        lists.fill(1, &mut b, CAP);
        assert_eq!(b.len(), 12);

        // Chunks taken on one core and freed on the other come back through the lists.
        let taken: Vec<usize> = core::iter::from_fn(|| a.pop()).collect();
        for &chunk in &taken {
            unsafe { (chunk as *mut u8).write_bytes(0xa5, SIZE) };
            assert!(b.push(chunk));
        }
        unsafe { lists.drain(1, &mut b, usize::MAX) };
        assert!(b.is_empty());
        lists.fill(1, &mut a, usize::MAX);
        let mut all = BTreeSet::new();
        while let Some(chunk) = a.pop() { assert!(all.insert(chunk)); }
        assert_eq!(all, (0..20).map(|i| base + i * SIZE).collect());
        assert!(lists.is_empty(1));

        // A full magazine takes no more, and the rest stays on the list.
        let mut many = std::vec![0usize; 2 * (MAG_CAP + 3)];
        let base = many.as_mut_ptr() as usize;
        for i in 0..MAG_CAP + 3 { unsafe { lists.push(0, base + i * 16) }; }
        lists.fill(0, &mut a, usize::MAX);
        assert!(a.is_full() && !lists.is_empty(0));
        lists.fill(0, &mut b, usize::MAX);
        assert_eq!(b.len(), 3);
    }

    #[test]
    fn slab_disjoint_osjit_cap_and_prefaulted_rt_pool() {
        static IN_RT_MODE: AtomicBool = AtomicBool::new(false);
        let mut src = HostPages { live: BTreeSet::new(), handed_out: 0 };
        const CAP_PAGES: usize = 24;
        const RT_PAGES: usize = 32;
        let mut slab = Box::new(SlabAllocator::<PAGE>::new(CAP_PAGES * PAGE, || IN_RT_MODE.load(Ordering::Relaxed)));
        let rt_pages: Vec<usize> = (0..RT_PAGES).map(|_| src.page()).collect();
        let rt_set: BTreeSet<usize> = rt_pages.iter().copied().collect();
        slab.prepopulate_rt_pool(&rt_pages.iter().map(|&p| VirtAddr(p as u64)).collect::<Vec<_>>());
        assert_eq!(slab.pool(PoolKind::HardRt).unformatted_pages(), RT_PAGES);

        assert_eq!(class_for(1, 1), Some(0));
        assert_eq!(class_for(17, 8), Some(1));
        assert_eq!(class_for(24, 64), Some(2), "alignment picks the class too");
        assert_eq!(class_for(2048, 8), Some(7));
        assert_eq!(class_for(2049, 8), None);

        // Every class, both pools, three cores: distinct, aligned, writable slots.
        let mut live: Vec<(*mut u8, usize, PoolKind)> = Vec::new();
        let mut seen = BTreeSet::new();
        for core in 0..3 {
            for (class, &size) in SLAB_CLASSES.iter().enumerate() {
                for pool in [PoolKind::OsJit, PoolKind::HardRt] {
                    let p = slab.alloc(core, pool, size, size.min(64), &mut src).expect("alloc");
                    assert_eq!(p as usize % size.min(64), 0, "slot is aligned");
                    assert!(seen.insert(p as usize), "slot is handed out once");
                    unsafe { core::ptr::write_bytes(p, (class as u8) << 4 | core as u8, size) };
                    let in_rt_page = rt_set.contains(&(p as usize & !(PAGE - 1)));
                    assert_eq!(in_rt_page, pool == PoolKind::HardRt, "HardRt slots come from RT pages only");
                    assert_eq!(unsafe { pool_of::<PAGE>(p) }, Some((pool, class)));
                    live.push((p, size, pool));
                }
            }
        }
        for (i, &(p, size, _)) in live.iter().enumerate() {
            let want = ((i / 2 % 8) as u8) << 4 | (i / 16) as u8;
            let bytes = unsafe { core::slice::from_raw_parts(p, size) };
            assert!(bytes.iter().all(|&b| b == want), "no slot overlaps another");
        }

        // Exhaust the OsJit cap with the largest class: one slot per page.
        let mut big: Vec<*mut u8> = Vec::new();
        let err = loop {
            match slab.alloc(0, PoolKind::OsJit, 2048, 8, &mut src) {
                Ok(p) => big.push(p),
                Err(e) => break e,
            }
        };
        assert_eq!(err, HalError::OutOfMemory, "the OsJit pool stops at its cap");
        assert!(slab.pool(PoolKind::OsJit).committed_bytes() <= CAP_PAGES * PAGE, "the cap holds");
        assert!(!big.is_empty());

        // The HardRt pool does not notice: it still allocates, and never asked the page source.
        let handed_before_rt = src.handed_out;
        let mut rt_live: Vec<*mut u8> = Vec::new();
        for _ in 0..40 {
            let p = slab.alloc(3, PoolKind::HardRt, 256, 8, &mut src).expect("HardRt alloc after OsJit exhaustion");
            assert!(rt_set.contains(&(p as usize & !(PAGE - 1))));
            rt_live.push(p);
        }
        assert_eq!(src.handed_out, handed_before_rt, "HardRt never grows from the page source");

        // In RT mode an OsJit allocation is refused; HardRt is unaffected.
        IN_RT_MODE.store(true, Ordering::Relaxed);
        assert_eq!(slab.alloc(3, PoolKind::OsJit, 64, 8, &mut src), Err(HalError::Unsupported));
        let rt_in_mode = slab.alloc(3, PoolKind::HardRt, 64, 8, &mut src).expect("HardRt alloc in RT mode");
        IN_RT_MODE.store(false, Ordering::Relaxed);
        rt_live.push(rt_in_mode);

        // Free everything, from a different core than the one that allocated: each slot goes
        // back to its own pool, and empty OsJit pages return to the source.
        unsafe {
            for p in big.drain(..) {
                assert_eq!(slab.dealloc(1, p, &mut src), Ok(PoolKind::OsJit));
            }
            for p in rt_live.drain(..) {
                assert_eq!(slab.dealloc(1, p, &mut src), Ok(PoolKind::HardRt), "an RT slot returns to the RT pool");
            }
            for (p, _, pool) in live.drain(..) {
                assert_eq!(slab.dealloc(2, p, &mut src), Ok(pool));
            }
        }
        for core in 0..4 {
            slab.flush_core(core, &mut src);
        }
        assert!(
            slab.pool(PoolKind::OsJit).committed_bytes() <= SLAB_CLASS_COUNT * PAGE,
            "empty OsJit slabs went back to the source, one warm page per class at most"
        );
        assert_eq!(slab.pool(PoolKind::HardRt).committed_bytes(), RT_PAGES * PAGE, "the RT pool keeps exactly its reservation");
        assert!(rt_set.iter().all(|p| src.live.contains(p)), "no RT page was ever given to the page source");

        // After the cap was hit and released, OsJit allocates again.
        let again = slab.alloc(0, PoolKind::OsJit, 2048, 8, &mut src).expect("OsJit recovers after frees");
        unsafe { slab.dealloc(0, again, &mut src).unwrap() };
    }

    #[test]
    fn slab_large_classes_bypass_magazines_zero_cross_core_hoard() {
        assert_eq!((mag_cap(5), mag_cap(6), mag_cap(7), mag_cap(SLAB_CLASS_COUNT)), (MAG_CAP, 0, 0, MAG_CAP), "512 B keeps its magazine, 1024 B and 2048 B go straight to the pool");
        let mut src = HostPages { live: BTreeSet::new(), handed_out: 0 };
        let mut rt_src = HostPages { live: BTreeSet::new(), handed_out: 0 };
        const RT_PAGES: usize = 8;
        let mut slab = Box::new(SlabAllocator::<PAGE>::new(64 * PAGE, || false));
        let rt_pages: Vec<VirtAddr> = (0..RT_PAGES).map(|_| VirtAddr(rt_src.page() as u64)).collect();
        slab.prepopulate_rt_pool(&rt_pages);
        // A `Box<Thread>`-sized slot (class 7, one a page) made on one core and freed on the next,
        // three at a time, round the four cores, 20 times; no core is ever flushed.
        for cycle in 0..20 {
            let core = cycle % 4;
            let live: Vec<*mut u8> = (0..3).map(|_| slab.alloc(core, PoolKind::OsJit, 2048, 8, &mut src).expect("alloc 2048 B")).collect();
            for &p in &live {
                assert_eq!(unsafe { pool_of::<PAGE>(p) }, Some((PoolKind::OsJit, 7)));
                unsafe { core::ptr::write_bytes(p, cycle as u8, 2048) };
            }
            assert_eq!(src.live.len(), 3, "cycle {cycle}: one page per live 2048 B slot");
            for p in live {
                assert_eq!(unsafe { slab.dealloc((core + 1) % 4, p, &mut src) }, Ok(PoolKind::OsJit));
            }
            assert_eq!(src.live.len(), 1, "cycle {cycle}: one warm spare page in all, none cached per core");
        }
        // 1024 B (three a page) the same way: at most one warm spare of its class besides.
        let pair: Vec<*mut u8> = (0..4).map(|i| slab.alloc(i, PoolKind::OsJit, 1024, 8, &mut src).unwrap()).collect();
        for (i, p) in pair.into_iter().enumerate() {
            unsafe { slab.dealloc((i + 2) % 4, p, &mut src).unwrap() };
        }
        assert_eq!(src.live.len(), 2, "one warm spare for 2048 B and one for 1024 B");
        assert_eq!(slab.pool(PoolKind::OsJit).committed_bytes(), 2 * PAGE);
        assert_eq!(slab.pool(PoolKind::HardRt).unformatted_pages(), RT_PAGES, "the HardRt pool was never touched");
        assert_eq!(slab.pool(PoolKind::HardRt).committed_bytes(), RT_PAGES * PAGE);
        assert_eq!(rt_src.handed_out, 0, "nothing came from the RT pages' source");
        // HardRt's large classes bypass too, from its own pages only.
        let handed = src.handed_out;
        let rt = slab.alloc(3, PoolKind::HardRt, 2048, 8, &mut src).expect("HardRt 2048 B");
        assert!(rt_pages.iter().any(|v| v.0 as usize == rt as usize & !(PAGE - 1)));
        unsafe { slab.dealloc(1, rt, &mut src).unwrap() };
        assert_eq!(src.handed_out, handed, "HardRt never grows from the page source");
    }
}
