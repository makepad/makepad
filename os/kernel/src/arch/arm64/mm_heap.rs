//! Physical frames and the kernel heap on arm64.
//!
//! Frames: the core buddy allocator over the direct map, seeded with the device tree's usable
//! RAM. Its per-frame state (one byte per frame between the aligned base and end of RAM) is carved from the
//! largest usable range.
//!
//! Heap: power-of-two size classes carved from whole frames; anything larger is a buddy block of
//! its own. Each core allocates and frees small chunks through its own magazines and goes to the
//! shared free lists, under `HEAP`, for half a magazine at a time.
//!
//! A kernel block of a MiB or more that the buddy cannot hand out contiguously (past
//! `MAX_ORDER`, or with RAM fragmented) takes its frames from anywhere instead, mapped back to
//! back in the large window. Only kernel code reads those blocks through their virtual
//! addresses. Nothing on arm64 turns a heap pointer into a physical address but `dealloc`
//! itself: DMA buffers come from `alloc_frames`, and every PAL block keeps to the direct map
//! (`guest_layout`), where uaccess and the guest's DMA expect it.

use super::{mmu::phys_to_virt, RacyCell, MAX_CPUS};
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use makepad_os_core::abi::{PhysMemKind, PhysMemRegion, VA_WC_BASE};
use makepad_os_core::buddy::{BuddyAllocator, BuddyNode, PhysNodeAccess};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::{Arch, PhysAddr};
use makepad_os_core::lockdep::assert_alloc_allowed;
use makepad_os_core::reclaim::Watermarks;
use makepad_os_core::slab::{chunk_mag_cap, ChunkLists, Magazine};
use makepad_os_core::sync::IrqSpinLock;

#[cfg(feature = "board-apple")]
pub const PAGE: usize = 16384;
// Buddy orders 0..=16 cover up to 1 GiB contiguous allocations (16 KiB << 16) for RAM stores.
#[cfg(feature = "board-apple")]
pub const MAX_ORDER: usize = 17;
#[cfg(not(feature = "board-apple"))]
pub const PAGE: usize = 4096;
// Virtual guest images can hold 256-512 MiB prewarmed caches in volatile RAM fallback.
#[cfg(feature = "board-virt")]
pub const MAX_ORDER: usize = 18;
// Match STORE_PUT_MAX_BYTES (128 MiB): buddy orders 0..=15 cover up to 128 MiB contiguous allocations.
#[cfg(all(not(feature = "board-apple"), not(feature = "board-virt")))]
pub const MAX_ORDER: usize = 16;
type Buddy = BuddyAllocator<'static, PAGE, MAX_ORDER>;

struct Hhdm;

impl PhysNodeAccess for Hhdm {
    unsafe fn read_node(&self, pfn: usize, page_size: usize) -> BuddyNode {
        (phys_to_virt((pfn as u64) * (page_size as u64)) as *const BuddyNode).read()
    }
    unsafe fn write_node(&self, pfn: usize, page_size: usize, node: BuddyNode) {
        (phys_to_virt((pfn as u64) * (page_size as u64)) as *mut BuddyNode).write(node)
    }
    unsafe fn zero_frames(&self, pfn: usize, count: usize, page_size: usize) {
        zero_frames((pfn as u64) * (page_size as u64), count * page_size)
    }
}

/// Zeroes `len` bytes of frames through the direct map, which holds RAM as Normal memory and is
/// up before the first frame is handed out: `dc zva` applies where `DCZID_EL0` permits it.
///
/// # Safety
/// The caller owns the frames.
pub(super) unsafe fn zero_frames(pa: u64, len: usize) {
    let dczid: u64;
    core::arch::asm!("mrs {}, dczid_el0", out(reg) dczid, options(nomem, nostack, preserves_flags));
    let (va, block) = (phys_to_virt(pa), 4usize << (dczid & 15));
    // `DZP` prohibits the instruction. A frame is a whole number of the blocks, 2 KiB at most.
    if dczid & 1 << 4 != 0 || (va as usize | len) & (block - 1) != 0 {
        core::ptr::write_bytes(va as *mut u8, 0, len);
        return;
    }
    for at in (va..va + len as u64).step_by(block) {
        core::arch::asm!("dc zva, {}", in(reg) at, options(nostack, preserves_flags));
    }
}

/// One zeroed frame the caller has not mapped yet. Goes back when dropped.
pub(super) struct SpareFrame(u64);

