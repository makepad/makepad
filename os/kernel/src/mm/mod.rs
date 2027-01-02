//! Physical memory: the buddy allocator over the boot memory map, reached through the direct
//! map (HHDM).

pub mod admission;
pub mod dma;
pub mod heap;
mod vma;
pub mod vmm;

use crate::arch::x86_64::RankedKLock;
pub use admission::FrameClass;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, PhysMemKind, PhysMemRegion, VA_HHDM_BASE, VA_NULL_GUARD_END};
use makepad_os_core::buddy::{BuddyAllocator, BuddyNode, PhysNodeAccess};
use makepad_os_core::hal::{HalError, PhysAddr};
use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;
use makepad_os_core::lockdep::rank;
use admission::Reserve;

pub const PAGE_SIZE: u64 = 4096;
/// Block sizes 4 KiB to 16 MiB. Kexec stages a kernel's image, and its ELF, as one block each.
pub const MAX_ORDER: usize = 13;
const _: () = assert!((PAGE_SIZE as usize) << (MAX_ORDER - 1) >= KEXEC_MAX_BYTES, "an accepted kernel must fit the largest block");
const FOUR_GIB: u64 = 4 << 30;

pub type Buddy = BuddyAllocator<'static, 4096, MAX_ORDER>;

static BUDDY: RankedKLock<Option<Buddy>, { rank::BUDDY }> = RankedKLock::new(None);
static HHDM_LIMIT: AtomicU64 = AtomicU64::new(FOUR_GIB);
static BASELINE_FREE_FRAMES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn phys_to_virt(phys: u64) -> *mut u8 {
    (VA_HHDM_BASE + phys) as *mut u8
}

/// Upper bound of the direct map. Device windows and holes can be absent below it.
pub fn hhdm_limit() -> u64 {
    HHDM_LIMIT.load(Ordering::Relaxed)
}

/// Check a firmware-supplied span before dereferencing it. The direct map is
/// immutable after handoff. Allocator-owned RAM is always present.
pub fn directly_mapped(phys: u64, len: u64) -> bool {
    let Some(end) = phys.checked_add(len).filter(|&n| n <= hhdm_limit()) else { return false };
    let mut at = phys;
    while at < end {
        let Some((pa, _, huge)) = vmm::translate(VA_HHDM_BASE + at) else { return false };
        if pa.0 != at { return false; }
        let step = if huge { vmm::HUGE_SIZE } else { PAGE_SIZE };
        at = (at & !(step - 1)) + step;
    }
    true
}

/// Free-list nodes and frame contents through the direct map.
pub struct HhdmAccess;

impl PhysNodeAccess for HhdmAccess {
    unsafe fn read_node(&self, pfn: usize, page_size: usize) -> BuddyNode {
        (phys_to_virt((pfn * page_size) as u64) as *const BuddyNode).read()
    }
    unsafe fn write_node(&self, pfn: usize, page_size: usize, node: BuddyNode) {
        (phys_to_virt((pfn * page_size) as u64) as *mut BuddyNode).write(node)
    }
    unsafe fn zero_frames(&self, pfn: usize, count: usize, page_size: usize) {
        core::ptr::write_bytes(phys_to_virt((pfn * page_size) as u64), 0, count * page_size)
    }
}

pub fn memory_map(bi: &BootInfo) -> &'static [PhysMemRegion] {
    unsafe { core::slice::from_raw_parts(phys_to_virt(bi.mem_map_phys) as *const PhysMemRegion, bi.mem_map_len as usize) }
}

fn is_ram(kind: u32) -> bool {
    kind == PhysMemKind::Usable as u32
        || kind == PhysMemKind::AcpiReclaimable as u32
        || kind == PhysMemKind::AcpiNvs as u32
        || kind == PhysMemKind::BootloaderReclaimable as u32
        || kind == PhysMemKind::KernelAndModules as u32
        || kind == PhysMemKind::BootData as u32
}

