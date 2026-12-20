//! The coherent DMA pool: zeroed, physically contiguous buffers a PCIe device reads and writes,
//! each mapped at its own slot in `VA_DMA_BASE` (write-back, or write-combining on request).
//!
//! Zero leaks by construction: a buffer is a buddy block of `1 << order` frames, and its slot of
//! addresses is kept per order once made. Freeing unmaps only the leaf entries (invalidated on
//! the OsJit cores, never on a Hard-RT core), frees the block and puts the slot on its order's
//! free list; the next buffer of that order maps into the same slot, through the page tables it
//! already has. After the first buffer of each order, an alloc/free cycle moves `free_frames`
//! by exactly 0.
//!
//! A write-combining buffer is never touched through the write-back direct map while its WC
//! mapping lives: x86 leaves a WB/WC alias of one frame undefined. On allocation its stale WB
//! lines (the buddy's free-list node, a previous owner's data) are flushed out of every cache
//! first, then it is mapped WC and zeroed through that mapping; on free the WC buffers drain
//! (`sfence`) before the mapping goes, and only then may the buddy write the frame through the
//! direct map again.
//!
//! The bus address a device is given is the physical address (`IommuDomain::Identity`). That
//! holds only while no IOMMU translates: on a machine whose IOMMU cannot be switched off,
//! `usable` is false and `alloc` hands out nothing, so no driver can give a device an address
//! that means something else on the bus.
//!
//! Lock: a sleeping `KMutex`, held across the TLB invalidation (nobody spins on it with
//! interrupts off). Called from threads only, never from an interrupt handler.

use super::{alloc_order, alloc_order_below, free_order, phys_to_virt, vmm, PAGE_SIZE};
use crate::arch::x86_64::{clflush_range, mfence, sfence};
use crate::sched::mutex::KMutex;
use alloc::vec::Vec;
use makepad_os_core::hal::{HalError, PageFlags, PhysAddr};
use makepad_os_core::pci::{DMA_FLAG_BELOW_4G, DMA_FLAG_CACHE_WC};

/// The largest buffer: one buddy block of order 11, 8 MiB. A driver splits larger memory into
/// buffers and lists their pages (a GSP firmware image goes through a Radix3 page table).
pub const DMA_MAX_ORDER: usize = 11;
const FOUR_GIB: u64 = 4 << 30;

/// How a device sees memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IommuDomain {
    /// No IOMMU: the bus address is the physical address.
    Identity,
}

impl IommuDomain {
    pub fn bus_address(self, phys: u64) -> u64 {
        match self {
            IommuDomain::Identity => phys,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Buffer {
    va: u64,
    phys: u64,
    order: u8,
    /// Mapped write-combining: drained before it is unmapped.
    wc: bool,
}

struct Pool {
    live: Vec<Buffer>,
    /// Slots whose buffer was freed: `(va, order)`.
    free_slots: Vec<(u64, u8)>,
}

static POOL: KMutex<Pool, { makepad_os_core::lockdep::rank::KMUTEX_DMA }> = KMutex::new(Pool { live: Vec::new(), free_slots: Vec::new() });
pub const DOMAIN: IommuDomain = IommuDomain::Identity;

fn order_of(bytes: usize) -> Option<usize> {
    let pages = (bytes.max(1) as u64).div_ceil(PAGE_SIZE);
    let order = pages.next_power_of_two().trailing_zeros() as usize;
    (order <= DMA_MAX_ORDER).then_some(order)
}

/// True when a device's bus address is the physical address: no IOMMU translates. False
/// means no device memory is handed out and no DMA driver should start.
pub fn usable() -> bool {
    crate::arch::x86_64::iommu::dma_usable()
}

/// A zeroed buffer of at least `bytes`: `(kernel address, bus address)`. `Unsupported` on a
/// machine whose IOMMU keeps translating.
pub fn alloc(bytes: usize, flags: u32) -> Result<(u64, u64), HalError> {
    if !usable() {
        return Err(HalError::Unsupported);
    }
    let order = order_of(bytes).ok_or(HalError::InvalidArg)?;
    let pages = 1u64 << order;
    let len = (pages * PAGE_SIZE) as usize;
    let wc = flags & DMA_FLAG_CACHE_WC != 0;
    let cache = if wc { PageFlags::CACHE_WC } else { PageFlags::CACHE_WB };
    let mut pool = POOL.lock();
    let block = if flags & DMA_FLAG_BELOW_4G != 0 { alloc_order_below(order, FOUR_GIB) } else { alloc_order(order) };
    let phys = block.ok_or(HalError::OutOfMemory)?.0;
    let reuse = pool.free_slots.iter().rposition(|&(_, o)| o as usize == order);
    let va = match reuse {
        Some(i) => pool.free_slots.swap_remove(i).0,
        None => match vmm::dma_va_reserve(pages * PAGE_SIZE) {
            Ok(va) => va,
            Err(e) => {
                let _ = free_order(PhysAddr(phys), order);
                return Err(e);
            }
        },
    };
    if wc {
        // No dirty write-back line of these frames may be written back over the device's data
        // later: flush them out of every cache before the WC mapping exists.
        clflush_range(phys_to_virt(phys) as u64, len);
        mfence();
    } else {
        unsafe { core::ptr::write_bytes(phys_to_virt(phys), 0, len) };
    }
    if let Err(e) = vmm::map_dma_pages(va, phys, pages, cache) {
        pool.free_slots.push((va, order as u8));
        let _ = free_order(PhysAddr(phys), order);
        return Err(e);
    }
    if wc {
        // Zeroed through the WC mapping only, and drained before the device is told of it.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        sfence();
    }
    pool.live.push(Buffer { va, phys, order: order as u8, wc });
    Ok((va, DOMAIN.bus_address(phys)))
}

/// Synchronizes CPU caches for `[va, va + len)` inside a live DMA buffer so non-snooped
/// PCIe device reads see CPU writes and subsequent CPU reads observe device writes.
pub fn sync(va: u64, len: usize, flags: u32) -> Result<(), HalError> {
    if flags != 0 {
        return Err(HalError::InvalidArg);
    }
    let end = va.checked_add(len as u64).ok_or(HalError::InvalidArg)?;
    // Keep the mapping live through the fence. A concurrent free needs this same lock.
    let pool = POOL.lock();
    let buffer = pool.live.iter().find(|b| {
        let limit = b.va + (1u64 << b.order) * PAGE_SIZE;
        b.va <= va && va < limit && end <= limit
    }).ok_or(HalError::InvalidArg)?;
    if len == 0 {
        return Ok(());
    }
    if buffer.wc {
        sfence();
    } else {
        clflush_range(va, len);
        mfence();
    }
    Ok(())
}

/// Gives back the buffer at kernel address `va`.
pub fn free(va: u64) -> Result<(), HalError> {
    let mut pool = POOL.lock();
    let at = pool.live.iter().position(|b| b.va == va).ok_or(HalError::NotFound)?;
    let b = pool.live.swap_remove(at);
    if b.wc {
        // Stores still in this core's WC buffers land before the mapping goes.
        sfence();
    }
    // The device was told to stop with this buffer; no core may still reach it through the
    // mapping before its frames go back (and the buddy writes them through the direct map).
    vmm::unmap_dma_pages(b.va, 1 << b.order);
    free_order(PhysAddr(b.phys), b.order as usize)?;
    pool.free_slots.push((b.va, b.order));
    Ok(())
}

/// Buffers handed out and not given back.
#[cfg(feature = "selftest")]
pub fn live_count() -> usize {
    POOL.lock().live.len()
}
