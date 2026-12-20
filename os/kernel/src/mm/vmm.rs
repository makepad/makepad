//! The live address space: dual-view W^X code mappings, guarded kernel stacks, MMIO windows,
//! the pre-faulted RT code slab, demand-paged reservations (`Vma`), and TLB shootdown that never
//! reaches a Hard-RT core.
//!
//! Heap arena locks nest above `VMM`, which nests above the frame allocator. Drop `VMM` before
//! waiting for other cores to invalidate their translations.

use super::{alloc_order, alloc_zeroed_frame, alloc_zeroed_order, free_order, phys_to_virt, PAGE_SIZE};
use crate::arch::x86_64::idt::VEC_TLB_SHOOTDOWN;
use crate::arch::x86_64::percpu::{self, cpu, cpu_local};
use crate::arch::x86_64::time::monotonic_ns;
use crate::arch::x86_64::{apic, invlpg, reload_cr3, smp, RankedKLock};
use crate::arch::CurrentArch;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{
    BootInfo, SFI_ARENA_SIZE, SFI_ARENA_STRIDE, VA_DMA_BASE, VA_DOM_STATIC_BASE, VA_HEAP_BASE, VA_JIT_RX_BASE, VA_MMAP_BASE, VA_MMAP_END, VA_MMIO_BASE, VA_NULL_GUARD_END,
    VA_RT_CODE_RX_BASE, VA_SFI_BASE, VA_STACK_BASE, VA_WC_BASE, WX_ALIAS_DELTA,
};
use makepad_os_core::hal::{Arch, CodeProt, CoreRole, HalError, PageFlags, PhysAddr, VirtAddr};
use makepad_os_core::lockdep::rank;
use makepad_os_core::paging::{PageTableMem, X64PageTable};
use makepad_os_core::safe_hw::{poll_bounded, PollError};
use makepad_os_core::slab::MAX_CPUS;

pub const HUGE_SIZE: u64 = 2 << 20;
pub const HUGE_ORDER: usize = 9;
pub const STACK_GUARD: u64 = 64 << 10;
/// Ranges up to this many pages are invalidated page by page; larger ones by a CR3 reload.
const INVLPG_MAX_PAGES: u64 = 32;

/// End of the lower half of the address space: reservations live below it.
const VA_LOW_END: u64 = 0x0000_8000_0000_0000;
/// Kernel-private demand-paged windows, above the heap's size-class arenas.
pub const VA_SAFE_STREAM_BASE: u64 = VA_HEAP_BASE + (40 << 40);
pub const VA_PATCH_RING_BASE: u64 = VA_HEAP_BASE + (41 << 40);
pub const VA_NET_RX_RING_BASE: u64 = VA_HEAP_BASE + (42 << 40);
/// Dedicated 4 TiB window below `VA_MMAP_BASE` for hypervisor guest RAM host views.
pub const VA_GUEST_RAM_BASE: u64 = VA_HEAP_BASE + (44 << 40);
const VA_GUEST_RAM_END: u64 = VA_HEAP_BASE + (48 << 40);

/// The kernel-only window after the WC aperture. Grow in place without calling the heap
/// (the heap itself needs reservations) or requiring contiguous physical memory.
const VA_VMAS: u64 = VA_WC_END;
const VMAS_PER_PAGE: usize = PAGE_SIZE as usize / core::mem::size_of::<Vma>();
const _: () = assert!(PAGE_SIZE as usize % core::mem::size_of::<Vma>() == 0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmaKind {
    /// A page that is touched and not there gets a zeroed frame, mapped with the VMA's `prot`.
    AnonRw,
    /// Code: a touched page gets a zeroed frame mapped twice, at its address as the VMA's
    /// `prot` says (`READ | EXEC`, `READ` alone, or neither: held, see `vma_protect_wx`) and
    /// read+write at `+ WX_ALIAS_DELTA`. With `rw_alias`, a touch of the write alias pages in
    /// too. With `HUGE_2M` in `prot`, a 2 MiB frame is used where the range and memory allow.
    JitCode { rw_alias: bool },
    /// Never paged in: a touch is a fault for whoever owns the range.
    Guard,
    /// Was in use, is unmapped, and its addresses are never handed out again.
    Retired,
    /// Host RW-NX view of guest VM physical RAM; owned solely by the hypervisor (`vm_destroy`),
    /// refused by `vma_unmap`, `vma_protect`, and `vma_decommit_range` to prevent UAF.
    GuestRam { vm_id: u32 },
}

/// One reservation of virtual address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vma {
    pub base: u64,
    pub len: u64,
    pub kind: VmaKind,
    pub prot: PageFlags,
}

/// The reservations, sorted by `base`, never overlapping. Lookup is a binary search; insert
/// and remove shift only the live tail. The backing pages stay mapped for reuse.
struct VmaTable {
    vmas: &'static mut [Vma],
    count: usize,
}

impl VmaTable {
    const fn new() -> Self {
        Self { vmas: &mut [], count: 0 }
    }

    fn ensure(&mut self, pt: &mut X64PageTable, needed: usize) -> Result<(), HalError> {
        while self.vmas.len() < needed {
            let at = VA_VMAS + core::mem::size_of_val(self.vmas) as u64;
            if at >= makepad_os_core::abi::VA_KERNEL_BASE {
                return Err(HalError::OutOfMemory);
            }
            let frame = alloc_order(0).ok_or(HalError::OutOfMemory)?;
            let rw = PageFlags::READ.union(PageFlags::WRITE);
            // SAFETY: VMM exclusively owns this supervisor-only window. Map one fresh
            // page at its unused end, then initialize every slot before extending the
            // slice. No references into the previous slice survive the exclusive borrow.
            unsafe {
                if let Err(e) = pt.map_page(&mut KernelPtMem, VirtAddr(at), frame, rw) {
                    let _ = free_order(frame, 0);
                    return Err(e);
                }
                for i in 0..VMAS_PER_PAGE {
                    (at as *mut Vma).add(i).write(Vma { base: 0, len: 0, kind: VmaKind::AnonRw, prot: PageFlags(0) });
                }
                let len = self.vmas.len() + VMAS_PER_PAGE;
                self.vmas = core::slice::from_raw_parts_mut(VA_VMAS as *mut Vma, len);
            }
        }
        Ok(())
    }

    /// Index of the first reservation that ends after `va`.
    fn lower_bound(&self, va: u64) -> usize {
        self.vmas[..self.count].partition_point(|v| v.base + v.len <= va)
    }

    fn find(&self, va: u64) -> Option<usize> {
        let i = self.lower_bound(va);
        (i < self.count && self.vmas[i].base <= va).then_some(i)
    }

    fn insert(&mut self, pt: &mut X64PageTable, vma: Vma) -> Result<(), HalError> {
        let i = self.lower_bound(vma.base);
        if i < self.count && self.vmas[i].base < vma.base + vma.len {
            return Err(HalError::AlreadyMapped);
        }
        // Keep room for a subsequent two-boundary unmap even under memory pressure.
        self.ensure(pt, self.count + 3)?;
        self.vmas.copy_within(i..self.count, i + 1);
        self.vmas[i] = vma;
        self.count += 1;
        Ok(())
    }

    fn insert_anon(&mut self, pt: &mut X64PageTable, vma: Vma) -> Result<(), HalError> {
        let i = self.lower_bound(vma.base);
        if i < self.count && self.vmas[i].base < vma.base + vma.len {
            return Err(HalError::AlreadyMapped);
        }
        if i > 0 && joins(&vma) && Self::same_run(&self.vmas[i - 1], &vma) {
            self.vmas[i - 1].len += vma.len;
            self.merge_around(i - 1, joins);
        } else if i < self.count && joins(&self.vmas[i]) && Self::same_run(&vma, &self.vmas[i]) {
            self.vmas[i].base = vma.base;
            self.vmas[i].len += vma.len;
        } else {
            self.insert(pt, vma)?;
        }
        Ok(())
    }

    fn remove(&mut self, i: usize) {
        self.vmas.copy_within(i + 1..self.count, i);
        self.count -= 1;
    }

    /// Preflight both cuts so an allocation failure cannot leave a partial split.
    fn split_range(&mut self, pt: &mut X64PageTable, start: u64, end: u64) -> Result<(), HalError> {
        let cuts = [start, end].into_iter().filter(|&va| self.find(va).is_some_and(|i| self.vmas[i].base < va)).count();
        self.ensure(pt, self.count + cuts)?;
        self.split_at(start);
        self.split_at(end);
        Ok(())
    }

    fn split_at(&mut self, va: u64) {
        let Some(i) = self.find(va) else { return };
        let whole = self.vmas[i];
        if whole.base == va {
            return;
        }
        self.vmas.copy_within(i + 1..self.count, i + 2);
        self.vmas[i].len = va - whole.base;
        self.vmas[i + 1] = Vma { base: va, len: whole.base + whole.len - va, ..whole };
        self.count += 1;
    }

    /// Joins the reservation at index `i` with its neighbours where they touch it and have its
    /// kind and protection, and `joins` allows it for their common boundary.
    fn merge_around(&mut self, i: usize, joins: impl Fn(&Vma) -> bool) {
        let mut i = i;
        if i > 0 && Self::same_run(&self.vmas[i - 1], &self.vmas[i]) && joins(&self.vmas[i]) {
            self.vmas[i - 1].len += self.vmas[i].len;
            self.remove(i);
            i -= 1;
        }
        if i + 1 < self.count && Self::same_run(&self.vmas[i], &self.vmas[i + 1]) && joins(&self.vmas[i + 1]) {
            self.vmas[i].len += self.vmas[i + 1].len;
            self.remove(i + 1);
        }
    }

    fn same_run(a: &Vma, b: &Vma) -> bool {
        a.base + a.len == b.base && a.kind == b.kind && a.prot == b.prot
    }

    /// The lowest address at or above `from` where `len` bytes below `hi` overlap no
    /// reservation.
    fn find_gap(&self, from: u64, hi: u64, len: u64) -> Option<u64> {
        let mut at = from;
        let mut i = self.lower_bound(at);
        loop {
            let end = at.checked_add(len).filter(|&end| end <= hi)?;
            if i < self.count && self.vmas[i].base < end {
                at = self.vmas[i].base + self.vmas[i].len;
                i += 1;
            } else {
                return Some(at);
            }
        }
    }

    fn find_gap_aligned(&self, from: u64, hi: u64, len: u64, align: u64) -> Option<u64> {
        let mut at = from.checked_next_multiple_of(align)?;
        let mut i = self.lower_bound(at);
        loop {
            let end = at.checked_add(len).filter(|&end| end <= hi)?;
            if i < self.count && self.vmas[i].base < end {
                at = (self.vmas[i].base + self.vmas[i].len).checked_next_multiple_of(align)?;
                i = self.lower_bound(at);
            } else {
                return Some(at);
            }
        }
    }