impl SpareFrame {
    pub(super) fn zeroed() -> Option<Self> {
        let pa = alloc_frames(0)?;
        // SAFETY: a fresh frame.
        unsafe { zero_frames(pa, PAGE) };
        Some(Self(pa))
    }

    pub(super) fn take(self) -> u64 {
        let pa = self.0;
        core::mem::forget(self);
        pa
    }
}

impl Drop for SpareFrame {
    fn drop(&mut self) { free_frames(self.0, 0); }
}

/// IRQs and FIQs stay masked while held: an interrupt on this core never spins on its own
/// holder. Lock order: `SCHED -> HEAP -> BUDDY`, `REGIONS -> {HEAP, mmu::LOCK} -> BUDDY`.
/// `SLOTS` is a leaf. Guarded stacks and the large window take `mmu::LOCK` with neither `HEAP`
/// nor `BUDDY` held: nothing may allocate one of those while holding `mmu::LOCK`.
static BUDDY: IrqSpinLock<Option<Buddy>, super::Arm64> = IrqSpinLock::new(None);
static METADATA_BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "board-apple")]
pub fn metadata_bytes() -> u64 { METADATA_BYTES.load(Ordering::Relaxed) }

static TOTAL_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Seeds the frame allocator. `usable` is RAM nothing else holds; the direct map must already
/// cover it. Returns the frames handed to the allocator.
pub fn init_frames(usable: &[DtbMemRegion]) -> usize {
    let page = PAGE as u64;
    let aligned = || usable.iter().filter_map(|r| {
        let lo = r.base.checked_next_multiple_of(page)?;
        let hi = r.base.checked_add(r.size)? & !(page - 1);
        (lo < hi).then_some((lo, hi))
    });
    let Some(lo) = aligned().map(|(lo, _)| lo).min() else { return 0 };
    let max_end = aligned().map(|(_, hi)| hi).max().unwrap_or(lo);
    let min_base = lo & !((page << (MAX_ORDER - 1)) - 1);
    let state_len = ((max_end - min_base) / page) as usize;
    let state_bytes = state_len.next_multiple_of(PAGE) as u64;
    let Some((state_pa, _)) = aligned().filter(|(lo, hi)| hi - lo >= state_bytes + page)
        .max_by_key(|(lo, hi)| hi - lo) else { return 0 };
    // SAFETY: the caller mapped all usable pages. The state pages stay excluded from every seed.
    let state = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(state_pa) as *mut u8, state_len) };
    let mut buddy = Buddy::with_base_pfn(state, min_base / page, min_base.max(page));
    let mut added = 0;
    for (lo, hi) in aligned() {
        let region = PhysMemRegion::new(lo, hi - lo, PhysMemKind::Usable);
        added += buddy.seed_usable_regions(&Hhdm, &[region], &[(state_pa, state_pa + state_bytes)]);
    }
    METADATA_BYTES.store(state_bytes, Ordering::Relaxed);
    TOTAL_FRAMES.store(added as u64, Ordering::Relaxed);
    // The direct map must end below the large window (Apple's could reach past it).
    LARGE_OPEN.store(phys_to_virt(max_end) <= LARGE_BASE, Ordering::Relaxed);
    *BUDDY.lock() = Some(buddy);
    added
}

/// Frames only a page read back in may use: the fault that needs one cannot wait for memory.
pub const RESERVE_FRAMES: u64 = 256;
/// The fewest of them that were ever left.
static RESERVE_MIN: AtomicU64 = AtomicU64::new(RESERVE_FRAMES);

pub fn reserve_min() -> u64 { RESERVE_MIN.load(Ordering::Relaxed) }

/// An ordinary allocation of `frames`: refused where it would cut into the reserve.
fn take(frames: usize, alloc: impl FnOnce(&mut Buddy) -> Option<PhysAddr>) -> Option<u64> {
    let mut buddy = BUDDY.lock();
    let buddy = buddy.as_mut()?;
    if !Watermarks::admits(RESERVE_FRAMES, buddy.free_frames() as u64, frames as u64) { return None; }
    alloc(buddy).map(|p| p.0)
}

/// One frame, from the reserve too. For `store_mmap::fill` alone.
pub(super) fn alloc_fill_frame() -> Option<u64> {
    let mut buddy = BUDDY.lock();
    let buddy = buddy.as_mut()?;
    let pa = buddy.alloc_order(&Hhdm, 0)?;
    RESERVE_MIN.fetch_min(buddy.free_frames() as u64, Ordering::Relaxed);
    Some(pa.0)
}

