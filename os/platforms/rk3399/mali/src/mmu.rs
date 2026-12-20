//! Midgard AArch64-48-bit LPAE (4-level, 4 KiB pages) GPU MMU for `AS0..AS7`.
//!
//! ## Mali LPAE vs CPU ARMv8 Stage-1 PTE Format
//!
//! Mali Midgard GPUs (`ARM_MALI_LPAE`) walk 4-level 4 KiB page tables (9 bits per level:
//! L0 `[47:39]`, L1 `[38:30]`, L2 `[29:21]`, L3 `[20:12]`, offset `[11:0]`):
//!
//! - **Level 0..2 table entry:** `(next_table_pa & 0x0000_FFFF_FFFF_F000) | 0x3`
//! - **Level 3 page entry (Mali LPAE):**
//!   - `[1:0]`   = `0b01` (valid L3 page entry)
//!   - `[4:2]`   = `attr_idx` (`0..=7`, selects byte `attr_idx` of `AS_MEMATTR`)
//!   - `[6]`     = `READ_ENABLE` (`1 << 6`) — **NOTE:** Mali LPAE uses Stage-2-like independent
//!                 Read (bit 6) and Write (bit 7) enable bits (`0b11 << 6 = 0xC0` for R/W,
//!                 `0b01 << 6 = 0x40` for R/O), unlike CPU Stage-1 where `0b11 << 6` is R/O!
//!   - `[7]`     = `WRITE_ENABLE` (`1 << 7`)
//!   - `[9:8]`   = shareability (`0b00` None, `0b10` Outer, `0b11` Inner)
//!   - `[10]`    = `AF` (Access Flag = `1 << 10`, set for ARM LPAE compatibility)
//!   - `[47:12]` = physical page address (`pa & !0xFFF`, 40-bit PA on Mali-T860)
//!   - `[54]`    = `XN` (Execute-Never = `1 << 54`; cleared for shader code pages)

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::regs::mmu as reg;
use crate::{poll, GpuAlloc, GpuBuf, MaliError};

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_MASK: u64 = !(PAGE_SIZE as u64 - 1);
pub const PA_MASK: u64 = 0x0000_FFFF_FFFF_F000;
pub const VA_BITS: u32 = 48;
pub const MAX_GPU_VA: u64 = 1u64 << VA_BITS;

/// Keep the DMA32 identity aperture for scanout. All paged allocations
/// share one VA allocator across the producer and the GPU worker.
pub const PAGED_BASE: u64 = 1 << 32;

pub struct PagePool {
    free: BTreeMap<u64, u64>,
    live: BTreeMap<u64, Arc<Vec<GpuBuf>>>,
}

impl Default for PagePool {
    fn default() -> Self {
        Self {
            free: BTreeMap::from([(PAGED_BASE, MAX_GPU_VA - PAGED_BASE)]),
            live: BTreeMap::new(),
        }
    }
}

impl PagePool {
    pub fn insert(&mut self, runs: Arc<Vec<GpuBuf>>, len: usize) -> Option<GpuBuf> {
        if len == 0 || !len.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        let bytes = len as u64;
        let (&va, &size) = self.free.iter().find(|&(_, &size)| size >= bytes)?;
        self.free.remove(&va);
        if bytes < size {
            self.free.insert(va + bytes, size - bytes);
        }
        self.live.insert(va, runs);
        Some(GpuBuf { va, pa: 0, len })
    }

    pub fn runs(&self, buf: &GpuBuf) -> Option<Arc<Vec<GpuBuf>>> {
        self.live.get(&buf.gpu_va()).cloned()
    }

    /// The caller has waited for the GPU fence and the AS invalidation.
    pub fn remove(&mut self, buf: GpuBuf) -> Option<Vec<GpuBuf>> {
        let va = buf.gpu_va();
        // A CPU copy still using the run list must keep its DMA pages pinned.
        Arc::get_mut(self.live.get_mut(&va)?)?;
        let runs = Arc::into_inner(self.live.remove(&va)?)?;
        let mut start = va;
        let mut end = va + buf.len as u64;
        if let Some((&left, &size)) = self.free.range(..va).next_back() {
            if left + size == start {
                self.free.remove(&left);
                start = left;
            }
        }
        if let Some(size) = self.free.remove(&end) {
            end += size;
        }
        self.free.insert(start, end - start);
        Some(runs)
    }
}

