//! Apple's boot tables and dynamic 47-bit, 16 KiB translations.
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_apple_core::apple_silicon::{
    l1_index_16k, l2_index_16k, l3_index_16k, l2_block_desc_16k, l3_page_desc_16k,
    BLOCK_SIZE_32M, PAGE_SIZE_16K,
};
use makepad_os_core::arm64::{desc_is_wx, PteFlags, DESC_AF, DESC_PXN, DESC_SW_OWNED, DESC_TABLE_OR_PAGE, DESC_VALID};
use makepad_os_core::dtb::{DtbMemRegion, DTB_MAX_REGIONS};
use makepad_os_core::hal::HalError;

pub const KERNEL: u64 = 0xffff_ffff_8000_0000;
pub const FDT: u64 = KERNEL + BLOCK_SIZE_32M;
pub const DEVICES: u64 = 0xffff_ffc0_0000_0000;
pub const APPLE_JIT_RX_BASE: u64 = 0xffff_fe00_0000_0000;
pub const APPLE_JIT_RW_BASE: u64 = 0xffff_ff00_0000_0000;
pub const APPLE_JIT_WINDOW_SIZE: u64 = 512 << 30;

const PAGE: u64 = PAGE_SIZE_16K as u64;
const DESC_16K_ADDR_MASK: u64 = 0x0000_ffff_ffff_c000;
const DESC_32M_ADDR_MASK: u64 = 0x0000_ffff_fe00_0000;
const EMPTY: DtbMemRegion = DtbMemRegion { base: 0, size: 0 };
type Result<T> = core::result::Result<T, HalError>;
type Entry = (u64, usize);
type MmioWindow = (u64, u64, PteFlags, u64);

#[derive(Default)]
struct Invalidations {
    pages: [u64; 16],
    count: usize,
}

impl Invalidations {
    fn push(&mut self, va: u64) {
        if let Some(slot) = self.pages.get_mut(self.count) { *slot = va; }
        self.count += 1;
    }

    fn flush(&mut self, mem: &mut impl TableBacking) {
        if self.count == 0 { return; }
        mem.dsb_ishst();
        // Both invalidation primitives complete with DSB ISH before any make or frame reuse.
        if self.count > self.pages.len() {
            mem.invalidate_all();
        } else {
            for &va in &self.pages[..self.count] { mem.invalidate(va); }
        }
        self.count = 0;
    }
}

fn va_is_high_47(va: u64) -> bool { va >> 47 == 0x1_ffff }
fn va_is_low_47(va: u64) -> bool { va >> 47 == 0 }

trait TableBacking {
    fn read(&self, entry: Entry) -> u64;
    fn write(&mut self, entry: Entry, desc: u64);
    fn alloc_table(&mut self) -> Result<u64>;
    fn alloc_zeroed_frame(&mut self) -> Result<u64>;
    fn free_frame(&mut self, pa: u64);
    fn dsb_ishst(&mut self);
    fn invalidate(&mut self, va: u64);
    fn invalidate_all(&mut self);
    fn isb(&mut self);
}

#[derive(Debug)]
pub struct JitSlab {
    rx_va: u64,
    rw_va: u64,
    pages: usize,
}

impl JitSlab {
    pub fn rx_va(&self) -> u64 { self.rx_va }
    pub fn rw_va(&self) -> u64 { self.rw_va }
}

struct Tables16k<B> {
    mem: B,
    low: u64,
    high: u64,
    usable: [DtbMemRegion; DTB_MAX_REGIONS],
    usable_len: usize,
    mmio: [MmioWindow; 64],
    extra_mmio: alloc::vec::Vec<MmioWindow>,
    mmio_count: usize,
    mmio_next_va: u64,
    jit_offset: u64,
}

impl<B: TableBacking> makepad_os_core::paging::copy_tables::Tables for Tables16k<B> {
    unsafe fn child(&self, parent: u64, slot: usize) -> Result<Option<u64>> {
        let d = self.mem.read((parent, slot));
        if d == 0 { Ok(None) } else if d & 3 == 3 { Ok(Some(d & DESC_16K_ADDR_MASK)) } else { Err(HalError::AlreadyMapped) }
    }
    fn alloc_zeroed(&mut self) -> Option<u64> { self.mem.alloc_zeroed_frame().ok() }
    fn free(&mut self, pa: u64) { self.mem.free_frame(pa); }
    unsafe fn link(&mut self, parent: u64, slot: usize, child: u64) {
        self.mem.dsb_ishst();
        self.mem.write((parent, slot), child | 3);
    }
}

impl<B: TableBacking> Tables16k<B> {
    const fn new(mem: B, low: u64, high: u64) -> Self {
        Self { mem, low, high, usable: [EMPTY; DTB_MAX_REGIONS], usable_len: 0,
            mmio: [(0, 0, PteFlags::DeviceMmio, 0); 64], extra_mmio: alloc::vec::Vec::new(),
            mmio_count: 0, mmio_next_va: DEVICES, jit_offset: 0 }
    }

    fn prepare_copy_tables(&mut self, plan: &mut makepad_os_core::paging::copy_tables::Plan, base: u64, end: u64) -> Result<()> {
        let root = self.root(base)?;
        if self.root(end - 1)? != root { return Err(HalError::InvalidArg); }
        unsafe { plan.prepare(self, root, base, end)?; }
        self.publish();
        Ok(())
    }

    fn publish_copy_pages(&mut self, base: u64, frames: &[u64], flags: Option<PteFlags>) {
        for (i, &pa) in frames.iter().enumerate() {
            let desc = flags.map_or(pa | DESC_TABLE_OR_PAGE, |f| l3_page_desc_16k(pa, f));
            let entry = self.leaf(base + i as u64 * PAGE, false).expect("prepared copy table");
            self.mem.write(entry, desc | DESC_SW_OWNED);
        }
        self.publish();
    }

    fn root(&self, va: u64) -> Result<u64> {
        if va_is_high_47(va) { Ok(self.high) }
        else if va_is_low_47(va) { Ok(self.low) }
        else { Err(HalError::InvalidArg) }
    }

    fn table(&mut self, entry: Entry, create: bool) -> Result<u64> {
        let d = self.mem.read(entry);
        if d & DESC_VALID != 0 {
            if d & DESC_TABLE_OR_PAGE == 0 { return Err(HalError::AlreadyMapped); }
            return Ok(d & DESC_16K_ADDR_MASK);
        }
        if !create { return Err(HalError::NotMapped); }
        let pa = self.mem.alloc_table()?;
        self.mem.dsb_ishst(); // Zeroed entries must be visible before publishing the parent.
        self.mem.write(entry, pa | 3);
        self.mem.dsb_ishst();
        Ok(pa)
    }

    fn level2(&mut self, va: u64, create: bool) -> Result<Entry> {
        if va & (PAGE - 1) != 0 { return Err(HalError::UnalignedAddress); }
        let l2 = self.table((self.root(va)?, l1_index_16k(va)), create)?;
        Ok((l2, l2_index_16k(va)))
    }

    fn leaf(&mut self, va: u64, create: bool) -> Result<Entry> {
        let l2 = self.level2(va, create)?;
        Ok((self.table(l2, create)?, l3_index_16k(va)))
    }

    fn install(&mut self, entry: Entry, desc: u64) -> Result<()> {
        if desc_is_wx(desc) { return Err(HalError::InvalidArg); }
        let old = self.mem.read(entry);
        if old & DESC_VALID != 0 || old & 3 == DESC_TABLE_OR_PAGE { return Err(HalError::AlreadyMapped); }
        self.mem.write(entry, desc);
        Ok(())
    }

