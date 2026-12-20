//! The page tables the kernel starts on, built with the same `X64PageTable` engine the kernel
//! and the test monitor use, out of one contiguous pool below 4 GiB (so the root fits the
//! 32-bit CR3 load of the kernel's AP trampoline).

use makepad_os_core::abi::{FramebufferInfo, BSP_STACK_SIZE, VA_BSP_STACK_TOP, VA_HHDM_BASE, VA_WC_BASE};
use makepad_os_core::elf::{ElfError, ElfLoadTarget};
use makepad_os_core::hal::{HalError, PageFlags, PhysAddr, VirtAddr};
use makepad_os_core::paging::{PageTableMem, X64PageTable};

pub const PAGE: u64 = 4096;
const HUGE: u64 = 2 << 20;

/// Zeroed frames handed out in order. Under UEFI physical memory is identity-mapped, so a
/// table's physical address is also its pointer.
pub struct PtPool {
    pub base: u64,
    pub frames: usize,
    used: usize,
}

impl PtPool {
    /// # Safety
    /// `base..base + frames * 4096` must be memory the loader owns.
    pub unsafe fn new(base: u64, frames: usize) -> Self {
        core::ptr::write_bytes(base as *mut u8, 0, frames * PAGE as usize);
        Self { base, frames, used: 0 }
    }
}

impl PageTableMem for PtPool {
    fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
        (self.used < self.frames).then(|| {
            self.used += 1;
            PhysAddr(self.base + (self.used as u64 - 1) * PAGE)
        })
    }
    fn free_pt_frame(&mut self, _pa: PhysAddr) {}
    unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
        &mut *(pa.0 as *mut [u64; 512])
    }
    unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
        &*(pa.0 as *const [u64; 512])
    }
}

/// How many table frames `build` and the kernel's segments can need at most.
pub fn frames_needed(map_end: u64, kernel_pages: usize, fb_len: u64) -> usize {
    // Per mapped range: one PD per GiB and one PDPT per 512 GiB; twice, for the identity map and
    // the direct map. Then the kernel image, the framebuffer and the boot stack, each with its
    // own upper levels, and the root.
    let gib = map_end.div_ceil(1 << 30) as usize;
    let linear = gib + gib.div_ceil(512);
    1 + 2 * linear + (3 + kernel_pages / 512 + 4) + (3 + (fb_len / HUGE) as usize + 2) + 4
}

fn map_range(pt: &mut X64PageTable, pool: &mut PtPool, va: u64, pa: u64, len: u64, step: u64, flags: PageFlags) -> Result<(), HalError> {
    let mut off = 0;
    while off < len {
        unsafe { pt.map_page(pool, VirtAddr(va + off), PhysAddr(pa + off), flags) }?;
        off += step;
    }
    Ok(())
}

/// Everything but the kernel image: the identity map and the direct map of `0..map_end`
/// (2 MiB pages), the boot stack with an unmapped guard below it, and the framebuffer.
pub fn build(pool: &mut PtPool, map_end: u64, stack_phys: u64, fb: &FramebufferInfo) -> Result<X64PageTable, HalError> {
    let pml4 = pool.alloc_zeroed_pt_frame().ok_or(HalError::OutOfMemory)?;
    let mut pt = X64PageTable::from_pml4(pml4);
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    // Read+execute only, never writable: the jump into the kernel and the kernel's AP and
    // kexec trampolines run from the identity map, nothing writes through it.
    map_range(&mut pt, pool, 0, 0, map_end, HUGE, PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M))?;
    map_range(&mut pt, pool, VA_HHDM_BASE, 0, map_end, HUGE, rw.union(PageFlags::HUGE_2M))?;
    map_range(&mut pt, pool, VA_BSP_STACK_TOP - BSP_STACK_SIZE, stack_phys, BSP_STACK_SIZE, PAGE, rw)?;
    if fb.present == 1 {
        map_range(&mut pt, pool, VA_WC_BASE, fb.phys_base, fb.size.next_multiple_of(PAGE), PAGE, rw.union(PageFlags::CACHE_WC))?;
    }
    Ok(pt)
}

/// Places the kernel's segments in one contiguous block and maps them with each segment's own
/// permissions.
pub struct KernelLoader<'a> {
    pub pt: &'a mut X64PageTable,
    pub pool: &'a mut PtPool,
    pub image_base: u64,
    pub image_pages: usize,
    pub used_pages: usize,
}

impl ElfLoadTarget for KernelLoader<'_> {
    fn alloc_zeroed_pages(&mut self, page_count: usize) -> Result<(PhysAddr, *mut u8), ElfError> {
        if self.used_pages + page_count > self.image_pages {
            return Err(ElfError::OutOfMemory);
        }
        let pa = self.image_base + self.used_pages as u64 * PAGE;
        self.used_pages += page_count;
        unsafe { core::ptr::write_bytes(pa as *mut u8, 0, page_count * PAGE as usize) };
        Ok((PhysAddr(pa), pa as *mut u8))
    }
    fn map_4k(&mut self, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), ElfError> {
        unsafe { self.pt.map_page(self.pool, va, pa, flags) }.map_err(ElfError::MapFailed)
    }
}
