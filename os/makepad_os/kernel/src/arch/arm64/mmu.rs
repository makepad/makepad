//! ARMv8-A stage-1 translation, 4 KiB granule, four levels, 48-bit VAs: TTBR0 for the lower
//! half (boot identity map, JIT code and data, anonymous memory), TTBR1 for the kernel (its
//! image, the direct map of RAM at `VA_HHDM_BASE`, device registers at `VA_MMIO_BASE`, and
//! non-cacheable DMA aliases at `VA_DMA_BASE`).
//!
//! Descriptors come from `makepad_os_core::arm64::PteFlags`, where no kind is both writable and
//! executable. Tables come from a pool in BSS until the frame allocator runs, then from it.
//!
//! Non-coherent DMA (the RK3399's PCIe, SDMMC and GMAC masters do not snoop the CPU caches):
//! `map_dma_nc` maps a buffer Normal non-cacheable, after cleaning and invalidating its
//! cacheable direct-map alias, so no dirty line can later be written back over device data.
//! Buffers that stay cacheable use `dcache_clean_range` before a device reads them and
//! `dcache_invalidate_range` before the CPU reads what a device wrote.

use super::{mm_heap, RacyCell};
use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{VA_DMA_BASE, VA_HHDM_BASE, VA_KERNEL_BASE, VA_MMIO_BASE};
use makepad_os_core::arm64::{block_desc, desc_is_valid, desc_pa, page_desc, table_desc, va_index, va_is_canonical, va_is_high, PteFlags, BLOCK_2M, DESC_SW_OWNED, DESC_TABLE_OR_PAGE};
pub use makepad_os_core::arm64::PAGE_SIZE;
use makepad_os_core::hal::HalError;
use makepad_os_core::sync::{IrqGuard, IrqSpinLock};

pub const OFF_L0_LO: usize = 0x0000;
pub const OFF_L1_LO: usize = 0x1000;
pub const OFF_L2_LO: usize = 0x2000;
pub const OFF_L0_HI: usize = 0x6000;
pub const OFF_L1_KERNEL: usize = 0x7000;
pub const OFF_L2_KERNEL: usize = 0x8000;
pub const OFF_L3_KERNEL: usize = 0x9000;

type Table = [u64; 512];

/// The tables `entry` builds before the MMU is on.
#[repr(C, align(4096))]
pub struct BootTables {
    pub l0_lo: Table,
    pub l1_lo: Table,
    pub l2_lo: [Table; 4],
    pub l0_hi: Table,
    pub l1_kernel: Table,
    pub l2_kernel: Table,
    pub l3_kernel: [Table; 8],
}

pub static BOOT_TABLES: RacyCell<BootTables> = RacyCell::new(BootTables {
    l0_lo: [0; 512],
    l1_lo: [0; 512],
    l2_lo: [[0; 512]; 4],
    l0_hi: [0; 512],
    l1_kernel: [0; 512],
    l2_kernel: [0; 512],
    l3_kernel: [[0; 512]; 8],
});

/// Tables for the direct map and the device window, before the frame allocator exists.
const POOL_PAGES: usize = 64;
#[repr(C, align(4096))]
struct Pool([Table; POOL_PAGES]);
static POOL: RacyCell<Pool> = RacyCell::new(Pool([[0; 512]; POOL_PAGES]));
static POOL_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Physical address of the kernel's first byte (`_head`), set once at boot.
static KERNEL_PA: AtomicU64 = AtomicU64::new(0);
static KERNEL_END_VA: AtomicU64 = AtomicU64::new(0);
/// Set once the direct map covers RAM.
static HHDM_READY: AtomicU64 = AtomicU64::new(0);

/// Guards every table walk and change. IRQs and FIQs stay masked while it is held, so an
/// interrupt handler on this core can never spin on it against its own holder.
static LOCK: IrqSpinLock<(), super::Arm64> = IrqSpinLock::new(());

