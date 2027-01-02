//! The kernel heap: two disjoint slab pools with per-core magazines, and for anything larger
//! than a slab slot either a few contiguous frames or a demand-paged block of virtual memory.
//!
//! * `PoolKind::OsJit` grows on demand up to a cap and is what `alloc` (`Box`, `Vec`, ...) uses.
//! * A large OsJit block (over 2048 bytes) is a power-of-two number of pages. Up to 64 KiB it
//!   is contiguous frames from the frame allocator, reached through the direct map. Above
//!   that (or when no contiguous run is free) it is a block of its size class's arena under
//!   `VA_HEAP_BASE`: pages get frames when they are first touched, so there is no size limit
//!   but RAM and the large-block budget, and a zeroed block costs nothing until it is used.
//!   A freed block of 128 KiB to 4 MiB stays mapped (warm) while warm blocks span less than
//!   their budget, and is handed out first: no page faults, and no TLB shootdown on its free.
//! * `PoolKind::HardRt` is handed its pages once at boot, already present and touched, and never
//!   grows or shrinks: an allocation there cannot fault, cannot reach the frame allocator and
//!   cannot wait behind OsJit work.
//!
//! The slab classes of 1024 B and up (`slab::mag_cap` 0) have no magazines: they are taken from
//! and given back to their pool directly, under its lock, so their pages are never cached per
//! core.
//!
//! An OsJit allocation on a core in RT mode is an `RtFaultReason::HeapAllocInRtMode` trap.

use super::{alloc_order, alloc_zeroed_order, free_frames, free_order, phys_to_virt, vmm, PAGE_SIZE};
use crate::arch::x86_64::percpu::{self, cpu_local};
use crate::arch::x86_64::{RankedKLock, RacyCell};
use crate::arch::CurrentArch;
use crate::sched::rt;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{VA_HEAP_BASE, VA_HHDM_BASE};
use makepad_os_core::hal::{Arch, HalError, PageFlags, PhysAddr, RtFaultReason, VirtAddr};
use makepad_os_core::lockdep::{assert_alloc_allowed, rank};
use makepad_os_core::sync::{LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE};
use makepad_os_core::slab::{class_for, mag_cap, pool_of, Magazine, PerCpuSlabCache, PoolKind, RemoteFreeStacks, SlabPageSource, SlabPool, MAG_BATCH, MAX_CPUS, SLAB_CLASS_COUNT};
#[cfg(feature = "selftest")]
use makepad_os_core::slab::MAG_CAP;

/// Pages the Hard-RT pool owns from boot (64 x 4 KiB = 256 KiB, one contiguous block).
pub const RT_RESERVE_PAGES: usize = 64;
const RT_RESERVE_ORDER: usize = 6;

type Pool = SlabPool<{ PAGE_SIZE as usize }>;

static OSJIT: RankedKLock<Pool, { rank::SLAB_POOL }, LOCK_FLAG_NO_ALLOC> = RankedKLock::new(SlabPool::new(PoolKind::OsJit, 0));
static HARD_RT: RankedKLock<Pool, { rank::SLAB_POOL }, { LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE }> = RankedKLock::new(SlabPool::new(PoolKind::HardRt, 0));
static RT_REMOTE_FREE: RemoteFreeStacks = RemoteFreeStacks::new();
/// One core's magazines; touched only by that core, with interrupts off.
static CACHES: [RacyCell<PerCpuSlabCache>; MAX_CPUS] = [const { RacyCell::new(PerCpuSlabCache::new()) }; MAX_CPUS];

static RT_RESERVE_BASE: AtomicU64 = AtomicU64::new(0);

// --- large blocks ---------------------------------------------------------------------------

/// Largest block that is tried as contiguous frames first: 16 pages.
const CONTIGUOUS_MAX_ORDER: usize = 4;
/// One arena of virtual addresses per block size (`PAGE_SIZE << order`), 1 TiB each.
const ARENA_SHIFT: u32 = 40;
const ARENA_COUNT: usize = 29; // orders 0..=28: the largest block is a whole arena
/// Freed blocks of a class that wait to be handed out again. A freed block beyond these keeps
/// its addresses unused (its frames are returned either way): a slot costs 8 bytes, an
/// address costs nothing.
const ARENA_RECYCLE: usize = 32;
/// The classes whose freed blocks keep their frames (128 KiB to 4 MiB): the store's bounce
/// buffers and growing vectors, which come and go many times a second while the JIT compiles.
const WARM_ORDERS: core::ops::RangeInclusive<usize> = CONTIGUOUS_MAX_ORDER + 1..=10;
/// The most that warm blocks span: 32 MiB, and no more than 1/16 of the large-block budget.
const WARM_MAX_BYTES: usize = 32 << 20;

