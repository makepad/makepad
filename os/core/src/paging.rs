//! 4-level x86_64 page tables (PML4 -> PDPT -> PD -> PT) and the dual-view W^X mapper.
//!
//! All table memory is reached through `PageTableMem`, so the loader, the VMM, the kernel and
//! the host tests share this one engine. Nothing here touches a TLB: callers that edit live
//! tables invalidate afterwards.

use crate::abi::{BootInfo, PhysMemKind, PhysMemRegion, PhysSpan, VA_DMA_BASE, VA_HHDM_BASE, VA_JIT_RX_BASE, WX_ALIAS_DELTA};
use crate::hal::{CodeProt, HalError, PageFlags, PhysAddr, VirtAddr};
use core::sync::atomic::AtomicU64;

pub trait PageTableMem {
    fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr>;
    fn free_pt_frame(&mut self, pa: PhysAddr);
    /// # Safety
    /// `pa` must be a page-table frame this object owns or was given.
    unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512];
    /// # Safety
    /// `pa` must be a page-table frame this object owns or was given.
    unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512];
}

/// Page-table memory that can also be walked while other CPUs update entries.
pub trait AtomicPageTableMem: PageTableMem {
    /// # Safety
    /// `pa` must stay live and all concurrent accesses must use this atomic view.
    /// Construct it directly from the frame address, without an intermediate
    /// reference to a non-atomic table.
    unsafe fn table_atomic(&self, pa: PhysAddr) -> &[AtomicU64; 512];
}

/// Prepare all intermediate tables for a range without changing the live page table.
#[cfg(feature = "alloc")]
pub mod copy_tables {
    use crate::hal::HalError;
    use alloc::vec::Vec;

    /// Until publication the caller owns every data frame, including a partially filled one.
    pub struct Frames {
        pages: Vec<u64>,
        populated: usize,
        free: fn(u64),
    }

    impl Frames {
        pub fn populate(count: usize, mut alloc: impl FnMut() -> Option<u64>, free: fn(u64),
            mut fill: impl FnMut(usize, u64) -> Result<(), HalError>) -> Result<Self, HalError> {
            let mut pages = Vec::new();
            pages.try_reserve_exact(count).map_err(|_| HalError::OutOfMemory)?;
            // Materialize all demand-paged backing pages before allocating physical frames so
            // recording frame addresses cannot fault after consuming the last free frame.
            pages.resize(count, 0);
            let mut frames = Self { pages, populated: 0, free };
            for i in 0..count {
                let pa = alloc().ok_or(HalError::OutOfMemory)?;
                frames.pages[i] = pa;
                frames.populated = i + 1;
                fill(i, pa)?;
            }
            Ok(frames)
        }

        pub fn pages(&self) -> &[u64] { &self.pages[..self.populated] }
        /// Transfer each frame to the page table and retain only displaced frames for
        /// release after the TLB shootdown. The compacted output never overtakes input.
        pub fn exchange(&mut self, mut publish: impl FnMut(usize, u64) -> Option<u64>) -> usize {
            let mut retired = 0;
            for i in 0..self.populated {
                if let Some(old) = publish(i, self.pages[i]) {
                    self.pages[retired] = old;
                    retired += 1;
                }
            }
            self.populated = retired;
            retired
        }

        pub fn published(&mut self) { self.populated = 0; }
    }

    impl Drop for Frames {
        fn drop(&mut self) {
            for &pa in &self.pages[..self.populated] { (self.free)(pa); }
        }
    }

    pub trait Tables {
        /// An existing child table, an empty slot, or an incompatible block mapping.
        ///
        /// # Safety
        /// `parent` must be a live table and `slot` a valid index in it.
        unsafe fn child(&self, parent: u64, slot: usize) -> Result<Option<u64>, HalError>;
        fn alloc_zeroed(&mut self) -> Option<u64>;
        fn free(&mut self, pa: u64);
        /// # Safety
        /// Both frames must be live tables. The parent slot must be in bounds and empty.
        unsafe fn link(&mut self, parent: u64, slot: usize, child: u64);
    }

    pub struct Plan {
        links: Vec<(u64, usize, u64)>,
        shifts: &'static [u32],
        index_mask: usize,
        len: u64,
    }

    impl Plan {
        /// Reserve the journal before taking the MMU lock. A misaligned range may
        /// straddle one additional entry per level.
        pub fn new(len: u64, granule: u64) -> Result<Self, HalError> {
            let (shifts, index_mask): (&[u32], usize) = match granule {
                4096 => (&[39, 30, 21], 511),
                16384 => (&[36, 25], 2047),
                _ => return Err(HalError::InvalidArg),
            };
            if len == 0 || len % granule != 0 { return Err(HalError::InvalidArg); }
            let count = shifts.iter().map(|&s| len.div_ceil(1 << s) + 1).sum::<u64>();
            let mut links: Vec<(u64, usize, u64)> = Vec::new();
            links.try_reserve_exact(count as usize).map_err(|_| HalError::OutOfMemory)?;
            // The x86 kernel heap is demand-paged. Fault in the journal before the
            // page-table lock, including the last byte of a potentially unaligned page.
            let bytes = count as usize * size_of::<(u64, usize, u64)>();
            if bytes != 0 {
                let ptr = links.as_mut_ptr().cast::<u8>();
                for i in (0..bytes).step_by(4096).chain(core::iter::once(bytes - 1)) {
                    unsafe { ptr.add(i).write_volatile(0); }
                }
            }
            Ok(Self { links, shifts, index_mask, len })
        }

        /// The caller holds the page-table lock throughout. Children are initialized
        /// before their parents become visible. Failure only frees private frames.
        ///
        /// # Safety
        /// The root and all linked tables must belong to `mem` and use this geometry.
        /// The caller serializes the walk and publication against other MMU edits.
        pub unsafe fn prepare(&mut self, mem: &mut impl Tables, root: u64, base: u64, end: u64) -> Result<(), HalError> {
            if end.checked_sub(base) != Some(self.len) { return Err(HalError::InvalidArg); }
            if let Err(e) = self.visit(mem, root, base, end, 0) {
                for (_, _, pa) in self.links.drain(..) { mem.free(pa); }
                return Err(e);
            }
            for (parent, slot, child) in self.links.drain(..).rev() { mem.link(parent, slot, child); }
            Ok(())
        }

        unsafe fn visit(&mut self, mem: &mut impl Tables, parent: u64, mut va: u64, end: u64, level: usize) -> Result<(), HalError> {
            let shift = self.shifts[level];
            while va < end {
                let slot = (va >> shift) as usize & self.index_mask;
                let next = end.min((va | ((1 << shift) - 1)).saturating_add(1));
                let child = match mem.child(parent, slot)? {
                    Some(pa) => pa,
                    None => {
                        let pa = mem.alloc_zeroed().ok_or(HalError::OutOfMemory)?;
                        self.links.push((parent, slot, pa));
                        pa
                    }
                };
                if level + 1 < self.shifts.len() { self.visit(mem, child, va, next, level + 1)?; }
                va = next;
            }
            Ok(())
        }
    }
}