    fn overlaps_guest_ram(&self, va: u64, end: u64) -> bool {
        let mut i = self.lower_bound(va);
        while i < self.count && self.vmas[i].base < end {
            if matches!(self.vmas[i].kind, VmaKind::GuestRam { .. }) {
                return true;
            }
            i += 1;
        }
        false
    }
}

struct Vmm {
    initialized: bool,
    pt: X64PageTable,
    jit_cursor: u64,   // never reused after a unit retires
    stack_cursor: u64, // never reused: a stale stack pointer faults instead of aliasing
    mmio_cursor: u64,
    /// Write-combining device windows (PCIe BAR1), above the boot framebuffer's window.
    wc_cursor: u64,
    /// Coherent DMA slots (`mm::dma`): every slot is reused by its pool, never unmapped whole.
    dma_cursor: u64,
    mmap_cursor: u64, // only moves up, and starts over at the window's base when it reaches the end
    guest_ram_cursor: u64,
    sfi_cursor: u64,
    vmas: VmaTable,
}

impl Vmm {
    const fn uninit() -> Self {
        Self {
            initialized: false,
            pt: X64PageTable::from_pml4(PhysAddr(0)),
            jit_cursor: 0,
            stack_cursor: 0,
            mmio_cursor: 0,
            wc_cursor: 0,
            dma_cursor: 0,
            mmap_cursor: 0,
            guest_ram_cursor: 0,
            sfi_cursor: 0,
            vmas: VmaTable::new(),
        }
    }
}

/// Initialized in place by `vmm::init()` before the first reservation.
static VMM: RankedKLock<Vmm, { rank::VMM }> = RankedKLock::new(Vmm::uninit());
/// The core that holds `VMM` (its id + 1), so a page fault taken inside the VMM itself is
/// reported instead of waiting for a lock its own core holds.
static VMM_OWNER: AtomicU32 = AtomicU32::new(0);
/// 4 KiB frames that demand paging has handed out and not taken back yet.
static DEMAND_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Page-table frames come from the buddy allocator and are edited through the direct map.
pub struct KernelPtMem;

impl PageTableMem for KernelPtMem {
    fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
        alloc_zeroed_frame()
    }
    fn free_pt_frame(&mut self, pa: PhysAddr) {
        let _ = free_order(pa, 0);
    }
    unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
        &mut *(phys_to_virt(pa.0) as *mut [u64; 512])
    }
    unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
        &*(phys_to_virt(pa.0) as *const [u64; 512])
    }
}

fn with_vmm<R>(f: impl FnOnce(&mut Vmm) -> R) -> R {
    let mut guard = VMM.lock();
    assert!(guard.initialized, "vmm used before vmm::init");
    VMM_OWNER.store(percpu::core_id() + 1, Ordering::Release);
    let result = f(&mut guard);
    VMM_OWNER.store(0, Ordering::Release);
    result
}

/// Adopts the loader's page tables and maps the Hard-RT code slab: one 2 MiB frame at
/// `VA_RT_CODE_RX_BASE` (read+execute) and its write alias, present from boot and never
/// unmapped, so RT code can be patched without a page fault or a shootdown ever touching it.
pub fn init(bi: &BootInfo) {
    // The loader maps the framebuffer at `VA_WC_BASE`; device windows start past it (and never
    // below 64 MiB in), with a 2 MiB guard, however large the firmware's framebuffer is.
    let fb_reserve = if bi.fb.present != 0 { bi.fb.size.next_multiple_of(HUGE_SIZE).saturating_add(HUGE_SIZE) } else { 0 };
    {
        let mut v = VMM.lock();
        v.pt = X64PageTable::from_pml4(PhysAddr(bi.pml4_phys));
        v.jit_cursor = VA_JIT_RX_BASE;
        v.stack_cursor = VA_STACK_BASE;
        v.mmio_cursor = VA_MMIO_BASE;
        v.wc_cursor = VA_WC_BASE + fb_reserve.max(64 << 20);
        v.dma_cursor = VA_DMA_BASE;
        v.mmap_cursor = VA_MMAP_BASE;
        v.guest_ram_cursor = VA_GUEST_RAM_BASE;
        v.sfi_cursor = VA_SFI_BASE;
        v.vmas.count = 0;
        v.initialized = true;
    }
    // The first megabyte is never anybody's: a null pointer plus a small offset lands here.
    with_vmm(|v| v.vmas.insert(&mut v.pt, Vma { base: 0, len: VA_NULL_GUARD_END, kind: VmaKind::Guard, prot: PageFlags(0) })).expect("empty reservation table");
    let frame = alloc_zeroed_order(HUGE_ORDER).expect("no 2 MiB frame for the RT code slab");
    with_vmm(|v| unsafe { v.pt.map_wx_page(&mut KernelPtMem, VirtAddr(VA_RT_CODE_RX_BASE), frame, true, CodeProt::ReadExec) })
        .expect("RT code slab mapping failed");
}

pub fn translate(va: u64) -> Option<(PhysAddr, u64, bool)> {
    with_vmm(|v| unsafe { v.pt.translate(&KernelPtMem, VirtAddr(va)) })
}

#[cfg(feature = "selftest")]
/// Maps a fresh zeroed frame (4 KiB, or 2 MiB with `huge`) as a dual-view code page at the next
/// free JIT address. Returns `(rx_va, rw_va)`.
pub fn map_wx(huge: bool) -> Result<(u64, u64), HalError> {
    let (size, order) = if huge { (HUGE_SIZE, HUGE_ORDER) } else { (PAGE_SIZE, 0) };
    let frame = alloc_zeroed_order(order).ok_or(HalError::OutOfMemory)?;
    let result = with_vmm(|v| {
        let rx = v.jit_cursor.next_multiple_of(size);
        if rx + size > VA_RT_CODE_RX_BASE {
            return Err(HalError::OutOfMemory);
        }
        let rw = unsafe { v.pt.map_wx_page(&mut KernelPtMem, VirtAddr(rx), frame, huge, CodeProt::ReadExec) }?;
        v.jit_cursor = rx + size;
        Ok((rx, rw.0))
    });
    if result.is_err() {
        let _ = free_order(frame, order);
    }
    result
}

#[cfg(feature = "selftest")]
fn wx_size(rx_va: u64) -> Result<u64, HalError> {
    let (_, _, huge) = translate(rx_va + WX_ALIAS_DELTA).ok_or(HalError::NotMapped)?;
    Ok(if huge { HUGE_SIZE } else { PAGE_SIZE })
}

#[cfg(feature = "selftest")]
/// Changes the protection of the RX view only and invalidates it on every OsJit core.
pub fn protect_wx(rx_va: u64, prot: CodeProt) -> Result<(), HalError> {
    let size = wx_size(rx_va)?;
    with_vmm(|v| unsafe { v.pt.protect_wx_rx(&mut KernelPtMem, VirtAddr(rx_va), prot) })?;
    flush_tlb_range_non_rt(rx_va, size);
    Ok(())
}

#[cfg(feature = "selftest")]
/// Unmaps both views, invalidates them on every OsJit core and frees the frame, and the page
/// tables it was the last entry of.
pub fn unmap_wx(rx_va: u64) -> Result<(), HalError> {
    let (frame, huge) = with_vmm(|v| unsafe { v.pt.unmap_wx_page(&mut KernelPtMem, VirtAddr(rx_va)) })?;
    let size = if huge { HUGE_SIZE } else { PAGE_SIZE };
    flush_tlb_range_non_rt(rx_va, size);
    flush_tlb_range_non_rt(rx_va + WX_ALIAS_DELTA, size);
    let freed = free_order(frame, if huge { HUGE_ORDER } else { 0 });
    prune_and_free_tables(rx_va, rx_va + size, true);
    freed
}

/// A kernel stack of `size` bytes with `STACK_GUARD` unmapped bytes below it. Returns the top.
pub fn alloc_kstack(size: usize) -> Option<u64> {
    let size = (size as u64).next_multiple_of(PAGE_SIZE);
    let base = with_vmm(|v| {
        let base = v.stack_cursor + STACK_GUARD;
        v.stack_cursor = base + size;
        base
    });
    let flags = PageFlags::READ.union(PageFlags::WRITE);
    let mut off = 0;
    while off < size {
        let mapped = alloc_zeroed_frame().and_then(|frame| {
            let r = with_vmm(|v| unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(base + off), frame, flags) });
            if r.is_err() {
                let _ = free_order(frame, 0);
            }
            r.ok()
        });
        if mapped.is_none() {
            unmap_and_free(base, off);
            return None;
        }
        off += PAGE_SIZE;
    }
    Some(base + size)
}

/// Unmaps the `size`-byte stack whose top is `top` and frees its frames. The address range is
/// never handed out again.
pub fn free_kstack(top: u64, size: usize) {
    let size = (size as u64).next_multiple_of(PAGE_SIZE);
    unmap_and_free(top - size, size);
}

/// Unmaps `len` bytes of 4 KiB pages at `base`, and frees each frame only after every OsJit
/// core has forgotten its translation. The page tables this leaves empty go too.
fn unmap_and_free(base: u64, len: u64) {
    const BATCH: usize = 32;
    let mut off = 0;
    while off < len {
        let mut frames = [PhysAddr(0); BATCH];
        let mut n = 0;
        let start = off;
        while off < len && n < BATCH {
            if let Ok((frame, _)) = with_vmm(|v| unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(base + off)) }) {
                frames[n] = frame;
                n += 1;
            }
            off += PAGE_SIZE;
        }
        flush_tlb_range_non_rt(base + start, off - start);
        for frame in &frames[..n] {
            let _ = free_order(*frame, 0);
        }
    }
    prune_and_free_tables(base, base + len, false);
}

/// What one round of table pruning covers: from a 2 MiB boundary, at most 25 PTs, 2 PDs and
/// 2 PDPTs are reached; with the write alias twice that, which `PRUNE_TABLES` holds.
const PRUNE_PIECE: u64 = 24 * HUGE_SIZE;
const PRUNE_TABLES: usize = 64;

/// Gives back the page tables that `[base, end)` (and, with `wx`, its write alias) no longer
/// needs: every PT, PD and PDPT there that holds no entry is detached under the lock, then
/// every OsJit core drops its paging-structure caches, and only then are the frames freed, so
/// no core can walk a table that is somebody else's memory by now. A Hard-RT core gets no
/// interrupt: it never touches a range that is unmapped under it (see `flush_tlb_range_non_rt`).
///
/// Without this an address range used once kept its tables for good, and a mapping window
/// whose addresses only move up would leak a table per 2 MiB it ever passed.
///
/// Cost: per 48 MiB of range one lock round that walks only the tables present there (a
/// 512-entry scan each); one shootdown round per piece that detached something, none for a
/// range whose tables are all still in use. Must not be called with a lock held that another
/// core spins on with interrupts off.
fn prune_and_free_tables(base: u64, end: u64, wx: bool) {
    let mut at = base;
    while at < end {
        let piece_end = end.min((at & !(HUGE_SIZE - 1)) + PRUNE_PIECE);
        let mut detached = [PhysAddr(0); PRUNE_TABLES];
        let mut n = 0;
        with_vmm(|v| {
            let mut take = |table: PhysAddr| {
                detached[n] = table;
                n += 1;
            };
            unsafe {
                v.pt.prune_empty_tables(&mut KernelPtMem, VirtAddr(at), VirtAddr(piece_end), &mut take);
                if wx {
                    v.pt.prune_empty_tables(&mut KernelPtMem, VirtAddr(at + WX_ALIAS_DELTA), VirtAddr(piece_end + WX_ALIAS_DELTA), &mut take);
                }
            }
        });
        if n > 0 {
            flush_tlb_all_non_rt();
            for &table in &detached[..n] {
                let _ = free_order(table, 0);
            }
        }
        at = piece_end;
    }
}