/// Freed blocks of one class, the last freed handed out first.
struct Freed {
    blocks: [u64; ARENA_RECYCLE],
    len: usize,
}

impl Freed {
    const EMPTY: Self = Self { blocks: [0; ARENA_RECYCLE], len: 0 };

    fn push(&mut self, block: u64) -> bool {
        let Some(slot) = self.blocks.get_mut(self.len) else { return false };
        *slot = block;
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<u64> {
        self.len = self.len.checked_sub(1)?;
        Some(self.blocks[self.len])
    }
}

struct Arena {
    /// Bytes handed out from the start of the arena so far; also the length of its reservation.
    bump: u64,
    /// Blocks whose frames went back: untouched pages, which read as zero.
    recycled: Freed,
    /// Blocks that kept their frames, which hold what their last owner wrote.
    warm: Freed,
}

struct Arenas {
    class: [Arena; ARENA_COUNT],
    /// Bytes that the warm blocks of every class span.
    warm_bytes: usize,
}

static ARENAS: RankedKLock<Arenas, { rank::ARENAS }, LOCK_FLAG_NO_ALLOC> =
    RankedKLock::new(Arenas { class: [const { Arena { bump: 0, recycled: Freed::EMPTY, warm: Freed::EMPTY } }; ARENA_COUNT], warm_bytes: 0 });
/// Bytes of large blocks handed out, and the most there may be (half of the RAM that was free
/// at boot). Charged in full when a block is allocated, whether or not its pages are touched,
/// so a page fault on heap memory finds a frame.
static LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);
static LARGE_CAP: AtomicUsize = AtomicUsize::new(0);

fn arena_base(order: usize) -> u64 {
    VA_HEAP_BASE + ((order as u64) << ARENA_SHIFT)
}

/// Is `ptr` a block of an arena (as opposed to frames in the direct map)?
fn in_arena(ptr: *const u8) -> bool {
    (VA_HEAP_BASE..arena_base(ARENA_COUNT)).contains(&(ptr as u64))
}

/// A block of the class, and whether it is warm (its pages may hold old bytes); any other is
/// untouched pages, which read as zero. Null when the arena is full.
fn arena_alloc(order: usize) -> (*mut u8, bool) {
    if order >= ARENA_COUNT {
        return (core::ptr::null_mut(), false);
    }
    let size = PAGE_SIZE << order;
    let base = arena_base(order);
    let mut guard = ARENAS.lock();
    let arenas = &mut *guard;
    let arena = &mut arenas.class[order];
    if let Some(block) = arena.warm.pop() {
        arenas.warm_bytes -= size as usize;
        return (block as *mut u8, true);
    }
    if let Some(block) = arena.recycled.pop() {
        return (block as *mut u8, false);
    }
    if arena.bump + size > 1 << ARENA_SHIFT {
        return (core::ptr::null_mut(), false);
    }
    // The reservation covers exactly what was handed out: a stray pointer past it faults.
    let grown = if arena.bump == 0 {
        vmm::vma_reserve(base, size, vmm::VmaKind::KernelHeap, PageFlags::READ.union(PageFlags::WRITE))
    } else {
        vmm::vma_set_len(base, arena.bump + size)
    };
    if grown.is_err() {
        return (core::ptr::null_mut(), false);
    }
    arena.bump += size;
    ((base + arena.bump - size) as *mut u8, false)
}

/// Keeps a freed block warm while warm blocks span less than their budget; else its frames go.
fn arena_free(ptr: *mut u8, order: usize) {
    let size = (PAGE_SIZE as usize) << order;
    let budget = WARM_MAX_BYTES.min(LARGE_CAP.load(Ordering::Relaxed) / 16);
    {
        let mut guard = ARENAS.lock();
        let arenas = &mut *guard;
        if WARM_ORDERS.contains(&order) && arenas.warm_bytes + size <= budget && arenas.class[order].warm.push(ptr as u64) {
            arenas.warm_bytes += size;
            return;
        }
    }
    decommit_block(ptr as u64, order);
}

/// Gives the block's frames back, outside the arena lock (this shoots down TLBs), so that it
/// is all-zero pages-to-be, and keeps its addresses for the class if a slot is free.
fn decommit_block(block: u64, order: usize) {
    let _ = vmm::vma_decommit(block, PAGE_SIZE << order);
    let _ = ARENAS.lock().class[order].recycled.push(block);
}