    fn publish(&mut self) { self.mem.dsb_ishst(); self.mem.isb(); }

    fn map_raw_desc_checked(&mut self, va: u64, desc: u64) -> Result<()> {
        if desc & 3 != 3 || desc_is_wx(desc) { return Err(HalError::InvalidArg); }
        let entry = self.leaf(va, true)?;
        self.install(entry, desc)?;
        self.publish();
        Ok(())
    }

    fn map_page(&mut self, va: u64, pa: u64, flags: PteFlags) -> Result<()> {
        self.map_page_owned(va, pa, flags, false)
    }

    fn map_page_owned(&mut self, va: u64, pa: u64, flags: PteFlags, owned: bool) -> Result<()> {
        if pa & (PAGE - 1) != 0 { return Err(HalError::UnalignedAddress); }
        if pa > DESC_16K_ADDR_MASK { return Err(HalError::InvalidArg); }
        let desc = l3_page_desc_16k(pa, flags) | if owned { DESC_SW_OWNED } else { 0 };
        self.map_raw_desc_checked(va, desc)
    }

    fn map_pages_owned(&mut self, base: u64, pages: &[(u64, bool)], flags: PteFlags) -> Result<()> {
        if base & (PAGE - 1) != 0 { return Err(HalError::UnalignedAddress); }
        for (i, &(pa, owned)) in pages.iter().enumerate() {
            let va = base + i as u64 * PAGE;
            if pa & (PAGE - 1) != 0 || pa > DESC_16K_ADDR_MASK {
                self.unmap_range_batched(base, i as u64 * PAGE, |_| {});
                return Err(if pa & (PAGE - 1) != 0 { HalError::UnalignedAddress } else { HalError::InvalidArg });
            }
            let desc = l3_page_desc_16k(pa, flags) | if owned { DESC_SW_OWNED } else { 0 };
            if desc_is_wx(desc) {
                self.unmap_range_batched(base, i as u64 * PAGE, |_| {});
                return Err(HalError::InvalidArg);
            }
            let mapped = self.leaf(va, true).and_then(|e| self.install(e, desc));
            if let Err(e) = mapped {
                self.unmap_range_batched(base, i as u64 * PAGE, |_| {});
                return Err(e);
            }
        }
        if !pages.is_empty() {
            self.publish();
        }
        Ok(())
    }

    /// Walk existing L3 tables only. A missing parent skips its entire 64 GiB or 32 MiB
    /// span. An inclusive last byte lets the final high-half page end at the address limit.
    fn walk_leaves(&mut self, base: u64, len: u64, mut visit: impl FnMut(&mut B, u64, Entry, u64)) {
        if len == 0 { return; }
        let last = base.saturating_add(len - 1);
        let mut va = base;
        while va <= last {
            let Ok(root) = self.root(va) else { break };
            let l1 = self.mem.read((root, l1_index_16k(va)));
            let span = if l1 & 3 != 3 {
                1 << 36
            } else {
                let l2 = self.mem.read((l1 & DESC_16K_ADDR_MASK, l2_index_16k(va)));
                if l2 & 3 == 3 {
                    let end = last.min(va | (BLOCK_SIZE_32M - 1));
                    for i in l3_index_16k(va)..=l3_index_16k(end) {
                        let entry = (l2 & DESC_16K_ADDR_MASK, i);
                        let old = self.mem.read(entry);
                        if old & DESC_TABLE_OR_PAGE != 0 {
                            visit(&mut self.mem, (va & !(BLOCK_SIZE_32M - 1)) + i as u64 * PAGE, entry, old);
                        }
                    }
                }
                BLOCK_SIZE_32M
            };
            let Some(next) = (va | (span - 1)).checked_add(1) else { break };
            va = next;
        }
    }

    fn unmap_range_batched(&mut self, base: u64, len: u64, mut on_owned: impl FnMut(u64)) {
        self.unmap_leaves(base, len, |_| true, |_, pa| on_owned(pa));
    }

    /// Unmaps the leaves `take` picks by their descriptor. `on_owned` gets the address and frame
    /// of each that owned its frame, once no translation of it is left.
    fn unmap_leaves(&mut self, base: u64, len: u64, take: impl Fn(u64) -> bool, mut on_owned: impl FnMut(u64, u64)) {
        if (base | len) & (PAGE - 1) != 0 { return; }
        let mut tlb = Invalidations::default();
        let mut frames = [(0u64, 0u64); 64];
        let mut count = 0;
        self.walk_leaves(base, len, |mem, va, entry, old| {
            if !take(old) { return; }
            mem.write(entry, 0);
            if old & DESC_VALID != 0 { tlb.push(va); }
            if old & DESC_SW_OWNED != 0 {
                frames[count] = (va, old & DESC_16K_ADDR_MASK);
                count += 1;
                if count == frames.len() {
                    tlb.flush(mem);
                    for &(va, pa) in &frames { on_owned(va, pa); }
                    count = 0;
                }
            }
        });
        tlb.flush(&mut self.mem);
        for &(va, pa) in &frames[..count] { on_owned(va, pa); }
    }

    /// Unmaps resident pages that own their frame: those not accessed since [`Self::age_range`],
    /// or `any`.
    fn evict_range(&mut self, base: u64, len: u64, any: bool, on_owned: impl FnMut(u64, u64)) {
        let owned = DESC_VALID | DESC_SW_OWNED;
        self.unmap_leaves(base, len, |d| d & owned == owned && (any || d & DESC_AF == 0), on_owned);
    }

    /// Clears the accessed flag of every resident page, so that its next access faults. Returns
    /// how many are resident, and how many of those were not accessed since the last call.
    fn age_range(&mut self, base: u64, len: u64) -> (u64, u64) {
        let mut tlb = Invalidations::default();
        let (mut resident, mut idle) = (0, 0);
        self.walk_leaves(base, len, |mem, va, entry, old| {
            if old & DESC_VALID == 0 { return; }
            resident += 1;
            if old & DESC_AF == 0 { idle += 1; return; }
            mem.write(entry, old & !DESC_AF);
            tlb.push(va);
        });
        tlb.flush(&mut self.mem);
        (resident, idle)
    }

    /// Sets the accessed flag again. No TLB holds an entry without it, so nothing is invalidated.
    fn mark_accessed(&mut self, base: u64, len: u64) {
        let mut set = false;
        self.walk_leaves(base, len, |mem, _, entry, old| {
            if old & (DESC_VALID | DESC_AF) == DESC_VALID {
                mem.write(entry, old | DESC_AF);
                set = true;
            }
        });
        if set { self.publish(); }
    }

    fn protect_range_batched(
        &mut self,
        base: u64,
        len: u64,
        flags: Option<PteFlags>,
        retain: bool,
        on_owned: impl FnMut(u64),
    ) -> Result<()> {
        if (base | len) & (PAGE - 1) != 0 { return Err(HalError::UnalignedAddress); }
        if len != 0 { base.checked_add(len - 1).ok_or(HalError::InvalidArg)?; }
        if flags.is_none() && !retain {
            self.unmap_range_batched(base, len, on_owned);
            return Ok(());
        }
        if flags.is_some_and(|f| desc_is_wx(l3_page_desc_16k(0, f))) {
            return Err(HalError::InvalidArg);
        }

        // Break every live translation while retaining the frame and ownership in the
        // invalid descriptor. The writer lock excludes other table edits across both passes.
        let mut tlb = Invalidations::default();
        self.walk_leaves(base, len, |mem, va, entry, old| {
            if old & DESC_VALID != 0 {
                mem.write(entry, old & !DESC_VALID);
                tlb.push(va);
            }
        });
        tlb.flush(&mut self.mem);
        if let Some(f) = flags {
            self.walk_leaves(base, len, |mem, _, entry, old| {
                let new = l3_page_desc_16k(old & DESC_16K_ADDR_MASK, f) | (old & DESC_SW_OWNED);
                mem.write(entry, new);
            });
            self.publish();
        }
        Ok(())
    }