/// Ends of the device and DMA windows (`makepad_os_core::abi`): no cursor ever passes them.
const VA_DMA_END: u64 = VA_DMA_BASE + (16 << 40);
const VA_MMIO_END: u64 = VA_MMIO_BASE + (16 << 40);
const VA_WC_END: u64 = VA_WC_BASE + (32 << 40);

/// The page-aligned physical span `[first, end)` that covers `len` bytes at `phys`.
/// `InvalidArg` for an empty or overflowing range.
fn device_span(phys: u64, len: u64) -> Result<(u64, u64), HalError> {
    if len == 0 {
        return Err(HalError::InvalidArg);
    }
    let first = phys & !(PAGE_SIZE - 1);
    let end = phys.checked_add(len).and_then(|e| e.checked_next_multiple_of(PAGE_SIZE)).ok_or(HalError::InvalidArg)?;
    Ok((first, end))
}

/// Maps the physical span `[first, end)` at `va0`: a 2 MiB page wherever `huge` allows it, the
/// physical address is 2 MiB aligned and 2 MiB remain (the caller keeps `va0` congruent to
/// `first` modulo 2 MiB), 4 KiB pages elsewhere. All or nothing: on a failure half way the
/// pages mapped so far are taken out again. Nobody has these addresses yet, so no core can hold
/// a translation of them.
fn map_device_range(v: &mut Vmm, va0: u64, first: u64, end: u64, rw: PageFlags, huge: bool) -> Result<(), HalError> {
    let mut pa = first;
    while pa < end {
        let va = va0 + (pa - first);
        let big = huge && pa % HUGE_SIZE == 0 && end - pa >= HUGE_SIZE;
        let (flags, step) = if big { (rw.union(PageFlags::HUGE_2M), HUGE_SIZE) } else { (rw, PAGE_SIZE) };
        if let Err(e) = unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(va), PhysAddr(pa), flags) } {
            let mut p = first;
            while p < pa {
                let was_huge = matches!(unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(va0 + (p - first))) }, Ok((_, true)));
                p += if was_huge { HUGE_SIZE } else { PAGE_SIZE };
            }
            // A PT this attempt made for a 4 KiB head or tail is empty now: detach it and give
            // its frame back, so its 2 MiB slot stays free for a later huge mapping at the
            // unchanged cursor. These addresses were never handed out (no core holds a
            // translation or paging-structure entry of them), so no shootdown is needed.
            unsafe {
                v.pt.prune_empty_leaf_pts(&mut KernelPtMem, VirtAddr(va0), VirtAddr(va0 + (pa - first)), |pt_pa| {
                    let _ = free_order(pt_pa, 0);
                });
            }
            return Err(e);
        }
        pa += step;
    }
    Ok(())
}

/// Maps `len` bytes of device memory at the next free MMIO address with the given cache mode.
/// A range that holds a whole aligned 2 MiB block maps with 2 MiB pages there (a 256 MiB ECAM
/// window takes 128 page-directory entries, no page-table frame) and keeps its physical offset
/// inside 2 MiB; a smaller one packs at the cursor with 4 KiB pages. One unmapped page follows
/// every window. All or nothing, like `map_device_range`. `InvalidArg` for an empty or
/// overflowing range, `OutOfMemory` when the MMIO window is used up.
pub fn map_mmio(phys: u64, len: usize, cache: PageFlags) -> Result<u64, HalError> {
    let (first, end) = device_span(phys, len as u64)?;
    let use_huge = first.checked_next_multiple_of(HUGE_SIZE).and_then(|h| h.checked_add(HUGE_SIZE)).is_some_and(|h_end| h_end <= end);
    let rw = PageFlags::READ.union(PageFlags::WRITE).union(cache);
    with_vmm(|v| {
        let va0 = if use_huge {
            v.mmio_cursor.checked_next_multiple_of(HUGE_SIZE).and_then(|c| c.checked_add(first & (HUGE_SIZE - 1))).ok_or(HalError::OutOfMemory)?
        } else {
            v.mmio_cursor
        };
        let next = va0.checked_add(end - first).and_then(|e| e.checked_add(PAGE_SIZE)).filter(|&n| n <= VA_MMIO_END).ok_or(HalError::OutOfMemory)?;
        map_device_range(v, va0, first, end, rw, use_huge)?;
        v.mmio_cursor = next; // one unmapped page between windows
        Ok(va0 + (phys - first))
    })
}

/// Maps `len` bytes of device memory write-combining at the next free WC address: 2 MiB pages
/// wherever the physical address is 2 MiB aligned with 2 MiB to go, 4 KiB pages at the edges.
/// The address keeps the physical offset inside 2 MiB, so a 32 GiB BAR takes 32 page-directory
/// frames instead of 64 MiB of page tables. All or nothing, like `map_mmio`.
pub fn map_wc(phys: u64, len: u64) -> Result<u64, HalError> {
    let (first, end) = device_span(phys, len)?;
    let rw = PageFlags::READ.union(PageFlags::WRITE).union(PageFlags::CACHE_WC);
    with_vmm(|v| {
        let va0 = v.wc_cursor.checked_next_multiple_of(HUGE_SIZE).and_then(|c| c.checked_add(first & (HUGE_SIZE - 1))).ok_or(HalError::OutOfMemory)?;
        // A 2 MiB guard between windows.
        let next = va0
            .checked_add(end - first)
            .and_then(|e| e.checked_next_multiple_of(HUGE_SIZE))
            .and_then(|e| e.checked_add(HUGE_SIZE))
            .filter(|&n| n <= VA_WC_END)
            .ok_or(HalError::OutOfMemory)?;
        map_device_range(v, va0, first, end, rw, true)?;
        v.wc_cursor = next;
        Ok(va0 + (phys - first))
    })
}

/// Reserves a fresh `len`-byte slot of coherent-DMA addresses, aligned to its own size (a power
/// of two, at least a page), with an unmapped page after it. `mm::dma` keeps the slot for good
/// and reuses it. `OutOfMemory` when the DMA window is used up.
pub fn dma_va_reserve(len: u64) -> Result<u64, HalError> {
    if len < PAGE_SIZE || !len.is_power_of_two() {
        return Err(HalError::InvalidArg);
    }
    with_vmm(|v| {
        let va = v.dma_cursor.checked_next_multiple_of(len).ok_or(HalError::OutOfMemory)?;
        let next = va.checked_add(len).and_then(|e| e.checked_add(PAGE_SIZE)).filter(|&n| n <= VA_DMA_END).ok_or(HalError::OutOfMemory)?;
        v.dma_cursor = next;
        Ok(va)
    })
}

/// Maps `pages` 4 KiB pages of `phys..` at `va` read+write with cache mode `cache`. All or
/// nothing. The page tables of a DMA slot stay with the slot, so mapping it again takes no
/// frame.
pub fn map_dma_pages(va: u64, phys: u64, pages: u64, cache: PageFlags) -> Result<(), HalError> {
    let flags = PageFlags::READ.union(PageFlags::WRITE).union(cache);
    with_vmm(|v| {
        for i in 0..pages {
            if let Err(e) = unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(va + i * PAGE_SIZE), PhysAddr(phys + i * PAGE_SIZE), flags) } {
                for j in 0..i {
                    let _ = unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(va + j * PAGE_SIZE)) };
                }
                return Err(e);
            }
        }
        Ok(())
    })
}

/// Unmaps a DMA slot's leaf entries and returns once no OsJit core holds a translation of them
/// (the frames may be freed then). A Hard-RT core never gets an IPI for it. Must not be called
/// with a lock held that another core spins on with interrupts off.
pub fn unmap_dma_pages(va: u64, pages: u64) {
    with_vmm(|v| {
        for i in 0..pages {
            let _ = unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(va + i * PAGE_SIZE)) };
        }
    });
    flush_tlb_range_non_rt(va, pages * PAGE_SIZE);
}