/// A block of `2^order` frames, its physical address.
pub fn alloc_frames(order: usize) -> Option<u64> {
    take(1 << order, |b| b.alloc_order(&Hhdm, order))
}

#[cfg(not(feature = "board-apple"))]
pub fn alloc_frames_below(order: usize, limit: u64) -> Option<u64> {
    take(1 << order, |b| b.alloc_order_below(&Hhdm, order, limit))
}

/// `2^order` contiguous frames, each an order-0 allocation of its own: freed one by one.
pub(super) fn alloc_run(order: usize) -> Option<u64> {
    take(1 << order, |b| b.alloc_contiguous(&Hhdm, 1 << order))
}

/// Exactly `frames` contiguous frames, aligned as the power-of-two block that covers them.
#[cfg(feature = "board-apple")]
pub fn alloc_exact(frames: usize) -> Option<u64> {
    take(frames, |b| b.alloc_contiguous(&Hhdm, frames))
}

/// Gives back a whole run of `alloc_exact`.
#[cfg(feature = "board-apple")]
pub fn free_exact(pa: u64, frames: usize) {
    if let Some(b) = BUDDY.lock().as_mut() {
        let _ = b.free_run(&Hhdm, PhysAddr(pa), frames);
    }
}

pub fn free_frames(pa: u64, order: usize) {
    if let Some(b) = BUDDY.lock().as_mut() {
        let _ = b.free_order(&Hhdm, PhysAddr(pa), order);
    }
}

pub fn free_frame_count() -> u64 {
    BUDDY.lock().as_ref().map_or(0, |b| b.free_frames() as u64)
}

/// Non-blocking snapshot for hard-IRQ diagnostics; returns `None` if `BUDDY` is contended.
#[cfg(feature = "board-rk3566")]
pub fn try_free_frame_count() -> Option<u64> {
    BUDDY.try_lock().map(|g| g.as_ref().map_or(0, |b| b.free_frames() as u64))
}

pub fn total_frame_count() -> u64 {
    TOTAL_FRAMES.load(Ordering::Relaxed)
}

/// The buddy order that holds `bytes` at `align`.
pub const fn order_for(bytes: usize, align: usize) -> usize {
    let need = if bytes > align { bytes } else { align };
    let pages = need.div_ceil(PAGE);
    let pages = if pages == 0 { 1 } else { pages };
    pages.next_power_of_two().trailing_zeros() as usize
}

// --- heap -----------------------------------------------------------------------------------------

#[cfg(feature = "board-apple")]
const CLASSES: usize = 10;
#[cfg(not(feature = "board-apple"))]
const CLASSES: usize = 8;
const MIN_CLASS_SHIFT: u32 = 4; // 16 B
const MAX_SMALL: usize = 1 << (CLASSES - 1 + MIN_CLASS_SHIFT as usize);

/// The free chunks no core holds, by their direct-map address.
static HEAP: IrqSpinLock<ChunkLists<CLASSES>, super::Arm64> = IrqSpinLock::new(ChunkLists::new());
/// Blocks past the small classes. The small ones count on the core that handled them.
static HEAP_BYTES: AtomicU64 = AtomicU64::new(0);

/// One core's side of the heap, on cache lines of its own.
#[repr(align(128))]
struct CoreHeap {
    /// Touched only by this core with interrupts masked, so no lock guards them.
    mags: RacyCell<[Magazine; CLASSES]>,
    /// Bytes handed out less bytes taken back here: wraps where other cores' chunks come home.
    bytes: AtomicU64,
}

static CORES: [CoreHeap; MAX_CPUS] = [const {
    CoreHeap { mags: RacyCell::new([const { Magazine::new() }; CLASSES]), bytes: AtomicU64::new(0) }
}; MAX_CPUS];

/// Runs `f` on this core's magazine of `class`, interrupts masked, and adds `bytes` to its count
/// when it succeeds.
fn with_magazine<T>(class: usize, bytes: u64, f: impl FnOnce(&mut Magazine) -> Option<T>) -> Option<T> {
    let saved = super::Arm64::disable_irqs();
    let core = &CORES[super::core_index()];
    // SAFETY: only this core gets here for this slot, and nothing interrupts it. `f` allocates
    // nothing from the heap.
    let result = f(unsafe { &mut (*core.mags.get())[class] });
    if result.is_some() {
        // No other core writes the counter, so it needs no atomic update.
        core.bytes.store(core.bytes.load(Ordering::Relaxed).wrapping_add(bytes), Ordering::Relaxed);
    }
    super::Arm64::restore_irqs(saved);
    result
}