/// Valid L0..L2 table descriptor tag bits (`ENTRY_IS_PTE = 0b11`).
pub const PTE_TYPE_TABLE: u64 = 0x3;
/// Valid L3 leaf ATE descriptor tag bits (`ENTRY_IS_ATE = 0b01` on ARM Mali Midgard LPAE;
/// unlike CPU Stage-1 where L3 is `0b11`, putting `0b11` at L3 triggers `0xC3` L3 translation fault).
pub const PTE_TYPE_PAGE: u64 = 0x1;
/// Mali LPAE Read permission bit (`bit 6`).
pub const PTE_AP_READ: u64 = 1 << 6;
/// Mali LPAE Write permission bit (`bit 7`).
pub const PTE_AP_WRITE: u64 = 1 << 7;
/// Access Flag (`bit 10`).
pub const PTE_AF: u64 = 1 << 10;
/// Execute-Never (`bit 54`).
pub const PTE_XN: u64 = 1 << 54;

/// Memory shareability domain encoded in PTE bits `[9:8]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Shareability {
    None = 0b00,
    Outer = 0b10,
    Inner = 0b11,
}

/// Mapping attributes for a 4 KiB Mali LPAE page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapFlags {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    /// Index `0..=7` into `AS_MEMATTR` (`0` = Normal-NC `0x48`, `1` = Normal-WB `0x88`).
    pub attr_idx: u8,
    pub shareability: Shareability,
}

impl MapFlags {
    /// Read/Write, Execute-Never, Normal-NC (`AS_MEMATTR[0] = 0x48`, CPU-coherent DMA32).
    pub const DMA_RW: Self = Self {
        read: true,
        write: true,
        exec: false,
        attr_idx: 0,
        shareability: Shareability::Inner,
    };

    /// Read-Only, Execute-Never, Normal-NC (`AS_MEMATTR[0] = 0x48`).
    pub const DMA_RO: Self = Self {
        read: true,
        write: false,
        exec: false,
        attr_idx: 0,
        shareability: Shareability::Inner,
    };

    /// Read + Execute, GPU-cached WB (`AS_MEMATTR[1] = 0x88`), for uploaded Midgard shader binaries.
    pub const SHADER_RX: Self = Self {
        read: true,
        write: false,
        exec: true,
        attr_idx: 1,
        shareability: Shareability::Inner,
    };

    /// Read-Only, Execute-Never, GPU-cached WB (`AS_MEMATTR[1] = 0x88`) for UBOs, VBs, IBs, and read-only textures.
    pub const GPU_CACHED_RO: Self = Self {
        read: true,
        write: false,
        exec: false,
        attr_idx: 1,
        shareability: Shareability::Inner,
    };

    /// Read/Write, Execute-Never, GPU-cached WB (`AS_MEMATTR[1] = 0x88`) for tiler heap, varyings,
    /// descriptors, render targets, and scanout framebuffer (flushed by JS `CFG_END_FLUSH_CLEAN_INVALIDATE`).
    pub const GPU_CACHED_RW: Self = Self {
        read: true,
        write: true,
        exec: false,
        attr_idx: 1,
        shareability: Shareability::Inner,
    };

    /// Encode a Level-3 Mali LPAE leaf PTE for physical page `pa`.
    #[inline]
    pub const fn encode_l3_pte(self, pa: u64) -> u64 {
        let mut pte = (pa & PA_MASK) | PTE_TYPE_PAGE | PTE_AF;
        pte |= ((self.attr_idx & 0x7) as u64) << 2;
        if self.read {
            pte |= PTE_AP_READ;
        }
        if self.write {
            pte |= PTE_AP_WRITE;
        }
        pte |= (self.shareability as u64) << 8;
        if !self.exec {
            pte |= PTE_XN;
        }
        pte
    }
}

/// Encode a Level-0..2 Mali LPAE table descriptor pointing to `next_table_pa`.
#[inline]
pub const fn encode_table_pte(next_table_pa: u64) -> u64 {
    (next_table_pa & PA_MASK) | PTE_TYPE_TABLE
}