/// Gives back the frames of every warm block, oldest first (so the last freed is the next
/// handed out): for an exact count of free frames.
pub fn trim_warm() {
    for order in WARM_ORDERS {
        let warm = {
            let mut guard = ARENAS.lock();
            let arenas = &mut *guard;
            let warm = core::mem::replace(&mut arenas.class[order].warm, Freed::EMPTY);
            arenas.warm_bytes -= warm.len * ((PAGE_SIZE as usize) << order);
            warm
        };
        for &block in &warm.blocks[..warm.len] {
            decommit_block(block, order);
        }
    }
}

/// A large OsJit block. `zeroed` asks for zero bytes (free for a block that is not warm).
fn large_alloc(layout: Layout, zeroed: bool) -> *mut u8 {
    let order = large_order(layout);
    let size = (PAGE_SIZE as usize) << order.min(ARENA_COUNT);
    if LARGE_BYTES.fetch_add(size, Ordering::AcqRel) + size > LARGE_CAP.load(Ordering::Relaxed) {
        LARGE_BYTES.fetch_sub(size, Ordering::AcqRel);
        return core::ptr::null_mut();
    }
    if order <= CONTIGUOUS_MAX_ORDER {
        let frames = if zeroed { alloc_zeroed_order(order) } else { alloc_order(order) };
        if let Some(pa) = frames {
            return phys_to_virt(pa.0);
        }
    }
    let (ptr, warm) = arena_alloc(order);
    if ptr.is_null() {
        LARGE_BYTES.fetch_sub(size, Ordering::AcqRel);
    } else if warm && zeroed {
        // SAFETY: the block is ours and at least `layout.size()` bytes long.
        unsafe { ptr.write_bytes(0, layout.size()) };
    }
    ptr
}

unsafe fn large_free(ptr: *mut u8, layout: Layout) {
    let order = large_order(layout);
    if in_arena(ptr) {
        arena_free(ptr, order);
    } else {
        let _ = free_order(PhysAddr(ptr as u64 - VA_HHDM_BASE), order);
    }
    LARGE_BYTES.fetch_sub((PAGE_SIZE as usize) << order, Ordering::AcqRel);
}

#[cfg(feature = "selftest")]
/// `(bytes handed out, budget)` of large blocks.
pub fn large_stats() -> (usize, usize) {
    (LARGE_BYTES.load(Ordering::Relaxed), LARGE_CAP.load(Ordering::Relaxed))
}

/// OsJit slab pages come from the frame allocator, through the direct map.
struct BuddyPages;

impl SlabPageSource for BuddyPages {
    fn alloc_slab_page(&mut self) -> Option<VirtAddr> {
        alloc_order(0).map(|pa| VirtAddr(phys_to_virt(pa.0) as u64))
    }
    fn free_slab_page(&mut self, page: VirtAddr) {
        let _ = free_order(PhysAddr(page.0 - VA_HHDM_BASE), 0);
    }
}

/// The Hard-RT pool has no source: it lives on what it was given.
struct NoPages;

impl SlabPageSource for NoPages {
    fn alloc_slab_page(&mut self) -> Option<VirtAddr> {
        None
    }
    fn free_slab_page(&mut self, _page: VirtAddr) {}
}

/// Sets the OsJit budgets (a quarter of the RAM that is free now for slab slots, half of it
/// for large blocks) and gives the Hard-RT pool its pages.
pub fn init() {
    let cap = free_frames() / 4 * PAGE_SIZE as usize;
    LARGE_CAP.store(cap * 2, Ordering::Relaxed);
    *OSJIT.lock() = SlabPool::new(PoolKind::OsJit, cap);
    let block = alloc_zeroed_order(RT_RESERVE_ORDER).expect("no memory for the Hard-RT pool");
    let mut pages = [VirtAddr(0); RT_RESERVE_PAGES];
    for (i, page) in pages.iter_mut().enumerate() {
        *page = VirtAddr(phys_to_virt(block.0 + i as u64 * PAGE_SIZE) as u64);
    }
    HARD_RT.lock().prepopulate_rt_pool(&pages);
    RT_RESERVE_BASE.store(pages[0].0, Ordering::Release);
    kprintln!("[heap] OsJit cap {} MiB slab + {} MiB large, Hard-RT pool {} KiB pre-faulted", cap >> 20, (cap * 2) >> 20, (RT_RESERVE_PAGES * PAGE_SIZE as usize) >> 10);
}