/// Builds the frame allocator from the boot memory map.
///
/// Only `Usable` regions are seeded, and from them everything the running epoch still needs is
/// clipped: the kernel image, its raw ELF copy, the boot page tables and stack
/// (`boot_reserved`), `BootInfo`, the memory map, the framebuffer, the crash log and the
/// allocator's own metadata. Nothing else is: after a kexec the previous kernel's image, tables
/// and stacks are simply usable RAM again.
pub fn init(bi: &BootInfo) {
    let regions = memory_map(bi);
    let mut usable_end = 0u64;
    let mut ram_end = 0u64;
    for r in regions {
        let end = r.base.saturating_add(r.len);
        if r.kind == PhysMemKind::Usable as u32 {
            usable_end = usable_end.max(end);
        }
        if is_ram(r.kind) {
            ram_end = ram_end.max(end);
        }
    }
    // The loader's direct map ends where RAM does, and never beyond what the CPU can address
    // or the direct map's slot of addresses holds: a map entry above that is firmware noise.
    let hhdm_limit = makepad_os_core::uefi_map::direct_map_end(ram_end, crate::arch::x86_64::phys_addr_bits());
    if ram_end > hhdm_limit {
        kprintln!("[mm] warning: the memory map lists RAM up to {:#x}, beyond the {:#x} this CPU addresses; the rest is not used", ram_end, hhdm_limit);
    }
    HHDM_LIMIT.store(hhdm_limit, Ordering::Relaxed);
    let total_pfns = (usable_end.min(hhdm_limit) / PAGE_SIZE) as usize;

    let mut reserved = [(0u64, 0u64); 24];
    let mut n = 0;
    let mut reserve = |base: u64, len: u64| {
        if len != 0 && n < reserved.len() {
            reserved[n] = (base, base + len);
            n += 1;
        }
    };
    for span in &bi.boot_reserved {
        reserve(span.base, span.len);
    }
    reserve(bi.kernel_phys_base, bi.kernel_phys_end - bi.kernel_phys_base);
    reserve(bi.kernel_elf_phys, bi.kernel_elf_len);
    reserve(bi.boot_info_phys, core::mem::size_of::<BootInfo>() as u64);
    reserve(bi.mem_map_phys, (bi.mem_map_len as usize * core::mem::size_of::<PhysMemRegion>()) as u64);
    reserve(bi.pstore_phys, u64::from(bi.pstore_len));
    reserve(bi.initrd_phys, bi.initrd_len);
    if bi.fb.present != 0 {
        reserve(bi.fb.phys_base, bi.fb.size);
    }

    // The allocator's own metadata (one byte per frame) comes out of the first usable gap.
    let meta_len = (total_pfns as u64).div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let mut meta = None;
    'regions: for r in regions.iter().filter(|r| r.kind == PhysMemKind::Usable as u32) {
        let mut cand = r.base.max(VA_NULL_GUARD_END).div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let end = r.base.saturating_add(r.len).min(hhdm_limit);
        loop {
            if cand + meta_len > end {
                continue 'regions;
            }
            match reserved[..n].iter().find(|&&(s, e)| s < cand + meta_len && cand < e) {
                Some(&(_, e)) => cand = e.div_ceil(PAGE_SIZE) * PAGE_SIZE,
                None => break,
            }
        }
        meta = Some(cand);
        break;
    }
    let meta = meta.expect("no room for the frame allocator's metadata");
    reserved[n] = (meta, meta + meta_len);
    n += 1;

    let frame_state = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(meta), total_pfns) };
    let mut buddy = Buddy::new(frame_state, VA_NULL_GUARD_END);
    let seeded = buddy.seed_usable_regions(&HhdmAccess, regions, &reserved[..n]);
    BASELINE_FREE_FRAMES.store(seeded as u64, Ordering::Relaxed);
    *BUDDY.lock() = Some(buddy);
    kprintln!(
        "[mm] {} MiB usable in {} frames ({} reserved spans, metadata at {:#x}), direct map to {:#x}",
        (seeded as u64 * PAGE_SIZE) >> 20,
        seeded,
        n,
        meta,
        hhdm_limit
    );
}

pub fn with_buddy<R>(f: impl FnOnce(&mut Buddy, &HhdmAccess) -> R) -> R {
    let mut guard = BUDDY.lock();
    f(guard.as_mut().expect("frame allocator used before mm::init"), &HhdmAccess)
}

/// Whether `class` may take `frames` more frames right now. For a caller that is about to
/// allocate through the kernel's heap on somebody else's behalf.
pub fn admits(class: FrameClass, frames: usize) -> bool {
    with_buddy(|b, _| Reserve::of(b.total_usable_frames()).admits(class, b.free_frames(), frames))
}

/// A block for the kernel itself, from the reserve too.
pub fn alloc_order(order: usize) -> Option<PhysAddr> {
    alloc_order_for(FrameClass::Kernel, order)
}

/// A block of `1 << order` frames on behalf of `class`: refused where it would cut into what is
/// kept for the classes above it.
pub fn alloc_order_for(class: FrameClass, order: usize) -> Option<PhysAddr> {
    with_buddy(|b, a| {
        let admitted = Reserve::of(b.total_usable_frames()).admits(class, b.free_frames(), 1usize.checked_shl(order as u32)?);
        if admitted { b.alloc_order(a, order) } else { None }
    })
}

/// A block of `1 << order` frames that ends at or below `limit` (a device that can only
/// address the first 4 GiB, say).
pub fn alloc_order_below(order: usize, limit: u64) -> Option<PhysAddr> {
    with_buddy(|b, a| b.alloc_order_below(a, order, limit))
}

/// A zeroed block of `1 << order` frames.
pub fn alloc_zeroed_order(order: usize) -> Option<PhysAddr> {
    alloc_zeroed_order_for(FrameClass::Kernel, order)
}

pub fn alloc_zeroed_order_for(class: FrameClass, order: usize) -> Option<PhysAddr> {
    let pa = alloc_order_for(class, order)?;
    // SAFETY: the direct-mapped block is exclusively ours once alloc_order releases BUDDY.
    unsafe { core::ptr::write_bytes(phys_to_virt(pa.0), 0, (PAGE_SIZE as usize) << order) };
    Some(pa)
}

pub fn alloc_zeroed_frame() -> Option<PhysAddr> {
    alloc_zeroed_order(0)
}

pub fn free_order(pa: PhysAddr, order: usize) -> Result<(), HalError> {
    with_buddy(|b, a| b.free_order(a, pa, order))
}

pub fn free_frames() -> usize {
    with_buddy(|b, _| b.free_frames())
}

/// Frames of usable RAM the allocator manages, free or not.
pub fn total_frames() -> usize {
    with_buddy(|b, _| b.total_usable_frames())
}

/// Free frames right after the allocator was seeded: what this epoch started with.
pub fn baseline_free_frames() -> u64 {
    BASELINE_FREE_FRAMES.load(Ordering::Relaxed)
}

/// `Box::new` that gives the value back where the heap has no room for it.
pub fn try_box<T>(value: T) -> Result<Box<T>, T> {
    const { assert!(core::mem::size_of::<T>() != 0) };
    // SAFETY: the layout is not empty, and the block is this function's until the box owns it.
    unsafe {
        let ptr = alloc::alloc::alloc(core::alloc::Layout::new::<T>()).cast::<T>();
        if ptr.is_null() {
            return Err(value);
        }
        ptr.write(value);
        Ok(Box::from_raw(ptr))
    }
}