/// Refills an empty magazine from the shared list, or from a fresh frame when that is empty too.
fn refill(class: usize, mag: &mut Magazine) -> Option<()> {
    let chunk = 1usize << (class as u32 + MIN_CLASS_SHIFT);
    let mut heap = HEAP.lock();
    if heap.is_empty(class) {
        let base = phys_to_virt(alloc_frames(0)?) as usize;
        // Lowest first off the list.
        // SAFETY: the chunks of a fresh frame.
        for i in (0..PAGE / chunk).rev() { unsafe { heap.push(class, base + i * chunk) }; }
    }
    heap.fill(class, mag, chunk_mag_cap(chunk).div_ceil(2));
    Some(())
}

fn class_of(size: usize) -> usize {
    let size = size.max(1 << MIN_CLASS_SHIFT).next_power_of_two();
    (size.trailing_zeros() - MIN_CLASS_SHIFT) as usize
}

// Thread::new requests exactly one Vec<u128> of STACK_SIZE bytes. Give
// this entire layout class a guarded kernel VA. The PA selects the slot,
// so no extra allocator, bookkeeping or permanent VA consumption is needed.
fn guarded(layout: Layout) -> bool {
    layout.size() == super::entry::STACK_SIZE && layout.align() == core::mem::align_of::<u128>()
}

/// PAL heap pointers must stay in the direct map for uaccess and DMA. A PAL block past the
/// small classes asks for page alignment: the guarded stacks and the large window both refuse
/// it, and a buddy block is page aligned anyway. A size that page alignment would overflow
/// keeps its layout: no window holds it either.
pub(super) fn guest_layout(layout: Layout) -> Layout {
    if layout.size() <= MAX_SMALL { return layout; }
    layout.align_to(PAGE).unwrap_or(layout)
}

mod stacks {
    use super::{free_frames, PAGE};
    use super::super::{board::vm, entry::STACK_SIZE};
    use makepad_os_core::arm64::PteFlags;

    // One slot per aligned buddy block in 0xffff_e000_0000_0000..0xffff_f000_0000_0000, above the
    // large window and below what the board keeps near the top of the high half. Stride is
    // 2 * STACK_SIZE: the lower half is an unmapped guard (bit STACK_SHIFT == 0) and the upper
    // half is the mapped stack (bit STACK_SHIFT == 1), so vectors::MKP_VENTRY detects stack
    // overflow in constant time without touching any system register.
    const BASE: u64 = 0xffff_e000_0000_0000;
    const END: u64 = 0xffff_f000_0000_0000;
    #[cfg(feature = "board-apple")]
    const _: () = assert!(END <= super::super::apple_mmu::APPLE_JIT_RX_BASE && END <= super::super::apple_mmu::DEVICES);
    #[cfg(not(feature = "board-apple"))]
    const _: () = assert!(END <= makepad_os_core::abi::VA_KERNEL_BASE);
    const STRIDE: u64 = (STACK_SIZE * 2) as u64;
    const _: () = assert!(STACK_SIZE.is_power_of_two() && STACK_SIZE % PAGE == 0);
    const _: () = assert!(BASE == 0xffff_e000_0000_0000 && END == 0xffff_f000_0000_0000);
    const _: () = assert!(super::LARGE_END <= BASE);

    pub(super) fn map(pa: u64) -> Option<u64> {
        debug_assert_eq!(pa % STACK_SIZE as u64, 0);
        let slot = pa / STACK_SIZE as u64;
        if slot >= (END - BASE) / STRIDE { return None; }
        let va = BASE + slot * STRIDE + STACK_SIZE as u64;
        let pages: [_; STACK_SIZE / PAGE] = core::array::from_fn(|i| (pa + (i * PAGE) as u64, false));
        vm::map_pages_owned(va, &pages, PteFlags::KernelRw).ok()?;
        Some(va)
    }

    pub(super) fn release(va: u64, order: usize) {
        let pa = (va - BASE) / STRIDE * STACK_SIZE as u64;
        vm::unmap_range_batched(va, STACK_SIZE as u64, |_| {});
        free_frames(pa, order);
    }
}

// --- the large window -----------------------------------------------------------------------------