unsafe fn drain_remote_class_to_pool(pool: &mut Pool, list: *mut u8) {
    RemoteFreeStacks::for_each_drained(list, |p| pool.free_slot(p as usize, &mut NoPages));
}

fn drain_all_remote_into_hard_rt(pool: &mut Pool) {
    for class in 0..SLAB_CLASS_COUNT {
        unsafe { drain_remote_class_to_pool(pool, RT_REMOTE_FREE.drain_all(class)) };
    }
}

fn alloc_rt_slot(class: usize, core: u16) -> Result<usize, HalError> {
    let list = RT_REMOTE_FREE.drain_all(class);
    if !list.is_null() {
        unsafe {
            let tail = list.cast::<*mut u8>().read();
            if !tail.is_null() { drain_remote_class_to_pool(&mut HARD_RT.lock(), tail); }
        }
        return Ok(list as usize);
    }
    let mut pool = HARD_RT.lock();
    match pool.alloc_slot(class, &mut NoPages, core) {
        Err(HalError::OutOfMemory) => {
            drain_all_remote_into_hard_rt(&mut pool);
            pool.alloc_slot(class, &mut NoPages, core)
        }
        result => result,
    }
}

fn refill_rt(class: usize, mag: &mut Magazine, core: u16) -> Result<(), HalError> {
    let mut slot = RT_REMOTE_FREE.drain_all(class);
    while !slot.is_null() && !mag.is_full() {
        let next = unsafe { slot.cast::<*mut u8>().read() };
        mag.push(slot as usize);
        slot = next;
    }
    if !slot.is_null() {
        unsafe { drain_remote_class_to_pool(&mut HARD_RT.lock(), slot) };
    }
    if !mag.is_empty() { return Ok(()); }
    let mut pool = HARD_RT.lock();
    match pool.refill(class, mag, &mut NoPages, core) {
        Err(HalError::OutOfMemory) => {
            drain_all_remote_into_hard_rt(&mut pool);
            pool.refill(class, mag, &mut NoPages, core)
        }
        result => result,
    }
}

fn large_order(layout: Layout) -> usize {
    let pages = layout.size().max(layout.align()).div_ceil(PAGE_SIZE as usize);
    pages.next_power_of_two().trailing_zeros() as usize
}

/// Allocates from the named pool. Null when the pool is exhausted, and for an OsJit request on
/// a core in RT mode (after the trap).
pub fn alloc_in(kind: PoolKind, layout: Layout) -> *mut u8 {
    if kind == PoolKind::OsJit && percpu::ready() && cpu_local().in_rt_mode.load(Ordering::Acquire) {
        rt::rt_fault_trap(RtFaultReason::HeapAllocInRtMode);
        return core::ptr::null_mut();
    }
    if kind == PoolKind::OsJit { assert_alloc_allowed::<CurrentArch>(); }
    let Some(class) = class_for(layout.size(), layout.align()) else {
        // Larger than a slab slot. The Hard-RT pool has nothing of that size to give.
        return match kind {
            PoolKind::OsJit => large_alloc(layout, false),
            PoolKind::HardRt => core::ptr::null_mut(),
        };
    };
    let saved = CurrentArch::disable_irqs();
    let core = percpu::core_id();
    if mag_cap(class) == 0 {
        // One or two slots a page: straight from the pool, so a block freed on another core
        // (a thread's `Box<Thread>`) never strands a page in a magazine there.
        let slot = match kind {
            PoolKind::OsJit => OSJIT.lock().alloc_slot(class, &mut BuddyPages, core as u16),
            PoolKind::HardRt => alloc_rt_slot(class, core as u16),
        };
        CurrentArch::restore_irqs(saved);
        return slot.map_or(core::ptr::null_mut(), |p| p as *mut u8);
    }
    let mag = unsafe { (*CACHES[core as usize].get()).mag_mut(kind, class) };
    if mag.is_empty() {
        let _ = match kind {
            PoolKind::OsJit => OSJIT.lock().refill(class, mag, &mut BuddyPages, core as u16),
            PoolKind::HardRt => refill_rt(class, mag, core as u16),
        };
    }
    let slot = mag.pop();
    CurrentArch::restore_irqs(saved);
    slot.map_or(core::ptr::null_mut(), |p| p as *mut u8)
}