/// Maps one low physical page at its own address, read+execute (the kexec trampoline page).
pub fn map_identity_rx(phys: u64) -> Result<(), HalError> {
    let r = with_vmm(|v| unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(phys), PhysAddr(phys), PageFlags::READ.union(PageFlags::EXEC)) });
    match r {
        Ok(()) | Err(HalError::AlreadyMapped) => {
            flush_tlb_range_non_rt(phys, PAGE_SIZE);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Removes the boot identity map (PML4 slot 0: the low 512 GiB) from the kernel's tables and
/// from the calling core's TLB. After this a null or low-address dereference faults.
pub fn drop_identity_map() {
    with_vmm(|v| unsafe {
        let pml4 = v.pt.pml4_phys();
        KernelPtMem.table_mut(pml4)[0] = 0;
    });
    reload_cr3();
}

// ---------------------------------------------------------------------------------------------
// Demand-paged reservations
// ---------------------------------------------------------------------------------------------

fn page_aligned(v: u64) -> bool {
    v % PAGE_SIZE == 0
}

/// Reserves `[base, base + len)`. No memory is committed until a page is touched.
///
/// Inside the JIT and stack ranges, whose addresses are otherwise handed out by a cursor and
/// never reused, a reservation must lie above the cursor and moves it past itself.
/// `AlreadyMapped` if the range overlaps another reservation.
pub fn vma_reserve(base: u64, len: u64, kind: VmaKind, prot: PageFlags) -> Result<(), HalError> {
    let end = base.checked_add(len).ok_or(HalError::InvalidArg)?;
    if len == 0 || !page_aligned(base) || !page_aligned(len) || base < VA_NULL_GUARD_END || end > VA_LOW_END {
        return Err(HalError::InvalidArg);
    }
    if matches!(kind, VmaKind::GuestRam { .. }) {
        return Err(HalError::InvalidArg);
    }
    if matches!(kind, VmaKind::JitCode { .. }) && !(base >= VA_JIT_RX_BASE && end <= VA_RT_CODE_RX_BASE) {
        return Err(HalError::InvalidArg);
    }
    if kind == VmaKind::AnonRw {
        prot.validate_wx()?;
    }
    let result = with_vmm(|v| {
        for (lo, hi, cursor) in [(VA_JIT_RX_BASE, VA_RT_CODE_RX_BASE, &mut v.jit_cursor), (VA_STACK_BASE, VA_HEAP_BASE, &mut v.stack_cursor)] {
            if base < hi && lo < end {
                if base < *cursor {
                    return Err(HalError::AlreadyMapped);
                }
                *cursor = end;
            }
        }
        v.vmas.insert(&mut v.pt, Vma { base, len, kind, prot })
    });
    // Reported after the lock is gone: the console's lock is never taken under the VMM's.
    if result == Err(HalError::OutOfMemory) {
        table_full(base, len);
    }
    result
}

fn table_full(base: u64, len: u64) {
    let count = with_vmm(|v| v.vmas.count);
    kprintln!("[vmm] reservation failed at {} live ranges: {:#x}+{:#x}", count, base, len);
}

/// The reservation that contains `va`.
pub fn vma_lookup(va: u64) -> Option<Vma> {
    with_vmm(|v| v.vmas.find(va).map(|i| v.vmas.vmas[i]))
}

/// Changes the length of the reservation at `base` (an arena that grows). Growing fails with
/// `AlreadyMapped` if it would run into the next reservation; shrinking commits nothing back
/// (use `vma_decommit` first).
pub fn vma_set_len(base: u64, len: u64) -> Result<(), HalError> {
    if len == 0 || !page_aligned(len) || base.checked_add(len).is_none_or(|end| end > VA_LOW_END) {
        return Err(HalError::InvalidArg);
    }
    with_vmm(|v| {
        let i = v.vmas.find(base).filter(|&i| v.vmas.vmas[i].base == base).ok_or(HalError::NotMapped)?;
        if matches!(v.vmas.vmas[i].kind, VmaKind::GuestRam { .. }) {
            return Err(HalError::InvalidArg);
        }
        if i + 1 < v.vmas.count && v.vmas.vmas[i + 1].base < base + len {
            return Err(HalError::AlreadyMapped);
        }
        v.vmas.vmas[i].len = len;
        Ok(())
    })
}

/// Takes back every frame in `[va, va + len)`, which must lie inside one reservation. The
/// reservation stays, and so do its page tables: an `AnonRw` page touched again is a fresh
/// zeroed page in the table it had. Returns the number of 4 KiB frames freed.
///
/// Cost: O(pages that were present), not O(len): absent page-table subtrees are skipped. One
/// TLB shootdown round per 256 pages (for code, one per view), never a CR3 reload for a range
/// of up to 32 pages. Must not be called with a lock held that another core spins on with
/// interrupts off (see `flush_tlb_range_non_rt`).
pub fn vma_decommit(va: u64, len: u64) -> Result<u64, HalError> {
    let end = va.checked_add(len).ok_or(HalError::InvalidArg)?;
    if !page_aligned(va) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    let vma = vma_lookup(va).filter(|vma| end <= vma.base + vma.len).ok_or(HalError::NotMapped)?;
    if matches!(vma.kind, VmaKind::GuestRam { .. }) {
        return Err(HalError::InvalidArg);
    }
    Ok(decommit(matches!(vma.kind, VmaKind::JitCode { .. }), va, end, false))
}

/// Unmaps every frame in `[base, end)` (both views with `wx`), and frees each only after every
/// OsJit core has forgotten its translation. Returns the number of 4 KiB frames freed.
///
/// With `prune_tables` (the range leaves its reservation) the page tables it leaves empty go
/// in the same rounds: a batch's frames and the tables it emptied are detached under one lock
/// hold and released after one shootdown, which reloads CR3 on every OsJit core (dropping
/// their paging-structure caches too) only when a table went. Such a batch spans at most
/// `PRUNE_PIECE`. Without it (the reservation stays) the tables stay for the next pages there,
/// and a small range is invalidated page by page.
fn decommit(wx: bool, base: u64, end: u64, prune_tables: bool) -> u64 {
    const BATCH: usize = 256;
    let mut freed = 0;
    let mut cursor = base;
    while cursor < end {
        let mut frames = [(PhysAddr(0), false); BATCH];
        let mut tables = [PhysAddr(0); PRUNE_TABLES];
        let (mut n, mut detached) = (0, 0);
        let (mut lo, mut hi) = (end, base);
        let from = cursor;
        let stop = if prune_tables { end.min((from & !(HUGE_SIZE - 1)) + PRUNE_PIECE) } else { end };
        with_vmm(|v| {
            while n < BATCH && cursor < stop {
                let Some((at, size)) = (unsafe { v.pt.next_mapped(&KernelPtMem, VirtAddr(cursor), VirtAddr(stop)) }) else {
                    cursor = stop;
                    break;
                };
                let leaf = at.0 & !(size - 1);
                cursor = leaf + size;
                // A 2 MiB frame that sticks out of the range is not cut up: it stays.
                if leaf < base || leaf + size > end {
                    continue;
                }
                let unmapped = unsafe {
                    if wx {
                        v.pt.unmap_wx_page(&mut KernelPtMem, VirtAddr(leaf))
                    } else {
                        v.pt.unmap_page(&mut KernelPtMem, VirtAddr(leaf))
                    }
                };
                if let Ok(frame) = unmapped {
                    frames[n] = frame;
                    n += 1;
                    (lo, hi) = (lo.min(leaf), hi.max(leaf + size));
                }
            }
            if prune_tables {
                // Past `stop` only a leaf that sticks out of the range reaches: no table there.
                let to = cursor.min(stop);
                let mut take = |table: PhysAddr| {
                    tables[detached] = table;
                    detached += 1;
                };
                unsafe {
                    v.pt.prune_empty_tables(&mut KernelPtMem, VirtAddr(from), VirtAddr(to), &mut take);
                    if wx {
                        v.pt.prune_empty_tables(&mut KernelPtMem, VirtAddr(from + WX_ALIAS_DELTA), VirtAddr(to + WX_ALIAS_DELTA), &mut take);
                    }
                }
            }
        });
        // Frames and tables go back only after every OsJit core has forgotten them.
        if detached != 0 {
            flush_tlb_all_non_rt();
        } else if n != 0 {
            flush_tlb_range_non_rt(lo, hi - lo);
            if wx {
                flush_tlb_range_non_rt(lo + WX_ALIAS_DELTA, hi - lo);
            }
        }
        for &(frame, huge) in &frames[..n] {
            let _ = free_order(frame, if huge { HUGE_ORDER } else { 0 });
            freed += if huge { 512 } else { 1 };
        }
        for &table in &tables[..detached] {
            let _ = free_order(table, 0);
        }
    }
    DEMAND_FRAMES.fetch_sub(freed, Ordering::Relaxed);
    freed
}

/// Takes the reservation at `base` out of use. It is marked retired under the lock first, so
/// from then on no fault pages anything in; only then are its frames taken back (outside the
/// lock: that is a TLB shootdown), and last the entry goes unless it is retired for good.
fn take_vma(base: u64, retire: bool) -> Result<(), HalError> {
    let vma = with_vmm(|v| {
        let i = v.vmas.find(base).filter(|&i| v.vmas.vmas[i].base == base).ok_or(HalError::NotMapped)?;
        let vma = v.vmas.vmas[i];
        if matches!(vma.kind, VmaKind::GuestRam { .. }) {
            return Err(HalError::InvalidArg);
        }
        v.vmas.vmas[i].kind = VmaKind::Retired;
        Ok(vma)
    })?;
    if !matches!(vma.kind, VmaKind::Guard | VmaKind::Retired) {
        decommit(matches!(vma.kind, VmaKind::JitCode { .. }), vma.base, vma.base + vma.len, true);
    }
    if !retire {
        with_vmm(|v| {
            if let Some(i) = v.vmas.find(base).filter(|&i| v.vmas.vmas[i].base == base && v.vmas.vmas[i].kind == VmaKind::Retired) {
                v.vmas.remove(i);
            }
        });
    }
    Ok(())
}

/// Frees the reservation at `base` with all its frames. The addresses may be reserved again.
pub fn vma_release(base: u64) -> Result<(), HalError> {
    take_vma(base, false)
}

/// Frees the frames of the reservation at `base` and keeps its addresses reserved for good:
/// a stale jump or load into a retired unit traps instead of landing in somebody else's code.
#[cfg(feature = "selftest")]
pub fn vma_retire(base: u64) -> Result<(), HalError> {
    take_vma(base, true)
}

#[cfg(feature = "selftest")]
/// 4 KiB frames currently handed out by demand paging.
pub fn demand_frames() -> u64 {
    DEMAND_FRAMES.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------
// What the resident JIT image asks for: anonymous memory, code units, thread stacks
// ---------------------------------------------------------------------------------------------

/// Maps one frame of a loaded image at `va` with its segment's flags. The address is fresh:
/// nothing was mapped there, so no core holds a translation to drop.
pub fn map_image_page(va: u64, frame: PhysAddr, flags: PageFlags) -> Result<(), HalError> {
    with_vmm(|v| unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(va), frame, flags) })
}

/// Whether neighbours at `vma` may be joined into one entry: only where the addresses are
/// handed out by `vma_reserve_anon` or belong to a code unit's data. Everywhere else an entry
/// is one caller's reservation and keeps its own base.
fn joins(vma: &Vma) -> bool {
    vma.kind == VmaKind::AnonRw && ((VA_MMAP_BASE..VA_MMAP_END).contains(&vma.base) || (VA_JIT_RX_BASE..VA_RT_CODE_RX_BASE).contains(&vma.base))
}

/// Anonymous demand-paged memory in the mapping window `[VA_MMAP_BASE, VA_MMAP_END)`:
/// `len` bytes at `hint` if that is free, else at the next free addresses above the last ones
/// handed out: the search cursor only moves up and starts over at the window's base when it
/// reaches the end, so an address that was just given back is not the next one handed out (a
/// stale pointer into an unmapped range faults for a long time, and a range that comes and
/// goes costs no memory: its page tables are given back with it). With `fixed`, exactly at
/// `hint`, anywhere in the lower half: what is
/// reserved there is unmapped first, unless `noreplace`, which then fails with `AlreadyMapped`.
///
/// Cost: one walk from the search cursor. Only reservation metadata is committed.
pub fn vma_reserve_anon(hint: u64, len: u64, prot: PageFlags, fixed: bool, noreplace: bool) -> Result<u64, HalError> {
    prot.validate_wx()?;
    if len == 0 || !page_aligned(hint) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    if fixed {
        let end = hint.checked_add(len).ok_or(HalError::InvalidArg)?;
        if hint < VA_NULL_GUARD_END || end > VA_LOW_END {
            return Err(HalError::InvalidArg);
        }
        if !noreplace {
            vma_unmap(hint, len)?;
        }
    }
    let result = with_vmm(|v| {
        let free_at_hint = hint >= VA_MMAP_BASE && v.vmas.find_gap(hint, VA_MMAP_END, len) == Some(hint);
        let base = if fixed || free_at_hint {
            hint
        } else {
            let found = v.vmas.find_gap(v.mmap_cursor, VA_MMAP_END, len).or_else(|| v.vmas.find_gap(VA_MMAP_BASE, VA_MMAP_END, len)).ok_or(HalError::OutOfMemory)?;
            v.mmap_cursor = found + len;
            found
        };
        v.vmas.insert_anon(&mut v.pt, Vma { base, len, kind: VmaKind::AnonRw, prot })?;
        Ok(base)
    });
    if result == Err(HalError::OutOfMemory) {
        table_full(hint, len);
    }
    result
}

impl makepad_os_core::paging::copy_tables::Tables for KernelPtMem {
    unsafe fn child(&self, parent: u64, slot: usize) -> Result<Option<u64>, HalError> {
        use makepad_os_core::paging::{PTE_ADDR_MASK, PTE_HUGE, PTE_PRESENT};
        let entry = unsafe { self.table_ref(PhysAddr(parent))[slot] };
        if entry == 0 { Ok(None) } else if entry & (PTE_PRESENT | PTE_HUGE) == PTE_PRESENT {
            Ok(Some(entry & PTE_ADDR_MASK))
        } else { Err(HalError::AlreadyMapped) }
    }
    fn alloc_zeroed(&mut self) -> Option<u64> { self.alloc_zeroed_pt_frame().map(|p| p.0) }
    fn free(&mut self, pa: u64) { self.free_pt_frame(PhysAddr(pa)); }
    unsafe fn link(&mut self, parent: u64, slot: usize, child: u64) {
        use makepad_os_core::paging::{PTE_PRESENT, PTE_WRITABLE};
        unsafe { self.table_mut(PhysAddr(parent))[slot] = child | PTE_PRESENT | PTE_WRITABLE; }
    }
}

/// Publish privately populated frames into the anonymous mapping window or at a fixed
/// address. All validation and table allocation precede the first displaced leaf.
pub fn vma_map_copy(hint: u64, len: u64, prot: PageFlags, fixed: bool, noreplace: bool,
    frames: &mut makepad_os_core::paging::copy_tables::Frames) -> Result<u64, HalError> {
    use makepad_os_core::paging::copy_tables::Plan;
    let mut plan = Plan::new(len, PAGE_SIZE)?;
    if prot.contains(PageFlags::READ) { X64PageTable::encode_flags(prot)?; }
    let (base, retired, alias) = with_vmm(|v| {
        let base = if fixed {
            hint
        } else if hint >= VA_MMAP_BASE && v.vmas.find_gap(hint, VA_MMAP_END, len) == Some(hint) {
            hint
        } else {
            v.vmas.find_gap(v.mmap_cursor, VA_MMAP_END, len).or_else(|| v.vmas.find_gap(VA_MMAP_BASE, VA_MMAP_END, len)).ok_or(HalError::OutOfMemory)?
        };
        let end = base.checked_add(len).filter(|&end| end <= VA_LOW_END).ok_or(HalError::InvalidArg)?;
        if !page_aligned(base) || base < VA_NULL_GUARD_END { return Err(HalError::InvalidArg); }
        // Stacks and the kernel's demand-paged heap live in the lower half too.
        // In particular they can contain the frames list and page-table journal in use here.
        if base < VA_MMAP_BASE && end > VA_STACK_BASE { return Err(HalError::InvalidArg); }
        let first = v.vmas.lower_bound(base);
        let last = v.vmas.vmas[..v.vmas.count].partition_point(|r| r.base < end);
        let overlap = &v.vmas.vmas[first..last];
        if (!fixed || noreplace) && !overlap.is_empty() { return Err(HalError::AlreadyMapped); }
        if overlap.iter().any(|r| !matches!(r.kind, VmaKind::AnonRw | VmaKind::JitCode { .. })) { return Err(HalError::InvalidArg); }
        let left = overlap.first().copied().filter(|r| r.base < base);
        let right = overlap.last().copied().filter(|r| r.base + r.len > end);
        let after = v.vmas.count - overlap.len() + 1 + usize::from(left.is_some()) + usize::from(right.is_some());
        v.vmas.ensure(&mut v.pt, after + 2)?;
        let mut at = base;
        while let Some((leaf, size)) = unsafe { v.pt.next_mapped(&KernelPtMem, VirtAddr(at), VirtAddr(end)) } {
            // A present leaf outside these reservations belongs to another mapping.
            if size != PAGE_SIZE || v.vmas.find(leaf.0).is_none() { return Err(HalError::AlreadyMapped); }
            at = leaf.0 + size;
        }
        unsafe { plan.prepare(&mut KernelPtMem, v.pt.pml4_phys().0, base, end)?; }
        let mut alias = false;
        let retired = frames.exchange(|i, pa| unsafe {
            let va = VirtAddr(base + i as u64 * PAGE_SIZE);
            let old = if v.vmas.find(va.0).is_some_and(|j| matches!(v.vmas.vmas[j].kind, VmaKind::JitCode { .. })) {
                alias = true;
                v.pt.unmap_wx_page(&mut KernelPtMem, va)
            } else {
                v.pt.unmap_page(&mut KernelPtMem, va)
            };
            if prot.contains(PageFlags::READ) {
                v.pt.map_page(&mut KernelPtMem, va, PhysAddr(pa), prot)
            } else {
                v.pt.map_held_page(&mut KernelPtMem, va, PhysAddr(pa))
            }.expect("prepared 4K leaf");
            old.ok().map(|(old, _)| old.0)
        });
        v.vmas.vmas.copy_within(last..v.vmas.count, first);
        v.vmas.count -= last - first;
        if let Some(r) = left { v.vmas.insert(&mut v.pt, Vma { len: base - r.base, ..r }).unwrap(); }
        if let Some(r) = right { v.vmas.insert(&mut v.pt, Vma { base: end, len: r.base + r.len - end, ..r }).unwrap(); }
        v.vmas.insert(&mut v.pt, Vma { base, len, prot, kind: VmaKind::AnonRw }).unwrap();
        if !fixed { v.mmap_cursor = end; }
        DEMAND_FRAMES.fetch_add(len / PAGE_SIZE - retired as u64, Ordering::Relaxed);
        Ok((base, retired, alias))
    })?;
    // The displaced frames still belong to the caller until both shootdowns complete.
    if retired != 0 {
        flush_tlb_range_non_rt(base, len);
        if alias { flush_tlb_range_non_rt(base + WX_ALIAS_DELTA, len); }
    }
    Ok(base)
}

/// Takes the anonymous and code reservations in `[va, va + len)` out of use, whole or in part
/// (a reservation that sticks out is cut at the boundary), with their frames. Addresses in
/// the range that nothing reserves are skipped. With `retire` the range stays reserved for
/// good as one retired entry, joined with retired neighbours; without it the addresses are free.
///
/// Each piece is retired under the lock before its frames go (no fault pages it in again),
/// decommitted outside the lock, and only then removed.
fn take_range(va: u64, len: u64, retire: bool) -> Result<(), HalError> {
    let end = va.checked_add(len).ok_or(HalError::InvalidArg)?;
    if len == 0 || !page_aligned(va) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    let mut from = va;
    while from < end {
        // Split and retire the next in-use piece under the same VMM lock so a concurrent
        // `insert_anon` cannot merge a newly allocated neighbour across the split boundary
        // before the target range becomes `Retired`.
        let piece = with_vmm(|v| -> Result<Option<Vma>, HalError> {
            if from == va && v.vmas.overlaps_guest_ram(va, end) {
                return Err(HalError::InvalidArg);
            }
            v.vmas.split_range(&mut v.pt, from, end)?;
            let mut i = v.vmas.lower_bound(from);
            while i < v.vmas.count && v.vmas.vmas[i].base < end {
                let vma = v.vmas.vmas[i];
                if matches!(vma.kind, VmaKind::AnonRw | VmaKind::JitCode { .. }) {
                    debug_assert!(vma.base >= from && vma.base + vma.len <= end);
                    v.vmas.vmas[i].kind = VmaKind::Retired;
                    return Ok(Some(vma));
                }
                i += 1;
            }
            Ok(None)
        })
        .inspect_err(|&e| {
            if e == HalError::OutOfMemory {
                table_full(va, len);
            }
        })?;
        let Some(piece) = piece else { break };
        decommit(matches!(piece.kind, VmaKind::JitCode { .. }), piece.base, piece.base + piece.len, true);
        from = piece.base + piece.len;
        if !retire {
            with_vmm(|v| {
                if let Some(i) = v.vmas.find(piece.base).filter(|&i| v.vmas.vmas[i] == Vma { kind: VmaKind::Retired, ..piece }) {
                    v.vmas.remove(i);
                }
            });
        }
    }
    if retire {
        // One entry for the whole range, gaps included, joined with what was retired beside it.
        with_vmm(|v| {
            let first = v.vmas.lower_bound(va);
            let mut last = first;
            while last < v.vmas.count && v.vmas.vmas[last].base < end {
                if v.vmas.vmas[last].kind != VmaKind::Retired {
                    return; // something else lives here: the pieces stay as they are
                }
                last += 1;
            }
            v.vmas.vmas.copy_within(last..v.vmas.count, first);
            v.vmas.count -= last - first;
            if v.vmas.insert(&mut v.pt, Vma { base: va, len, kind: VmaKind::Retired, prot: PageFlags(0) }).is_ok() {
                v.vmas.merge_around(first, |vma| vma.kind == VmaKind::Retired);
            }
        });
    }
    Ok(())
}

/// Unmaps `[va, va + len)`: the anonymous reservations there, whole or in part.
pub fn vma_unmap(va: u64, len: u64) -> Result<(), HalError> {
    take_range(va, len, false)
}

/// Takes back the frames of `[va, va + len)` and keeps every reservation there as it is.
/// Returns the number of 4 KiB frames freed.
pub fn vma_decommit_range(va: u64, len: u64) -> Result<u64, HalError> {
    let end = va.checked_add(len).ok_or(HalError::InvalidArg)?;
    if !page_aligned(va) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    if with_vmm(|v| v.vmas.overlaps_guest_ram(va, end)) {
        return Err(HalError::InvalidArg);
    }
    let (mut freed, mut from) = (0, va);
    while from < end {
        let piece = with_vmm(|v| {
            let i = v.vmas.lower_bound(from);
            (i < v.vmas.count && v.vmas.vmas[i].base < end).then(|| v.vmas.vmas[i])
        });
        let Some(piece) = piece else { break };
        let (lo, hi) = (piece.base.max(from), (piece.base + piece.len).min(end));
        if matches!(piece.kind, VmaKind::AnonRw | VmaKind::JitCode { .. }) {
            freed += decommit(matches!(piece.kind, VmaKind::JitCode { .. }), lo, hi, false);
        }
        from = hi;
    }
    Ok(freed)
}

/// Changes the protection of the anonymous memory in `[va, va + len)`, which must be reserved
/// from end to end. Pages that are there change now; pages that come later get the new
/// protection. Without `READ` a resident frame stays in a non-present leaf until unmap,
/// decommit, or a protection change that makes its original contents accessible again.
///
/// Cost: O(pages present in the range) and one TLB shootdown round.
pub fn vma_protect(va: u64, len: u64, prot: PageFlags) -> Result<(), HalError> {
    prot.validate_wx()?;
    let end = va.checked_add(len).ok_or(HalError::InvalidArg)?;
    if len == 0 || !page_aligned(va) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    let changed = with_vmm(|v| {
        if v.vmas.overlaps_guest_ram(va, end) {
            return Err(HalError::InvalidArg);
        }
        // Reserved from end to end, anonymous throughout?
        let mut at = va;
        let mut i = v.vmas.lower_bound(va);
        while at < end {
            if i == v.vmas.count || v.vmas.vmas[i].base > at || v.vmas.vmas[i].kind != VmaKind::AnonRw {
                return Err(HalError::NotMapped);
            }
            at = v.vmas.vmas[i].base + v.vmas.vmas[i].len;
            i += 1;
        }
        v.vmas.split_range(&mut v.pt, va, end)?;
        let mut i = v.vmas.lower_bound(va);
        while i < v.vmas.count && v.vmas.vmas[i].base < end {
            v.vmas.vmas[i].prot = prot;
            i += 1;
        }
        // Every step either joins two entries or moves on, so this ends.
        let mut i = v.vmas.lower_bound(va);
        while i < v.vmas.count && v.vmas.vmas[i].base < end {
            let before = v.vmas.count;
            v.vmas.merge_around(i, joins);
            i = if v.vmas.count == before { i + 1 } else { i.saturating_sub(1) };
        }
        let mut changed = false;
        let mut cursor = va;
        while let Some((at, size)) = unsafe { v.pt.next_mapped(&KernelPtMem, VirtAddr(cursor), VirtAddr(end)) } {
            let leaf = at.0 & !(size - 1);
            if prot.contains(PageFlags::READ) {
                unsafe { v.pt.protect_page(&mut KernelPtMem, VirtAddr(leaf), prot)?; }
                changed = true;
            } else {
                changed |= unsafe { v.pt.hold_page(&mut KernelPtMem, VirtAddr(leaf))? };
            }
            cursor = leaf + size;
        }
        Ok(changed)
    })
    .inspect_err(|&e| {
        if e == HalError::OutOfMemory {
            table_full(va, len);
        }
    })?;
    if changed {
        flush_tlb_range_non_rt(va, len);
    }
    Ok(())
}

/// The reservation flags that stand for a code view's protection, and back.
fn code_flags(prot: CodeProt) -> PageFlags {
    match prot {
        CodeProt::None => PageFlags(0),
        CodeProt::ReadOnly => PageFlags::READ,
        CodeProt::ReadExec => PageFlags::READ.union(PageFlags::EXEC),
    }
}

fn code_prot_of(flags: PageFlags) -> CodeProt {
    if !flags.contains(PageFlags::READ) {
        CodeProt::None
    } else if flags.contains(PageFlags::EXEC) {
        CodeProt::ReadExec
    } else {
        CodeProt::ReadOnly
    }
}

/// Changes the code view of `[rx_va, rx_va + len)`, which must lie in code reservations from
/// end to end; the write alias stays read-write. The protection is kept in the reservations
/// (cut at the range's ends, joined again where neighbours agree): pages that are there change
/// now, and a page that comes later gets it when it is paged in. No frame is taken, so holding
/// a range nothing was written to costs no memory.
///
/// Cost: one walk of the reservations in the range, O(pages present in the range) table
/// updates and, if any changed, one TLB shootdown round.
pub fn vma_protect_wx(rx_va: u64, len: u64, prot: CodeProt) -> Result<(), HalError> {
    let end = rx_va.checked_add(len).ok_or(HalError::InvalidArg)?;
    if len == 0 || !page_aligned(rx_va) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    let flags = code_flags(prot);
    let is_code = |vma: &Vma| matches!(vma.kind, VmaKind::JitCode { .. });
    let changed: (u64, u64) = with_vmm(|v| {
        // Code from end to end? Nothing changes before that is known.
        let mut at = rx_va;
        let mut i = v.vmas.lower_bound(rx_va);
        while at < end {
            if i == v.vmas.count || v.vmas.vmas[i].base > at || !is_code(&v.vmas.vmas[i]) {
                return Err(HalError::NotMapped);
            }
            let vma = v.vmas.vmas[i];
            at = vma.base + vma.len;
            i += 1;
        }
        v.vmas.split_range(&mut v.pt, rx_va, end)?;
        let mut i = v.vmas.lower_bound(rx_va);
        while i < v.vmas.count && v.vmas.vmas[i].base < end {
            let vma = &mut v.vmas.vmas[i];
            vma.prot = if vma.prot.contains(PageFlags::HUGE_2M) { flags.union(PageFlags::HUGE_2M) } else { flags };
            i += 1;
        }
        // Every step either joins two entries or moves on, so this ends.
        let mut i = v.vmas.lower_bound(rx_va);
        while i < v.vmas.count && v.vmas.vmas[i].base < end {
            let before = v.vmas.count;
            v.vmas.merge_around(i, is_code);
            i = if v.vmas.count == before { i + 1 } else { i.saturating_sub(1) };
        }
        // Only what is mapped has a table entry to change; a 2 MiB page changes as a whole.
        let mut changed = (end, rx_va);
        let mut cursor = rx_va;
        while let Some((at, size)) = unsafe { v.pt.next_mapped(&KernelPtMem, VirtAddr(cursor), VirtAddr(end)) } {
            let leaf = at.0 & !(size - 1);
            if unsafe { v.pt.protect_wx_rx(&mut KernelPtMem, VirtAddr(leaf), prot) }.is_ok() {
                changed = (changed.0.min(leaf), changed.1.max(leaf + size));
            }
            cursor = leaf + size;
        }
        Ok(changed)
    })
    .inspect_err(|&e| {
        if e == HalError::OutOfMemory {
            table_full(rx_va, len);
        }
    })?;
    if changed.0 < changed.1 {
        flush_tlb_range_non_rt(changed.0, changed.1 - changed.0);
    }
    Ok(())
}

/// A code unit: `code_len` bytes of dual-view code (read+execute at the returned address,
/// read+write `WX_ALIAS_DELTA` above it) followed by `rest_len` bytes of read-write data, all
/// demand-paged. At `at` if that is given and still ahead of the units handed out so far, else
/// at the next 2 MiB boundary. A unit's addresses are never handed out twice.
pub fn wx_reserve_unit(at: u64, code_len: u64, rest_len: u64) -> Result<u64, HalError> {
    // The data starts where the code ends, so the code is whole pages.
    let total = code_len.checked_add(rest_len).and_then(|n| n.checked_next_multiple_of(HUGE_SIZE)).ok_or(HalError::InvalidArg)?;
    if code_len == 0 || !page_aligned(code_len) || at % HUGE_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let result = with_vmm(|v| {
        let base = if at != 0 { at } else { v.jit_cursor.next_multiple_of(HUGE_SIZE) };
        let end = base.checked_add(total).filter(|&end| end <= VA_RT_CODE_RX_BASE).ok_or(HalError::OutOfMemory)?;
        if base < v.jit_cursor.max(VA_JIT_RX_BASE) {
            return Err(HalError::AlreadyMapped);
        }
        v.vmas.ensure(&mut v.pt, v.vmas.count + 4)?;
        v.vmas.insert(&mut v.pt, Vma { base, len: code_len, kind: VmaKind::JitCode { rw_alias: true }, prot: PageFlags::READ.union(PageFlags::EXEC) })?;
        if total > code_len {
            v.vmas.insert(&mut v.pt, Vma { base: base + code_len, len: total - code_len, kind: VmaKind::AnonRw, prot: PageFlags::READ.union(PageFlags::WRITE) })?;
        }
        v.jit_cursor = end;
        Ok(base)
    });
    if result == Err(HalError::OutOfMemory) {
        table_full(at, total);
    }
    result
}

/// Takes back every frame of the unit `wx_reserve_unit(_, code_len, rest_len)` returned at
/// `base` and retires its addresses.
pub fn wx_retire_unit(base: u64, code_len: u64, rest_len: u64) -> Result<(), HalError> {
    let total = code_len.checked_add(rest_len).and_then(|n| n.checked_next_multiple_of(HUGE_SIZE)).ok_or(HalError::InvalidArg)?;
    if base < VA_JIT_RX_BASE || base.checked_add(total).is_none_or(|end| end > VA_RT_CODE_RX_BASE) {
        return Err(HalError::InvalidArg);
    }
    take_range(base, total, true)
}

/// A 4 GiB software-fault-isolation arena, read-write and demand-paged, with 4 GiB of
/// addresses nobody maps behind it. Arenas are not handed back.
pub fn vma_reserve_arena_4g() -> Result<u64, HalError> {
    let result = with_vmm(|v| {
        let base = v.sfi_cursor;
        if base + SFI_ARENA_STRIDE > VA_DOM_STATIC_BASE {
            return Err(HalError::OutOfMemory);
        }
        v.vmas.insert(&mut v.pt, Vma { base, len: SFI_ARENA_SIZE, kind: VmaKind::AnonRw, prot: PageFlags::READ.union(PageFlags::WRITE) })?;
        v.sfi_cursor = base + SFI_ARENA_STRIDE;
        Ok(base)
    });
    if result == Err(HalError::OutOfMemory) {
        table_full(VA_SFI_BASE, SFI_ARENA_SIZE);
    }
    result
}

/// A demand-paged stack of `size` bytes with a `STACK_GUARD` guard reservation below it; the
/// two pages at its top are there already (what a new thread's first frames need before it
/// can take a fault). Returns the top. A touch of the guard is a fault for the stack's owner.
pub fn alloc_demand_stack(size: usize) -> Option<u64> {
    let size = (size as u64).next_multiple_of(PAGE_SIZE);
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let base = with_vmm(|v| {
        let guard = v.stack_cursor;
        let base = guard + STACK_GUARD;
        if base + size > VA_HEAP_BASE || v.vmas.ensure(&mut v.pt, v.vmas.count + 4).is_err() {
            return None;
        }
        v.vmas.insert(&mut v.pt, Vma { base: guard, len: STACK_GUARD, kind: VmaKind::Guard, prot: PageFlags(0) }).ok()?;
        v.vmas.insert(&mut v.pt, Vma { base, len: size, kind: VmaKind::AnonRw, prot: rw }).ok()?;
        v.stack_cursor = base + size;
        Some(base)
    })?;
    let top = base + size;
    for page in [top - PAGE_SIZE, top - 2 * PAGE_SIZE] {
        let mapped = alloc_zeroed_frame().and_then(|frame| {
            let r = with_vmm(|v| unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(page), frame, rw) });
            if r.is_err() {
                let _ = free_order(frame, 0);
            }
            r.ok()
        });
        if mapped.is_none() {
            free_demand_stack(top, size as usize);
            return None;
        }
        DEMAND_FRAMES.fetch_add(1, Ordering::Relaxed);
    }
    Some(top)
}