/// Split a 48-bit GPU virtual address into its 4 nine-bit page-table indices `(l0, l1, l2, l3)`.
#[inline]
pub const fn va_indices(gpu_va: u64) -> [usize; 4] {
    [
        ((gpu_va >> 39) & 0x1FF) as usize,
        ((gpu_va >> 30) & 0x1FF) as usize,
        ((gpu_va >> 21) & 0x1FF) as usize,
        ((gpu_va >> 12) & 0x1FF) as usize,
    ]
}

/// Encode `AS_LOCKADDR` for flushing/locking `[va, va + size)` on Midgard.
///
/// Midgard encodes the lock region size in bits `[5:0]` as `region_width` where
/// `region_bytes = 1 << (region_width + 1)` (minimum width 11 = 4 KiB, maximum 55).
/// Passing `size == 0` or `>= (1 << 48)` locks the entire 48-bit address space (`width = 47`).
pub fn encode_lockaddr(va: u64, size: u64) -> u64 {
    if size == 0 || size >= MAX_GPU_VA {
        return 47;
    }
    let end = va.saturating_add(size - 1);
    let diff = va ^ end;
    let width = if diff == 0 {
        11u64
    } else {
        (63 - diff.leading_zeros()).clamp(11, 47) as u64
    };
    let mask = !((1u64 << (width + 1)) - 1);
    (va & mask) | width
}

#[derive(Default)]
struct DirtyRanges(Vec<(u64, u64)>);

impl DirtyRanges {
    fn mark(&mut self, start: u64, end: u64) -> Result<(), MaliError> {
        if let Some(last) = self.0.last_mut() {
            if last.1 >= start && last.0 <= end {
                last.0 = last.0.min(start);
                last.1 = last.1.max(end);
                return Ok(());
            }
        }
        self.0.try_reserve(1).map_err(|_| MaliError::OutOfMemory)?;
        self.0.push((start, end));
        Ok(())
    }

    fn flush(&mut self, mmio: &impl Mmio, clock: &impl Clock, as_nr: u32, memory: bool) -> Result<(), MaliError> {
        self.0.sort_unstable();
        let mut spans = self.0.iter().copied().peekable();
        while let Some((mut start, mut end)) = spans.next() {
            while let Some((_, next)) = spans.next_if(|&(base, _)| base <= end) {
                end = end.max(next);
            }
            // LOCKADDR must be naturally aligned. Split at power-of-two
            // boundaries so two pages straddling a boundary never lock an AS.
            while start < end {
                let shift = start.trailing_zeros().min((end - start).ilog2()).min(VA_BITS - 1);
                let bytes = 1u64 << shift;
                MaliMmu::flush_range(mmio, clock, as_nr, start, bytes, memory)?;
                start += bytes;
            }
        }
        self.0.clear();
        Ok(())
    }
}

struct Table {
    buf: GpuBuf,
    used: u16,
}

/// A 4-level Mali LPAE address space page table tree.
pub struct MaliMmu {
    l0: GpuBuf,
    tables: BTreeMap<u64, Table>,
    mapped: DirtyRanges,
    unmapped: DirtyRanges,
    /// Detached pages cannot be reused until every affected TLB entry is gone.
    detached: Vec<GpuBuf>,
    /// Recycle one empty L1–L3 walk path for short-lived allocations.
    spare: [Option<GpuBuf>; 3],
    pub memattr: u64,
}

impl MaliMmu {
    /// Allocate a fresh, empty 4-level LPAE root page table.
    pub fn new(alloc: &mut impl GpuAlloc) -> Result<Self, MaliError> {
        let l0 = Self::alloc_table(alloc)?;
        alloc.publish_ptes();
        let mut tables = BTreeMap::new();
        tables.insert(l0.pa, Table { buf: l0, used: 0 });
        Ok(Self {
            l0,
            tables,
            mapped: DirtyRanges::default(),
            unmapped: DirtyRanges::default(),
            detached: Vec::new(),
            spare: [None; 3],
            memattr: reg::MEMATTR_DEFAULT,
        })
    }

    fn alloc_table(alloc: &mut impl GpuAlloc) -> Result<GpuBuf, MaliError> {
        // GpuAlloc guarantees zero-filled pages.
        let buf = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if buf.pa == 0 || buf.pa & !PA_MASK != 0 {
            alloc.free_gpu(buf);
            return Err(MaliError::InvalidArg("invalid page table address"));
        }
        Ok(buf)
    }