// x86_64 PTE bits (with IA32_PAT = IA32_PAT_MAKEPADOS)
pub const PTE_PRESENT: u64 = 1 << 0;
pub const PTE_WRITABLE: u64 = 1 << 1;
pub const PTE_USER: u64 = 1 << 2;
pub const PTE_PWT: u64 = 1 << 3; // PAT1 = WC when PCD=0, PWT=1
pub const PTE_PCD: u64 = 1 << 4; // PAT3 = UC when PCD=1, PWT=1
pub const PTE_HUGE: u64 = 1 << 7; // PS bit in PD (2 MiB) or PDPT (1 GiB)
pub const PTE_GLOBAL: u64 = 1 << 8;
/// Software bit: the leaf is mapped but held at `CodeProt::None` (P=0, address kept).
pub const PTE_SW_HELD: u64 = 1 << 9;
pub const PTE_NX: u64 = 1 << 63;
pub const PTE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// PAT0=WB, PAT1=WC, PAT2=UC-, PAT3=UC (and the same again for PAT4..7).
pub const IA32_PAT_MAKEPADOS: u64 = 0x0007_0106_0007_0106;

const SIZE_4K: u64 = 1 << 12;
const SIZE_2M: u64 = 1 << 21;

const fn is_canonical(va: u64) -> bool {
    let top = va >> 47;
    top == 0 || top == 0x1_FFFF
}

const fn index(va: u64, level: usize) -> usize {
    ((va >> (12 + 9 * level)) & 0x1FF) as usize
}

/// A leaf entry found by a walk: the table that holds it, its slot, and its level (0 = 4 KiB
/// PT entry, 1 = 2 MiB PD entry, 2 = 1 GiB PDPT entry).
#[derive(Clone, Copy)]
pub(crate) struct Leaf {
    pub(crate) table: PhysAddr,
    pub(crate) slot: usize,
    pub(crate) level: usize,
    pub(crate) entry: u64,
}

pub struct X64PageTable {
    pml4_phys: PhysAddr,
}

impl X64PageTable {
    pub const fn from_pml4(pml4_phys: PhysAddr) -> Self {
        Self { pml4_phys }
    }

    pub const fn pml4_phys(&self) -> PhysAddr {
        self.pml4_phys
    }

    /// Converts `PageFlags` to x86_64 leaf bits. WRITE|EXEC is `Err(WxViolation)`.
    pub fn encode_flags(flags: PageFlags) -> Result<u64, HalError> {
        let flags = flags.validate_wx()?;
        if !flags.contains(PageFlags::READ) {
            return Err(HalError::InvalidArg); // x86 has no present-but-unreadable page
        }
        let mut e = PTE_PRESENT;
        if flags.contains(PageFlags::WRITE) {
            e |= PTE_WRITABLE;
        }
        if !flags.contains(PageFlags::EXEC) {
            e |= PTE_NX;
        }
        if flags.contains(PageFlags::HUGE_2M) {
            e |= PTE_HUGE;
        }
        if flags.contains(PageFlags::GLOBAL) {
            e |= PTE_GLOBAL;
        }
        match flags.cache_mode() {
            0 => {}
            1 => e |= PTE_PWT,
            2 => e |= PTE_PCD | PTE_PWT,
            _ => return Err(HalError::InvalidArg),
        }
        Ok(e)
    }

    unsafe fn find_leaf<M: PageTableMem>(&self, mem: &M, va: VirtAddr) -> Option<Leaf> {
        if !is_canonical(va.0) {
            return None;
        }
        let mut table = self.pml4_phys;
        let mut level = 3;
        loop {
            let slot = index(va.0, level);
            let entry = mem.table_ref(table)[slot];
            if level == 0 || (level < 3 && entry & PTE_HUGE != 0) {
                return if entry == 0 { None } else { Some(Leaf { table, slot, level, entry }) };
            }
            if entry & PTE_PRESENT == 0 {
                return None;
            }
            table = PhysAddr(entry & PTE_ADDR_MASK);
            level -= 1;
        }
    }