extern "C" {
    static __kernel_end: u8;
}

pub fn init_kernel_layout(kernel_pa: u64) {
    KERNEL_PA.store(kernel_pa, Ordering::Release);
    // SAFETY: only the address is taken.
    KERNEL_END_VA.store(core::ptr::addr_of!(__kernel_end) as u64, Ordering::Release);
}

pub fn kernel_pa() -> u64 {
    KERNEL_PA.load(Ordering::Acquire)
}

pub fn kernel_image_len() -> u64 {
    KERNEL_END_VA.load(Ordering::Acquire) - VA_KERNEL_BASE
}

/// The physical address of a kernel-image virtual address (static data, code).
pub fn kernel_virt_to_phys(va: u64) -> u64 {
    va - VA_KERNEL_BASE + kernel_pa()
}

pub fn phys_to_virt(pa: u64) -> u64 {
    VA_HHDM_BASE + pa
}

pub fn mmio_va(pa: u64) -> u64 {
    VA_MMIO_BASE + pa
}

pub fn mark_hhdm_ready() {
    HHDM_READY.store(1, Ordering::Release);
}

/// Where a table page is reachable: through the kernel image (boot tables and the pool), else
/// the direct map.
fn table_ptr(pa: u64) -> *mut u64 {
    let kpa = kernel_pa();
    if pa >= kpa && pa < kpa + kernel_image_len() {
        (pa - kpa + VA_KERNEL_BASE) as *mut u64
    } else {
        phys_to_virt(pa) as *mut u64
    }
}

fn alloc_table() -> Result<u64, HalError> {
    let i = POOL_NEXT.fetch_add(1, Ordering::AcqRel);
    if i < POOL_PAGES {
        // SAFETY: each pool page is handed out once.
        let va = unsafe { (*POOL.get()).0[i].as_mut_ptr() } as u64;
        return Ok(kernel_virt_to_phys(va));
    }
    if HHDM_READY.load(Ordering::Acquire) == 0 {
        return Err(HalError::OutOfMemory);
    }
    let pa = mm_heap::alloc_frames(0).ok_or(HalError::OutOfMemory)?;
    // SAFETY: a fresh frame, reachable through the direct map.
    unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, PAGE_SIZE as usize) };
    Ok(pa)
}

fn root_pa(va: u64) -> u64 {
    let tables = kernel_virt_to_phys(BOOT_TABLES.get() as u64);
    tables + if va_is_high(va) { OFF_L0_HI as u64 } else { OFF_L0_LO as u64 }
}

/// The entry for `va` at `level` (2 = 2 MiB blocks, 3 = pages), creating tables on the way.
fn entry_ptr(va: u64, level: u32, create: bool) -> Result<*mut u64, HalError> {
    if !va_is_canonical(va) {
        return Err(HalError::InvalidArg);
    }
    let mut table = root_pa(va);
    for l in 0..level {
        let e = table_ptr(table).wrapping_add(va_index(va, l));
        // SAFETY: `e` is inside a live table page.
        let d = unsafe { e.read_volatile() };
        if desc_is_valid(d) {
            if d & DESC_TABLE_OR_PAGE == 0 {
                return Err(HalError::AlreadyMapped); // a block covers it
            }
            table = desc_pa(d);
        } else if create {
            let next = alloc_table()?;
            // SAFETY: as above; the table is zeroed before it is linked.
            unsafe { e.write_volatile(table_desc(next)) };
            dsb_ishst();
            table = next;
        } else {
            return Err(HalError::NotMapped);
        }
    }
    Ok(table_ptr(table).wrapping_add(va_index(va, level)))
}

fn dsb_ishst() {
    // SAFETY: a barrier.
    unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) }
}

/// Invalidates the translation of one page on every core.
pub fn tlbi_va(va: u64) {
    // SAFETY: TLB maintenance has no memory effects beyond translation.
    unsafe { asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) (va >> 12) & 0xFFF_FFFF_FFFF, options(nostack, preserves_flags)) }
}