    /// Physical address of the Level-0 root page table.
    #[inline]
    pub fn l0_pa(&self) -> u64 {
        self.l0.pa
    }

    /// Number of 4 KiB page-table pages currently owned (including L0).
    #[inline]
    pub fn table_count(&self) -> usize {
        self.tables.len() + self.detached.len() + self.spare.iter().flatten().count()
    }

    fn table(&self, pa: u64) -> Result<GpuBuf, MaliError> {
        self.tables.get(&pa).map(|t| t.buf)
            .ok_or(MaliError::MmuFault("missing intermediate table"))
    }

    /// Value to program into `AS_TRANSTAB_LO/HI` for 48-bit LPAE table mode.
    #[inline]
    pub fn as_transtab(&self) -> u64 {
        (self.l0.pa & reg::TRANSTAB_BASE_MASK)
            | reg::TRANSTAB_ADRMODE_TABLE
            | reg::TRANSTAB_READ_INNER
            | reg::TRANSTAB_SHARE_OUTER
    }

    /// Map one 4 KiB page `gpu_va -> pa` with `flags`.
    pub fn map_page(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        pa: u64,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        if gpu_va & !PAGE_MASK != 0 || pa & !PAGE_MASK != 0 {
            return Err(MaliError::InvalidArg("map_page addresses must be 4 KiB aligned"));
        }
        if gpu_va >= MAX_GPU_VA || pa >= MAX_GPU_VA {
            return Err(MaliError::InvalidArg("map_page exceeds 48-bit Midgard address space"));
        }
        self.map_range(alloc, gpu_va, pa, PAGE_SIZE, flags)
    }

    fn ensure_leaf(&mut self, alloc: &mut impl GpuAlloc, idx: [usize; 4]) -> Result<u64, MaliError> {
        let mut cur = self.l0;
        for &slot in &idx[..3] {
            let entry = alloc.read_pte(&cur, slot * 8);
            cur = if entry & 3 == PTE_TYPE_TABLE {
                self.table(entry & PA_MASK)?
            } else {
                let next = match self.spare.iter_mut().find_map(Option::take) {
                    Some(buf) => buf,
                    None => Self::alloc_table(alloc)?,
                };
                self.tables.insert(next.pa, Table { buf: next, used: 0 });
                self.tables.get_mut(&cur.pa).unwrap().used += 1;
                alloc.write_pte(&cur, slot * 8, encode_table_pte(next.pa));
                next
            };
        }
        Ok(cur.pa)
    }

    /// Map a contiguous range `[gpu_va, gpu_va + len)` -> `[pa, pa + len)` (rounded up to 4 KiB).
    pub fn map_range(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        pa: u64,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        if len == 0 {
            return Ok(());
        }
        if gpu_va.max(pa).saturating_add(len as u64) > MAX_GPU_VA {
            return Err(MaliError::InvalidArg("map_range exceeds 48-bit Midgard address space"));
        }
        let base_va = gpu_va & PAGE_MASK;
        let base_pa = pa & PAGE_MASK;
        if (gpu_va & !PAGE_MASK) != (pa & !PAGE_MASK) {
            return Err(MaliError::InvalidArg("map_range VA/PA page offsets differ"));
        }
        let offset = (gpu_va - base_va) as usize;
        let total = offset.checked_add(len).ok_or(MaliError::InvalidArg("map_range overflow"))?;
        let end = base_va + total.next_multiple_of(PAGE_SIZE) as u64;
        self.mapped.mark(base_va, end)?;
        let mut va = base_va;
        while va < end {
            let idx = va_indices(va);
            let leaf = self.ensure_leaf(alloc, idx)?;
            let table = self.tables.get_mut(&leaf).unwrap();
            let count = (512 - idx[3]).min(((end - va) >> PAGE_SHIFT) as usize);
            for slot in idx[3]..idx[3] + count {
                let off = slot * 8;
                if alloc.read_pte(&table.buf, off) & 3 == 0 {
                    table.used += 1;
                }
                alloc.write_pte(&table.buf, off, flags.encode_l3_pte(base_pa + (va - base_va)));
                va += PAGE_SIZE as u64;
            }
        }
        Ok(())
    }

    /// Identity-map `[pa, pa + len)` at `gpu_va == pa` (rounded to enclosing 4 KiB pages).
    pub fn map_range_identity(
        &mut self,
        alloc: &mut impl GpuAlloc,
        pa: u64,
        len: usize,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        self.map_range(alloc, pa, pa, len, flags)
    }

