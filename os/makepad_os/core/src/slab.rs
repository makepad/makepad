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
pub const MAX_CPUS: usize = 64;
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

    static IN_RT_MODE: AtomicBool = AtomicBool::new(false);
    fn rt_check() -> bool {
        IN_RT_MODE.load(Ordering::Relaxed)
    }

    #[test]
    fn slab_disjoint_osjit_cap_and_prefaulted_rt_pool() {
        let mut src = HostPages { live: BTreeSet::new(), handed_out: 0 };
        const CAP_PAGES: usize = 24;
        const RT_PAGES: usize = 32;
        let mut slab = Box::new(SlabAllocator::<PAGE>::new(CAP_PAGES * PAGE, rt_check));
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
        let mut slab = Box::new(SlabAllocator::<PAGE>::new(64 * PAGE, rt_check));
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