/// Software-retained `PROT_NONE` leaf: bit 0 (`VALID`) is clear so hardware always faults,
/// while bit 1 (`DESC_TABLE_OR_PAGE`) marks a live physical frame retained across `PROT_NONE`.
#[inline]
fn desc_is_retained(d: u64) -> bool {
    !desc_is_valid(d) && (d & DESC_TABLE_OR_PAGE) != 0
}

#[inline]
fn desc_is_live(d: u64) -> bool {
    desc_is_valid(d) || desc_is_retained(d)
}

#[inline]
fn retained_desc(d: u64) -> u64 {
    desc_pa(d) | DESC_TABLE_OR_PAGE | (d & DESC_SW_OWNED)
}

/// Maps one 4 KiB page. `owned`: the frame belongs to the mapping (freed by `unmap_page`).
pub fn map_page_owned(va: u64, pa: u64, flags: PteFlags, owned: bool) -> Result<(), HalError> {
    map_pages_owned(va, &[(pa, owned)], flags)
}

/// Installs consecutive 4 KiB leaves under one lock. Ownership transfers only on success.
pub fn map_pages_owned(base_va: u64, pages: &[(u64, bool)], flags: PteFlags) -> Result<(), HalError> {
    if base_va % PAGE_SIZE != 0 || pages.iter().any(|&(pa, _)| pa % PAGE_SIZE != 0) {
        return Err(HalError::UnalignedAddress);
    }
    if pages.is_empty() { return Ok(()); }
    let last = (pages.len() as u64 - 1).checked_mul(PAGE_SIZE).ok_or(HalError::InvalidArg)?;
    base_va.checked_add(last).ok_or(HalError::InvalidArg)?;
    let _g = LOCK.lock();
    for (i, &(pa, owned)) in pages.iter().enumerate() {
        let va = base_va + i as u64 * PAGE_SIZE;
        let result = entry_ptr(va, 3, true).and_then(|e| {
            // SAFETY: the lock protects this live L3 entry.
            unsafe {
                if desc_is_live(e.read_volatile()) { return Err(HalError::AlreadyMapped); }
                e.write_volatile(page_desc(pa, flags) | if owned { DESC_SW_OWNED } else { 0 });
            }
            Ok(())
        });
        if let Err(err) = result {
            for prev in (base_va..va).step_by(PAGE_SIZE as usize) {
                let e = entry_ptr(prev, 3, false).unwrap();
                // SAFETY: we installed every leaf in this prefix under the same lock.
                unsafe { e.write_volatile(0) };
            }
            if i != 0 { tlbi_all_el1is(); }
            return Err(err);
        }
    }
    dsb_ishst();
    // SAFETY: a barrier.
    unsafe { asm!("isb", options(nostack, preserves_flags)) };
    Ok(())
}

struct CopyTables;

impl makepad_os_core::paging::copy_tables::Tables for CopyTables {
    unsafe fn child(&self, parent: u64, slot: usize) -> Result<Option<u64>, HalError> {
        let d = unsafe { table_ptr(parent).add(slot).read_volatile() };
        if d == 0 { Ok(None) } else if d & 3 == 3 { Ok(Some(desc_pa(d))) } else { Err(HalError::AlreadyMapped) }
    }
    fn alloc_zeroed(&mut self) -> Option<u64> {
        let pa = mm_heap::alloc_frames(0)?;
        unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, PAGE_SIZE as usize); }
        Some(pa)
    }
    fn free(&mut self, pa: u64) { mm_heap::free_frames(pa, 0); }
    unsafe fn link(&mut self, parent: u64, slot: usize, child: u64) {
        dsb_ishst();
        unsafe { table_ptr(parent).add(slot).write_volatile(table_desc(child)); }
    }
}