/// Past the abi's 32 TiB write-combining window and below the guarded stacks on 4 KiB boards.
/// On Apple's 47-bit high half it lies below the JIT and device windows, and above the direct
/// map, which `init_frames` checks.
const LARGE_BASE: u64 = 0xffff_d000_0000_0000;
const LARGE_END: u64 = LARGE_BASE + ((window::SLOTS as u64) << window::SLOT_SHIFT);
const _: () = assert!(VA_WC_BASE + (32 << 40) <= LARGE_BASE);
#[cfg(feature = "board-apple")]
const _: () = assert!(LARGE_END <= super::apple_mmu::APPLE_JIT_RX_BASE && LARGE_END <= super::apple_mmu::DEVICES);
/// The smallest block the window holds; smaller ones stay with the buddy.
const LARGE_MIN: usize = 1 << 20;
/// Window blocks take buddy runs of up to 2 MiB, smaller ones when RAM is fragmented.
const RUN_ORDER: usize = Buddy::huge_2m_order();

static LARGE_OPEN: AtomicBool = AtomicBool::new(false);
static SLOTS: IrqSpinLock<window::Slots, super::Arm64> = IrqSpinLock::new(window::Slots::new());

/// Whether a block the buddy refused may come from the large window: a kernel block of a MiB
/// or more. A page-aligned layout stays with the buddy, physically contiguous in the direct map.
fn windowed(layout: Layout) -> bool {
    layout.size() >= LARGE_MIN && layout.align() < PAGE
}

mod large {
    use super::{alloc_run, free_frames, window, LARGE_BASE, LARGE_END, LARGE_OPEN, PAGE, RUN_ORDER, SLOTS};
    use super::super::board::vm;
    use core::sync::atomic::Ordering;
    use makepad_os_core::arm64::PteFlags;

    /// Leaves installed per `mmu::LOCK` hold.
    const BATCH: usize = 64;

    pub(super) fn contains(ptr: *const u8) -> bool {
        (LARGE_BASE..LARGE_END).contains(&(ptr as u64))
    }

    fn slot_of(va: u64) -> usize {
        ((va - LARGE_BASE) >> window::SLOT_SHIFT) as usize
    }

    /// A block of `size` bytes, null when the window or RAM cannot hold it.
    pub(super) fn alloc(size: usize) -> *mut u8 {
        if !LARGE_OPEN.load(Ordering::Relaxed) { return core::ptr::null_mut(); }
        let Some(n) = window::slots_for(size, PAGE) else { return core::ptr::null_mut() };
        let Some(start) = SLOTS.lock().take(n) else { return core::ptr::null_mut() };
        let va = LARGE_BASE + ((start as u64) << window::SLOT_SHIFT);
        if back(va, window::mapped_len(size, PAGE)) { return va as *mut u8; }
        SLOTS.lock().put(start, n);
        core::ptr::null_mut()
    }

    /// Gives a block's frames and slots back.
    pub(super) fn free(va: u64, size: usize) {
        vm::unmap_range_batched(va, window::mapped_len(size, PAGE), |pa| free_frames(pa, 0));
        if let Some(n) = window::slots_for(size, PAGE) { SLOTS.lock().put(slot_of(va), n); }
    }

    /// Resizes a block where it is: maps or unmaps its tail, and takes the following slots when
    /// it outgrows its run. False (the block unchanged) when they or the frames are not free.
    pub(super) fn resize(va: u64, old: usize, new: usize) -> bool {
        let (Some(have), Some(want)) = (window::slots_for(old, PAGE), window::slots_for(new, PAGE)) else { return false };
        let (from, to) = (window::mapped_len(old, PAGE), window::mapped_len(new, PAGE));
        let start = slot_of(va);
        if to <= from {
            vm::unmap_range_batched(va + to, from - to, |pa| free_frames(pa, 0));
            SLOTS.lock().put(start + want, have - want);
            return true;
        }
        if !SLOTS.lock().grow(start, have, want) { return false; }
        if back(va + from, to - from) { return true; }
        SLOTS.lock().put(start + have, want - have);
        false
    }

    /// Maps fresh frames, owned by their leaves, over `[va, va + len)`. On failure nothing of
    /// it stays mapped and every frame went back.
    fn back(va: u64, len: u64) -> bool {
        let page = PAGE as u64;
        let mut mapped = 0;
        let backed = window::back_runs((len / page) as usize, RUN_ORDER, alloc_run, |pa, order| {
            let run = page << order;
            let mut off = 0;
            while off < run {
                let n = ((run - off) / page).min(BATCH as u64) as usize;
                let leaves: [(u64, bool); BATCH] = core::array::from_fn(|i| (pa + off + i as u64 * page, true));
                if vm::map_pages_owned(va + mapped, &leaves[..n], PteFlags::KernelRw).is_err() {
                    // A failed batch transfers nothing: the run's unmapped frames are still ours.
                    (off..run).step_by(PAGE).for_each(|o| free_frames(pa + o, 0));
                    return false;
                }
                off += n as u64 * page;
                mapped += n as u64 * page;
            }
            true
        });
        if !backed { vm::unmap_range_batched(va, mapped, |pa| free_frames(pa, 0)); }
        backed
    }
}