    fn for_each_mapped_page(&self, base: u64, pages: usize, mut f: impl FnMut(u64, u64)) {
        for i in 0..pages {
            let va = base.wrapping_add(i as u64 * PAGE);
            if let Some((pa, _)) = self.translate(va) {
                f(va, pa & DESC_16K_ADDR_MASK);
            }
        }
    }

    fn clear_low_root(&mut self) {
        for i in 0..2048 {
            if self.mem.read((self.low, i)) != 0 {
                self.mem.write((self.low, i), 0);
            }
        }
        self.mem.dsb_ishst();
        self.mem.invalidate_all();
    }

    fn replace(&mut self, va: u64, flags: Option<PteFlags>, retain: bool) -> Result<u64> {
        let entry = self.leaf(va, false)?;
        let old = self.mem.read(entry);
        let valid = old & 3 == 3;
        let retained = old & 3 == DESC_TABLE_OR_PAGE;
        if !valid && !retained { return Err(HalError::NotMapped); }
        let pa = old & DESC_16K_ADDR_MASK;
        let new = match flags {
            Some(flags) => {
                let d = l3_page_desc_16k(pa, flags);
                if desc_is_wx(d) { return Err(HalError::InvalidArg); }
                Some(d | (old & DESC_SW_OWNED))
            }
            None if retain => Some(pa | DESC_TABLE_OR_PAGE | (old & DESC_SW_OWNED)),
            None => None,
        };
        if valid {
            self.mem.write(entry, if flags.is_none() && retain { new.unwrap() } else { 0 });
            self.mem.dsb_ishst();
            self.mem.invalidate(va);
        } else if flags.is_none() && !retain {
            self.mem.write(entry, 0);
        }
        if let Some(desc) = new.filter(|_| flags.is_some()) {
            self.mem.write(entry, desc);
            self.publish();
        }
        Ok(pa)
    }

    fn unmap_page(&mut self, va: u64) -> Result<u64> { self.replace(va, None, false) }
    fn set_flags(&mut self, va: u64, flags: PteFlags) -> Result<()> { self.replace(va, Some(flags), false).map(|_| ()) }
    #[cfg(test)]
    fn retain_none(&mut self, va: u64) -> Result<()> { self.replace(va, None, true).map(|_| ()) }

    fn translate(&self, va: u64) -> Option<(u64, u64)> {
        let l1 = self.mem.read((self.root(va).ok()?, l1_index_16k(va)));
        if l1 & 3 != 3 { return None; }
        let l2 = self.mem.read((l1 & DESC_16K_ADDR_MASK, l2_index_16k(va)));
        if l2 & DESC_VALID == 0 { return None; }
        if l2 & DESC_TABLE_OR_PAGE == 0 {
            return Some(((l2 & DESC_32M_ADDR_MASK) | (va & (BLOCK_SIZE_32M - 1)), l2));
        }
        let l3 = self.mem.read((l2 & DESC_16K_ADDR_MASK, l3_index_16k(va)));
        (l3 & 3 == 3).then_some(((l3 & DESC_16K_ADDR_MASK) | (va & (PAGE - 1)), l3))
    }