    /// Map a contiguous GPU range backed by any number of physical page runs.
    pub fn map_buf(
        &mut self,
        alloc: &mut impl GpuAlloc,
        buf: &GpuBuf,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        if buf.pa != 0 {
            return self.map_range_identity(alloc, buf.pa, buf.len, flags);
        }
        let runs = alloc.page_runs(buf).ok_or(MaliError::InvalidArg("missing GPU pages"))?;
        let mut va = buf.gpu_va();
        let end = va.checked_add(buf.len as u64).filter(|&v| v <= MAX_GPU_VA)
            .ok_or(MaliError::InvalidArg("invalid GPU span"))?;
        for run in runs.iter() {
            if run.pa == 0 || !run.len.is_multiple_of(PAGE_SIZE) || run.len as u64 > end - va {
                return Err(MaliError::InvalidArg("invalid GPU page run"));
            }
            self.map_range(alloc, va, run.pa, run.len, flags)?;
            va += run.len as u64;
        }
        if va != end {
            return Err(MaliError::InvalidArg("incomplete GPU page list"));
        }
        Ok(())
    }

    /// Clear the L3 leaf entry for `gpu_va` (returns `Ok(())` if already unmapped).
    pub fn unmap_page(&mut self, alloc: &mut impl GpuAlloc, gpu_va: u64) -> Result<(), MaliError> {
        if gpu_va & !PAGE_MASK != 0 || gpu_va >= MAX_GPU_VA {
            return Err(MaliError::InvalidArg("unmap_page invalid gpu_va"));
        }
        self.unmap_range(alloc, gpu_va, gpu_va + PAGE_SIZE as u64)
    }

    /// Also handles a partially installed mapping after allocation failure.
    pub(crate) fn unmap_buf(&mut self, alloc: &mut impl GpuAlloc, buf: GpuBuf) -> Result<(), MaliError> {
        let end = buf.gpu_va().saturating_add(buf.len as u64);
        if end > MAX_GPU_VA {
            return Err(MaliError::InvalidArg("unmap_buf exceeds 48-bit Midgard address space"));
        }
        self.unmap_range(alloc, buf.gpu_va() & PAGE_MASK, end.next_multiple_of(PAGE_SIZE as u64))
    }

    fn unmap_range(&mut self, alloc: &mut impl GpuAlloc, mut va: u64, end: u64) -> Result<(), MaliError> {
        self.unmapped.mark(va, end)?;
        while va < end {
            self.detached.try_reserve(3).map_err(|_| MaliError::OutOfMemory)?;
            let idx = va_indices(va);
            let count = (512 - idx[3]).min(((end - va) >> PAGE_SHIFT) as usize);
            let mut path = [self.l0; 4];
            let mut level = 0;
            while level < 3 {
                let pte = alloc.read_pte(&path[level], idx[level] * 8);
                if pte & 3 != PTE_TYPE_TABLE { break; }
                level += 1;
                path[level] = self.table(pte & PA_MASK)?;
            }
            if level == 3 {
                let table = self.tables.get_mut(&path[3].pa).unwrap();
                for slot in idx[3]..idx[3] + count {
                    if alloc.read_pte(&table.buf, slot * 8) & 3 == PTE_TYPE_PAGE {
                        alloc.write_pte(&table.buf, slot * 8, 0);
                        table.used -= 1;
                    }
                }
            }
            while level > 0 && self.tables[&path[level].pa].used == 0 {
                self.detached.push(self.tables.remove(&path[level].pa).unwrap().buf);
                level -= 1;
                alloc.write_pte(&path[level], idx[level] * 8, 0);
                self.tables.get_mut(&path[level].pa).unwrap().used -= 1;
            }
            va += (count * PAGE_SIZE) as u64;
        }
        Ok(())
    }