/// The large window's bookkeeping: arithmetic and a slot bitmap, free of kernel state.
mod window {
    /// A window slot spans 256 MiB. A block takes a run of whole slots, and its last slot
    /// always ends in at least one unmapped page.
    pub const SLOT_SHIFT: u32 = 28;
    /// 16 TiB of slots. A block of a MiB or more takes no more slots than it has MiB, so the
    /// window outlasts up to 64 GiB of RAM.
    pub const SLOTS: usize = 1 << 16;
    const WORDS: usize = SLOTS / 64;

    /// The bytes a block of `size` maps: whole pages.
    pub fn mapped_len(size: usize, page: usize) -> u64 {
        size.next_multiple_of(page) as u64
    }

    /// The slots a block of `size` bytes and its guard page take, `None` past the window.
    pub fn slots_for(size: usize, page: usize) -> Option<usize> {
        let span = (size as u64).checked_next_multiple_of(page as u64)?.checked_add(page as u64)?;
        let n = span.div_ceil(1 << SLOT_SHIFT);
        (n <= SLOTS as u64).then_some(n as usize)
    }

    /// Backs `pages` pages with buddy runs from `alloc` (an order to the run's first frame),
    /// each as large as fits and at most `cap`, stepping down an order whenever one is refused.
    /// Each run goes to `back`; a refusal there, or of a single frame, stops with false.
    pub fn back_runs(pages: usize, mut cap: usize, mut alloc: impl FnMut(usize) -> Option<u64>, mut back: impl FnMut(u64, usize) -> bool) -> bool {
        let mut left = pages;
        while left != 0 {
            let order = (left.ilog2() as usize).min(cap);
            let Some(pa) = alloc(order) else {
                if order == 0 { return false; }
                cap = order - 1;
                continue;
            };
            if !back(pa, order) { return false; }
            left -= 1 << order;
        }
        true
    }

    /// One bit per slot, set while a block holds it.
    pub struct Slots {
        used: [u64; WORDS],
    }

    impl Slots {
        pub const fn new() -> Self {
            Self { used: [0; WORDS] }
        }

        /// The lowest run of `n` free slots, now held.
        pub fn take(&mut self, n: usize) -> Option<usize> {
            let mut start = 0;
            while n != 0 && start + n <= SLOTS {
                let Some(used) = self.first_used(start, start + n) else {
                    self.mark(start, n, true);
                    return Some(start);
                };
                start = self.first_free(used + 1)?;
            }
            None
        }

        /// Grows the run at `start` from `have` to `want` slots, if those after it are free.
        pub fn grow(&mut self, start: usize, have: usize, want: usize) -> bool {
            if want <= have { return true; }
            if start + want > SLOTS || self.first_used(start + have, start + want).is_some() { return false; }
            self.mark(start + have, want - have, true);
            true
        }

        pub fn put(&mut self, start: usize, n: usize) {
            self.mark(start, n, false);
        }

        fn first_used(&self, from: usize, to: usize) -> Option<usize> {
            let mut i = from;
            while i < to {
                let bits = self.used[i / 64] >> (i % 64);
                if bits != 0 {
                    let at = i + bits.trailing_zeros() as usize;
                    return (at < to).then_some(at);
                }
                i = (i / 64 + 1) * 64;
            }
            None
        }

        fn first_free(&self, from: usize) -> Option<usize> {
            let mut i = from;
            while i < SLOTS {
                let free = !self.used[i / 64] >> (i % 64);
                if free != 0 { return Some(i + free.trailing_zeros() as usize); }
                i = (i / 64 + 1) * 64;
            }
            None
        }