    /// Maps one 4 KiB page, or one 2 MiB page with `HUGE_2M`. Refuses WRITE|EXEC, a
    /// non-canonical VA and unaligned addresses; an occupied slot is `AlreadyMapped`.
    ///
    /// # Safety
    /// The tables must be the ones `mem` manages; mapping live memory changes what code sees.
    pub unsafe fn map_page<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), HalError> {
        let leaf_bits = Self::encode_flags(flags)?;
        self.map_leaf_raw(mem, va, pa, flags.contains(PageFlags::HUGE_2M), leaf_bits)
    }

    /// Map an inaccessible 4 KiB frame directly into a software-held leaf.
    ///
    /// # Safety
    /// See `map_page`.
    pub unsafe fn map_held_page<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr, pa: PhysAddr) -> Result<(), HalError> {
        self.map_leaf_raw(mem, va, pa, false, PTE_SW_HELD)
    }

    /// Writes one leaf with exactly `leaf_bits` (which carry `PTE_HUGE` when `huge`), in a
    /// single store: the entry goes from empty to its final value and is never anything in
    /// between. Intermediate tables are made as needed.
    ///
    /// # Safety
    /// See `map_page`. The caller answers for `leaf_bits`: this checks no W^X rule.
    unsafe fn map_leaf_raw<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr, pa: PhysAddr, huge: bool, leaf_bits: u64) -> Result<(), HalError> {
        if !is_canonical(va.0) {
            return Err(HalError::InvalidArg);
        }
        let size = if huge { SIZE_2M } else { SIZE_4K };
        if va.0 % size != 0 || pa.0 % size != 0 {
            return Err(HalError::UnalignedAddress);
        }
        if pa.0 & !PTE_ADDR_MASK != 0 {
            return Err(HalError::InvalidArg);
        }
        let leaf_level = if huge { 1 } else { 0 };
        let mut table = self.pml4_phys;
        let mut level = 3;
        while level > leaf_level {
            let slot = index(va.0, level);
            let entry = mem.table_ref(table)[slot];
            if entry & PTE_PRESENT == 0 {
                if entry != 0 {
                    return Err(HalError::AlreadyMapped);
                }
                let frame = mem.alloc_zeroed_pt_frame().ok_or(HalError::OutOfMemory)?;
                mem.table_mut(table)[slot] = frame.0 | PTE_PRESENT | PTE_WRITABLE;
                table = frame;
            } else if entry & PTE_HUGE != 0 {
                return Err(HalError::AlreadyMapped);
            } else {
                table = PhysAddr(entry & PTE_ADDR_MASK);
            }
            level -= 1;
        }
        let slot = index(va.0, leaf_level);
        if mem.table_ref(table)[slot] != 0 {
            return Err(HalError::AlreadyMapped);
        }
        mem.table_mut(table)[slot] = pa.0 | leaf_bits;
        Ok(())
    }

    /// Takes the page tables that hold nothing any more out of `[start, end)`: a PT, PD or PDPT
    /// whose 512 entries are all zero is detached from its parent and handed to `on_detached`,
    /// children before parents. Only the lower half is walked (PML4 slots 0..256; the kernel's
    /// half keeps its tables), and only tables a slot of the range leads to; a table that also
    /// serves addresses outside the range goes only when it is empty as a whole. A 2 MiB or
    /// 1 GiB leaf and a held leaf (`PTE_SW_HELD`, not present) are entries, never tables.
    ///
    /// Nothing is freed here. A core may still hold a detached table in its paging-structure
    /// cache, so the caller invalidates those on every core that walks these tables and only
    /// then frees what `on_detached` was given.
    ///
    /// Cost: one 512-entry scan per table the range reaches; absent subtrees are skipped.
    ///
    /// # Safety
    /// See `map_page`.
    pub unsafe fn prune_empty_tables<M: PageTableMem>(&mut self, mem: &mut M, start: VirtAddr, end: VirtAddr, mut on_detached: impl FnMut(PhysAddr)) {
        const LOWER_HALF_END: u64 = 1 << 47;
        let end = end.0.min(LOWER_HALF_END);
        if start.0 < end {
            Self::prune_level(mem, self.pml4_phys, 3, 0, start.0, end, &mut on_detached);
        }
    }

    /// Detaches every completely zero level-0 page table (PT) whose 2 MiB PDE overlaps
    /// `[start, end)` and hands its frame to `on_detached`. Never detaches PML4, PDPT or PD
    /// frames, huge 2 MiB / 1 GiB leaves, or a PT with any non-zero entry (present or
    /// `PTE_SW_HELD`). Unlike `prune_empty_tables` it works in either half: it is the rollback
    /// of a fresh device range (`vmm::map_device_range`), so a misaligned 4 KiB head mapped
    /// before a failure never leaves an empty PT wedged in a 2 MiB slot a later huge mapping
    /// needs. Nothing is freed here, and no TLB is touched: a fresh range was never handed out,
    /// so no core holds a translation or paging-structure cache entry of it.
    ///
    /// Cost: O(overlapped 2 MiB slots * 512), integer-only.
    ///
    /// # Safety
    /// See `map_page`. The caller answers for the range never having been visible to any core
    /// (or for invalidating before it frees what `on_detached` was given).
    pub unsafe fn prune_empty_leaf_pts<M: PageTableMem>(&mut self, mem: &mut M, start: VirtAddr, end: VirtAddr, mut on_detached: impl FnMut(PhysAddr)) {
        if start.0 >= end.0 {
            return;
        }
        let mut va = start.0 & !(SIZE_2M - 1);
        while va < end.0 {
            let pml4e = mem.table_ref(self.pml4_phys)[index(va, 3)];
            if pml4e & PTE_PRESENT != 0 && pml4e & PTE_HUGE == 0 {
                let pdpt = PhysAddr(pml4e & PTE_ADDR_MASK);
                let pdpte = mem.table_ref(pdpt)[index(va, 2)];
                if pdpte & PTE_PRESENT != 0 && pdpte & PTE_HUGE == 0 {
                    let pd = PhysAddr(pdpte & PTE_ADDR_MASK);
                    let pd_slot = index(va, 1);
                    let pde = mem.table_ref(pd)[pd_slot];
                    if pde & PTE_PRESENT != 0 && pde & PTE_HUGE == 0 {
                        let pt = PhysAddr(pde & PTE_ADDR_MASK);
                        if mem.table_ref(pt).iter().all(|&e| e == 0) {
                            mem.table_mut(pd)[pd_slot] = 0;
                            on_detached(pt);
                        }
                    }
                }
            }
            va = match va.checked_add(SIZE_2M) {
                Some(next) => next,
                None => break,
            };
        }
    }

    /// Prunes below `table` (level 3 = PML4 .. 0 = PT, serving addresses from `base`) and tells
    /// whether `table` itself is empty afterwards.
    unsafe fn prune_level<M: PageTableMem>(mem: &mut M, table: PhysAddr, level: usize, base: u64, start: u64, end: u64, on_detached: &mut dyn FnMut(PhysAddr)) -> bool {
        if level > 0 {
            let span = 1u64 << (12 + 9 * level);
            let first = (start.saturating_sub(base) / span) as usize;
            let last = (((end - 1 - base) / span) as usize).min(511);
            for slot in first..=last {
                let entry = mem.table_ref(table)[slot];
                // Only a present entry without PS leads to a table.
                if entry & PTE_PRESENT == 0 || entry & PTE_HUGE != 0 {
                    continue;
                }
                let child = PhysAddr(entry & PTE_ADDR_MASK);
                if Self::prune_level(mem, child, level - 1, base + slot as u64 * span, start, end, on_detached) {
                    mem.table_mut(table)[slot] = 0;
                    on_detached(child);
                }
            }
        }
        level < 3 && mem.table_ref(table).iter().all(|&entry| entry == 0)
    }

    /// Unmaps one 4 KiB or 2 MiB leaf; returns `(phys, was_huge)`. Intermediate tables stay
    /// (see `prune_empty_tables`).
    ///
    /// # Safety
    /// See `map_page`; the caller invalidates the TLB.
    pub unsafe fn unmap_page<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr) -> Result<(PhysAddr, bool), HalError> {
        let leaf = self.find_leaf(mem, va).ok_or(HalError::NotMapped)?;
        if leaf.level > 1 {
            return Err(HalError::Unsupported);
        }
        let size = if leaf.level == 1 { SIZE_2M } else { SIZE_4K };
        if va.0 % size != 0 {
            return Err(HalError::UnalignedAddress);
        }
        mem.table_mut(leaf.table)[leaf.slot] = 0;
        Ok((PhysAddr(leaf.entry & PTE_ADDR_MASK & !(size - 1)), leaf.level == 1))
    }

    /// Omit whole 2 MiB device windows and holes from the write-back direct map.
    /// Keep a leaf if even one byte holds RAM or firmware data. The boot map
    /// may be out of order or compacted, so retain the explicit boot spans too.
    /// No new frames or cache-type changes. The temporary RX identity map stays
    /// in place for the transfer of control and AP startup.
    ///
    /// # Safety
    /// Only for an unpublished root built by the caller with 2 MiB direct
    /// mappings of 0..end. Discard the root on error.
    pub unsafe fn remove_direct_map_holes<M: PageTableMem>(
        &mut self, mem: &mut M, bi: &BootInfo, regions: &[PhysMemRegion], end: u64,
    ) -> Result<(), HalError> {
        if regions.is_empty() || end % SIZE_2M != 0 || end > VA_DMA_BASE - VA_HHDM_BASE {
            return Err(HalError::InvalidArg);
        }
        let boot = [
            PhysSpan::new(bi.boot_info_phys, core::mem::size_of::<BootInfo>() as u64),
            PhysSpan::new(bi.mem_map_phys, core::mem::size_of_val(regions) as u64),
            PhysSpan::new(bi.pstore_phys, u64::from(bi.pstore_len)),
            PhysSpan::new(bi.initrd_phys, bi.initrd_len),
            PhysSpan::new(bi.kernel_elf_phys, bi.kernel_elf_len),
            PhysSpan::new(bi.kernel_phys_base, bi.kernel_phys_end.saturating_sub(bi.kernel_phys_base)),
        ];
        let keep = regions.iter()
            .filter(|r| r.kind != PhysMemKind::Mmio as u32 && r.kind != PhysMemKind::Framebuffer as u32)
            .map(|r| PhysSpan::new(r.base, r.len))
            .chain(bi.boot_reserved.iter().copied()).chain(boot).filter(|s| s.len != 0 && s.base < end);
        // Walk between span boundaries, never rescan the map per page of RAM.
        let mut pa = 0;
        while pa < end {
            let mut covered = pa;
            let mut next = end;
            for span in keep.clone() {
                let start = span.base & !(SIZE_2M - 1);
                if start <= pa {
                    covered = covered.max(span.base.saturating_add(span.len).min(end).next_multiple_of(SIZE_2M));
                } else {
                    next = next.min(start);
                }
            }
            if covered > pa {
                pa = covered;
                continue;
            }
            while pa < next {
                // SAFETY: this is a full leaf in the unpublished direct map.
                let removed = unsafe { self.unmap_page(mem, VirtAddr(VA_HHDM_BASE + pa)) }?;
                if removed != (PhysAddr(pa), true) { return Err(HalError::InvalidArg); }
                pa += SIZE_2M;
            }
        }
        Ok(())
    }

    /// Retains a frame in a non-present leaf. Returns whether it was present before.
    ///
    /// # Safety
    /// See `map_page`. Invalidate any formerly present translation before returning to the caller.
    pub unsafe fn hold_page<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr) -> Result<bool, HalError> {
        let leaf = self.find_leaf(mem, va).ok_or(HalError::NotMapped)?;
        if leaf.level > 1 { return Err(HalError::Unsupported); }
        mem.table_mut(leaf.table)[leaf.slot] = (leaf.entry & PTE_ADDR_MASK) | PTE_SW_HELD | if leaf.level == 1 { PTE_HUGE } else { 0 };
        Ok(leaf.entry & PTE_PRESENT != 0)
    }

    /// Replaces the permissions and cache mode of an existing leaf. Refuses WRITE|EXEC.
    ///
    /// # Safety
    /// See `map_page`; the caller invalidates the TLB.
    pub unsafe fn protect_page<M: PageTableMem>(&mut self, mem: &mut M, va: VirtAddr, flags: PageFlags) -> Result<(), HalError> {
        let mut bits = Self::encode_flags(flags)? & !PTE_HUGE;
        let leaf = self.find_leaf(mem, va).ok_or(HalError::NotMapped)?;
        if leaf.level > 1 {
            return Err(HalError::Unsupported);
        }
        if leaf.level == 1 {
            bits |= PTE_HUGE;
        }
        mem.table_mut(leaf.table)[leaf.slot] = (leaf.entry & PTE_ADDR_MASK) | bits;
        Ok(())
    }

    /// Translates a VA to `(PA, raw_pte_flags, is_huge)`; `None` unless it is present.
    ///
    /// # Safety
    /// The tables must be the ones `mem` manages.
    pub unsafe fn translate<M: PageTableMem>(&self, mem: &M, va: VirtAddr) -> Option<(PhysAddr, u64, bool)> {
        let leaf = self.find_leaf(mem, va)?;
        if leaf.entry & PTE_PRESENT == 0 {
            return None;
        }
        let size = 1u64 << (12 + 9 * leaf.level);
        let base = leaf.entry & PTE_ADDR_MASK & !(size - 1);
        Some((PhysAddr(base + (va.0 & (size - 1))), leaf.entry & !PTE_ADDR_MASK, leaf.level > 0))
    }

    /// The first address in `[from, end)` that has a 4 KiB or 2 MiB leaf (present or held),
    /// rounded down to that leaf's start but never below `from`, and the leaf's size. Whole
    /// absent subtrees are skipped, so walking a sparse range costs O(leaves + tables touched),
    /// not O(range).
    ///
    /// # Safety
    /// The tables must be the ones `mem` manages.
    pub unsafe fn next_mapped<M: PageTableMem>(&self, mem: &M, from: VirtAddr, end: VirtAddr) -> Option<(VirtAddr, u64)> {
        let mut va = from.0 & !(SIZE_4K - 1);
        'walk: while va < end.0 && is_canonical(va) {
            let mut table = self.pml4_phys;
            for level in (0..4).rev() {
                let entry = mem.table_ref(table)[index(va, level)];
                let leaf = level == 0 || (level < 3 && entry & PTE_HUGE != 0);
                if (leaf && entry != 0 && level < 2) || (leaf && entry & PTE_PRESENT != 0) {
                    return Some((VirtAddr(va.max(from.0)), 1u64 << (12 + 9 * level)));
                }
                if leaf || entry & PTE_PRESENT == 0 {
                    // Nothing under this entry: on to the next one at this level.
                    let span = 1u64 << (12 + 9 * level);
                    match (va | (span - 1)).checked_add(1) {
                        Some(next) => va = next,
                        None => return None,
                    }
                    continue 'walk;
                }
                table = PhysAddr(entry & PTE_ADDR_MASK);
            }
        }
        None
    }

    fn check_rx_va(rx_va: VirtAddr) -> Result<(), HalError> {
        if rx_va.0 < VA_JIT_RX_BASE || rx_va.0 >= VA_JIT_RX_BASE + WX_ALIAS_DELTA {
            return Err(HalError::InvalidArg);
        }
        Ok(())
    }

    fn rx_bits(prot: CodeProt, huge: bool) -> u64 {
        let ps = if huge { PTE_HUGE } else { 0 };
        match prot {
            CodeProt::None => PTE_SW_HELD | ps,
            CodeProt::ReadOnly => PTE_PRESENT | PTE_NX | ps,
            CodeProt::ReadExec => PTE_PRESENT | ps,
        }
    }

    /// Maps one frame twice: at `rx_va` with `prot` (never writable) and at
    /// `rx_va + WX_ALIAS_DELTA` read-write and never executable. Returns the write alias.
    ///
    /// # Safety
    /// See `map_page`.
    pub unsafe fn map_wx_page<M: PageTableMem>(
        &mut self,
        mem: &mut M,
        rx_va: VirtAddr,
        pa: PhysAddr,
        huge_2m: bool,
        prot: CodeProt,
    ) -> Result<VirtAddr, HalError> {
        Self::check_rx_va(rx_va)?;
        let huge = if huge_2m { PageFlags::HUGE_2M } else { PageFlags(0) };
        let rw_va = VirtAddr(rx_va.0 + WX_ALIAS_DELTA);
        // The code view is written once, with the protection asked for: a held or read-only
        // page is at no moment present and executable.
        self.map_leaf_raw(mem, rx_va, pa, huge_2m, Self::rx_bits(prot, huge_2m))?;
        if let Err(e) = self.map_page(mem, rw_va, pa, PageFlags::READ.union(PageFlags::WRITE).union(huge)) {
            let _ = self.unmap_page(mem, rx_va);
            return Err(e);
        }
        Ok(rw_va)
    }

    /// Changes only the RX view; the write alias stays read-write and never executable.
    ///
    /// # Safety
    /// See `map_page`; the caller invalidates the TLB.
    pub unsafe fn protect_wx_rx<M: PageTableMem>(&mut self, mem: &mut M, rx_va: VirtAddr, prot: CodeProt) -> Result<(), HalError> {
        Self::check_rx_va(rx_va)?;
        let leaf = self.find_leaf(mem, rx_va).ok_or(HalError::NotMapped)?;
        if leaf.level > 1 {
            return Err(HalError::Unsupported);
        }
        mem.table_mut(leaf.table)[leaf.slot] = (leaf.entry & PTE_ADDR_MASK) | Self::rx_bits(prot, leaf.level == 1);
        Ok(())
    }

    /// Unmaps both views and returns the one frame behind them.
    ///
    /// # Safety
    /// See `map_page`; the caller invalidates the TLB.
    pub unsafe fn unmap_wx_page<M: PageTableMem>(&mut self, mem: &mut M, rx_va: VirtAddr) -> Result<(PhysAddr, bool), HalError> {
        Self::check_rx_va(rx_va)?;
        let rx = self.unmap_page(mem, rx_va)?;
        let rw = self.unmap_page(mem, VirtAddr(rx_va.0 + WX_ALIAS_DELTA))?;
        debug_assert_eq!(rx, rw);
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{VA_MMIO_BASE, VA_WC_BASE};
    use core::cell::Cell;
    use std::boxed::Box;
    use std::vec::Vec;

    /// Table frames live in a Vec; frame `i` has the fake physical address `(i + 1) << 12`.
    /// Every access first looks at what the store before it left behind (the engine does one
    /// `table_mut` per store), so a state that lasts for one store only is still seen.
    #[derive(Default)]
    struct MockPageTableMem {
        frames: Vec<Box<[u64; 512]>>,
        freed: Vec<PhysAddr>,
        /// A leaf that was present, not writable and executable at some moment.
        exec_leaf_seen: Cell<bool>,
    }

    impl MockPageTableMem {
        fn audit(&self) {
            // A table pointer is P|RW; a present entry with RW=0 and NX=0 is an executable leaf.
            if self.frames.iter().flat_map(|f| f.iter()).any(|&e| e & (PTE_PRESENT | PTE_WRITABLE | PTE_NX) == PTE_PRESENT) {
                self.exec_leaf_seen.set(true);
            }
        }
    }

    impl PageTableMem for MockPageTableMem {
        fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
            self.frames.push(Box::new([0; 512]));
            Some(PhysAddr((self.frames.len() as u64) << 12))
        }
        fn free_pt_frame(&mut self, pa: PhysAddr) {
            self.freed.push(pa);
        }
        unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
            self.audit();
            &mut self.frames[(pa.0 >> 12) as usize - 1]
        }
        unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
            self.audit();
            &self.frames[(pa.0 >> 12) as usize - 1]
        }
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn private_copy_releases_frames_on_allocation_or_source_failure() {
        use super::copy_tables::Frames;
        use core::sync::atomic::{AtomicU64, Ordering};
        static FREED: AtomicU64 = AtomicU64::new(0);
        let release = |pa| { FREED.fetch_or(1u64 << pa, Ordering::Relaxed); };
        for source_fault in [true, false] {
            FREED.store(0, Ordering::Relaxed);
            let mut next = 0;
            let result = Frames::populate(3, || {
                next += 1;
                (source_fault || next < 3).then_some(next)
            }, release, |i, _| if source_fault && i == 2 { Err(HalError::InvalidArg) } else { Ok(()) });
            assert_eq!(result.err(), Some(if source_fault { HalError::InvalidArg } else { HalError::OutOfMemory }));
            assert_eq!(FREED.load(Ordering::Relaxed), if source_fault { 0b1110 } else { 0b0110 });
        }
    }

    #[test]
    fn unpublished_direct_map_keeps_boot_and_ram_but_omits_whole_device_leaves() {
        let mut mem = MockPageTableMem::default();
        let mut pt = X64PageTable::from_pml4(mem.alloc_zeroed_pt_frame().unwrap());
        let h = SIZE_2M;
        let end = 18 * h;
        let bar = 2 * h;
        let mut bi = BootInfo::zeroed();
        bi.boot_info_phys = SIZE_4K;
        bi.mem_map_phys = 2 * SIZE_4K;
        bi.boot_reserved[0] = PhysSpan::new(9 * h, SIZE_4K);
        bi.kernel_elf_phys = 14 * h - SIZE_4K;
        bi.kernel_elf_len = 2 * SIZE_4K;
        bi.initrd_phys = 15 * h;
        bi.initrd_len = SIZE_4K;
        // The firmware can interleave device and RAM regions. A partial leaf
        // containing even the last usable frame must remain entirely mapped.
        let regions = [
            PhysMemRegion::new(16 * h, h, PhysMemKind::Usable),
            PhysMemRegion::new(bar, 5 * h, PhysMemKind::Mmio),
            PhysMemRegion::new(bar - SIZE_4K, SIZE_4K, PhysMemKind::Usable),
            PhysMemRegion::new(11 * h, h, PhysMemKind::Framebuffer),
            PhysMemRegion::new(12 * h, h, PhysMemKind::Reserved),
            PhysMemRegion::new(8 * h, SIZE_4K, PhysMemKind::AcpiNvs),
            PhysMemRegion::new(10 * h, SIZE_4K, PhysMemKind::BootData),
            PhysMemRegion::new(u64::MAX - SIZE_4K, 2 * SIZE_4K, PhysMemKind::Reserved),
        ];
        let rw = PageFlags::READ.union(PageFlags::WRITE);
        let huge = rw.union(PageFlags::HUGE_2M);
        let wc = rw.union(PageFlags::CACHE_WC);
        let uc = rw.union(PageFlags::CACHE_UC);
        // SAFETY: this test owns the root and every page-table frame. No CPU uses it.
        unsafe {
            for pa in (0..end).step_by(h as usize) {
                pt.map_page(&mut mem, VirtAddr(VA_HHDM_BASE + pa), PhysAddr(pa), huge).unwrap();
            }
            pt.map_page(&mut mem, VirtAddr(bar), PhysAddr(bar), PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M)).unwrap();
            pt.map_page(&mut mem, VirtAddr(VA_WC_BASE), PhysAddr(11 * h), wc).unwrap();
            pt.map_page(&mut mem, VirtAddr(VA_MMIO_BASE), PhysAddr(bar), uc).unwrap();
            let frames = mem.frames.len();
            pt.remove_direct_map_holes(&mut mem, &bi, &regions, end).unwrap();
            assert_eq!(mem.frames.len(), frames);
            assert!(mem.freed.is_empty());
            for i in 0..18 {
                let pa = i * h + h - 1;
                let leaf = pt.translate(&mem, VirtAddr(VA_HHDM_BASE + pa));
                if matches!(i, 2..=7 | 11 | 17) {
                    assert_eq!(leaf, None, "device or hole {i}");
                } else {
                    assert_eq!(leaf, Some((PhysAddr(pa), X64PageTable::encode_flags(huge).unwrap(), true)), "retained leaf {i}");
                }
            }
            assert_eq!(pt.translate(&mem, VirtAddr(bar)), Some((PhysAddr(bar), PTE_PRESENT | PTE_HUGE, true)));
            assert_eq!(pt.translate(&mem, VirtAddr(VA_WC_BASE)), Some((PhysAddr(11 * h), X64PageTable::encode_flags(wc).unwrap(), false)));
            assert_eq!(pt.translate(&mem, VirtAddr(VA_MMIO_BASE)), Some((PhysAddr(bar), X64PageTable::encode_flags(uc).unwrap(), false)));
        }
    }

    #[test]
    fn retained_leaf_preserves_frame_until_unmap() {
        for huge in [false, true] {
            let mut mem = MockPageTableMem::default();
            let root = mem.alloc_zeroed_pt_frame().unwrap();
            let mut pt = X64PageTable::from_pml4(root);
            let va = VirtAddr(4 << 20);
            let pa = PhysAddr(8 << 20);
            let flags = PageFlags::READ.union(if huge { PageFlags::HUGE_2M } else { PageFlags(0) });
            unsafe {
                pt.map_page(&mut mem, va, pa, flags).unwrap();
                assert_eq!(pt.hold_page(&mut mem, va), Ok(true));
                assert_eq!(pt.hold_page(&mut mem, va), Ok(false));
                assert_eq!(pt.translate(&mem, va), None);
                assert_eq!(pt.next_mapped(&mem, va, VirtAddr(va.0 + SIZE_4K)), Some((va, if huge { SIZE_2M } else { SIZE_4K })));
                let rw = flags.union(PageFlags::WRITE);
                pt.protect_page(&mut mem, va, rw).unwrap();
                assert_eq!(pt.translate(&mem, va), Some((pa, X64PageTable::encode_flags(rw).unwrap(), huge)));
                pt.hold_page(&mut mem, va).unwrap();
                assert_eq!(pt.unmap_page(&mut mem, va), Ok((pa, huge)));
            }
        }
    }

    #[test]
    fn map_wx_page_never_writes_transient_exec() {
        for huge in [false, true] {
            let ps = if huge { PTE_HUGE } else { 0 };
            for (prot, bits) in [(CodeProt::None, PTE_SW_HELD | ps), (CodeProt::ReadOnly, PTE_PRESENT | PTE_NX | ps), (CodeProt::ReadExec, PTE_PRESENT | ps)] {
                let mut mem = MockPageTableMem::default();
                let pml4 = mem.alloc_zeroed_pt_frame().unwrap();
                let mut pt = X64PageTable::from_pml4(pml4);
                let (rx_va, pa) = (VA_JIT_RX_BASE + (6 << 20), 0x80_0000u64);
                let rw_va = unsafe { pt.map_wx_page(&mut mem, VirtAddr(rx_va), PhysAddr(pa), huge, prot) }.unwrap();
                mem.audit();
                assert_eq!(
                    mem.exec_leaf_seen.get(),
                    prot == CodeProt::ReadExec,
                    "{prot:?} huge={huge}: a present, executable code view exists exactly when ReadExec was asked for"
                );
                let leaf = unsafe { pt.find_leaf(&mem, VirtAddr(rx_va)) }.unwrap();
                assert_eq!(leaf.entry, pa | bits, "{prot:?} huge={huge}: the code view holds its final bits");
                let (rw_pa, rw_bits, _) = unsafe { pt.translate(&mem, rw_va) }.unwrap();
                assert_eq!((rw_pa, rw_bits), (PhysAddr(pa), PTE_PRESENT | PTE_WRITABLE | PTE_NX | ps), "{prot:?} huge={huge}: the write alias");
                assert_eq!(unsafe { pt.unmap_wx_page(&mut mem, VirtAddr(rx_va)) }, Ok((PhysAddr(pa), huge)), "{prot:?} huge={huge}: both views unmap");
            }
        }
    }

    #[test]
    fn prune_empty_tables_reclaims_pt_pd_pdpt() {
        let mut mem = MockPageTableMem::default();
        let pml4 = mem.alloc_zeroed_pt_frame().unwrap();
        let mut pt = X64PageTable::from_pml4(pml4);
        let rw = PageFlags::READ.union(PageFlags::WRITE);
        let prune = |pt: &mut X64PageTable, mem: &mut MockPageTableMem, start: u64, end: u64| {
            let mut detached = Vec::new();
            unsafe { pt.prune_empty_tables(mem, VirtAddr(start), VirtAddr(end), |pa| detached.push(pa)) };
            detached
        };
        // Two pages under one PD in different PTs, in a PML4 slot nothing else uses.
        let base = 0x0000_3000_0000_0000u64;
        let (a, b) = (base + 0x5000, base + (2 << 20) + 0x7000);
        unsafe {
            pt.map_page(&mut mem, VirtAddr(a), PhysAddr(0x10_0000), rw).unwrap();
            pt.map_page(&mut mem, VirtAddr(b), PhysAddr(0x10_1000), rw).unwrap();
        }
        assert_eq!(mem.frames.len(), 1 + 4, "PDPT, PD and two PTs were made");
        let (pdpt, pd, pt_a, pt_b) = (PhysAddr(2 << 12), PhysAddr(3 << 12), PhysAddr(4 << 12), PhysAddr(5 << 12));
        assert_eq!(prune(&mut pt, &mut mem, base, base + (1 << 30)), Vec::<PhysAddr>::new(), "tables that hold a page stay");

        unsafe { pt.unmap_page(&mut mem, VirtAddr(a)).unwrap() };
        assert_eq!(prune(&mut pt, &mut mem, base + (2 << 20), base + (4 << 20)), Vec::<PhysAddr>::new(), "a range that does not reach the empty PT leaves it");
        assert_eq!(prune(&mut pt, &mut mem, base, base + (1 << 30)), [pt_a], "the empty PT goes, its PD still holds the other");
        assert_eq!(unsafe { pt.translate(&mem, VirtAddr(b)) }.map(|t| t.0), Some(PhysAddr(0x10_1000)), "the page beside it is untouched");

        unsafe { pt.unmap_page(&mut mem, VirtAddr(b)).unwrap() };
        assert_eq!(prune(&mut pt, &mut mem, b, b + 0x1000), [pt_b, pd, pdpt], "the last page's PT, PD and PDPT go, children first");
        assert_eq!(unsafe { mem.table_ref(pml4) }.iter().filter(|&&e| e != 0).count(), 0, "the PML4 slot is empty again");
        assert_eq!(prune(&mut pt, &mut mem, 0, u64::MAX), Vec::<PhysAddr>::new(), "nothing is detached twice");
        assert!(mem.freed.is_empty(), "pruning frees nothing itself: the caller does, after its TLB flush");

        // The addresses map again, through fresh tables.
        unsafe { pt.map_page(&mut mem, VirtAddr(a), PhysAddr(0x10_2000), rw).unwrap() };
        assert_eq!(mem.frames.len(), 1 + 4 + 3, "three new tables for the same address");
        unsafe { pt.unmap_page(&mut mem, VirtAddr(a)).unwrap() };
        assert_eq!(prune(&mut pt, &mut mem, a, a + 0x1000).len(), 3);

        // A 2 MiB leaf and a held leaf are entries, not tables: nothing below them is walked,
        // and the tables that hold them stay.
        let code = VA_JIT_RX_BASE + (64 << 20);
        unsafe {
            pt.map_wx_page(&mut mem, VirtAddr(code), PhysAddr(0x4000_0000), true, CodeProt::None).unwrap();
            pt.map_wx_page(&mut mem, VirtAddr(code + (2 << 20)), PhysAddr(0x5000), false, CodeProt::None).unwrap();
        }
        let tables = mem.frames.len();
        assert_eq!(prune(&mut pt, &mut mem, 0, u64::MAX), Vec::<PhysAddr>::new(), "held and 2 MiB leaves keep their tables");
        assert_eq!(unsafe { pt.unmap_wx_page(&mut mem, VirtAddr(code)) }, Ok((PhysAddr(0x4000_0000), true)), "the held 2 MiB leaf is intact");
        assert_eq!(unsafe { pt.unmap_wx_page(&mut mem, VirtAddr(code + (2 << 20))) }, Ok((PhysAddr(0x5000), false)), "the held 4 KiB leaf is intact");
        // Code view: PT, PD, PDPT. Write alias, one PML4 slot further up: PT, PD, PDPT.
        assert_eq!(prune(&mut pt, &mut mem, code, code + (4 << 20)).len(), 3, "the code view's tables");
        assert_eq!(prune(&mut pt, &mut mem, code + WX_ALIAS_DELTA, code + WX_ALIAS_DELTA + (4 << 20)).len(), 3, "the write alias's tables");
        assert_eq!(mem.frames.len(), tables, "pruning allocates nothing");

        // The kernel's half is never pruned, empty or not.
        unsafe {
            pt.map_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000), PhysAddr(0x5000), rw).unwrap();
            pt.unmap_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000)).unwrap();
        }
        assert_eq!(prune(&mut pt, &mut mem, 0, u64::MAX), Vec::<PhysAddr>::new(), "upper-half tables stay");
        assert_eq!(prune(&mut pt, &mut mem, VA_HHDM_BASE, VA_HHDM_BASE + (1 << 30)), Vec::<PhysAddr>::new(), "also when the range names them");
        assert_eq!(unsafe { mem.table_ref(pml4) }.iter().filter(|&&e| e != 0).count(), 1, "only the upper-half slot is left");
    }

    #[test]
    fn prune_empty_leaf_pts_reclaims_rollback_pt_and_allows_huge_reuse() {
        let mut mem = MockPageTableMem::default();
        let pml4 = mem.alloc_zeroed_pt_frame().unwrap();
        let mut pt = X64PageTable::from_pml4(pml4);
        let rw = PageFlags::READ.union(PageFlags::WRITE).union(PageFlags::CACHE_UC);
        let prune = |pt: &mut X64PageTable, mem: &mut MockPageTableMem, start: u64, end: u64| {
            let mut detached = Vec::new();
            unsafe { pt.prune_empty_leaf_pts(mem, VirtAddr(start), VirtAddr(end), |pa| detached.push(pa)) };
            detached
        };
        // A device range in the kernel's half: a 4 KiB head just below a 2 MiB boundary, then
        // the huge middle fails (here: the caller gives up), and the head is unmapped again.
        let slot = VA_MMIO_BASE + (8 << 20);
        let head = slot + SIZE_2M - SIZE_4K;
        // A neighbour in the next 2 MiB slot keeps its own PT.
        let neighbour = slot + SIZE_2M + 0x3000;
        unsafe {
            pt.map_page(&mut mem, VirtAddr(neighbour), PhysAddr(0xFE00_3000), rw).unwrap();
            pt.map_page(&mut mem, VirtAddr(head), PhysAddr(0xFD1F_F000), rw).unwrap();
        }
        let frames = mem.frames.len();
        let pd = {
            let pml4e = unsafe { mem.table_ref(pml4) }[index(slot, 3)];
            let pdpte = unsafe { mem.table_ref(PhysAddr(pml4e & PTE_ADDR_MASK)) }[index(slot, 2)];
            PhysAddr(pdpte & PTE_ADDR_MASK)
        };
        let head_pt = PhysAddr(unsafe { mem.table_ref(pd) }[index(slot, 1)] & PTE_ADDR_MASK);
        assert_eq!(prune(&mut pt, &mut mem, head, head + SIZE_4K), Vec::<PhysAddr>::new(), "a PT that holds a page stays");
        unsafe { pt.unmap_page(&mut mem, VirtAddr(head)).unwrap() };
        // Without pruning the empty PT blocks a 2 MiB leaf at its slot.
        assert_eq!(unsafe { pt.map_page(&mut mem, VirtAddr(slot), PhysAddr(0xFD00_0000), rw.union(PageFlags::HUGE_2M)) }, Err(HalError::AlreadyMapped), "the wedged PT");
        // The rollback range reaches the head's slot and the neighbour's (still populated) slot.
        assert_eq!(prune(&mut pt, &mut mem, head, neighbour + SIZE_4K), [head_pt], "only the empty PT is detached");
        assert_eq!(unsafe { mem.table_ref(pd) }[index(slot, 1)], 0, "its PDE is zero again");
        assert_eq!(unsafe { pt.translate(&mem, VirtAddr(neighbour)) }.map(|t| t.0), Some(PhysAddr(0xFE00_3000)), "the neighbour is untouched");
        assert!(mem.freed.is_empty(), "pruning frees nothing itself");
        assert_eq!(mem.frames.len(), frames, "pruning allocates nothing");
        // The 2 MiB slot takes a huge leaf now, and pruning never detaches it or its PD.
        unsafe { pt.map_page(&mut mem, VirtAddr(slot), PhysAddr(0xFD00_0000), rw.union(PageFlags::HUGE_2M)).unwrap() };
        assert_eq!(unsafe { pt.translate(&mem, VirtAddr(slot + 0x1234)) }.map(|t| (t.0, t.2)), Some((PhysAddr(0xFD00_1234), true)));
        assert_eq!(prune(&mut pt, &mut mem, slot, slot + (4 << 20)), Vec::<PhysAddr>::new(), "a huge leaf is an entry, not a table");
        // A held (not present) leaf keeps its PT; an empty and inverted range does nothing.
        let code = VA_JIT_RX_BASE + (96 << 20);
        unsafe { pt.map_wx_page(&mut mem, VirtAddr(code), PhysAddr(0x6000), false, CodeProt::None).unwrap() };
        assert_eq!(prune(&mut pt, &mut mem, code, code + SIZE_4K), Vec::<PhysAddr>::new(), "a held leaf keeps its PT");
        assert_eq!(prune(&mut pt, &mut mem, code + SIZE_4K, code), Vec::<PhysAddr>::new());
        // The top of the address space ends the walk without overflowing.
        assert_eq!(prune(&mut pt, &mut mem, u64::MAX - SIZE_4K, u64::MAX), Vec::<PhysAddr>::new());
    }

    #[test]
    fn paging_x64_4k_2m_pat_and_wx_dual_view() {
        let mut mem = MockPageTableMem::default();
        let pml4 = mem.alloc_zeroed_pt_frame().unwrap();
        let mut pt = X64PageTable::from_pml4(pml4);
        let rw = PageFlags::READ.union(PageFlags::WRITE);
        let rx = PageFlags::READ.union(PageFlags::EXEC);
        let flags_of = |pt: &X64PageTable, mem: &MockPageTableMem, va: u64| unsafe { pt.translate(mem, VirtAddr(va)) };

        unsafe {
            // 4 KiB write-back data page.
            pt.map_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000), PhysAddr(0x5000), rw).unwrap();
            let (pa, f, huge) = flags_of(&pt, &mem, VA_HHDM_BASE + 0x5123).unwrap();
            assert_eq!((pa, huge), (PhysAddr(0x5123), false), "4 KiB translation keeps the page offset");
            assert_eq!(f, PTE_PRESENT | PTE_WRITABLE | PTE_NX, "RW data is P|RW|NX, write-back");

            // 2 MiB write-combining page.
            pt.map_page(&mut mem, VirtAddr(VA_WC_BASE), PhysAddr(0xE000_0000), rw.union(PageFlags::HUGE_2M).union(PageFlags::CACHE_WC)).unwrap();
            let (pa, f, huge) = flags_of(&pt, &mem, VA_WC_BASE + 0x12_3456).unwrap();
            assert_eq!((pa, huge), (PhysAddr(0xE012_3456), true), "2 MiB translation keeps the 21-bit offset");
            assert_eq!(f, PTE_PRESENT | PTE_WRITABLE | PTE_NX | PTE_HUGE | PTE_PWT, "WC is PAT1: PWT only");

            // 4 KiB uncached MMIO page, global.
            pt.map_page(&mut mem, VirtAddr(VA_MMIO_BASE), PhysAddr(0xFEC0_0000), rw.union(PageFlags::CACHE_UC).union(PageFlags::GLOBAL)).unwrap();
            let (_, f, _) = flags_of(&pt, &mem, VA_MMIO_BASE).unwrap();
            assert_eq!(f, PTE_PRESENT | PTE_WRITABLE | PTE_NX | PTE_PCD | PTE_PWT | PTE_GLOBAL, "UC is PAT3: PCD|PWT");

            // Read-execute text: not writable, executable.
            pt.map_page(&mut mem, VirtAddr(0xFFFF_FFFF_8000_0000), PhysAddr(0x20_0000), rx).unwrap();
            let (_, f, _) = flags_of(&pt, &mem, 0xFFFF_FFFF_8000_0000).unwrap();
            assert_eq!(f, PTE_PRESENT, "RX text is P only: RW=0, NX=0");

            // Refusals.
            let wx = PageFlags::READ.union(PageFlags::WRITE).union(PageFlags::EXEC);
            assert_eq!(pt.map_page(&mut mem, VirtAddr(0x40_0000), PhysAddr(0x40_0000), wx), Err(HalError::WxViolation));
            assert_eq!(pt.protect_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000), wx), Err(HalError::WxViolation));
            assert_eq!(X64PageTable::encode_flags(wx), Err(HalError::WxViolation));
            assert_eq!(pt.map_page(&mut mem, VirtAddr(0x0000_8000_0000_0000), PhysAddr(0x1000), rw), Err(HalError::InvalidArg), "non-canonical VA");
            assert_eq!(pt.map_page(&mut mem, VirtAddr(0x40_0800), PhysAddr(0x1000), rw), Err(HalError::UnalignedAddress));
            assert_eq!(pt.map_page(&mut mem, VirtAddr(0x40_0000), PhysAddr(0x1000), rw.union(PageFlags::HUGE_2M)), Err(HalError::UnalignedAddress));
            assert_eq!(pt.map_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000), PhysAddr(0x9000), rw), Err(HalError::AlreadyMapped));
            assert_eq!(pt.map_page(&mut mem, VirtAddr(VA_WC_BASE + 0x1000), PhysAddr(0x9000), rw), Err(HalError::AlreadyMapped), "4 KiB inside a huge page");

            // protect and unmap.
            pt.protect_page(&mut mem, VirtAddr(VA_HHDM_BASE + 0x5000), PageFlags::READ).unwrap();
            assert_eq!(flags_of(&pt, &mem, VA_HHDM_BASE + 0x5000).unwrap().1, PTE_PRESENT | PTE_NX, "read-only after protect");
            assert_eq!(pt.unmap_page(&mut mem, VirtAddr(VA_WC_BASE)), Ok((PhysAddr(0xE000_0000), true)));
            assert_eq!(pt.unmap_page(&mut mem, VirtAddr(VA_WC_BASE)), Err(HalError::NotMapped));
            assert!(flags_of(&pt, &mem, VA_WC_BASE).is_none());

            // Dual-view W^X, for a 4 KiB and for a 2 MiB frame.
            for (rx_va, pa, huge) in [(VA_JIT_RX_BASE + 0x3000, 0x70_3000u64, false), (VA_JIT_RX_BASE + (4 << 20), 0x80_0000, true)] {
                let ps = if huge { PTE_HUGE } else { 0 };
                let rw_va = pt.map_wx_page(&mut mem, VirtAddr(rx_va), PhysAddr(pa), huge, CodeProt::ReadExec).unwrap();
                assert_eq!(rw_va.0, rx_va + WX_ALIAS_DELTA, "the write alias is exactly 1 TiB above");
                let (rx_pa, rx_f, rx_huge) = flags_of(&pt, &mem, rx_va).unwrap();
                let (rw_pa, rw_f, _) = flags_of(&pt, &mem, rw_va.0).unwrap();
                assert_eq!((rx_pa, rw_pa, rx_huge), (PhysAddr(pa), PhysAddr(pa), huge), "both views reach the same frame");
                assert_eq!(rx_f, PTE_PRESENT | ps, "RX view: RW=0, NX=0");
                assert_eq!(rw_f, PTE_PRESENT | PTE_WRITABLE | PTE_NX | ps, "RW view: RW=1, NX=1");

                pt.protect_wx_rx(&mut mem, VirtAddr(rx_va), CodeProt::None).unwrap();
                assert!(flags_of(&pt, &mem, rx_va).is_none(), "CodeProt::None is not present");
                assert_eq!(flags_of(&pt, &mem, rw_va.0).unwrap().1, rw_f, "the write alias is untouched by None");
                pt.protect_wx_rx(&mut mem, VirtAddr(rx_va), CodeProt::ReadOnly).unwrap();
                assert_eq!(flags_of(&pt, &mem, rx_va).unwrap().1, PTE_PRESENT | PTE_NX | ps, "ReadOnly: NX=1, RW=0");
                assert_eq!(flags_of(&pt, &mem, rw_va.0).unwrap().1, rw_f, "the write alias is untouched by ReadOnly");
                pt.protect_wx_rx(&mut mem, VirtAddr(rx_va), CodeProt::ReadExec).unwrap();
                assert_eq!(flags_of(&pt, &mem, rx_va).unwrap(), (PhysAddr(pa), PTE_PRESENT | ps, huge), "ReadExec restores the frame");
                assert_eq!(flags_of(&pt, &mem, rw_va.0).unwrap().1, rw_f, "the write alias is untouched by ReadExec");

                // A held (None) view still unmaps and gives its frame back once.
                pt.protect_wx_rx(&mut mem, VirtAddr(rx_va), CodeProt::None).unwrap();
                assert_eq!(pt.unmap_wx_page(&mut mem, VirtAddr(rx_va)), Ok((PhysAddr(pa), huge)));
                assert!(flags_of(&pt, &mem, rw_va.0).is_none(), "the write alias is gone too");
            }
            assert_eq!(
                pt.map_wx_page(&mut mem, VirtAddr(VA_HHDM_BASE), PhysAddr(0x1000), false, CodeProt::ReadExec),
                Err(HalError::InvalidArg),
                "the RX view must be inside the JIT range"
            );

            // A sparse walk: three leaves in 1 TiB are found without visiting what lies between.
            let base = VA_JIT_RX_BASE + (8 << 30);
            let next = |pt: &X64PageTable, mem: &MockPageTableMem, from: u64, end: u64| pt.next_mapped(mem, VirtAddr(from), VirtAddr(end)).map(|v| v.0 .0);
            assert_eq!(next(&pt, &mem, base, base + (1 << 40)), None, "an empty range");
            pt.map_page(&mut mem, VirtAddr(base + 0x5000), PhysAddr(0x9000), rw).unwrap();
            pt.map_page(&mut mem, VirtAddr(base + (3 << 30)), PhysAddr(0x40_0000), rw.union(PageFlags::HUGE_2M)).unwrap();
            pt.map_wx_page(&mut mem, VirtAddr(base + (700 << 30)), PhysAddr(0xA000), false, CodeProt::None).unwrap();
            let end = base + (1 << 40);
            assert_eq!(next(&pt, &mem, base, end), Some(base + 0x5000));
            assert_eq!(next(&pt, &mem, base + 0x5000, end), Some(base + 0x5000), "a mapped start is its own answer");
            assert_eq!(next(&pt, &mem, base + 0x5001, end), Some(base + 0x5001), "inside a leaf: never below `from`");
            assert_eq!(next(&pt, &mem, base + 0x6000, end), Some(base + (3 << 30)), "a 2 MiB leaf");
            assert_eq!(pt.next_mapped(&mem, VirtAddr(base + 0x6000), VirtAddr(end)).map(|v| v.1), Some(SIZE_2M), "with its size");
            assert_eq!(pt.next_mapped(&mem, VirtAddr(base), VirtAddr(end)).map(|v| v.1), Some(SIZE_4K));
            assert_eq!(next(&pt, &mem, base + (3 << 30) + (2 << 20), end), Some(base + (700 << 30)), "a held (not present) leaf still counts");
            assert_eq!(next(&pt, &mem, base + (700 << 30) + 0x1000, end), None);
            assert_eq!(next(&pt, &mem, base, base + 0x5000), None, "the end is exclusive");
        }
    }
}