    /// First reserve all tables and check every destination entry. With the writer lock
    /// held, the publication pass then needs no allocations. An early-pool miss leaves
    /// only empty intermediate tables, which the next attempt can use.
    fn direct_span(&mut self, r: DtbMemRegion, publish: bool) -> core::result::Result<(), &'static str> {
        let end = r.base + r.size;
        let mut pa = r.base;
        while pa < end {
            let va = VA_HHDM_BASE + pa;
            let entry = self.level2(va, !publish).map_err(|_| "no direct-map L2")?;
            let stop = end.min((pa & !(BLOCK_SIZE_32M - 1)) + BLOCK_SIZE_32M);
            if stop - pa == BLOCK_SIZE_32M && self.mem.read(entry) & DESC_VALID == 0 {
                if publish {
                    self.install(entry, l2_block_desc_16k(pa, PteFlags::KernelRw)).map_err(|_| "direct block conflict")?;
                }
            } else {
                let table = self.table(entry, !publish).map_err(|_| "no direct-map L3")?;
                for frame in (pa..stop).step_by(PAGE_SIZE_16K) {
                    let page = (table, l3_index_16k(VA_HHDM_BASE + frame));
                    if self.mem.read(page) & DESC_VALID != 0 { return Err("direct page conflict"); }
                    if publish {
                        self.install(page, l3_page_desc_16k(frame, PteFlags::KernelRw)).map_err(|_| "direct page conflict")?;
                    }
                }
            }
            pa = stop;
        }
        Ok(())
    }

    fn map_direct_regions(&mut self, usable: &[DtbMemRegion]) -> core::result::Result<usize, &'static str> {
        if usable.len() > self.usable.len() || self.usable_len != 0 { return Err("invalid direct-map region list"); }
        let mut count = 0;
        let mut pages = 0;
        for r in usable {
            let lo = r.base.checked_next_multiple_of(PAGE).ok_or("RAM base overflow")?;
            let hi = r.base.checked_add(r.size).ok_or("RAM end overflow")? & !(PAGE - 1);
            if lo >= hi { continue; }
            if hi > APPLE_JIT_RX_BASE - VA_HHDM_BASE { return Err("RAM exceeds direct map"); }
            if self.usable[..count].iter().any(|r| r.base < hi && lo < r.base + r.size)
                || self.mmio_windows().any(|&(pa, end, _, _)| pa < hi && lo < end) {
                return Err("overlapping direct map");
            }
            self.usable[count] = DtbMemRegion { base: lo, size: hi - lo };
            count += 1;
            pages += ((hi - lo) / PAGE) as usize;
        }
        for publish in [false, true] {
            for i in 0..count { self.direct_span(self.usable[i], publish)?; }
        }
        self.mem.dsb_ishst();
        self.mem.invalidate_all();
        self.usable_len = count;
        Ok(pages)
    }

    fn mmio_windows(&self) -> impl Iterator<Item = &MmioWindow> {
        self.mmio[..self.mmio_count].iter().chain(&self.extra_mmio)
    }

    fn map_mmio_16k(&mut self, pa: u64, size: u64, flags: PteFlags) -> Option<u64> {
        if size == 0 || flags.executable() { return None; }
        let first = pa & !(PAGE - 1);
        let end = pa.checked_add(size)?.checked_next_multiple_of(PAGE)?;
        if end > 1 << 48 || self.usable[..self.usable_len].iter().any(|r| first < r.base + r.size && r.base < end) {
            return None;
        }
        for &(start, stop, attr, va) in self.mmio_windows() {
            if attr == flags && start <= first && end <= stop { return Some(va + (pa - start)); }
        }
        // The inline cache covers pre-heap boot. Reserve overflow metadata before mapping
        // anything so even failure under memory pressure cannot leave an untracked window.
        if self.mmio_count == self.mmio.len() { self.extra_mmio.try_reserve(1).ok()?; }
        let va = self.mmio_next_va;
        let next = va.checked_add(end - first + PAGE)?;
        if next > DEVICES + (1 << 36) { return None; }
        for off in (0..end - first).step_by(PAGE_SIZE_16K) {
            if self.map_page(va + off, first + off, flags).is_err() {
                for mapped in (0..off).step_by(PAGE_SIZE_16K) { self.unmap_page(va + mapped).ok()?; }
                return None;
            }
        }
        self.mmio_next_va = next;
        if self.mmio_count < self.mmio.len() {
            self.mmio[self.mmio_count] = (first, end, flags, va);
            self.mmio_count += 1;
        } else {
            self.extra_mmio.push((first, end, flags, va));
        }
        Some(va + (pa - first))
    }

    fn alloc_jit_rx_rw(&mut self, pages: usize) -> Result<JitSlab> {
        if pages == 0 { return Err(HalError::InvalidArg); }
        let next = (pages as u64).checked_add(1).and_then(|n| n.checked_mul(PAGE))
            .and_then(|n| self.jit_offset.checked_add(n)).filter(|n| *n <= APPLE_JIT_WINDOW_SIZE).ok_or(HalError::OutOfMemory)?;
        let mut slab = JitSlab { rx_va: APPLE_JIT_RX_BASE + self.jit_offset, rw_va: APPLE_JIT_RW_BASE + self.jit_offset, pages: 0 };
        while slab.pages < pages {
            let off = slab.pages as u64 * PAGE;
            let result = self.mem.alloc_zeroed_frame().and_then(|pa| {
                if let Err(e) = self.map_page(slab.rx_va + off, pa, PteFlags::JitRx) {
                    self.mem.free_frame(pa);
                    return Err(e);
                }
                if let Err(e) = self.map_page(slab.rw_va + off, pa, PteFlags::JitRw) {
                    self.unmap_page(slab.rx_va + off)?;
                    self.mem.free_frame(pa);
                    return Err(e);
                }
                Ok(())
            });
            if let Err(e) = result { self.free_jit_rx_rw(slab); return Err(e); }
            slab.pages += 1;
        }
        self.jit_offset = next;
        Ok(slab)
    }

    fn free_jit_rx_rw(&mut self, slab: JitSlab) {
        for i in 0..slab.pages {
            let off = i as u64 * PAGE;
            let pa = self.unmap_page(slab.rx_va + off).expect("live JIT RX alias");
            let alias = self.unmap_page(slab.rw_va + off).expect("live JIT RW alias");
            assert_eq!(pa, alias);
            self.mem.free_frame(pa);
        }
        let offset = slab.rx_va - APPLE_JIT_RX_BASE;
        if offset + (slab.pages as u64 + 1) * PAGE == self.jit_offset {
            self.jit_offset = offset;
        }
    }

    fn ensure_ttbr0_exec_page(&mut self, pa: u64) -> Result<()> {
        if pa == 0 || pa & (PAGE - 1) != 0 || !va_is_low_47(pa) { return Err(HalError::InvalidArg); }
        match self.translate(pa) {
            Some((mapped, desc)) if mapped == pa && !desc_is_wx(desc) && desc & DESC_PXN == 0 => Ok(()),
            Some(_) => Err(HalError::AlreadyMapped),
            None => self.map_ttbr0_trampoline(pa),
        }
    }

    fn map_ttbr0_trampoline(&mut self, pa: u64) -> Result<()> {
        if pa == 0 || pa & (PAGE - 1) != 0 || !va_is_low_47(pa) { return Err(HalError::InvalidArg); }
        self.map_page(pa, pa, PteFlags::KernelRx)
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub(super) use hardware::*;
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub(super) const PAGE_16K_ORDER: usize = (PAGE_SIZE_16K / super::mm_heap::PAGE).trailing_zeros() as usize;

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
mod hardware {
    use super::*;
    use super::super::{mm_heap, Arm64, RacyCell};
    use core::arch::asm;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use makepad_os_core::sync::IrqSpinLock;

    const _: () = assert!(mm_heap::PAGE.is_power_of_two() && PAGE_SIZE_16K >= mm_heap::PAGE
        && (mm_heap::PAGE << PAGE_16K_ORDER) == PAGE_SIZE_16K);

    #[repr(C, align(16384))]
    #[derive(Copy, Clone)]
    pub(crate) struct Table([u64; 2048]);
    const ZERO: Table = Table([0; 2048]);

    #[repr(C, align(16384))]
    pub(crate) struct BootTables {
        pub(crate) identity: Table,
        pub(crate) switch: Table,
        pub(crate) high: Table,
        pub(crate) kernel_l2: Table,
        pub(crate) kernel_pages: Table,
        pub(crate) fdt_pages: Table,
        pub(crate) devices: Table,
    }
    pub(crate) static TABLES: RacyCell<BootTables> = RacyCell::new(BootTables {
        identity: ZERO, switch: ZERO, high: ZERO, kernel_l2: ZERO, kernel_pages: ZERO, fdt_pages: ZERO, devices: ZERO,
    });
    static EARLY_POOL: RacyCell<[Table; 32]> = RacyCell::new([ZERO; 32]);
    static EARLY_NEXT: AtomicUsize = AtomicUsize::new(0);
    // Lock-free mirror of `LOCK.mem.heap_ready` so `uart8250::try_drain` and `uart8250::fatal`
    // never contend on or self-deadlock against `LOCK` across SMP cores.
    static HEAP_READY: AtomicBool = AtomicBool::new(false);

    struct AppleBacking { kernel: DtbMemRegion, fdt: DtbMemRegion, heap_ready: bool }
    type AppleMmu = Tables16k<AppleBacking>;
    // Boot publishes the assembly-built roots here. Heap allocations nest BUDDY inside LOCK.
    static LOCK: IrqSpinLock<AppleMmu, Arm64> = IrqSpinLock::new(Tables16k::new(
        AppleBacking { kernel: EMPTY, fdt: EMPTY, heap_ready: false }, 0, 0));

    impl AppleBacking {
        fn table_ptr(&self, pa: u64) -> *mut u64 {
            let va = if pa >= self.kernel.base && pa - self.kernel.base < self.kernel.size {
                KERNEL + (pa - self.kernel.base)
            } else { VA_HHDM_BASE + pa };
            va as *mut u64
        }
    }
    impl TableBacking for AppleBacking {
        fn read(&self, (pa, idx): Entry) -> u64 { unsafe { self.table_ptr(pa).add(idx).read_volatile() } }
        fn write(&mut self, (pa, idx): Entry, desc: u64) { unsafe { self.table_ptr(pa).add(idx).write_volatile(desc) }; }
        fn alloc_table(&mut self) -> Result<u64> {
            if self.heap_ready { return self.alloc_zeroed_frame(); }
            // The MMU lock serializes all pool allocations.
            let idx = EARLY_NEXT.load(Ordering::Relaxed);
            if idx >= 32 { return Err(HalError::OutOfMemory); }
            EARLY_NEXT.store(idx + 1, Ordering::Relaxed);
            // Each BSS table was cleared by entry. It is issued only once.
            let va = unsafe { EARLY_POOL.get().cast::<Table>().add(idx) } as u64;
            Ok(self.kernel.base + (va - KERNEL))
        }
        fn alloc_zeroed_frame(&mut self) -> Result<u64> {
            let pa = mm_heap::alloc_frames(PAGE_16K_ORDER).ok_or(HalError::OutOfMemory)?;
            unsafe { core::ptr::write_bytes((VA_HHDM_BASE + pa) as *mut u8, 0, PAGE_SIZE_16K) };
            Ok(pa)
        }
        fn free_frame(&mut self, pa: u64) { mm_heap::free_frames(pa, PAGE_16K_ORDER); }
        fn dsb_ishst(&mut self) { unsafe { asm!("dsb ishst", options(nostack)) }; }
        fn invalidate(&mut self, va: u64) {
            unsafe { asm!("tlbi vaae1is, {}", "dsb ish", "isb", in(reg) (va >> 12) & 0xfff_ffff_ffff, options(nostack)) };
        }
        fn invalidate_all(&mut self) { unsafe { asm!("tlbi vmalle1is", "dsb ish", "isb", options(nostack)) }; }
        fn isb(&mut self) { unsafe { asm!("isb", options(nostack)) }; }
    }

    pub fn init(kernel_pa: u64, kernel_len: u64, fdt_pa: u64, fdt_len: u64) {
        let mut mmu = LOCK.lock();
        mmu.mem.kernel = DtbMemRegion { base: kernel_pa, size: kernel_len };
        mmu.mem.fdt = DtbMemRegion { base: fdt_pa, size: fdt_len };
        mmu.low = kernel_pa + (TABLES.get() as u64 - KERNEL);
        mmu.high = mmu.low + core::mem::offset_of!(BootTables, high) as u64;
    }
    pub fn kernel_pa() -> u64 { LOCK.lock().mem.kernel.base }
    pub fn kernel_image_len() -> u64 { LOCK.lock().mem.kernel.size }
    pub fn fdt_region() -> DtbMemRegion { LOCK.lock().mem.fdt }
    pub fn fdt_va() -> u64 { FDT + (fdt_region().base & (PAGE - 1)) }
    pub fn mark_heap_ready() {
        LOCK.lock().mem.heap_ready = true;
        HEAP_READY.store(true, Ordering::Release);
    }
    pub fn is_ready() -> bool { HEAP_READY.load(Ordering::Acquire) }
    pub fn map_direct_regions(usable: &[DtbMemRegion]) -> core::result::Result<usize, &'static str> {
        LOCK.lock().map_direct_regions(usable)
    }
    pub fn prepare_copy_tables(plan: &mut makepad_os_core::paging::copy_tables::Plan, base: u64, end: u64) -> Result<()> {
        LOCK.lock().prepare_copy_tables(plan, base, end)
    }

    pub fn publish_copy_pages(base: u64, frames: &[u64], flags: Option<PteFlags>) {
        LOCK.lock().publish_copy_pages(base, frames, flags);
    }
    pub fn map_page(va: u64, pa: u64, flags: PteFlags) -> Result<()> { LOCK.lock().map_page(va, pa, flags) }
    pub fn map_page_owned(va: u64, pa: u64, flags: PteFlags, owned: bool) -> Result<()> { LOCK.lock().map_page_owned(va, pa, flags, owned) }
    pub fn map_pages_owned(base: u64, pages: &[(u64, bool)], flags: PteFlags) -> Result<()> { LOCK.lock().map_pages_owned(base, pages, flags) }
    pub fn unmap_page(va: u64) -> Result<u64> { LOCK.lock().unmap_page(va) }
    pub fn unmap_range_batched(base: u64, len: u64, on_owned: impl FnMut(u64)) { LOCK.lock().unmap_range_batched(base, len, on_owned); }
    pub fn evict_range(base: u64, len: u64, any: bool, on_owned: impl FnMut(u64, u64)) { LOCK.lock().evict_range(base, len, any, on_owned); }
    pub fn age_range(base: u64, len: u64) -> (u64, u64) { LOCK.lock().age_range(base, len) }
    pub fn mark_accessed(base: u64, len: u64) { LOCK.lock().mark_accessed(base, len); }
    pub fn protect_range_batched(base: u64, len: u64, flags: Option<PteFlags>, retain: bool, on_owned: impl FnMut(u64)) -> Result<()> {
        LOCK.lock().protect_range_batched(base, len, flags, retain, on_owned)
    }
    pub fn for_each_mapped_page(base: u64, pages: usize, f: impl FnMut(u64, u64)) { LOCK.lock().for_each_mapped_page(base, pages, f); }
    pub fn clear_boot_identity() { LOCK.lock().clear_low_root(); }
    pub fn enable_ttbr0() {
        // SAFETY: clears TCR_EL1.EPD0 (bit 7) after clearing the early boot identity map so
        // lower-half 47-bit 16 KiB translations (VA_JIT_HOST_BASE..VA_MMAP_END) walk TTBR0_EL1.
        unsafe {
            asm!(
                "mrs x9, tcr_el1",
                "bic x9, x9, #0x80",
                "msr tcr_el1, x9",
                "isb",
                "tlbi vmalle1is",
                "dsb ish",
                "isb",
                out("x9") _,
                options(nostack),
            );
        }
    }
    pub fn set_flags(va: u64, flags: PteFlags) -> Result<()> { LOCK.lock().set_flags(va, flags) }
    pub fn translate(va: u64) -> Option<(u64, u64)> { LOCK.lock().translate(va) }
    pub fn map_mmio_16k(pa: u64, size: u64, flags: PteFlags) -> Option<u64> { LOCK.lock().map_mmio_16k(pa, size, flags) }
    pub fn alloc_jit_rx_rw(pages: usize) -> Result<JitSlab> { LOCK.lock().alloc_jit_rx_rw(pages) }
    pub fn free_jit_rx_rw(slab: JitSlab) { LOCK.lock().free_jit_rx_rw(slab); }
    pub fn ensure_ttbr0_exec_page(pa: u64) -> Result<()> { LOCK.lock().ensure_ttbr0_exec_page(pa) }
    pub fn map_ttbr0_trampoline(pa: u64) -> Result<()> { LOCK.lock().map_ttbr0_trampoline(pa) }
    pub fn verify_wx_rejected() -> bool {
        LOCK.lock().map_raw_desc_checked(APPLE_JIT_RX_BASE, 3) == Err(HalError::InvalidArg)
    }

    /// Cleans every active `TTBR0` and `TTBR1` translation table page (both static `TABLES` /
    /// `EARLY_POOL` and heap-allocated L2/L3 tables) to PoC before releasing secondary cores.
    pub fn clean_boot_tables_for_smp() {
        let mmu = LOCK.lock();
        let clean_table = |pa: u64| {
            let va = mmu.mem.table_ptr(pa) as u64;
            super::super::apple_boot::apple_hw::dcache_clean_range(va, PAGE_SIZE_16K);
        };
        let entries = makepad_os_apple_core::apple_silicon::ENTRIES_PER_16K_TABLE;
        for root in [mmu.low, mmu.high] {
            if root == 0 {
                continue;
            }
            clean_table(root);
            for i1 in 0..entries {
                let d1 = mmu.mem.read((root, i1));
                if d1 & 3 != 3 {
                    continue;
                }
                let l2 = d1 & DESC_16K_ADDR_MASK;
                clean_table(l2);
                for i2 in 0..entries {
                    let d2 = mmu.mem.read((l2, i2));
                    if d2 & 3 != 3 {
                        continue;
                    }
                    let l3 = d2 & DESC_16K_ADDR_MASK;
                    clean_table(l3);
                }
            }
        }
    }

    pub fn sync_jit_icache(rx_va: u64, rw_va: u64, len: usize) {
        if len == 0 { return; }
        let (Some(r_end), Some(w_end)) = (rx_va.checked_add(len as u64), rw_va.checked_add(len as u64)) else { return };
        unsafe {
            let ctr: u64;
            asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
            let (d, i) = (4u64 << ((ctr >> 16) & 15), 4u64 << (ctr & 15));
            for p in ((rw_va & !(d - 1))..w_end).step_by(d as usize) { asm!("dc cvau, {}", in(reg) p, options(nostack)); }
            asm!("dsb ish", options(nostack));
            for p in ((rx_va & !(i - 1))..r_end).step_by(i as usize) { asm!("ic ivau, {}", in(reg) p, options(nostack)); }
            asm!("dsb ish", "isb", options(nostack));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::DESC_AP_RO;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Debug, PartialEq)]
    enum Event { Write(Entry, u64), StoreBarrier, Invalidate(u64), InvalidateAll, Isb }
    #[derive(Default)]
    struct Mock {
        entries: BTreeMap<Entry, u64>,
        events: Vec<Event>,
        frames: BTreeSet<u64>,
        next: u64,
        fail_frame: Option<usize>,
        fail_table_at: Option<u64>,
    }
    impl TableBacking for Mock {
        fn read(&self, e: Entry) -> u64 { self.entries.get(&e).copied().unwrap_or(0) }
        fn write(&mut self, e: Entry, d: u64) { self.events.push(Event::Write(e, d)); self.entries.insert(e, d); }
        fn alloc_table(&mut self) -> Result<u64> {
            if Some(self.next) == self.fail_table_at { return Err(HalError::OutOfMemory); }
            self.next += PAGE;
            Ok(self.next)
        }
        fn alloc_zeroed_frame(&mut self) -> Result<u64> {
            if self.fail_frame == Some(self.frames.len()) { return Err(HalError::OutOfMemory); }
            let pa = self.alloc_table()?;
            assert!(self.frames.insert(pa));
            Ok(pa)
        }
        fn free_frame(&mut self, pa: u64) { assert!(self.frames.remove(&pa)); }
        fn dsb_ishst(&mut self) { self.events.push(Event::StoreBarrier); }
        fn invalidate(&mut self, va: u64) { self.events.push(Event::Invalidate(va)); }
        fn invalidate_all(&mut self) { self.events.push(Event::InvalidateAll); }
        fn isb(&mut self) { self.events.push(Event::Isb); }
    }

    #[test]
    fn m2_apple_mmu_ensure_ttbr0_exec_page_reuses_32m_block_and_maps_16k() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let entry = m.level2(PAGE, true).unwrap();
        m.mem.write(entry, l2_block_desc_16k(0, PteFlags::KernelRx));
        m.mem.events.clear();
        assert_eq!(m.ensure_ttbr0_exec_page(PAGE), Ok(()));
        assert!(m.mem.events.is_empty());
        assert_eq!(m.ensure_ttbr0_exec_page(BLOCK_SIZE_32M), Ok(()));
        assert_eq!(m.translate(BLOCK_SIZE_32M), Some((BLOCK_SIZE_32M, l3_page_desc_16k(BLOCK_SIZE_32M, PteFlags::KernelRx))));
        let rw = BLOCK_SIZE_32M + PAGE;
        m.map_page(rw, rw, PteFlags::KernelRw).unwrap();
        assert_eq!(m.ensure_ttbr0_exec_page(rw), Err(HalError::AlreadyMapped));
        for pa in [0, PAGE + 1, KERNEL] { assert_eq!(m.ensure_ttbr0_exec_page(pa), Err(HalError::InvalidArg)); }
    }

    #[test]
    fn direct_map_preserves_firmware_holes_inside_a_block() {
        let args = 0x100_03a6_0000;
        let top = args + 4 * PAGE;
        let next = 0x100_0400_0000;
        let inbox = args + PAGE + 0x228;
        let build = |first| {
            let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
            m.map_direct_regions(&[
                DtbMemRegion { base: args - PAGE, size: PAGE },
                DtbMemRegion { base: first, size: next + BLOCK_SIZE_32M - first },
            ]).unwrap();
            m
        };
        let old = build(args + PAGE);
        assert_eq!(old.translate(VA_HHDM_BASE + inbox),
            Some((inbox, l3_page_desc_16k(args + PAGE, PteFlags::KernelRw))));
        let protected = build(top);
        for pa in (args..top).step_by(PAGE_SIZE_16K) {
            assert_eq!(protected.translate(VA_HHDM_BASE + pa), None);
        }
        assert_eq!(protected.translate(VA_HHDM_BASE + inbox), None);
        for pa in [args - PAGE, top] {
            assert_eq!(protected.translate(VA_HHDM_BASE + pa), Some((pa, l3_page_desc_16k(pa, PteFlags::KernelRw))));
        }
        assert_eq!(protected.translate(VA_HHDM_BASE + next), Some((next, l2_block_desc_16k(next, PteFlags::KernelRw))));
    }

    #[test]
    fn copy_table_oom_leaves_fixed_mapping_intact() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        // Crossing an L1 boundary needs both an L2 and an L3 table on the right.
        let base = (1 << 36) - PAGE;
        let old = 1 << 40;
        m.map_page(base, old, PteFlags::KernelRo).unwrap();
        let original = m.mem.entries.clone();
        let mut plan = makepad_os_core::paging::copy_tables::Plan::new(2 * PAGE, PAGE).unwrap();
        m.mem.fail_frame = Some(1);
        assert_eq!(m.prepare_copy_tables(&mut plan, base, base + 2 * PAGE), Err(HalError::OutOfMemory));
        assert_eq!(m.mem.entries, original);
        assert!(m.mem.frames.is_empty());
        m.mem.fail_frame = None;
        m.prepare_copy_tables(&mut plan, base, base + 2 * PAGE).unwrap();
        assert_eq!(m.unmap_page(base), Ok(old));
        let fresh = [old + PAGE, old + 2 * PAGE];
        m.mem.events.clear();
        m.publish_copy_pages(base, &fresh, None);
        for (i, pa) in fresh.into_iter().enumerate() {
            let va = base + i as u64 * PAGE;
            let leaf = m.leaf(va, false).unwrap();
            assert!(m.mem.events.contains(&Event::Write(leaf, pa | DESC_SW_OWNED | DESC_TABLE_OR_PAGE)));
            assert!(!m.mem.events.iter().any(|e| matches!(e, Event::Write(at, d) if *at == leaf && d & DESC_VALID != 0)));
            assert_eq!(m.translate(va), None);
            m.set_flags(va, PteFlags::KernelRo).unwrap();
            assert_eq!(m.translate(va).unwrap().0, pa);
            assert_eq!(m.unmap_page(va), Ok(pa));
        }
    }

    #[test]
    fn m1_apple_mmu_16k_map_unmap_wx_rejection_and_jit_alias() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let pa = 1 << 40;
        m.map_page(KERNEL, pa, PteFlags::KernelRw).unwrap();
        assert_eq!(m.translate(KERNEL + 135).unwrap().0, pa + 135);
        let leaf = m.leaf(KERNEL, false).unwrap();
        m.mem.events.clear();
        m.set_flags(KERNEL, PteFlags::KernelRo).unwrap();
        let ro = l3_page_desc_16k(pa, PteFlags::KernelRo);
        assert_eq!(m.mem.events, [Event::Write(leaf, 0), Event::StoreBarrier, Event::Invalidate(KERNEL),
            Event::Write(leaf, ro), Event::StoreBarrier, Event::Isb]);
        // PROT_NONE retention keeps the physical frame inaccessible until restored or unmapped.
        m.retain_none(KERNEL).unwrap();
        assert_eq!(m.translate(KERNEL), None);
        assert_eq!(m.map_page(KERNEL, pa, PteFlags::KernelRw), Err(HalError::AlreadyMapped));
        m.set_flags(KERNEL, PteFlags::KernelRo).unwrap();
        assert_eq!(m.translate(KERNEL + 135).unwrap().0, pa + 135);
        m.retain_none(KERNEL).unwrap();
        assert_eq!(m.unmap_page(KERNEL), Ok(pa));
        assert_eq!(m.translate(KERNEL), None);
        m.mem.events.clear();
        assert_eq!(m.map_raw_desc_checked(FDT, pa | 3), Err(HalError::InvalidArg));
        assert_eq!(m.map_page(1 << 47, pa, PteFlags::KernelRo), Err(HalError::InvalidArg));
        assert!(m.mem.events.is_empty());
        m.mem.write((m.low, 0), 1);
        assert!(m.map_ttbr0_trampoline(PAGE).is_err());
        assert_eq!(m.translate(PAGE), None);
        m.mem.write((m.low, 0), 0);
        let l2 = m.level2(PAGE, true).unwrap();
        m.mem.write(l2, l2_block_desc_16k(0, PteFlags::KernelRx));
        assert_eq!(m.map_ttbr0_trampoline(PAGE), Err(HalError::AlreadyMapped));
        m.map_ttbr0_trampoline(BLOCK_SIZE_32M).unwrap();
        assert_eq!(m.translate(BLOCK_SIZE_32M).unwrap().0, BLOCK_SIZE_32M);
        let mem = [DtbMemRegion { base: pa + 8, size: 2 * PAGE - 8 },
            DtbMemRegion { base: pa + 3 * PAGE, size: 2 * BLOCK_SIZE_32M - 3 * PAGE },
            DtbMemRegion { base: pa + (1 << 36), size: PAGE }];
        // The last bank needs another L2. A failed reservation publishes no RAM leaves.
        m.mem.fail_table_at = Some(m.mem.next + 2 * PAGE);
        assert!(m.map_direct_regions(&mem).is_err());
        assert_eq!(m.translate(VA_HHDM_BASE + pa + PAGE), None);
        m.mem.fail_table_at = None;
        assert_eq!(m.map_direct_regions(&mem), Ok(2 * 2048 - 1));
        assert_eq!(m.translate(VA_HHDM_BASE + pa + (1 << 36)).unwrap().0, pa + (1 << 36));
        for off in [PAGE, 3 * PAGE, BLOCK_SIZE_32M + 555] {
            assert_eq!(m.translate(VA_HHDM_BASE + pa + off).unwrap().0, pa + off);
        }
        for off in [0, 2 * PAGE] { assert!(m.translate(VA_HHDM_BASE + pa + off).is_none()); }
        let mut empty = Tables16k::new(Mock::default(), PAGE, 2 * PAGE);
        assert!(empty.map_direct_regions(&[DtbMemRegion { base: APPLE_JIT_RX_BASE - VA_HHDM_BASE, size: PAGE }]).is_err());
        let dev = PteFlags::DeviceMmio;
        assert_eq!(m.map_mmio_16k(pa + PAGE - 1, 2, dev), None);
        assert_eq!(m.map_mmio_16k(8, 8, PteFlags::KernelRx), None);
        for (start, size) in [(0, 0), ((1 << 48) - 1, 2), (u64::MAX - 7, 8)] {
            assert_eq!(m.map_mmio_16k(start, size, dev), None);
        }
        let io = m.map_mmio_16k(0x8004, PAGE, dev).unwrap();
        assert_eq!(m.map_mmio_16k(0xc000, 4, dev), Some(io + 0x3ffc));
        assert_eq!(m.translate(io + PAGE - 1).unwrap().0, 0x8004 + PAGE - 1);
        assert_eq!(m.translate(DEVICES + 2 * PAGE), None);
        m.mem.fail_frame = Some(1);
        assert!(matches!(m.alloc_jit_rx_rw(2), Err(HalError::OutOfMemory)));
        assert!(m.mem.frames.is_empty() && m.translate(APPLE_JIT_RW_BASE).is_none() && m.translate(APPLE_JIT_RX_BASE).is_none());
        m.mem.fail_frame = None;
        // A conflict on the second writer occurs after the second reader was installed.
        m.map_page(APPLE_JIT_RW_BASE + PAGE, pa, PteFlags::KernelRo).unwrap();
        assert!(matches!(m.alloc_jit_rx_rw(2), Err(HalError::AlreadyMapped)));
        assert!(m.mem.frames.is_empty());
        for va in [APPLE_JIT_RX_BASE, APPLE_JIT_RX_BASE + PAGE, APPLE_JIT_RW_BASE] {
            assert!(m.translate(va).is_none());
        }
        assert_eq!(m.unmap_page(APPLE_JIT_RW_BASE + PAGE), Ok(pa));
        let s = m.alloc_jit_rx_rw(2).unwrap();
        for off in [0, PAGE] {
            let (rx, rd) = m.translate(s.rx_va + off).unwrap();
            let (rw, wd) = m.translate(s.rw_va + off).unwrap();
            assert_eq!((rx, rd & (DESC_PXN | DESC_AP_RO), wd & (DESC_PXN | DESC_AP_RO)), (rw, DESC_AP_RO, DESC_PXN));
        }
        assert_eq!((s.rx_va(), s.rw_va()), (APPLE_JIT_RX_BASE, APPLE_JIT_RW_BASE));
        assert_eq!(m.translate(s.rx_va + 2 * PAGE), None);
        m.free_jit_rx_rw(s);
        assert!(m.mem.frames.is_empty() && m.translate(APPLE_JIT_RX_BASE).is_none() && m.translate(APPLE_JIT_RW_BASE).is_none());
        m.clear_low_root();
        assert_eq!(m.translate(BLOCK_SIZE_32M), None);
        assert_eq!(m.translate(VA_HHDM_BASE + pa + PAGE).unwrap().0, pa + PAGE);
    }

    #[test]
    fn apple_mmu_bbm_no_transient_zero_and_wrap_test() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let last = u64::MAX - PAGE + 1;
        let a = last - (1 << 31) + PAGE;
        let b = last;
        let pa = 1 << 40;
        m.map_page_owned(a, pa, PteFlags::JitRw, true).unwrap();
        m.map_page(b, pa + PAGE, PteFlags::JitRw).unwrap();
        let ea = m.leaf(a, false).unwrap();
        let eb = m.leaf(b, false).unwrap();
        let da = m.mem.read(ea);
        let db = m.mem.read(eb);
        m.mem.events.clear();
        m.protect_range_batched(a, 1 << 31, Some(PteFlags::JitRx), false, |_| panic!()).unwrap();
        assert_eq!(m.mem.events, [
            Event::Write(ea, da & !DESC_VALID), Event::Write(eb, db & !DESC_VALID),
            Event::StoreBarrier, Event::Invalidate(a), Event::Invalidate(b),
            Event::Write(ea, l3_page_desc_16k(pa, PteFlags::JitRx) | DESC_SW_OWNED),
            Event::Write(eb, l3_page_desc_16k(pa + PAGE, PteFlags::JitRx)),
            Event::StoreBarrier, Event::Isb,
        ]);
        m.map_page(0, pa + PAGE * 2, PteFlags::KernelRo).unwrap();
        m.mem.events.clear();
        let mut freed = Vec::new();
        m.unmap_range_batched(a, (1 << 31) + PAGE, |frame| freed.push(frame));
        assert_eq!(freed, [pa]);
        assert_eq!(m.mem.events, [Event::Write(ea, 0), Event::Write(eb, 0),
            Event::StoreBarrier, Event::Invalidate(a), Event::Invalidate(b)]);
        assert_eq!(m.translate(0).unwrap().0, pa + PAGE * 2);
    }

    #[test]
    fn eviction_takes_owned_pages_not_accessed_since_they_were_aged() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let (base, pa) = (0x4000_0000u64, 1u64 << 40);
        for i in 0..4 { m.map_page_owned(base + i * PAGE, pa + i * PAGE, PteFlags::KernelRo, i != 3).unwrap(); }
        let mut gone = Vec::new();
        m.evict_range(base, 8 * PAGE, false, |va, pa| gone.push((va, pa)));
        assert!(gone.is_empty(), "every page was accessed when it was mapped");
        m.mem.events.clear();
        assert_eq!(m.age_range(base, 8 * PAGE), (4, 0));
        assert_eq!(m.mem.events.iter().filter(|e| matches!(e, Event::Invalidate(_))).count(), 4, "a cached entry would hide an access");
        m.mem.events.clear();
        assert_eq!(m.age_range(base, 8 * PAGE), (4, 4));
        assert!(m.mem.events.is_empty());
        let leaf = m.leaf(base + PAGE, false).unwrap();
        m.mark_accessed(base + PAGE, PAGE);
        let young = l3_page_desc_16k(pa + PAGE, PteFlags::KernelRo) | DESC_SW_OWNED;
        assert_eq!(m.mem.events, [Event::Write(leaf, young), Event::StoreBarrier, Event::Isb]);
        assert_eq!(m.translate(base).unwrap().0, pa, "an aged page still translates");
        m.evict_range(base, 8 * PAGE, false, |va, pa| gone.push((va, pa)));
        assert_eq!(gone, [(base, pa), (base + 2 * PAGE, pa + 2 * PAGE)], "a borrowed frame stays");
        assert_eq!(m.translate(base), None);
        m.map_page_owned(base, pa, PteFlags::KernelRo, true).unwrap();
        gone.clear();
        m.evict_range(base, 8 * PAGE, true, |va, _| gone.push((va, 0)));
        assert_eq!(gone, [(base, 0), (base + PAGE, 0)]);
        // A page behind PROT_NONE keeps its frame and is neither aged nor evicted.
        m.map_page_owned(base, pa, PteFlags::KernelRo, true).unwrap();
        m.retain_none(base).unwrap();
        assert_eq!(m.age_range(base, PAGE), (0, 0));
        m.mark_accessed(base, PAGE);
        m.evict_range(base, PAGE, true, |_, _| panic!("retained"));
        assert_eq!(m.unmap_page(base), Ok(pa));
    }

    #[test]
    fn mmio_reuses_windows_after_inline_cache_fills() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        for i in 1..=80 { m.map_mmio_16k(i * PAGE, PAGE, PteFlags::DeviceMmio).unwrap(); }
        let end = m.mmio_next_va;
        m.mem.events.clear();
        for i in 1..=80 {
            let va = m.map_mmio_16k(i * PAGE + 8, 4, PteFlags::DeviceMmio).unwrap();
            assert_eq!(m.translate(va).unwrap().0, i * PAGE + 8);
        }
        assert_eq!(m.mmio_next_va, end);
        assert!(m.mem.events.is_empty());
    }

    #[test]
    fn apple_mmu_16k_batched_owned_unmap_protect_and_walk() {
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let base_rx = 0x4000_0000u64;
        let base_rw = base_rx + 0x1000_0000;
        let pa0 = 0x8_0000_0000u64;
        let pa1 = pa0 + PAGE;
        // Write alias owns pa0/pa1; RX code view borrows them (owned = false).
        m.map_pages_owned(base_rw, &[(pa0, true), (pa1, true)], PteFlags::JitRw).unwrap();
        m.map_pages_owned(base_rx, &[(pa0, false), (pa1, false)], PteFlags::JitRx).unwrap();
        let mut walked = Vec::new();
        m.for_each_mapped_page(base_rw, 2, |va, pa| walked.push((va, pa)));
        assert_eq!(walked, [(base_rw, pa0), (base_rw + PAGE, pa1)]);
        // Protecting RX -> RO -> NONE (unmapped, not retained) must never free borrowed frames.
        let mut freed = Vec::new();
        m.protect_range_batched(base_rx, 2 * PAGE, Some(PteFlags::KernelRo), false, |pa| freed.push(pa)).unwrap();
        assert!(freed.is_empty());
        assert_eq!(m.translate(base_rx).unwrap().0, pa0);
        m.protect_range_batched(base_rx, 2 * PAGE, None, false, |pa| freed.push(pa)).unwrap();
        assert!(freed.is_empty());
        assert_eq!(m.translate(base_rx), None);
        // Unmapping the owning write alias frees both frames exactly once.
        m.unmap_range_batched(base_rw, 2 * PAGE, |pa| freed.push(pa));
        assert_eq!(freed, [pa0, pa1]);
        assert_eq!(m.translate(base_rw), None);
    }

    /// An allocator's run past 64 MB, 14 MB into an L3 table so it spans four of them: its 2 MB
    /// chunks are decommitted (discard, then PROT_NONE), one while its pages are still retained
    /// under PROT_NONE, then the whole run is made writable again. Every frame is freed once, and
    /// a demand fault maps every chunk edge again, with no stale entry left behind.
    #[test]
    fn apple_mmu_16k_decommit_and_recommit_across_l3_tables() {
        const CHUNK: u64 = 2 << 20;
        let mut m = Tables16k::new(Mock { next: PAGE * 2, ..Mock::default() }, PAGE, PAGE * 2);
        let base = 0x5000_0000_0000u64 + 134 * BLOCK_SIZE_32M + 14 * (1 << 20);
        let len = 36 * CHUNK;
        let edges = || (0..len / CHUNK).flat_map(move |c| [base + c * CHUNK, base + (c + 1) * CHUNK - PAGE]);
        let mut next_pa = 1u64 << 40;
        let mut frame = || { next_pa += PAGE; next_pa };
        let mut mapped = BTreeSet::new();
        for va in edges() {
            let pa = frame();
            m.map_page_owned(va, pa, PteFlags::JitRw, true).unwrap();
            mapped.insert(pa);
        }
        let mut freed = Vec::new();
        let held = base + 5 * CHUNK;
        m.protect_range_batched(held, CHUNK, None, true, |pa| freed.push(pa)).unwrap();
        assert_eq!(m.translate(held), None);
        for c in 0..len / CHUNK {
            let chunk = base + c * CHUNK;
            m.unmap_range_batched(chunk, CHUNK, |pa| freed.push(pa));
            m.protect_range_batched(chunk, CHUNK, None, true, |pa| freed.push(pa)).unwrap();
        }
        assert_eq!(freed.len(), mapped.len());
        assert_eq!(freed.iter().copied().collect::<BTreeSet<_>>(), mapped, "each frame is freed once");
        m.protect_range_batched(base, len, Some(PteFlags::JitRw), true, |pa| freed.push(pa)).unwrap();
        for va in edges() {
            assert_eq!(m.translate(va), None, "{va:#x} kept a translation through decommit");
            let pa = frame();
            assert_eq!(m.map_page_owned(va, pa, PteFlags::JitRw, true), Ok(()), "{va:#x}");
            assert_eq!(m.translate(va).unwrap().0, pa);
        }
        m.unmap_range_batched(base, len, |pa| freed.push(pa));
        assert_eq!(freed.len(), 2 * mapped.len());
    }
}