    /// Publish all page edits before GPU use and retire empty tables only
    /// after all affected regions acknowledged their invalidations.
    pub fn flush_pending(
        &mut self, alloc: &mut impl GpuAlloc, mmio: &impl Mmio, clock: &impl Clock, as_nr: u32,
    ) -> Result<(), MaliError> {
        if self.mapped.0.is_empty() && self.unmapped.0.is_empty() {
            return Ok(());
        }
        alloc.publish_ptes();
        self.mapped.flush(mmio, clock, as_nr, false)?;
        self.unmapped.flush(mmio, clock, as_nr, true)?;
        for buf in self.detached.drain(..) {
            if let Some(slot) = self.spare.iter_mut().find(|slot| slot.is_none()) {
                *slot = Some(buf);
            } else {
                alloc.free_gpu(buf);
            }
        }
        Ok(())
    }

    /// Walk the 4-level LPAE tables in software and translate `gpu_va` -> `(pa, leaf_pte)`.
    pub fn translate(&self, alloc: &impl GpuAlloc, gpu_va: u64) -> Option<(u64, u64)> {
        if gpu_va >= MAX_GPU_VA {
            return None;
        }
        let idx = va_indices(gpu_va);
        let mut cur_buf = self.l0;
        for &level_idx in &idx[..3] {
            let entry = alloc.read_u64(&cur_buf, level_idx * 8);
            if entry & 0x3 != PTE_TYPE_TABLE {
                return None;
            }
            cur_buf = self.table(entry & PA_MASK).ok()?;
        }
        let leaf = alloc.read_u64(&cur_buf, idx[3] * 8);
        if leaf & 0x3 != PTE_TYPE_PAGE {
            return None;
        }
        let pa = (leaf & PA_MASK) | (gpu_va & !PAGE_MASK);
        Some((pa, leaf))
    }

    /// Program `ASn` (`0..=7`) on hardware: write `AS_TRANSTAB`, `AS_MEMATTR`, issue
    /// `AS_COMMAND = UPDATE`, then lock full VA space and issue `FLUSH_PT` + `FLUSH_MEM`,
    /// polling `AS_STATUS & 1 == 0` after each command.
    pub fn activate_as(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        as_nr: u32,
    ) -> Result<(), MaliError> {
        self.program_as(mmio, clock, as_nr)?;
        self.flush_as(mmio, clock, as_nr, 0, MAX_GPU_VA, true)
    }

    /// Fault recovery reinstalls the same page tables. Only the faulting
    /// translation needs to be discarded before retry.
    pub(crate) fn restore_as(
        &self, mmio: &impl Mmio, clock: &impl Clock, as_nr: u32, fault_va: u64,
    ) -> Result<(), MaliError> {
        self.program_as(mmio, clock, as_nr)?;
        let page = fault_va & (MAX_GPU_VA - 1) & PAGE_MASK;
        self.flush_as(mmio, clock, as_nr, page, PAGE_SIZE as u64, true)
    }

    fn program_as(&self, mmio: &impl Mmio, clock: &impl Clock, as_nr: u32) -> Result<(), MaliError> {
        if as_nr >= crate::regs::NUM_AS {
            return Err(MaliError::InvalidArg("AS index out of range 0..7"));
        }
        wait_as_idle(mmio, clock, as_nr)?;
        let transtab = self.as_transtab();
        mmio.w64(reg::as_reg(as_nr, reg::AS_TRANSTAB_LO), transtab);
        mmio.w64(reg::as_reg(as_nr, reg::AS_MEMATTR_LO), self.memattr);
        mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_UPDATE);
        wait_as_idle(mmio, clock, as_nr)
    }

    /// Lock `[va, va + size)` and issue `FLUSH_PT` (and `FLUSH_MEM` if `flush_mem` is true).
    pub fn flush_as(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        as_nr: u32,
        va: u64,
        size: u64,
        flush_mem: bool,
    ) -> Result<(), MaliError> {
        Self::flush_range(mmio, clock, as_nr, va, size, flush_mem)
    }

    pub(crate) fn flush_range(
        mmio: &impl Mmio,
        clock: &impl Clock,
        as_nr: u32,
        va: u64,
        size: u64,
        flush_mem: bool,
    ) -> Result<(), MaliError> {
        if as_nr >= crate::regs::NUM_AS {
            return Err(MaliError::InvalidArg("AS index out of range 0..7"));
        }
        wait_as_idle(mmio, clock, as_nr)?;
        let lockaddr = encode_lockaddr(va, size);
        mmio.w64(reg::as_reg(as_nr, reg::AS_LOCKADDR_LO), lockaddr);
        mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_LOCK);
        wait_as_idle(mmio, clock, as_nr)?;

        mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_FLUSH_PT);
        wait_as_idle(mmio, clock, as_nr)?;

        if flush_mem {
            mmio.w64(reg::as_reg(as_nr, reg::AS_LOCKADDR_LO), lockaddr);
            mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_LOCK);
            wait_as_idle(mmio, clock, as_nr)?;
            mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_FLUSH_MEM);
            wait_as_idle(mmio, clock, as_nr)?;
        }
        Ok(())
    }

    /// Called only after AS0 has been detached and all GPU units are idle.
    pub(crate) fn release_tables(&mut self, alloc: &mut impl GpuAlloc) {
        for table in core::mem::take(&mut self.tables).into_values() {
            alloc.free_gpu(table.buf);
        }
        for buf in self.detached.drain(..).chain(self.spare.iter_mut().filter_map(Option::take)) {
            alloc.free_gpu(buf);
        }
    }
}