pub fn prepare_copy_tables(plan: &mut makepad_os_core::paging::copy_tables::Plan, base: u64, end: u64) -> Result<(), HalError> {
    let _guard = LOCK.lock();
    unsafe { plan.prepare(&mut CopyTables, root_pa(base), base, end)?; }
    dsb_ishst();
    Ok(())
}

/// REGIONS serializes publication with demand faults. Tables have been prepared and old
/// translations invalidated. An RK allocator frame may span several hardware pages.
pub fn publish_copy_pages(base: u64, frames: &[u64], flags: Option<PteFlags>) {
    let _guard = LOCK.lock();
    let mut va = base;
    for &pa in frames {
        for off in (0..mm_heap::PAGE).step_by(PAGE_SIZE as usize) {
            let phys = pa + off as u64;
            let desc = flags.map_or(phys | DESC_TABLE_OR_PAGE, |f| page_desc(phys, f));
            let owned = off + PAGE_SIZE as usize == mm_heap::PAGE;
            let e = entry_ptr(va, 3, false).expect("prepared copy table");
            unsafe { e.write_volatile(desc | if owned { DESC_SW_OWNED } else { 0 }); }
            va += PAGE_SIZE;
        }
    }
    dsb_ishst();
    unsafe { asm!("isb", options(nostack, preserves_flags)); }
}

pub fn map_page(va: u64, pa: u64, flags: PteFlags) -> Result<(), HalError> {
    map_page_owned(va, pa, flags, false)
}

/// Removes a page mapping (valid or `PROT_NONE`-retained); returns its frame and ownership.
pub fn unmap_page(va: u64) -> Result<(u64, bool), HalError> {
    let _g = LOCK.lock();
    let e = entry_ptr(va, 3, false)?;
    // SAFETY: a level-3 entry of a live table.
    let d = unsafe { e.read_volatile() };
    if !desc_is_live(d) {
        return Err(HalError::NotMapped);
    }
    unsafe { e.write_volatile(0) };
    if desc_is_valid(d) {
        tlbi_va(va);
    }
    Ok((desc_pa(d), d & DESC_SW_OWNED != 0))
}

/// Changes a mapped or `PROT_NONE`-retained page's kind (W^X stays: a kind is never both).
pub fn protect_page(va: u64, flags: PteFlags) -> Result<(), HalError> {
    let _g = LOCK.lock();
    let e = entry_ptr(va, 3, false)?;
    // SAFETY: a level-3 entry of a live table.
    let d = unsafe { e.read_volatile() };
    if !desc_is_live(d) {
        return Err(HalError::NotMapped);
    }
    if desc_is_valid(d) {
        // Break before make: invalid, flush, then the new entry.
        unsafe { e.write_volatile(0) };
        tlbi_va(va);
    }
    unsafe { e.write_volatile(page_desc(desc_pa(d), flags) | (d & DESC_SW_OWNED)) };
    dsb_ishst();
    // SAFETY: a barrier.
    unsafe { asm!("isb", options(nostack, preserves_flags)) };
    Ok(())
}

/// Marks a mapped page inaccessible (`PROT_NONE`) while retaining its physical frame so a
/// subsequent `protect_page` atomically restores the exact contents without zeroing.
fn retain_none_page(va: u64) -> Result<(), HalError> {
    let _g = LOCK.lock();
    let e = entry_ptr(va, 3, false)?;
    let d = unsafe { e.read_volatile() };
    if !desc_is_live(d) {
        return Err(HalError::NotMapped);
    }
    if desc_is_valid(d) {
        unsafe { e.write_volatile(retained_desc(d)) };
        tlbi_va(va);
    }
    Ok(())
}

const BATCH_TLBI_THRESHOLD_PAGES: u64 = 64;
const CHUNK: usize = 128;
// Image teardown starts at its first frame. A batch must never end inside a frame.
const _: () = assert!(CHUNK * PAGE_SIZE as usize % mm_heap::PAGE == 0);