/// Frees the stack `alloc_demand_stack(size)` returned as `top`, with its guard. Its addresses
/// are never handed out again (the stack cursor only moves up), so a stale stack pointer faults.
pub fn free_demand_stack(top: u64, size: usize) {
    let size = (size as u64).next_multiple_of(PAGE_SIZE);
    let _ = take_vma(top - size, false);
    let _ = take_vma(top - size - STACK_GUARD, false);
}

/// Maps `frames` (`(phys_addr, is_huge_2m)`) of guest VM `vm_id` read-write, non-executable into
/// the dedicated `[VA_GUEST_RAM_BASE, VA_GUEST_RAM_END)` window with 2 MiB phase alignment
/// matching `gpa`. Returns the host virtual base address.
///
/// The resulting `VmaKind::GuestRam { vm_id }` VMA is refused by `vma_unmap`, `vma_protect`, and
/// `vma_decommit_range`; only `vma_unmap_guest_ram` tears it down.
pub fn vma_map_guest_ram(vm_id: u32, gpa: u64, frames: &[(PhysAddr, bool)]) -> Result<u64, HalError> {
    if vm_id == 0 || frames.is_empty() || !page_aligned(gpa) {
        return Err(HalError::InvalidArg);
    }
    let mut len = 0u64;
    for &(pa, is_huge) in frames {
        let step = if is_huge { HUGE_SIZE } else { PAGE_SIZE };
        if pa.0 % step != 0 || (is_huge && (gpa + len) % HUGE_SIZE != 0) {
            return Err(HalError::UnalignedAddress);
        }
        len = len.checked_add(step).ok_or(HalError::InvalidArg)?;
    }
    let phase = gpa & (HUGE_SIZE - 1);
    let span = phase.checked_add(len).and_then(|n| n.checked_next_multiple_of(HUGE_SIZE)).ok_or(HalError::InvalidArg)?;
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let result = with_vmm(|v| {
        let slot = v
            .vmas
            .find_gap_aligned(v.guest_ram_cursor, VA_GUEST_RAM_END, span, HUGE_SIZE)
            .or_else(|| v.vmas.find_gap_aligned(VA_GUEST_RAM_BASE, VA_GUEST_RAM_END, span, HUGE_SIZE))
            .ok_or(HalError::OutOfMemory)?;
        let base = slot + phase;
        let next_cursor = slot.saturating_add(span);
        v.guest_ram_cursor = if next_cursor >= VA_GUEST_RAM_END { VA_GUEST_RAM_BASE } else { next_cursor };
        v.vmas.insert(&mut v.pt, Vma { base, len, kind: VmaKind::GuestRam { vm_id }, prot: rw })?;

        let mut off = 0u64;
        for &(pa, is_huge) in frames {
            let (flags, step) = if is_huge { (rw.union(PageFlags::HUGE_2M), HUGE_SIZE) } else { (rw, PAGE_SIZE) };
            if let Err(e) = unsafe { v.pt.map_page(&mut KernelPtMem, VirtAddr(base + off), pa, flags) } {
                let mut back = 0u64;
                while back < off {
                    let was_huge = matches!(unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(base + back)) }, Ok((_, true)));
                    back += if was_huge { HUGE_SIZE } else { PAGE_SIZE };
                }
                unsafe {
                    v.pt.prune_empty_tables(&mut KernelPtMem, VirtAddr(base), VirtAddr(base + len), |pt_pa| {
                        let _ = free_order(pt_pa, 0);
                    });
                }
                if let Some(i) = v.vmas.find(base).filter(|&i| v.vmas.vmas[i].base == base) {
                    v.vmas.remove(i);
                }
                return Err(e);
            }
            off += step;
        }
        Ok(base)
    });
    if result == Err(HalError::OutOfMemory) {
        table_full(VA_GUEST_RAM_BASE, len);
    }
    result
}