/// Poll `AS_STATUS` bit 0 (`AS_ACTIVE`) until clear or timeout (50 ms).
pub fn wait_as_idle(mmio: &impl Mmio, clock: &impl Clock, as_nr: u32) -> Result<(), MaliError> {
    const TIMEOUT_NS: u64 = 50_000_000;
    const STEP_NS: u64 = 1_000;
    let status_reg = reg::as_reg(as_nr, reg::AS_STATUS);
    if poll(clock, TIMEOUT_NS, STEP_NS, || mmio.r32(status_reg) & reg::AS_STATUS_ACTIVE == 0) {
        Ok(())
    } else {
        Err(MaliError::Timeout("MMU AS_STATUS idle"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{FakeClock, MockGpuAlloc, MockMaliHw};
    use crate::{ColorTargetFormat, MaliDevice};
    use core::cell::Cell;

    struct TestAlloc {
        raw: MockGpuAlloc,
        pages: PagePool,
        barriers: Cell<usize>,
    }

    impl GpuAlloc for TestAlloc {
        fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
            self.raw.alloc_gpu(size, align)
        }

        fn free_gpu(&mut self, buf: GpuBuf) {
            if buf.pa == 0 {
                for run in self.pages.remove(buf).unwrap() {
                    self.raw.free_gpu(run);
                }
            } else {
                self.raw.free_gpu(buf);
            }
        }

        fn page_runs(&self, buf: &GpuBuf) -> Option<Arc<Vec<GpuBuf>>> {
            self.pages.runs(buf)
        }

        fn read_buf(&self, buf: &GpuBuf, off: usize, dst: &mut [u8]) {
            self.raw.read_buf(buf, off, dst);
        }

        fn write_buf(&mut self, buf: &GpuBuf, off: usize, src: &[u8]) {
            self.raw.write_buf(buf, off, src);
        }

        fn publish_ptes(&self) {
            self.barriers.set(self.barriers.get() + 1);
        }
    }

    #[test]
    fn strided_rows_cross_physical_runs_and_va_is_returned_after_last_borrow() {
        let (_, mut raw) = MockMaliHw::new(PAGE_SIZE * 3);
        let a = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let b = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let c = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let mut alloc = TestAlloc { raw, pages: PagePool::default(), barriers: Cell::new(0) };
        let image = alloc.pages.insert(Arc::new(vec![c, a]), PAGE_SIZE * 2).unwrap();
        let other = alloc.pages.insert(Arc::new(vec![b]), PAGE_SIZE).unwrap();
        let mut copies = Vec::new();
        image.for_each_span(&alloc, PAGE_SIZE - 4, 16, 8, 16, |cpu, offset, len| copies.push((cpu, offset, len)));
        assert_eq!(copies, [(c.va + PAGE_SIZE as u64 - 4, 0, 4), (a.va, 4, 4), (a.va + 12, 8, 8)]);
        let borrowed = alloc.page_runs(&image).unwrap();
        assert!(alloc.pages.remove(image).is_none());
        drop(borrowed);
        alloc.free_gpu(image);
        alloc.free_gpu(other);
        assert_eq!(alloc.pages.free, PagePool::default().free);
    }

    #[test]
    fn scattered_render_target_and_frame_scratch_only_flush_dirty_pages_after_init() {
        let clock = FakeClock::default();
        let (hw, mut raw) = MockMaliHw::new(1 << 20);
        let first = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let guard = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let last = raw.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        let mut pages = PagePool::default();
        let fb = pages.insert(Arc::new(vec![last, first]), 2 * PAGE_SIZE).unwrap();
        let alloc = TestAlloc { raw, pages, barriers: Cell::new(0) };
        let mut device = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        let after_init = hw.writes().len();
        device.alloc.barriers.set(0);
        device.map_buf(&fb, MapFlags::GPU_CACHED_RW).unwrap();
        device.flush_mappings(&clock).unwrap();
        assert_eq!(device.alloc.barriers.get(), 1);
        let lock = reg::as_reg(0, reg::AS_LOCKADDR_LO);
        assert_eq!(hw.r64(lock), PAGED_BASE | 12);
        assert_eq!(hw.as_commands().last(), Some(&(0, reg::CMD_FLUSH_PT)));
        for (off, page) in [(0, last), (PAGE_SIZE, first)] {
            let va = fb.gpu_va() + off as u64;
            assert_eq!(device.mmu.translate(&device.alloc, va).unwrap().0, page.pa);
        }
        device.submit_clear(&clock, fb.gpu_va(), 64, 32, 256, ColorTargetFormat::Bgra8888Linear,
            [0.0, 0.5, 1.0, 1.0]).unwrap();
        assert_eq!(device.alloc.read_u32(&last, 0), 0xFF00_80FF);
        assert_eq!(device.alloc.read_u32(&first, PAGE_SIZE - 4), 0xFF00_80FF);
        assert_eq!(device.alloc.read_u32(&guard, 0), 0);
        device.alloc.free_gpu(fb);
        device.reclaim(&clock).unwrap();
        assert_eq!(hw.r64(lock), PAGED_BASE | 12);
        assert!(device.mmu.translate(&device.alloc, fb.gpu_va()).is_none());
        assert!(device.alloc.page_runs(&fb).is_none());
        assert_eq!(hw.as_commands().last(), Some(&(0, reg::CMD_FLUSH_MEM)));
        device.shutdown();
        let writes = hw.writes();
        assert!(writes[after_init..].iter().all(|&(off, value)| off != lock || value & 63 < VA_BITS - 1));
    }

    #[test]
    fn empty_tables_recycle_only_after_successful_invalidation() {
        let clock = FakeClock::default();
        let (hw, mut alloc) = MockMaliHw::new(1 << 20);
        let mut mmu = MaliMmu::new(&mut alloc).unwrap();
        mmu.activate_as(&hw, &clock, 0).unwrap();
        let va = (1 << 47) - PAGE_SIZE as u64;
        mmu.map_range(&mut alloc, va, 0x8000, PAGE_SIZE * 2, MapFlags::DMA_RW).unwrap();
        let first = hw.writes().len();
        mmu.flush_pending(&mut alloc, &hw, &clock, 0).unwrap();
        let writes = hw.writes();
        let locks: Vec<_> = writes[first..].iter().filter_map(|&(off, value)| {
            (off == reg::as_reg(0, reg::AS_LOCKADDR_LO)).then_some(value & 63)
        }).collect();
        assert_eq!(locks, [11, 11]);
        assert_eq!(mmu.table_count(), 7);
        mmu.unmap_page(&mut alloc, va).unwrap();
        assert_eq!(mmu.translate(&alloc, va + PAGE_SIZE as u64).unwrap().0, 0x9000);
        mmu.unmap_page(&mut alloc, va + PAGE_SIZE as u64).unwrap();
        hw.set_reg(reg::as_reg(0, reg::AS_STATUS), reg::AS_STATUS_ACTIVE);
        assert!(matches!(mmu.flush_pending(&mut alloc, &hw, &clock, 0), Err(MaliError::Timeout(_))));
        assert_eq!(mmu.detached.len(), 6);
        hw.set_reg(reg::as_reg(0, reg::AS_STATUS), 0);
        mmu.flush_pending(&mut alloc, &hw, &clock, 0).unwrap();
        assert_eq!(mmu.tables.len(), 1);
        assert!(mmu.detached.is_empty());
        assert_eq!(mmu.table_count(), 4);
        let before = alloc.ram.lock().unwrap().next_alloc;
        mmu.map_page(&mut alloc, va, 0xC000, MapFlags::DMA_RW).unwrap();
        assert_eq!(before, alloc.ram.lock().unwrap().next_alloc);
    }
}