        fn mark(&mut self, start: usize, n: usize, used: bool) {
            for i in start..start + n {
                let bit = 1 << (i % 64);
                if used { self.used[i / 64] |= bit } else { self.used[i / 64] &= !bit }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const PAGE: usize = 4096;
        const SLOT: usize = 1 << SLOT_SHIFT;

        #[test]
        fn blocks_map_whole_pages_and_keep_a_guard_page() {
            assert_eq!(mapped_len(1 << 20, PAGE), 1 << 20);
            assert_eq!(mapped_len((1 << 20) + 1, PAGE), (1 << 20) + PAGE as u64);
            assert_eq!(slots_for(1 << 20, PAGE), Some(1));
            assert_eq!(slots_for(SLOT - PAGE, PAGE), Some(1));
            assert_eq!(slots_for(SLOT - PAGE + 1, PAGE), Some(2), "the guard page needs a second slot");
            assert_eq!(slots_for(SLOT, PAGE), Some(2));
            // The Rigol's 366,746,212-byte index entry, on 4 KiB and on 16 KiB pages.
            assert_eq!(slots_for(366_746_212, PAGE), Some(2));
            assert_eq!(slots_for(366_746_212, 16384), Some(2));
            assert_eq!(slots_for(SLOTS * SLOT - PAGE, PAGE), Some(SLOTS));
            assert_eq!(slots_for(SLOTS * SLOT, PAGE), None, "past the window");
            assert_eq!(slots_for(usize::MAX, PAGE), None);
        }

        #[test]
        fn runs_are_taken_lowest_first_reused_and_never_overlap() {
            let mut s = Slots::new();
            assert_eq!(s.take(0), None);
            assert_eq!(s.take(2), Some(0));
            assert_eq!(s.take(1), Some(2));
            assert_eq!(s.take(3), Some(3));
            s.put(0, 2);
            assert_eq!(s.take(3), Some(6), "a freed hole too small for the run is skipped");
            assert_eq!(s.take(2), Some(0), "and reused by one it fits");
            s.put(2, 1);
            s.put(3, 3);
            assert_eq!(s.take(4), Some(2));
            // Runs across bitmap words.
            assert_eq!(s.take(100), Some(9));
            assert_eq!(s.take(SLOTS), None);
            s.put(0, 109);
            assert_eq!(s.take(SLOTS), Some(0), "every slot came back");
            assert_eq!(s.take(1), None, "a full window refuses");
            s.put(SLOTS - 1, 1);
            assert_eq!(s.take(1), Some(SLOTS - 1));
        }

        #[test]
        fn a_run_grows_into_free_slots_only() {
            let mut s = Slots::new();
            assert_eq!(s.take(1), Some(0));
            assert_eq!(s.take(1), Some(1));
            assert!(!s.grow(0, 1, 2), "a held neighbour blocks growth");
            assert!(s.grow(1, 1, 70), "growth may cross a bitmap word");
            assert_eq!(s.take(1), Some(71));
            assert!(s.grow(1, 70, 70));
            s.put(1, 70);
            assert!(s.grow(0, 1, 71), "into the slots a freed run left");
            assert!(!s.grow(0, 71, 72), "up to the next held slot");
            assert!(!s.grow(SLOTS - 1, 1, 2), "nor past the window");
        }

        fn backing(pages: usize, cap: usize, largest: usize, frames: &mut usize) -> (bool, std::vec::Vec<usize>) {
            let mut runs = std::vec::Vec::new();
            let ok = back_runs(pages, cap, |order| {
                (order <= largest && *frames >= 1 << order).then(|| { *frames -= 1 << order; 0 })
            }, |_, order| { runs.push(order); true });
            (ok, runs)
        }

        #[test]
        fn backing_takes_the_largest_runs_and_steps_down_when_fragmented() {
            let mut frames = usize::MAX;
            assert_eq!(backing(1024 + 512 + 3, 9, 20, &mut frames), (true, std::vec![9, 9, 9, 1, 0]));
            // Fragmented: nothing above order 2 is free.
            assert_eq!(backing(13, 9, 2, &mut frames), (true, std::vec![2, 2, 2, 0]));
            // Only single frames left.
            assert_eq!(backing(3, 9, 0, &mut frames), (true, std::vec![0, 0, 0]));
            // Out of frames: the caller unmaps what was backed.
            let mut few = 5;
            assert_eq!(backing(8, 9, 20, &mut few), (false, std::vec![2, 0]));
            assert_eq!(few, 0);
            // A refused mapping stops at once.
            let mut calls = 0;
            assert!(!back_runs(64, 9, |_| Some(0), |_, _| { calls += 1; false }));
            assert_eq!(calls, 1);
        }
    }
}

/// Room for a `T`, for `Box::write` to fill, without invoking the global OOM handler. Taken before a
/// device starts, it keeps what owns the device from failing for want of memory afterwards.
pub(super) fn try_room<T>() -> Option<alloc::boxed::Box<core::mem::MaybeUninit<T>>> {
    use alloc::boxed::Box;
    let layout = Layout::new::<T>();
    if layout.size() == 0 { return Some(Box::new_uninit()); }
    // SAFETY: the layout is not empty, and the global allocation matches the box exactly. Its
    // content may be uninitialized.
    unsafe {
        let ptr = alloc::alloc::alloc(layout).cast::<core::mem::MaybeUninit<T>>();
        if ptr.is_null() { None } else { Some(Box::from_raw(ptr)) }
    }
}

/// Allocate kernel metadata without invoking the global OOM handler.
pub(super) fn try_box<T>(value: T) -> Result<alloc::boxed::Box<T>, T> {
    match try_room() {
        Some(room) => Ok(alloc::boxed::Box::write(room, value)),
        None => Err(value),
    }
}

pub struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        assert_alloc_allowed::<super::Arm64>();
        let size = layout.size().max(layout.align());
        if size <= MAX_SMALL {
            let class = class_of(size);
            let chunk = 1u64 << (class as u32 + MIN_CLASS_SHIFT);
            return with_magazine(class, chunk, |mag| {
                if mag.is_empty() { refill(class, mag)?; }
                mag.pop()
            }).map_or(core::ptr::null_mut(), |c| c as *mut u8);
        }
        let order = order_for(layout.size(), layout.align());
        match alloc_frames(order) {
            Some(pa) => {
                let va = phys_to_virt(pa);
                let va = if guarded(layout) {
                    let Some(mapped) = stacks::map(pa) else {
                        free_frames(pa, order);
                        return core::ptr::null_mut();
                    };
                    mapped
                } else { va };
                HEAP_BYTES.fetch_add((PAGE << order) as u64, Ordering::Relaxed);
                va as *mut u8
            }
            None if windowed(layout) => {
                let ptr = large::alloc(layout.size());
                if !ptr.is_null() { HEAP_BYTES.fetch_add(window::mapped_len(layout.size(), PAGE), Ordering::Relaxed); }
                ptr
            }
            None => core::ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        assert_alloc_allowed::<super::Arm64>();
        if large::contains(ptr) {
            HEAP_BYTES.fetch_sub(window::mapped_len(layout.size(), PAGE), Ordering::Relaxed);
            large::free(ptr as u64, layout.size());
            return;
        }
        let size = layout.size().max(layout.align());
        if size <= MAX_SMALL {
            let class = class_of(size);
            let chunk = 1usize << (class as u32 + MIN_CLASS_SHIFT);
            let cap = chunk_mag_cap(chunk);
            with_magazine(class, (chunk as u64).wrapping_neg(), |mag| {
                // SAFETY: the magazine holds only free chunks of its class.
                if mag.len() >= cap { unsafe { HEAP.lock().drain(class, mag, cap.div_ceil(2)) }; }
                mag.push(ptr as usize).then_some(())
            });
            return;
        }
        let order = order_for(layout.size(), layout.align());
        HEAP_BYTES.fetch_sub((PAGE << order) as u64, Ordering::Relaxed);
        if guarded(layout) {
            stacks::release(ptr as u64, order);
            return;
        }
        // A buddy block in the direct map: window blocks and guarded stacks returned above.
        free_frames(ptr as u64 - phys_to_virt(0), order);
    }

    /// A window block of a MiB or more resizes where it is; anything else moves.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        assert_alloc_allowed::<super::Arm64>();
        if large::contains(ptr) && new_size >= LARGE_MIN && large::resize(ptr as u64, layout.size(), new_size) {
            HEAP_BYTES.fetch_add(window::mapped_len(new_size, PAGE), Ordering::Relaxed);
            HEAP_BYTES.fetch_sub(window::mapped_len(layout.size(), PAGE), Ordering::Relaxed);
            return ptr;
        }
        // SAFETY: `GlobalAlloc::realloc`'s contract: `new_size` rounded up to the alignment fits.
        let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
        let new = self.alloc(new_layout);
        if !new.is_null() {
            core::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
            self.dealloc(ptr, layout);
        }
        new
    }
}

/// Bytes the heap has handed out and not had back.
pub fn heap_bytes() -> u64 {
    let sum = CORES.iter().fold(HEAP_BYTES.load(Ordering::Relaxed), |sum, c| sum.wrapping_add(c.bytes.load(Ordering::Relaxed)));
    // A chunk that moves between cores during the walk can count as freed alone.
    (sum as i64).max(0) as u64
}