/// Tears down a `VmaKind::GuestRam { vm_id }` host mapping created by `vma_map_guest_ram`,
/// flushes TLBs on OsJit cores only (never Hard-RT), and reclaims every empty host page-table
/// frame. Does NOT free the backing physical RAM frames (owned and freed by the VM's NPT/EPT).
pub fn vma_unmap_guest_ram(vm_id: u32, base: u64, len: u64) -> Result<(), HalError> {
    let end = base.checked_add(len).ok_or(HalError::InvalidArg)?;
    if len == 0 || !page_aligned(base) || !page_aligned(len) {
        return Err(HalError::InvalidArg);
    }
    with_vmm(|v| {
        let i = v
            .vmas
            .find(base)
            .filter(|&i| v.vmas.vmas[i].base == base && v.vmas.vmas[i].len == len && v.vmas.vmas[i].kind == VmaKind::GuestRam { vm_id })
            .ok_or(HalError::NotMapped)?;
        v.vmas.vmas[i].kind = VmaKind::Retired;
        Ok::<(), HalError>(())
    })?;
    let mut cursor = base;
    while cursor < end {
        with_vmm(|v| {
            let mut count = 0usize;
            while count < 256 && cursor < end {
                let Some((at, size)) = (unsafe { v.pt.next_mapped(&KernelPtMem, VirtAddr(cursor), VirtAddr(end)) }) else {
                    cursor = end;
                    break;
                };
                let leaf = at.0 & !(size - 1);
                cursor = leaf + size;
                let _ = unsafe { v.pt.unmap_page(&mut KernelPtMem, VirtAddr(leaf)) };
                count += 1;
            }
        });
    }
    flush_tlb_range_non_rt(base, len);
    prune_and_free_tables(base, end, false);
    with_vmm(|v| {
        if let Some(i) = v
            .vmas
            .find(base)
            .filter(|&i| v.vmas.vmas[i].base == base && v.vmas.vmas[i].len == len && v.vmas.vmas[i].kind == VmaKind::Retired)
        {
            v.vmas.remove(i);
        }
    });
    Ok(())
}