pub fn tlbi_all_el1is() {
    // SAFETY: invalidate stage-1 translations across the inner-shareable domain.
    unsafe { asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack, preserves_flags)) }
}

pub fn unmap_range_batched(base: u64, len: u64, mut on_freed: impl FnMut(u64)) {
    let pages = len.div_ceil(PAGE_SIZE);
    if pages < BATCH_TLBI_THRESHOLD_PAGES {
        // An ELF frame owns its first leaf. By the next owner (or the end of the
        // range), every sibling of the previous owner has finished invalidation.
        let mut pending = None;
        for page in 0..pages {
            if let Ok((pa, true)) = unmap_page(base + page * PAGE_SIZE) {
                if let Some(prev) = pending.replace(pa) { on_freed(prev); }
            }
        }
        if let Some(pa) = pending { on_freed(pa); }
        return;
    }
    for first in (0..pages).step_by(CHUNK) {
        let mut freed = [0u64; CHUNK];
        let mut n = 0;
        {
            let _guard = LOCK.lock();
            let mut cleared = false;
            for page in first..pages.min(first + CHUNK as u64) {
                let Ok(e) = entry_ptr(base + page * PAGE_SIZE, 3, false) else { continue };
                // SAFETY: the lock protects this live L3 entry through the invalidation.
                let d = unsafe { e.read_volatile() };
                if !desc_is_live(d) { continue; }
                unsafe { e.write_volatile(0) };
                if desc_is_valid(d) { cleared = true; }
                if d & DESC_SW_OWNED != 0 {
                    freed[n] = desc_pa(d);
                    n += 1;
                }
            }
            if cleared { tlbi_all_el1is(); }
        }
        for &pa in &freed[..n] { on_freed(pa); }
    }
}