/// Frees a block from `alloc_in`; the pool is read from the slab page itself.
///
/// # Safety
/// `ptr` must be a live allocation made with the same `layout`.
pub unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if class_for(layout.size(), layout.align()).is_none() {
        large_free(ptr, layout);
        return;
    }
    let Some((kind, class)) = pool_of::<{ PAGE_SIZE as usize }>(ptr) else {
        panic!("heap: {:p} is not a slab allocation", ptr);
    };
    let saved = CurrentArch::disable_irqs();
    if kind == PoolKind::HardRt && (!percpu::ready() || !cpu_local().in_rt_mode.load(Ordering::Acquire)) {
        CurrentArch::restore_irqs(saved);
        RT_REMOTE_FREE.push(class, ptr);
        return;
    }
    if mag_cap(class) == 0 {
        match kind {
            PoolKind::OsJit => OSJIT.lock().free_slot(ptr as usize, &mut BuddyPages),
            PoolKind::HardRt => HARD_RT.lock().free_slot(ptr as usize, &mut NoPages),
        }
        CurrentArch::restore_irqs(saved);
        return;
    }
    let mag = (*CACHES[percpu::core_id() as usize].get()).mag_mut(kind, class);
    if mag.is_full() {
        match kind {
            PoolKind::OsJit => OSJIT.lock().drain(mag, MAG_BATCH, &mut BuddyPages),
            PoolKind::HardRt => HARD_RT.lock().drain(mag, MAG_BATCH, &mut NoPages),
        }
    }
    mag.push(ptr as usize);
    CurrentArch::restore_irqs(saved);
}

/// Exercise remote deallocation while the pool lock is unavailable.
#[cfg(feature = "selftest")]
pub fn with_hard_rt_pool_locked(f: impl FnOnce()) {
    let _pool = HARD_RT.lock();
    f();
}

#[cfg(feature = "selftest")]
/// Returns the calling core's cached slots to their pools, so pool counters are exact.
pub fn flush_local_cache() {
    let saved = CurrentArch::disable_irqs();
    let cache = unsafe { &mut *CACHES[percpu::core_id() as usize].get() };
    for class in 0..SLAB_CLASS_COUNT {
        unsafe {
            OSJIT.lock().drain(cache.mag_mut(PoolKind::OsJit, class), MAG_CAP, &mut BuddyPages);
        }
    }
    {
        let mut pool = HARD_RT.lock();
        for class in 0..SLAB_CLASS_COUNT {
            unsafe { pool.drain(cache.mag_mut(PoolKind::HardRt, class), MAG_CAP, &mut NoPages) };
        }
        drain_all_remote_into_hard_rt(&mut pool);
    }
    CurrentArch::restore_irqs(saved);
}

#[cfg(feature = "selftest")]
/// The address range every Hard-RT allocation lies in.
pub fn rt_reserve_range() -> (u64, u64) {
    let base = RT_RESERVE_BASE.load(Ordering::Acquire);
    (base, base + RT_RESERVE_PAGES as u64 * PAGE_SIZE)
}

#[cfg(feature = "selftest")]
/// `(committed_bytes, cap_bytes, unformatted_pages)` of a pool.
pub fn pool_stats(kind: PoolKind) -> (usize, usize, usize) {
    let stats = |p: &Pool| (p.committed_bytes(), p.cap_bytes(), p.unformatted_pages());
    match kind {
        PoolKind::OsJit => stats(&OSJIT.lock()),
        PoolKind::HardRt => stats(&HARD_RT.lock()),
    }
}

/// What `alloc` (`Box`, `Vec`, ...) allocates from: the OsJit pool.
pub struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        alloc_in(PoolKind::OsJit, layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        assert_alloc_allowed::<CurrentArch>();
        dealloc(ptr, layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if class_for(layout.size(), layout.align()).is_some() {
            let ptr = alloc_in(PoolKind::OsJit, layout);
            if !ptr.is_null() {
                ptr.write_bytes(0, layout.size());
            }
            return ptr;
        }
        if percpu::ready() && cpu_local().in_rt_mode.load(Ordering::Acquire) {
            return alloc_in(PoolKind::OsJit, layout); // traps, returns null
        }
        // An arena block is untouched pages, which read as zero: nothing to clear, nothing
        // committed until it is written. A warm one is cleared.
        assert_alloc_allowed::<CurrentArch>();
        large_alloc(layout, true)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        assert_alloc_allowed::<CurrentArch>();
        let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
        let large = |l: Layout| class_for(l.size(), l.align()).is_none();
        // A large block that still fits its power-of-two size stays where it is.
        if large(layout) && large(new_layout) && large_order(layout) == large_order(new_layout) {
            return ptr;
        }
        let new = self.alloc(new_layout);
        if !new.is_null() {
            core::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
            self.dealloc(ptr, layout);
        }
        new
    }
}