/// What the page-fault handler learns about a not-present fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemandFault {
    /// The page is there now (or another core put it there first): retry the instruction.
    Mapped,
    /// Not a page of a demand-paged reservation.
    NotDemand,
    /// Inside a guard reservation.
    Guard,
    /// A page of a reservation, and no frame left for it.
    OutOfMemory,
}

/// Frames the page-fault handler took for pages that others brought in first.
#[cfg(feature = "selftest")]
pub static FAULT_RACES: AtomicU64 = AtomicU64::new(0);
/// The longest the page-fault handler has held the VMM's lock.
#[cfg(feature = "selftest")]
pub static FAULT_HOLD_MAX_NS: AtomicU64 = AtomicU64::new(0);

/// A frame the page-fault handler brings to the VMM: zeroed, of `1 << order` pages.
#[derive(Clone, Copy)]
struct SpareFrame {
    pa: PhysAddr,
    order: usize,
}

impl SpareFrame {
    /// Interrupts are off (a fault is handled on a stack the next one would reuse), so between
    /// two pages this answers a core that waits for a TLB shootdown.
    fn zeroed(order: usize) -> Option<Self> {
        let pa = alloc_order(order)?;
        for page in 0..1u64 << order {
            // SAFETY: the direct-mapped block is exclusively ours once alloc_order released it.
            unsafe { core::ptr::write_bytes(phys_to_virt(pa.0 + page * PAGE_SIZE), 0, PAGE_SIZE as usize) };
            service_shootdown_if_pending();
        }
        Some(Self { pa, order })
    }
}

/// One look at a fault under the VMM's lock.
enum FaultStep {
    Done(DemandFault),
    /// The page is to be brought in, and takes a zeroed frame of this order.
    Needs(usize),
}

/// Pages in the page at `cr2` if it belongs to a demand-paged reservation and the access
/// that faulted (`error_code`, as the processor pushed it) is one its protection allows.
/// Called from the page-fault handler, interrupts off.
///
/// Code pages: a touch of the write alias pages in whatever the code view's protection is,
/// and the code view comes up with that protection (so a held range that is written through
/// its alias stays held). A touch of the code view itself pages in only where it could
/// succeed: never a held range, never a write, and an instruction fetch only where the range
/// is executable. Everything else is a fault for the code's owner, and takes no frame.
///
/// The frame is allocated and zeroed with the lock free. The reservation is then looked up
/// again: what changed meanwhile decides, and a frame another core made unnecessary goes back.
///
/// Cost per fault: two binary searches of the reservations, one frame from the allocator
/// (zeroed: a 4 KiB clear), two or three page-table walks. No I/O, no waiting, no TLB shootdown
/// (a not-present entry is cached by no core). The lock is never held for a clear of more than
/// a page table.
pub fn demand_fault(cr2: u64, error_code: u64) -> DemandFault {
    if VMM_OWNER.load(Ordering::Acquire) == percpu::core_id() + 1 {
        return DemandFault::NotDemand; // a fault inside the VMM itself: never ours to hide
    }
    let page = cr2 & !(PAGE_SIZE - 1);
    let mut spare: Option<SpareFrame> = None;
    let mut huge = true;
    // At most three looks: for a 2 MiB frame, for a 4 KiB one where that did not fit, and the
    // last, which a 4 KiB frame always satisfies.
    loop {
        let step = with_vmm(|v| {
            #[cfg(feature = "selftest")]
            let since = monotonic_ns();
            let step = v.fault_step(page, error_code, &mut spare, &mut huge);
            #[cfg(feature = "selftest")]
            FAULT_HOLD_MAX_NS.fetch_max(monotonic_ns() - since, Ordering::Relaxed);
            step
        });
        if let Some(unused) = spare.take() {
            #[cfg(feature = "selftest")]
            FAULT_RACES.fetch_add(1, Ordering::Relaxed);
            let _ = free_order(unused.pa, unused.order);
        }
        match step {
            FaultStep::Done(result) => return result,
            FaultStep::Needs(order) => spare = SpareFrame::zeroed(order),
        }
        if spare.is_none() {
            if !huge {
                return DemandFault::OutOfMemory;
            }
            huge = false; // no 2 MiB frame is free: 4 KiB ones do as well
        }
    }
}