pub fn protect_range_batched(base: u64, len: u64, flags: Option<PteFlags>, retain: bool, on_freed: impl FnMut(u64)) -> Result<(), HalError> {
    if flags.is_none() && !retain {
        unmap_range_batched(base, len, on_freed);
        return Ok(());
    }
    let pages = len.div_ceil(PAGE_SIZE);
    if pages < BATCH_TLBI_THRESHOLD_PAGES {
        // One locked walk per page: no unlocked check that another core could invalidate
        // before `protect_page` takes the lock.
        for page in 0..pages {
            let va = base + page * PAGE_SIZE;
            let rc = match flags {
                Some(flags) => protect_page(va, flags),
                None => retain_none_page(va),
            };
            match rc {
                Ok(()) | Err(HalError::NotMapped) => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    }
    for first in (0..pages).step_by(CHUNK) {
        let mut entries = [(core::ptr::null_mut::<u64>(), 0u64); CHUNK];
        let mut n = 0;
        let mut any_valid = false;
        let _guard = LOCK.lock();
        // Validate the walks before breaking any mappings. An error must leave the chunk intact.
        for page in first..pages.min(first + CHUNK as u64) {
            let e = match entry_ptr(base + page * PAGE_SIZE, 3, false) {
                Ok(e) => e,
                Err(HalError::NotMapped) => continue,
                Err(e) => return Err(e),
            };
            let d = unsafe { e.read_volatile() };
            if desc_is_live(d) {
                any_valid |= desc_is_valid(d);
                entries[n] = (e, d);
                n += 1;
            }
        }
        if n == 0 { continue; }
        match flags {
            Some(flags) => {
                // SAFETY: the same lock protects each recorded L3 entry across break-before-make.
                if any_valid {
                    for &(e, d) in &entries[..n] {
                        if desc_is_valid(d) { unsafe { e.write_volatile(0) }; }
                    }
                    tlbi_all_el1is();
                }
                for &(e, d) in &entries[..n] {
                    unsafe { e.write_volatile(page_desc(desc_pa(d), flags) | (d & DESC_SW_OWNED)) };
                }
                dsb_ishst();
                unsafe { asm!("isb", options(nostack, preserves_flags)) };
            }
            None => {
                if any_valid {
                    for &(e, d) in &entries[..n] {
                        if desc_is_valid(d) { unsafe { e.write_volatile(retained_desc(d)) }; }
                    }
                    tlbi_all_el1is();
                }
            }
        }
    }
    Ok(())
}

/// The physical address `va` translates to, from the tables (not the TLB).
pub fn translate(va: u64) -> Option<u64> {
    let guard = LOCK.lock();
    translate_locked(&guard, va)
}

/// `translate` with `LOCK` already held: no other core can free a table mid-walk.
fn translate_locked(_guard: &IrqGuard<'_, (), super::Arm64>, va: u64) -> Option<u64> {
    if !va_is_canonical(va) {
        return None;
    }
    let mut table = root_pa(va);
    for level in 0..4 {
        // SAFETY: walking live tables.
        let d = unsafe { table_ptr(table).add(va_index(va, level)).read_volatile() };
        if !desc_is_valid(d) {
            return None;
        }
        let block = d & DESC_TABLE_OR_PAGE == 0;
        if level == 3 || block {
            let span = 1u64 << (39 - 9 * level); // 1 GiB, 2 MiB or 4 KiB
            return Some(desc_pa(d) + (va & (span - 1)));
        }
        table = desc_pa(d);
    }
    None
}

/// Calls `f(va, pa)` for each mapped page of the `pages` pages from `va_start` (aligned down).
/// The walk runs under `LOCK` in chunks of `WALK_CHUNK` pages; `f` runs after each chunk with
/// the lock dropped (IRQs and FIQs back on), so it may take other locks or fault.
pub fn for_each_mapped_page(va_start: u64, pages: usize, mut f: impl FnMut(u64, u64)) {
    const WALK_CHUNK: usize = 32;
    let base = va_start & !(PAGE_SIZE - 1);
    let mut first = 0;
    while first < pages {
        let mut found = [(0u64, 0u64); WALK_CHUNK];
        let mut n = 0;
        let end = pages.min(first + WALK_CHUNK);
        let mut wrapped = false;
        {
            let guard = LOCK.lock();
            for i in first..end {
                let Some(va) = (i as u64).checked_mul(PAGE_SIZE).and_then(|off| base.checked_add(off)) else {
                    wrapped = true;
                    break;
                };
                if let Some(pa) = translate_locked(&guard, va) {
                    found[n] = (va, pa);
                    n += 1;
                }
            }
        }
        for &(va, pa) in &found[..n] {
            f(va, pa);
        }
        if wrapped {
            return;
        }
        first = end;
    }
}

/// Maps `[va, va + len)` to `[pa, ..)`: 2 MiB blocks where both are aligned, pages elsewhere.
pub fn map_range(va: u64, pa: u64, len: u64, flags: PteFlags) -> Result<(), HalError> {
    if va % PAGE_SIZE != 0 || pa % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 {
        return Err(HalError::UnalignedAddress);
    }
    let mut off = 0;
    while off < len {
        let (v, p) = (va + off, pa + off);
        if v % BLOCK_2M == 0 && p % BLOCK_2M == 0 && len - off >= BLOCK_2M {
            let _g = LOCK.lock();
            let e = entry_ptr(v, 2, true)?;
            // SAFETY: a level-2 entry of a live table.
            unsafe {
                if desc_is_valid(e.read_volatile()) {
                    return Err(HalError::AlreadyMapped);
                }
                e.write_volatile(block_desc(p, flags));
            }
            off += BLOCK_2M;
        } else {
            map_page(v, p, flags)?;
            off += PAGE_SIZE;
        }
    }
    dsb_ishst();
    // SAFETY: a barrier.
    unsafe { asm!("isb", options(nostack, preserves_flags)) };
    Ok(())
}

/// Maps device registers `[pa, pa + len)` Device-nGnRnE at `VA_MMIO_BASE + pa`. Already-mapped
/// pages of the range are kept (the device window is mapped once at boot).
pub fn map_mmio(pa: u64, len: u64) -> Result<u64, HalError> {
    let start = pa & !(PAGE_SIZE - 1);
    let end = (pa + len).next_multiple_of(PAGE_SIZE);
    let mut p = start;
    while p < end {
        // `map_page` checks under the lock: a page or a 2 MiB device-window block already
        // there answers `AlreadyMapped`, which keeps it.
        match map_page(mmio_va(p), p, PteFlags::DeviceMmio) {
            Ok(()) | Err(HalError::AlreadyMapped) => {}
            Err(e) => return Err(e),
        }
        p += PAGE_SIZE;
    }
    Ok(mmio_va(pa))
}

/// Maps the physically contiguous `[pa, pa + len)` Normal non-cacheable at `VA_DMA_BASE + pa`,
/// for a non-coherent DMA master. The cacheable direct-map alias is cleaned and invalidated
/// first; the caller does not touch that alias while the buffer is in use.
pub fn map_dma_nc(pa: u64, len: u64) -> Result<u64, HalError> {
    if pa % PAGE_SIZE != 0 || len == 0 {
        return Err(HalError::UnalignedAddress);
    }
    let len = len.next_multiple_of(PAGE_SIZE);
    dcache_clean_invalidate_range(phys_to_virt(pa), len as usize);
    for off in (0..len).step_by(PAGE_SIZE as usize) {
        if let Err(e) = map_page(VA_DMA_BASE + pa + off, pa + off, PteFlags::NormalNcDma) {
            unmap_dma_nc(VA_DMA_BASE + pa, off);
            return Err(e);
        }
    }
    Ok(VA_DMA_BASE + pa)
}

pub fn unmap_dma_nc(va: u64, len: u64) {
    unmap_range_batched(va, len.next_multiple_of(PAGE_SIZE), |_| {});
}

fn dline() -> usize {
    let ctr: usize;
    // SAFETY: reading the cache type register.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    4 << ((ctr >> 16) & 0xF)
}

macro_rules! dcache_op {
    ($name:ident, $op:literal, $doc:literal) => {
        #[doc = $doc]
        pub fn $name(va: u64, len: usize) {
            let line = dline();
            let end = va as usize + len;
            let mut a = va as usize & !(line - 1);
            while a < end {
                // SAFETY: cache maintenance by VA of mapped memory.
                unsafe { asm!(concat!("dc ", $op, ", {}"), in(reg) a, options(nostack, preserves_flags)) };
                a += line;
            }
            // SAFETY: a barrier.
            unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        }
    };
}

dcache_op!(dcache_clean_invalidate_range, "civac", "Writes back and drops the lines over `[va, va + len)` (`dc civac`).");
dcache_op!(dcache_clean_range, "cvac", "Writes back the lines over `[va, va + len)` to the point of coherency (`dc cvac`), before a device reads them.");
dcache_op!(dcache_clean_pou_range, "cvau", "Writes back lines to the point of unification (`dc cvau`) for instruction fetch.");
dcache_op!(dcache_invalidate_range, "ivac", "Drops the lines over `[va, va + len)` (`dc ivac`), before the CPU reads what a device wrote. Partial lines at the ends are lost: buffers are line-aligned.");

/// Invalidates instruction caches across the inner-shareable domain after code is clean to PoU.
pub fn icache_invalidate_all() {
    // SAFETY: cache maintenance for instruction-fetch visibility.
    unsafe { asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack, preserves_flags)) };
}

/// Makes freshly written code visible to instruction fetch on every core.
pub fn icache_sync_range(va: u64, len: usize) {
    use makepad_os_core::hal::{Arch, VirtAddr};
    // SAFETY: the range is mapped (the caller's contract).
    unsafe { super::Arm64::icache_sync_range(VirtAddr(va), len) }
}
