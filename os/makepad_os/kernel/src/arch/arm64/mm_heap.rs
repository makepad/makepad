//! Physical frames and the kernel heap on arm64.
//!
//! Frames: the core buddy allocator over the direct map, seeded with the device tree's usable
//! RAM. Its per-frame state (one byte per frame between the aligned base and end of RAM) is carved from the
//! largest usable range.
//!
//! Heap: power-of-two size classes carved from whole frames, each class
//! a free list threaded through its free chunks; anything larger is a buddy block of its own.
//! Every operation is O(1) apart from the buddy's split and merge.

use super::mmu::phys_to_virt;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::abi::{PhysMemKind, PhysMemRegion};
use makepad_os_core::buddy::{BuddyAllocator, BuddyNode, PhysNodeAccess};
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hal::PhysAddr;
use makepad_os_core::sync::IrqSpinLock;

#[cfg(feature = "page-16k")]
pub const PAGE: usize = 16384;
#[cfg(feature = "page-16k")]
pub const MAX_ORDER: usize = 15;
#[cfg(not(feature = "page-16k"))]
pub const PAGE: usize = 4096;
// Match STORE_PUT_MAX_BYTES (128 MiB): buddy orders 0..=15 cover up to 128 MiB contiguous allocations.
#[cfg(not(feature = "page-16k"))]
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
        core::ptr::write_bytes(phys_to_virt((pfn as u64) * (page_size as u64)) as *mut u8, 0, count * page_size)
    }
}

/// IRQs and FIQs stay masked while held: an interrupt on this core never spins on its own
/// holder. Lock order: `SCHED -> HEAP -> BUDDY`, `REGIONS -> {HEAP, mmu::LOCK} -> BUDDY`.
static BUDDY: IrqSpinLock<Option<Buddy>, super::Arm64> = IrqSpinLock::new(None);
static METADATA_BYTES: AtomicU64 = AtomicU64::new(0);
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
    *BUDDY.lock() = Some(buddy);
    added
}

/// A block of `2^order` frames, its physical address.
pub fn alloc_frames(order: usize) -> Option<u64> {
    BUDDY.lock().as_mut()?.alloc_order(&Hhdm, order).map(|p| p.0)
}

pub fn alloc_frames_below(order: usize, limit: u64) -> Option<u64> {
    BUDDY.lock().as_mut()?.alloc_order_below(&Hhdm, order, limit).map(|p| p.0)
}

pub fn free_frames(pa: u64, order: usize) {
    if let Some(b) = BUDDY.lock().as_mut() {
        let _ = b.free_order(&Hhdm, PhysAddr(pa), order);
    }
}

pub fn free_frame_count() -> u64 {
    BUDDY.lock().as_ref().map_or(0, |b| b.free_frames() as u64)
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

#[cfg(feature = "page-16k")]
const CLASSES: usize = 10;
#[cfg(not(feature = "page-16k"))]
const CLASSES: usize = 8;
const MIN_CLASS_SHIFT: u32 = 4; // 16 B
const MAX_SMALL: usize = 1 << (CLASSES - 1 + MIN_CLASS_SHIFT as usize);

struct Heap {
    /// Direct-map address of the first free chunk of each class, 0 when empty.
    free: [u64; CLASSES],
}

static HEAP: IrqSpinLock<Heap, super::Arm64> = IrqSpinLock::new(Heap { free: [0; CLASSES] });
static HEAP_BYTES: AtomicU64 = AtomicU64::new(0);

fn class_of(size: usize) -> usize {
    let size = size.max(1 << MIN_CLASS_SHIFT).next_power_of_two();
    (size.trailing_zeros() - MIN_CLASS_SHIFT) as usize
}

pub struct KernelHeap;

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(layout.align());
        if size <= MAX_SMALL {
            let class = class_of(size);
            let chunk = 1usize << (class as u32 + MIN_CLASS_SHIFT);
            let mut heap = HEAP.lock();
            if heap.free[class] == 0 {
                let Some(pa) = alloc_frames(0) else { return core::ptr::null_mut() };
                let base = phys_to_virt(pa);
                // Thread the new frame's chunks onto the list, lowest first.
                for i in (0..PAGE / chunk).rev() {
                    let c = base + (i * chunk) as u64;
                    (c as *mut u64).write(heap.free[class]);
                    heap.free[class] = c;
                }
            }
            let c = heap.free[class];
            heap.free[class] = (c as *const u64).read();
            HEAP_BYTES.fetch_add(chunk as u64, Ordering::Relaxed);
            return c as *mut u8;
        }
        let order = order_for(layout.size(), layout.align());
        match alloc_frames(order) {
            Some(pa) => {
                HEAP_BYTES.fetch_add((PAGE << order) as u64, Ordering::Relaxed);
                phys_to_virt(pa) as *mut u8
            }
            None => core::ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let size = layout.size().max(layout.align());
        if size <= MAX_SMALL {
            let class = class_of(size);
            let mut heap = HEAP.lock();
            (ptr as *mut u64).write(heap.free[class]);
            heap.free[class] = ptr as u64;
            HEAP_BYTES.fetch_sub(1 << (class as u32 + MIN_CLASS_SHIFT), Ordering::Relaxed);
            return;
        }
        let order = order_for(layout.size(), layout.align());
        free_frames(ptr as u64 - phys_to_virt(0), order);
        HEAP_BYTES.fetch_sub((PAGE << order) as u64, Ordering::Relaxed);
    }
}

/// Bytes the heap has handed out and not had back.
pub fn heap_bytes() -> u64 {
    HEAP_BYTES.load(Ordering::Relaxed)
}