impl Vmm {
    /// Decides the fault at `page`, and maps `spare` there if the page is to be brought in and
    /// `spare` is a frame for it (which takes it out). `huge`: whether a 2 MiB frame may still
    /// be asked for.
    fn fault_step(&mut self, page: u64, error_code: u64, spare: &mut Option<SpareFrame>, huge: &mut bool) -> FaultStep {
        const PF_WRITE: u64 = 1 << 1;
        const PF_FETCH: u64 = 1 << 4;
        let (vma, rx_page) = match self.vmas.find(page) {
            Some(i) => (self.vmas.vmas[i], page),
            None => {
                // The write alias of a code page lies 1 TiB above the page itself.
                let Some(rx) = page.checked_sub(WX_ALIAS_DELTA) else { return FaultStep::Done(DemandFault::NotDemand) };
                match self.vmas.find(rx).map(|i| self.vmas.vmas[i]) {
                    Some(vma) if vma.kind == (VmaKind::JitCode { rw_alias: true }) => (vma, rx),
                    _ => return FaultStep::Done(DemandFault::NotDemand),
                }
            }
        };
        if matches!(vma.kind, VmaKind::Guard) {
            return FaultStep::Done(DemandFault::Guard);
        }
        // Retired, GuestRam, or an anonymous range nobody may read: the fault is its owner's matter.
        if matches!(vma.kind, VmaKind::Retired | VmaKind::GuestRam { .. }) || (vma.kind == VmaKind::AnonRw && !vma.prot.contains(PageFlags::READ)) {
            return FaultStep::Done(DemandFault::NotDemand);
        }
        // Something is at this address already: present means another core won the race for
        // the same page; held (`CodeProt::None`) means the fault is a protection matter.
        if unsafe { self.pt.next_mapped(&KernelPtMem, VirtAddr(page), VirtAddr(page + PAGE_SIZE)) }.is_some() {
            let present = unsafe { self.pt.translate(&KernelPtMem, VirtAddr(page)) }.is_some();
            return FaultStep::Done(if present { DemandFault::Mapped } else { DemandFault::NotDemand });
        }
        let wx = matches!(vma.kind, VmaKind::JitCode { .. });
        let code_prot = code_prot_of(vma.prot);
        if wx && page == rx_page {
            let refused = code_prot == CodeProt::None || error_code & PF_WRITE != 0 || (error_code & PF_FETCH != 0 && code_prot != CodeProt::ReadExec);
            if refused {
                return FaultStep::Done(DemandFault::NotDemand);
            }
        }
        let huge_base = rx_page & !(HUGE_SIZE - 1);
        let fits_huge = *huge && wx && vma.prot.contains(PageFlags::HUGE_2M) && huge_base >= vma.base && huge_base + HUGE_SIZE <= vma.base + vma.len;
        let frame = match *spare {
            Some(SpareFrame { pa, order: 0 }) => pa,
            Some(SpareFrame { pa, order: HUGE_ORDER }) if fits_huge => {
                if unsafe { self.pt.map_wx_page(&mut KernelPtMem, VirtAddr(huge_base), pa, true, code_prot) }.is_ok() {
                    *spare = None;
                    DEMAND_FRAMES.fetch_add(512, Ordering::Relaxed);
                    return FaultStep::Done(DemandFault::Mapped);
                }
                // Part of the 2 MiB is already there in 4 KiB pages: carry on with those.
                *huge = false;
                return FaultStep::Needs(0);
            }
            None if fits_huge => return FaultStep::Needs(HUGE_ORDER),
            _ => {
                *huge = false;
                return FaultStep::Needs(0);
            }
        };
        let mapped = unsafe {
            if wx {
                self.pt.map_wx_page(&mut KernelPtMem, VirtAddr(rx_page), frame, false, code_prot).map(|_| ())
            } else {
                self.pt.map_page(&mut KernelPtMem, VirtAddr(page), frame, vma.prot)
            }
        };
        FaultStep::Done(match mapped {
            Ok(()) => {
                *spare = None;
                DEMAND_FRAMES.fetch_add(1, Ordering::Relaxed);
                DemandFault::Mapped
            }
            Err(HalError::OutOfMemory) => DemandFault::OutOfMemory, // no frame for a page table
            Err(_) => DemandFault::NotDemand,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// TLB shootdown, OsJit cores only
// ---------------------------------------------------------------------------------------------

// Allow the same time as a shutdown IPI rendezvous. Bound spins even with a stalled TSC.
const SHOOTDOWN_TIMEOUT_NS: u64 = 500_000_000;
const SHOOTDOWN_MAX_SPINS: u32 = 10_000_000;
static SHOOTDOWN: RankedKLock<(), { rank::SHOOTDOWN }> = RankedKLock::new(());
static SHOOTDOWN_VA: AtomicU64 = AtomicU64::new(0);
static SHOOTDOWN_LEN: AtomicU64 = AtomicU64::new(0);
#[repr(align(64))]
struct CpuShootdownSlot(AtomicBool);
static SHOOTDOWN_CPU_PENDING: [CpuShootdownSlot; MAX_CPUS] = [const { CpuShootdownSlot(AtomicBool::new(false)) }; MAX_CPUS];
static SHOOTDOWN_REMAINING: AtomicU32 = AtomicU32::new(0);
/// Shootdown rounds that interrupted other cores since boot, and those of them that had every
/// target reload CR3 (a range longer than `INVLPG_MAX_PAGES`, or a table freed).
static SHOOTDOWN_ROUNDS: AtomicU64 = AtomicU64::new(0);
static SHOOTDOWN_RELOADS: AtomicU64 = AtomicU64::new(0);

/// `(rounds, CR3 reload rounds)` of TLB shootdowns that reached other cores since boot.
pub fn tlb_shootdown_count() -> (u64, u64) {
    (SHOOTDOWN_ROUNDS.load(Ordering::Relaxed), SHOOTDOWN_RELOADS.load(Ordering::Relaxed))
}

// Returning would let callers recycle frames still mapped on another CPU.
#[cold]
fn shootdown_failed(phase: &str, error: PollError) -> ! {
    let mut pending = 0u64;
    for (core, slot) in SHOOTDOWN_CPU_PENDING.iter().enumerate() {
        if slot.0.load(Ordering::Acquire) {
            pending |= 1 << core;
        }
    }
    panic!("TLB shootdown {phase} failed ({error:?}) va={:#x} len={:#x} remaining={} pending={pending:#x}",
        SHOOTDOWN_VA.load(Ordering::Acquire), SHOOTDOWN_LEN.load(Ordering::Acquire), SHOOTDOWN_REMAINING.load(Ordering::Acquire))
}

#[cfg(feature = "selftest")]
pub fn shootdown_remaining() -> u32 {
    SHOOTDOWN_REMAINING.load(Ordering::Acquire)
}

fn invalidate_local(va: u64, len: u64) {
    let pages = len.div_ceil(PAGE_SIZE);
    // Page by page for a short range (one INVLPG also drops a 2 MiB translation that covers
    // its address); anything longer by reloading CR3. A longer range is never answered with a
    // single INVLPG, even when it is 2 MiB-aligned: it may be mapped with 4 KiB pages, and
    // every one of them but the first would stay in the TLB.
    if pages <= INVLPG_MAX_PAGES {
        for i in 0..pages {
            invlpg(va + i * PAGE_SIZE);
        }
    } else {
        reload_cr3();
    }
}

#[cold]
#[inline(never)]
fn service_shootdown_for_cpu(c: usize) {
    if SHOOTDOWN_CPU_PENDING[c].0.swap(false, Ordering::AcqRel) {
        invalidate_local(SHOOTDOWN_VA.load(Ordering::Acquire), SHOOTDOWN_LEN.load(Ordering::Acquire));
        cpu_local().tlb_shootdown_count.fetch_add(1, Ordering::Relaxed);
        let prev = SHOOTDOWN_REMAINING.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "TLB shootdown double-ack underflow");
    }
}

/// Poll only the local slot. Call with interrupts disabled so the CPU cannot change between
/// claiming the request and invalidating its translations.
#[inline(always)]
pub fn service_shootdown_if_pending() {
    if let Some(c) = percpu::try_cpu_id() {
        if SHOOTDOWN_CPU_PENDING[c].0.load(Ordering::Acquire) {
            service_shootdown_for_cpu(c);
        }
    }
}

/// Service an IPI or poll from a caller with either interrupt state.
pub fn service_shootdown() {
    let saved = CurrentArch::disable_irqs();
    service_shootdown_if_pending();
    CurrentArch::restore_irqs(saved);
}

/// Invalidates `va..va+len` on the calling core and on every other online OsJit core, and
/// returns when all of them are done. A Hard-RT core is never in the target set and never gets
/// the IPI: what it may touch (the RT code slab, its pool) is never unmapped under it.
///
/// A core contending for an IrqSpinLock with interrupts off services its slot in spin_wait_hook.
pub fn flush_tlb_range_non_rt(va: u64, len: u64) {
    // Keep the initiating thread on the CPU whose translation we invalidate locally.
    let saved = CurrentArch::disable_irqs();
    invalidate_local(va, len);
    if !smp::smp_done() {
        CurrentArch::restore_irqs(saved);
        return; // the other cores reload CR3 on their way out of the boot barrier
    }
    let guard = poll_bounded(monotonic_ns, SHOOTDOWN_TIMEOUT_NS, SHOOTDOWN_MAX_SPINS,
        || Ok(SHOOTDOWN.try_lock()),
        || {
            service_shootdown_if_pending();
            core::hint::spin_loop();
        },
    ).unwrap_or_else(|e| shootdown_failed("acquisition", e));
    let me = percpu::core_id();
    let mut mask = 0u64;
    let n = percpu::cpu_count().min(MAX_CPUS as u32);
    for core in 0..n {
        let c = cpu(core);
        if core != me && c.online.load(Ordering::Acquire) && c.role() == CoreRole::OsJit {
            mask |= 1 << core;
        }
    }
    let count = mask.count_ones();
    if count == 0 {
        drop(guard);
        CurrentArch::restore_irqs(saved);
        return;
    }
    SHOOTDOWN_ROUNDS.fetch_add(1, Ordering::Relaxed);
    if len.div_ceil(PAGE_SIZE) > INVLPG_MAX_PAGES {
        SHOOTDOWN_RELOADS.fetch_add(1, Ordering::Relaxed);
    }
    SHOOTDOWN_VA.store(va, Ordering::Release);
    SHOOTDOWN_LEN.store(len, Ordering::Release);
    SHOOTDOWN_REMAINING.store(count, Ordering::Release);
    for core in 0..n {
        if mask & (1 << core) != 0 {
            SHOOTDOWN_CPU_PENDING[core as usize].0.store(true, Ordering::Release);
        }
    }
    for core in 0..n {
        if mask & (1 << core) != 0 {
            apic::send_ipi(core, VEC_TLB_SHOOTDOWN);
        }
    }
    poll_bounded(monotonic_ns, SHOOTDOWN_TIMEOUT_NS, SHOOTDOWN_MAX_SPINS,
        || Ok((SHOOTDOWN_REMAINING.load(Ordering::Acquire) == 0).then_some(())),
        core::hint::spin_loop,
    ).unwrap_or_else(|e| shootdown_failed("acknowledgement", e));
    drop(guard);
    CurrentArch::restore_irqs(saved);
}

/// Drops every translation and every paging-structure cache entry on the calling core and on
/// every other online OsJit core (a CR3 reload each), and returns when all are done. What
/// page tables are freed after: a core that still held one in its caches could walk freed
/// memory. Never reaches a Hard-RT core, like every shootdown here.
pub fn flush_tlb_all_non_rt() {
    flush_tlb_range_non_rt(0, (INVLPG_MAX_PAGES + 1) * PAGE_SIZE);
}
