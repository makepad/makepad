//! The GPU's virtual memory: a 49-bit address space in NVIDIA's GMMU v2 format, page tables
//! in coherent system memory.
//!
//! ```text
//! PD3 [48:47]  4 entries     8 B PDE
//! PD2 [46:38]  512 entries   8 B PDE
//! PD1 [37:29]  512 entries   8 B PDE
//! PD0 [28:21]  256 entries  16 B dual: low half a 2 MiB PTE, high half the 4 KiB PT's PDE
//! PT  [20:12]  512 entries   8 B PTE
//! ```
//! A PDE: aperture in bits 2:1, volatile bit 3, the table's address >> 12 from bit 8. A PTE:
//! valid bit 0, aperture 2:1, volatile 3, read-only 6, the page's address >> 12 from bit 8.
//! Where a PD0 entry has both halves, a valid 4 KiB PTE wins over the 2 MiB page.
//!
//! `VramAllocator` allocates coalescing page extents over the driver's VRAM heap.

use crate::transport::{DmaBuf, NvTransport};
use crate::NvError;
use std::collections::BTreeMap;
use std::sync::atomic::{fence, Ordering};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GmmuAperture {
    Invalid = 0,
    VidMem = 1,
    SysMemCoherent = 2,
    SysMemNonCoherent = 3,
}

impl GmmuAperture {
    pub fn from_bits(b: u64) -> GmmuAperture {
        match b & 3 {
            1 => GmmuAperture::VidMem,
            2 => GmmuAperture::SysMemCoherent,
            3 => GmmuAperture::SysMemNonCoherent,
            _ => GmmuAperture::Invalid,
        }
    }
    pub fn is_sysmem(self) -> bool {
        matches!(self, GmmuAperture::SysMemCoherent | GmmuAperture::SysMemNonCoherent)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPageSize {
    Page4K = 4096,
    Page2M = 2 << 20,
}

impl GpuPageSize {
    pub const fn bytes(self) -> u64 {
        self as u64
    }
}

pub const GMMU_VA_BITS: u32 = 49;
pub const GMMU_PTE_VALID: u64 = 1 << 0;
pub const GMMU_VOL: u64 = 1 << 3;
pub const GMMU_PTE_READ_ONLY: u64 = 1 << 6;
const ADDR_MASK: u64 = (1 << 46) - 1;
/// PD3, PD2, PD1: (shift, index bits).
const UPPER_LEVELS: [(u32, u32); 3] = [(47, 2), (38, 9), (29, 9)];
const PD0_SHIFT: u32 = 21;
const PT_SHIFT: u32 = 12;
const TABLE_BYTES: usize = 4096;

pub fn gmmu_pde(aperture: GmmuAperture, table: u64) -> u64 {
    ((table >> 12) & ADDR_MASK) << 8 | (aperture as u64) << 1 | if aperture.is_sysmem() { GMMU_VOL } else { 0 }
}

pub fn gmmu_pte(aperture: GmmuAperture, phys: u64, writable: bool) -> u64 {
    GMMU_PTE_VALID
        | (aperture as u64) << 1
        | if aperture.is_sysmem() { GMMU_VOL } else { 0 }
        | if writable { 0 } else { GMMU_PTE_READ_ONLY }
        | ((phys >> 12) & ADDR_MASK) << 8
}

pub fn gmmu_entry_addr(e: u64) -> u64 {
    ((e >> 8) & ADDR_MASK) << 12
}

pub fn gmmu_entry_aperture(e: u64) -> GmmuAperture {
    GmmuAperture::from_bits(e >> 1)
}

fn pd0_index(va: u64) -> u64 {
    (va >> PD0_SHIFT) & 0xFF
}
fn pt_index(va: u64) -> u64 {
    (va >> PT_SHIFT) & 0x1FF
}

/// Translates `gpu_va` through the tables under `pdb` (all in system memory, read with
/// `read_u64`): the aperture, the address of the byte, the page size and whether it is
/// writable.
pub fn gmmu_walk(pdb: u64, gpu_va: u64, read_u64: impl Fn(u64) -> Option<u64>) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
    if gpu_va >> GMMU_VA_BITS != 0 {
        return None;
    }
    let mut table = pdb;
    for (shift, bits) in UPPER_LEVELS {
        let pde = read_u64(table + 8 * ((gpu_va >> shift) & ((1 << bits) - 1)))?;
        if !gmmu_entry_aperture(pde).is_sysmem() {
            return None;
        }
        table = gmmu_entry_addr(pde);
    }
    let at = table + 16 * pd0_index(gpu_va);
    let (big, small) = (read_u64(at)?, read_u64(at + 8)?);
    if gmmu_entry_aperture(small).is_sysmem() {
        let pte = read_u64(gmmu_entry_addr(small) + 8 * pt_index(gpu_va))?;
        if pte & GMMU_PTE_VALID != 0 {
            return Some((gmmu_entry_aperture(pte), gmmu_entry_addr(pte) | (gpu_va & 0xFFF), GpuPageSize::Page4K, pte & GMMU_PTE_READ_ONLY == 0));
        }
    }
    if big & GMMU_PTE_VALID != 0 {
        let off = gpu_va & (GpuPageSize::Page2M.bytes() - 1);
        return Some((gmmu_entry_aperture(big), gmmu_entry_addr(big) + off, GpuPageSize::Page2M, big & GMMU_PTE_READ_ONLY == 0));
    }
    None
}

/// One page-table page and how many of its entries (PD0: halves) are in use.
struct Table<'a, T: NvTransport> {
    buf: DmaBuf<'a, T>,
    used: u32,
}

pub struct GpuVas<'a, T: NvTransport> {
    tx: &'a T,
    pdb: u64,
    /// By bus address: ordered, so the tables are walked and freed in one fixed order.
    tables: BTreeMap<u64, Table<'a, T>>,
    va_base: u64,
    va_end: u64,
    space: VaSpace,
}

struct VaSpace {
    va_cursor: u64,
    /// `alloc_va` hands out addresses below this only (the VRAM heap's VA sits above it).
    va_alloc_limit: u64,
    /// Address space given back (`free_va`): start -> length, adjacent spans merged.
    free_va: BTreeMap<u64, u64>,
}

impl VaSpace {
    fn new(base: u64, limit: u64) -> Self {
        Self { va_cursor: base, va_alloc_limit: limit, free_va: BTreeMap::new() }
    }

    /// Reserves `len` bytes of address space (aligned to `align`) for a later `map_range`:
    /// the first given-back span it fits in, else fresh space below the allocation limit.
    /// Cost: O(F) over the F given-back spans.
    pub fn alloc_va(&mut self, len: u64, align: u64) -> Result<u64, NvError> {
        let align = align.max(4096);
        if len == 0 || !align.is_power_of_two() {
            return Err(NvError::InvalidArg("a VA reservation of 0 bytes or a non-power-of-two alignment"));
        }
        let len = len.checked_next_multiple_of(4096).ok_or(NvError::Mmu("the GPU VA space is full"))?;
        let hit = self.free_va.iter().find_map(|(&start, &span)| {
            let aligned = start.checked_next_multiple_of(align)?;
            (aligned.checked_add(len)? <= start + span).then_some((start, span, aligned))
        });
        if let Some((start, span, aligned)) = hit {
            self.free_va.remove(&start);
            if aligned > start {
                self.free_va.insert(start, aligned - start);
            }
            let (end, span_end) = (aligned + len, start + span);
            if end < span_end {
                self.free_va.insert(end, span_end - end);
            }
            return Ok(aligned);
        }
        let va = self.va_cursor.checked_next_multiple_of(align).ok_or(NvError::Mmu("the GPU VA space is full"))?;
        let end = va.checked_add(len).filter(|&e| e <= self.va_alloc_limit).ok_or(NvError::Mmu("the GPU VA space is full"))?;
        if va > self.va_cursor {
            // The alignment gap stays reusable.
            self.free_va(self.va_cursor, va - self.va_cursor);
        }
        self.va_cursor = end;
        Ok(va)
    }

    /// Gives `[va, va + len)` (a range `alloc_va` returned, already unmapped) back, merged with
    /// the spans right before and after it; a span that ends at the cursor lowers the cursor.
    pub fn free_va(&mut self, va: u64, len: u64) {
        let Some(len) = len.checked_next_multiple_of(4096) else { return };
        if len == 0 {
            return;
        }
        let Some(mut end) = va.checked_add(len) else { return };
        let mut start = va;
        if let Some((&ps, &pl)) = self.free_va.range(..start).next_back() {
            if ps + pl == start {
                self.free_va.remove(&ps);
                start = ps;
            }
        }
        if let Some(nl) = self.free_va.remove(&end) {
            end += nl;
        }
        if end == self.va_cursor {
            self.va_cursor = start;
        } else {
            self.free_va.insert(start, end - start);
        }
    }
}

impl<'a, T: NvTransport> GpuVas<'a, T> {
    pub fn new(tx: &'a T, va_base: u64, va_end: u64) -> Result<Self, NvError> {
        if va_base >= va_end || va_end > 1 << GMMU_VA_BITS || va_base % 4096 != 0 {
            return Err(NvError::InvalidArg("a GPU VA range outside 49 bits"));
        }
        let mut vas = GpuVas { tx, pdb: 0, tables: BTreeMap::new(), va_base, va_end, space: VaSpace::new(va_base, va_end) };
        vas.pdb = vas.new_table()?;
        Ok(vas)
    }

    pub fn pdb_dma(&self) -> u64 {
        self.pdb
    }

    /// Page-table pages in use, the PDB included.
    pub fn table_count(&self) -> usize {
        self.tables.len()
    }

    /// Keeps `alloc_va` below `limit` (in `[va_base, va_end]`): the driver puts its VRAM heap's
    /// fixed VA there, so no system-memory mapping can ever reach it.
    pub fn set_va_alloc_limit(&mut self, limit: u64) -> Result<(), NvError> {
        if limit < self.va_base || limit > self.va_end || limit < self.space.va_cursor {
            return Err(NvError::InvalidArg("a VA allocation limit outside the VAS or below what is handed out"));
        }
        self.space.va_alloc_limit = limit;
        Ok(())
    }

    pub fn alloc_va(&mut self, len: u64, align: u64) -> Result<u64, NvError> {
        self.space.alloc_va(len, align)
    }

    pub fn free_va(&mut self, va: u64, len: u64) {
        self.space.free_va(va, len);
    }

    /// The highest address `alloc_va` has handed out so far (its fresh-space cursor).
    pub fn va_high_water(&self) -> u64 {
        self.space.va_cursor
    }

    /// Given-back spans waiting for reuse.
    pub fn free_va_spans(&self) -> usize {
        self.space.free_va.len()
    }

    fn new_table(&mut self) -> Result<u64, NvError> {
        let buf = DmaBuf::new(self.tx, TABLE_BYTES, 0)?;
        buf.fill(0, TABLE_BYTES, 0)?;
        let dma = buf.dma();
        if dma % 4096 != 0 {
            return Err(NvError::InvalidArg("a page table not page aligned"));
        }
        self.tables.insert(dma, Table { buf, used: 0 });
        Ok(dma)
    }

    fn rd(&self, table: u64, off: u64) -> u64 {
        self.tables[&table].buf.read_u64(off as usize).expect("a page-table entry")
    }

    fn wr(&mut self, table: u64, off: u64, v: u64, used_delta: i32) {
        let t = self.tables.get_mut(&table).expect("a page table");
        t.buf.write_u64(off as usize, v).expect("a page-table entry");
        t.used = t.used.checked_add_signed(used_delta).expect("page-table use count");
    }

    fn read_phys(&self, a: u64) -> Option<u64> {
        let t = self.tables.get(&(a & !0xFFF))?;
        t.buf.read_u64((a & 0xFFF) as usize).ok()
    }

    /// The PD3, PD2, PD1 entries leading to `va`'s PD0 (`(table, offset)` each), and the PD0.
    /// `create` makes missing tables; otherwise a missing one gives `None`.
    fn descend(&mut self, va: u64, create: bool) -> Result<Option<([(u64, u64); 3], u64)>, NvError> {
        let mut path = [(0, 0); 3];
        let mut table = self.pdb;
        for (k, (shift, bits)) in UPPER_LEVELS.into_iter().enumerate() {
            let off = 8 * ((va >> shift) & ((1 << bits) - 1));
            path[k] = (table, off);
            let pde = self.rd(table, off);
            table = if gmmu_entry_aperture(pde).is_sysmem() {
                gmmu_entry_addr(pde)
            } else if create {
                let child = match self.new_table() {
                    Ok(child) => child,
                    Err(error) => {
                        let mut detached = Vec::new();
                        self.prune_empty(table, &path[..k], &mut detached);
                        if !detached.is_empty() {
                            fence(Ordering::Release);
                            crate::invalidate_tlb(self.tx, self.pdb);
                        }
                        return Err(error);
                    }
                };
                self.wr(table, off, gmmu_pde(GmmuAperture::SysMemCoherent, child), 1);
                child
            } else {
                return Ok(None);
            };
        }
        Ok(Some((path, table)))
    }

    fn check_range(&self, gpu_va: u64, len: u64, align: u64) -> Result<(), NvError> {
        if len == 0 || gpu_va % align != 0 || len % align != 0 {
            return Err(NvError::InvalidArg("a GPU mapping not aligned to its page size"));
        }
        match gpu_va.checked_add(len) {
            Some(end) if gpu_va >= self.va_base && end <= self.va_end => Ok(()),
            _ => Err(NvError::InvalidArg("a GPU mapping outside the VA space")),
        }
    }

    /// Maps `len` bytes at `gpu_va` to `phys`. Every entry written is visible in memory when
    /// this returns, before any TLB invalidation or submission that relies on it.
    pub fn map_range(&mut self, gpu_va: u64, phys: u64, len: u64, aperture: GmmuAperture, page_size: GpuPageSize, writable: bool) -> Result<(), NvError> {
        let ps = page_size.bytes();
        self.check_range(gpu_va, len, ps)?;
        if phys % ps != 0 || aperture == GmmuAperture::Invalid {
            return Err(NvError::InvalidArg("a GPU mapping of an unaligned or invalid physical range"));
        }
        let mut done = 0;
        while done < len {
            if let Err(e) = self.map_one(gpu_va + done, phys + done, aperture, page_size, writable) {
                if done > 0 {
                    self.unmap_range(gpu_va, done)?;
                }
                return Err(e);
            }
            done += ps;
        }
        fence(Ordering::Release);
        Ok(())
    }

    fn map_one(&mut self, va: u64, phys: u64, aperture: GmmuAperture, page_size: GpuPageSize, writable: bool) -> Result<(), NvError> {
        let (_, pd0) = self.descend(va, true)?.expect("created");
        let off = 16 * pd0_index(va);
        match page_size {
            GpuPageSize::Page2M => {
                if self.rd(pd0, off) & GMMU_PTE_VALID != 0 {
                    return Err(NvError::Mmu("a 2 MiB page mapped twice"));
                }
                self.wr(pd0, off, gmmu_pte(aperture, phys, writable), 1);
            }
            GpuPageSize::Page4K => {
                let small = self.rd(pd0, off + 8);
                let pt = if gmmu_entry_aperture(small).is_sysmem() {
                    gmmu_entry_addr(small)
                } else {
                    let pt = self.new_table()?;
                    self.wr(pd0, off + 8, gmmu_pde(GmmuAperture::SysMemCoherent, pt), 1);
                    pt
                };
                let at = 8 * pt_index(va);
                if self.rd(pt, at) & GMMU_PTE_VALID != 0 {
                    return Err(NvError::Mmu("a 4 KiB page mapped twice"));
                }
                self.wr(pt, at, gmmu_pte(aperture, phys, writable), 1);
            }
        }
        Ok(())
    }

    /// Unmaps every page in the range (4 KiB or 2 MiB, as mapped) and frees the tables that
    /// become empty, up to (not including) the PDB.
    ///
    /// A table that empties is unhooked from its parent first and only set aside; once the
    /// walk is over (also when it stopped at an unmapped page) the entries are made visible,
    /// the GPU's TLB and paging-structure caches are invalidated, and only then do the tables'
    /// pages go back: the GPU can never walk a table whose memory is somebody else's.
    pub fn unmap_range(&mut self, gpu_va: u64, len: u64) -> Result<(), NvError> {
        self.check_range(gpu_va, len, 4096)?;
        let mut detached = Vec::new();
        let r = self.unmap_walk(gpu_va, gpu_va + len, &mut detached);
        fence(Ordering::Release);
        crate::invalidate_tlb(self.tx, self.pdb);
        drop(detached);
        r
    }

    fn unmap_walk(&mut self, gpu_va: u64, end: u64, detached: &mut Vec<Table<'a, T>>) -> Result<(), NvError> {
        let mut va = gpu_va;
        while va < end {
            let Some((path, pd0)) = self.descend(va, false)? else { return Err(NvError::Mmu("unmapping an unmapped page")) };
            let off = 16 * pd0_index(va);
            let small = self.rd(pd0, off + 8);
            let small_pt = gmmu_entry_aperture(small).is_sysmem().then(|| gmmu_entry_addr(small));
            let step = match small_pt {
                Some(pt) if self.rd(pt, 8 * pt_index(va)) & GMMU_PTE_VALID != 0 => {
                    self.wr(pt, 8 * pt_index(va), 0, -1);
                    if self.tables[&pt].used == 0 {
                        self.wr(pd0, off + 8, 0, -1);
                        detached.extend(self.tables.remove(&pt));
                    }
                    4096
                }
                _ if self.rd(pd0, off) & GMMU_PTE_VALID != 0 && va % GpuPageSize::Page2M.bytes() == 0 && end - va >= GpuPageSize::Page2M.bytes() => {
                    self.wr(pd0, off, 0, -1);
                    GpuPageSize::Page2M.bytes()
                }
                _ => return Err(NvError::Mmu("unmapping an unmapped page")),
            };
            // Unhook the directories that emptied, bottom up (never the PDB).
            self.prune_empty(pd0, &path, detached);
            va += step;
        }
        Ok(())
    }

    fn prune_empty(&mut self, mut child: u64, path: &[(u64, u64)], detached: &mut Vec<Table<'a, T>>) {
        for &(parent, entry) in path.iter().rev() {
            if self.tables[&child].used != 0 {
                break;
            }
            self.wr(parent, entry, 0, -1);
            detached.extend(self.tables.remove(&child));
            child = parent;
        }
    }

    /// Install one 2 MiB terminal entry per physical frame. On failure only
    /// entries installed by this call are undone.
    pub(crate) fn map_vram_frames(&mut self, va: u64, frames: &[u64], writable: bool) -> Result<(), NvError> {
        let len = frames.len() as u64 * FRAME_BYTES;
        self.check_range(va, len, FRAME_BYTES)?;
        for (i, &phys) in frames.iter().enumerate() {
            let offset = i as u64 * FRAME_BYTES;
            if let Err(e) = self.map_one(va + offset, phys, GmmuAperture::VidMem, GpuPageSize::Page2M, writable) {
                if offset != 0 {
                    self.unmap_range(va, offset)?;
                }
                return Err(e);
            }
        }
        fence(Ordering::Release);
        Ok(())
    }

    pub fn walk(&self, gpu_va: u64) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        gmmu_walk(self.pdb, gpu_va, |a| self.read_phys(a))
    }

    /// Pure-Rust page-table walker (shared with mock_hw.rs and unit tests).
    pub fn walk_raw<F: Fn(u64) -> Option<u64>>(pdb_dma: u64, gpu_va: u64, read_u64: F) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        gmmu_walk(pdb_dma, gpu_va, read_u64)
    }
}

// ---------------------------------------------------------------------------------------------
// VRAM
// ---------------------------------------------------------------------------------------------

pub const VRAM_MIN_ORDER: u32 = 12;

/// Physically contiguous ranges. Images share the same coalescing extent
/// allocator as virtual addresses, with one live entry per image.
pub struct VramAllocator {
    space: VaSpace,
    free: u64,
    live: BTreeMap<u64, u64>,
}

impl VramAllocator {
    pub fn new(size: u64) -> VramAllocator {
        let size = size & !((1 << VRAM_MIN_ORDER) - 1);
        Self { space: VaSpace::new(0, size), free: size, live: BTreeMap::new() }
    }

    /// The linear heap contracts for power-of-two blocks aligned to their size.
    pub fn alloc(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let size = bytes.max(align).max(1 << VRAM_MIN_ORDER).checked_next_power_of_two()?;
        self.alloc_extent(size, size)
    }

    pub(crate) fn alloc_extent(&mut self, bytes: u64, align: u64) -> Option<u64> {
        let size = bytes.checked_next_multiple_of(1 << VRAM_MIN_ORDER)?;
        let at = self.space.alloc_va(size, align).ok()?;
        self.free -= size;
        self.live.insert(at, size);
        Some(at)
    }

    // Frames of a virtual allocation have their own ownership record.
    pub(crate) fn take_block(&mut self, order: u32) -> Option<u64> {
        let size = 1u64 << order;
        let at = self.space.alloc_va(size, size).ok()?;
        self.free -= size;
        Some(at)
    }

    pub(crate) fn return_block(&mut self, at: u64, order: u32) {
        self.space.free_va(at, 1 << order);
        self.free += 1 << order;
    }

    pub fn free(&mut self, offset: u64) -> bool {
        let Some(size) = self.live.remove(&offset) else { return false };
        self.space.free_va(offset, size);
        self.free += size;
        true
    }

    pub(crate) fn allocation_at(&self, offset: u64) -> Option<(u64, u64)> {
        let (&start, &size) = self.live.range(..=offset).next_back()?;
        (offset - start < size).then_some((start, size))
    }

    pub fn live_count(&self) -> usize { self.live.len() }
    pub fn free_bytes(&self) -> u64 { self.free }
    pub fn size(&self) -> u64 { self.space.va_alloc_limit }
}

pub(crate) const FRAME_BYTES: u64 = GpuPageSize::Page2M.bytes();

/// A frame belongs to exactly one physical allocator until its GPU mappings retire.
pub(crate) trait VramFrames {
    fn take_frame(&mut self) -> Option<u64>;
    fn return_frame(&mut self, physical: u64);
    fn available_bytes(&self) -> u64;
}

/// Images need contiguous physical memory for the display engine. Linear
/// virtual buffers can use any remaining whole frames, even between images.
pub(crate) struct VramPagePool {
    pub base: u64,
    pub extents: VramAllocator,
}

impl VramPagePool {
    pub(crate) fn new(base: u64, bytes: u64) -> Self {
        debug_assert_eq!(base % FRAME_BYTES, 0);
        Self { base, extents: VramAllocator::new(bytes / FRAME_BYTES * FRAME_BYTES) }
    }
}

impl VramFrames for VramPagePool {
    fn take_frame(&mut self) -> Option<u64> {
        self.extents.take_block(FRAME_BYTES.trailing_zeros()).map(|offset| self.base + offset)
    }

    fn return_frame(&mut self, physical: u64) {
        self.extents.return_block(physical - self.base, FRAME_BYTES.trailing_zeros());
    }

    fn available_bytes(&self) -> u64 { self.extents.free_bytes() }
}

/// A device-owned virtually contiguous VRAM allocation. Clones refer to the
/// same allocation, so a failed free can be retried without trusting a raw VA.
#[derive(Clone, Debug)]
pub struct VirtualVramAlloc {
    va: crate::GpuPtr,
    bytes: u64,
    pub(crate) frames: std::sync::Arc<Vec<u64>>,
}

impl VirtualVramAlloc {
    pub fn gpu_ptr(&self) -> crate::GpuPtr { self.va }
    pub fn bytes(&self) -> u64 { self.bytes }
    pub fn mapped_bytes(&self) -> u64 { self.frames.len() as u64 * FRAME_BYTES }
}

pub(crate) struct VirtualVram {
    space: VaSpace,
    live: BTreeMap<u64, VirtualVramAlloc>,
}

impl VirtualVram {
    pub(crate) fn new(base: u64, limit: u64) -> Self {
        Self { space: VaSpace::new(base, limit), live: BTreeMap::new() }
    }

    pub(crate) fn reserve(&mut self, bytes: u64, pool: &mut impl VramFrames) -> Result<VirtualVramAlloc, NvError> {
        if bytes == 0 { return Err(NvError::InvalidArg("zero-byte virtual VRAM allocation")); }
        let len = bytes.checked_next_multiple_of(FRAME_BYTES).ok_or(NvError::VramOutOfMemory)?;
        if len > pool.available_bytes() { return Err(NvError::VramOutOfMemory); }
        let count = usize::try_from(len / FRAME_BYTES).map_err(|_| NvError::VramOutOfMemory)?;
        let mut frames = Vec::new();
        frames.try_reserve_exact(count).map_err(|_| NvError::VramOutOfMemory)?;
        let va = self.space.alloc_va(len, FRAME_BYTES)?;
        for _ in 0..count {
            let Some(frame) = pool.take_frame() else {
                for frame in frames { pool.return_frame(frame); }
                self.space.free_va(va, len);
                return Err(NvError::VramOutOfMemory);
            };
            frames.push(frame);
        }
        let alloc = VirtualVramAlloc { va: crate::GpuPtr(va), bytes, frames: std::sync::Arc::new(frames) };
        self.live.insert(va, alloc.clone());
        Ok(alloc)
    }

    pub(crate) fn validate(&self, alloc: &VirtualVramAlloc) -> Result<(), NvError> {
        if self.live.get(&alloc.va.0).is_some_and(|a| std::sync::Arc::ptr_eq(&a.frames, &alloc.frames)) {
            Ok(())
        } else {
            Err(NvError::InvalidArg("virtual VRAM allocation does not belong to this device"))
        }
    }

    pub(crate) fn containing(&self, va: u64, len: u64) -> Option<&VirtualVramAlloc> {
        let (&start, alloc) = self.live.range(..=va).next_back()?;
        (len != 0 && va.checked_add(len)? <= start + alloc.mapped_bytes()).then_some(alloc)
    }

    pub(crate) fn release(&mut self, alloc: VirtualVramAlloc, pool: &mut impl VramFrames) {
        self.live.remove(&alloc.va.0);
        self.space.free_va(alloc.va.0, alloc.mapped_bytes());
        for &frame in alloc.frames.iter() { pool.return_frame(frame); }
    }

    pub(crate) fn live_count(&self) -> usize { self.live.len() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SimNvTransport;

    #[test]
    fn gmmu_4level_4k_and_2m_dual_pde0_walk_and_unmap() {
        let tx = SimNvTransport::default();
        {
            let mut vas = GpuVas::new(&tx, 0x1_0000_0000, 0x100_0000_0000).unwrap();
            assert_eq!(vas.table_count(), 1, "only the PDB");
            let x = 0x20_0000_0000u64;
            // Two 2 MiB VRAM pages, then three 4 KiB system pages inside the first one's PD0 entry.
            vas.map_range(x, 0x40_0000, 4 << 20, GmmuAperture::VidMem, GpuPageSize::Page2M, true).unwrap();
            vas.map_range(x + 0x3000, 0x1_2345_6000, 3 * 4096, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true).unwrap();
            vas.map_range(0x1_0000_0000, 0x7_0000_0000, 5 * 4096, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, false).unwrap();
            // Both regions share PD2 and PD1 (PD1 entries 8 and 256), then a PD0 and a PT each.
            assert_eq!(vas.table_count(), 1 + 1 + 1 + 2 + 2);

            // The dual entry: a 2 MiB PTE in the low half, the 4 KiB PT's PDE in the high half.
            let (_, pd0) = vas.descend(x, false).unwrap().unwrap();
            let (lo, hi) = (vas.rd(pd0, 16 * pd0_index(x)), vas.rd(pd0, 16 * pd0_index(x) + 8));
            assert_eq!((lo & 1, gmmu_entry_aperture(lo), gmmu_entry_addr(lo)), (1, GmmuAperture::VidMem, 0x40_0000), "low half: the 2 MiB PTE");
            assert_eq!(gmmu_entry_aperture(hi), GmmuAperture::SysMemCoherent, "high half: the small PT");

            let s = GmmuAperture::SysMemCoherent;
            let v = GmmuAperture::VidMem;
            for (va, want) in [
                (x + 0x3000 + 0x123, Some((s, 0x1_2345_6123, GpuPageSize::Page4K, true))),
                (x + 0x5FFF, Some((s, 0x1_2345_8FFF, GpuPageSize::Page4K, true))),
                (x + 0x6000, Some((v, 0x40_6000, GpuPageSize::Page2M, true))),
                (x + 0x10_0007, Some((v, 0x50_0007, GpuPageSize::Page2M, true))),
                (x + 0x20_5555, Some((v, 0x60_5555, GpuPageSize::Page2M, true))),
                (x + 0x40_0000, None),
                (0x1_0000_4ABC, Some((s, 0x7_0000_4ABC, GpuPageSize::Page4K, false))),
                (0x1_0000_5000, None),
                (1 << 49, None),
            ] {
                assert_eq!(vas.walk(va), want, "walk of {va:#x}");
                assert_eq!(GpuVas::<SimNvTransport>::walk_raw(vas.pdb_dma(), va, |a| vas.read_phys(a)), want, "walk_raw of {va:#x}");
            }
            assert_eq!(vas.map_range(x + 0x4000, 0, 4096, s, GpuPageSize::Page4K, true), Err(NvError::Mmu("a 4 KiB page mapped twice")));
            assert_eq!(vas.map_range(x, 0, 2 << 20, v, GpuPageSize::Page2M, true), Err(NvError::Mmu("a 2 MiB page mapped twice")));
            assert!(vas.map_range(x + 0x1000, 0, 2 << 20, v, GpuPageSize::Page2M, true).is_err(), "an unaligned 2 MiB mapping");
            // A failed range leaves nothing behind: the third page collides, the first two roll back.
            let before = vas.table_count();
            assert!(vas.map_range(x + 0x1000, 0x9000_0000, 3 * 4096, s, GpuPageSize::Page4K, true).is_err());
            assert_eq!((vas.walk(x + 0x1000), vas.table_count()), (Some((v, 0x40_1000, GpuPageSize::Page2M, true)), before), "the partial mapping rolled back");

            // Unmap: the small pages first (the 2 MiB page shows through again), then the rest.
            vas.unmap_range(x + 0x3000, 3 * 4096).unwrap();
            assert_eq!(vas.walk(x + 0x3000), Some((v, 0x40_3000, GpuPageSize::Page2M, true)), "with the PT gone the 2 MiB page shows");
            assert!(vas.unmap_range(x + 0x3000, 4096).is_err(), "unmapping twice");
            vas.unmap_range(x, 4 << 20).unwrap();
            vas.unmap_range(0x1_0000_0000, 5 * 4096).unwrap();
            assert_eq!(vas.walk(x + 0x10_0000), None);
            assert_eq!(vas.table_count(), 1, "every table but the PDB freed");
            assert_eq!(tx.live_dma_allocs(), 1);
        }
        assert_eq!(tx.live_dma_allocs(), 0, "the PDB went back with the VAS");

        // The linear heap and the shared image/compute frame allocator.
        let mut a = VramAllocator::new(8 << 20);
        let x = a.alloc(5000, 256).unwrap();
        let y = a.alloc(4096, 4096).unwrap();
        let z = a.alloc(1 << 20, 1 << 20).unwrap();
        assert_eq!((x % 8192, y % 4096, z % (1 << 20)), (0, 0, 0), "blocks are aligned to their size");
        assert!(x + 8192 <= y || y + 4096 <= x, "blocks do not overlap");
        assert_eq!(a.free_bytes(), (8 << 20) - 8192 - 4096 - (1 << 20));
        assert!(a.alloc(8 << 20, 1).is_none(), "no room for the whole heap");
        assert!(a.free(y) && a.free(x) && a.free(z));
        assert!(!a.free(z), "a double free is refused");
        assert_eq!((a.free_bytes(), a.live_count()), (8 << 20, 0));
        assert_eq!(a.alloc(8 << 20, 1), Some(0), "freeing merged everything back into one block");
        let mut pool = VramPagePool::new(4 << 30, 128 << 20);
        let image = crate::surface::Surface3d::blocklinear_bytes(3840, 2160, crate::surface::SurfaceFormat::Bgra8);
        let images = [0, 1, 2].map(|i| {
            let at = pool.extents.alloc_extent(image, 4096).unwrap();
            assert_eq!(at, i * image);
            at
        });
        assert_eq!(pool.available_bytes(), (128 << 20) - 3 * image);
        let frame = pool.take_frame().unwrap();
        assert!(frame >= pool.base + 3 * image && frame % FRAME_BYTES == 0);
        for at in images { assert!(pool.extents.free(at)); }
        pool.return_frame(frame);
        assert_eq!(pool.extents.alloc_extent(128 << 20, 4096), Some(0));
        let mut odd = VramAllocator::new(12 << 10);
        assert_eq!((odd.alloc(8192, 1), odd.alloc(4096, 1), odd.alloc(4096, 1)), (Some(0), Some(8192), None), "a 12 KiB heap is an 8 KiB and a 4 KiB block");
    }

    #[test]
    fn gmmu_unmap_invalidates_tlb_before_freeing_tables_and_btreemap_deterministic() {
        use crate::regs::NV_PFB_PRI_MMU_INVALIDATE;
        use crate::transport::tap::{TapEvent, TapTransport};
        let sim = SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        let is_invalidate = |e: &TapEvent| matches!(e, TapEvent::Bar0Write(NV_PFB_PRI_MMU_INVALIDATE, _));
        let frees = |ev: &[TapEvent]| ev.iter().filter_map(|e| if let TapEvent::DmaFree(d) = e { Some(*d) } else { None }).collect::<Vec<_>>();
        {
            let mut vas = GpuVas::new(&tx, 0x1_0000_0000, 0x100_0000_0000).unwrap();
            let x = 0x20_0000_0000u64;
            // One 4 KiB page under fresh PD2, PD1, PD0 and PT pages.
            vas.map_range(x, 0x1_0000_0000, 4096, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true).unwrap();
            assert_eq!(vas.table_count(), 5);
            tx.take_events();
            vas.unmap_range(x, 4096).unwrap();
            let ev = tx.take_events();
            let inv = ev.iter().position(is_invalidate).expect("the unmap invalidated the GPU TLB");
            let freed = frees(&ev);
            assert_eq!((freed.len(), vas.table_count()), (4, 1), "the PT, PD0, PD1 and PD2 pages went back");
            assert!(ev.iter().position(|e| matches!(e, TapEvent::DmaFree(_))).is_some_and(|f| f > inv), "a table page was freed before the invalidation: {ev:?}");

            // An unmap that stops at an unmapped page still invalidates before it frees what it
            // already detached.
            vas.map_range(x, 0x1_0000_0000, 4096, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true).unwrap();
            tx.take_events();
            assert_eq!(vas.unmap_range(x, 2 * 4096), Err(NvError::Mmu("unmapping an unmapped page")));
            let ev = tx.take_events();
            let inv = ev.iter().position(is_invalidate).expect("a failed unmap invalidated too");
            assert_eq!(frees(&ev).len(), 4, "the tables the first page emptied went back");
            assert!(ev.iter().position(|e| matches!(e, TapEvent::DmaFree(_))).is_some_and(|f| f > inv), "a failed unmap freed before invalidating: {ev:?}");

            // Tables still held go back with the VAS in ascending address order, the same every run.
            for k in 0..4u64 {
                vas.map_range(x + (k << 30), 0x1_0000_0000, 4096, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true).unwrap();
            }
            tx.take_events();
        }
        let freed = frees(&tx.take_events());
        assert!(freed.len() > 4 && freed.windows(2).all(|w| w[0] < w[1]), "the VAS dropped its tables out of address order: {freed:x?}");
        assert_eq!(sim.live_dma_allocs(), 0);
    }

    #[test]
    fn gmmu_sysmem_va_limit_and_coalescing_free_va_reuse() {
        const BASE: u64 = 0x1_0000_0000;
        const LIMIT: u64 = 0x80_0000_0000;
        let tx = SimNvTransport::default();
        let mut vas = GpuVas::new(&tx, BASE, 0x100_0000_0000).unwrap();
        vas.set_va_alloc_limit(LIMIT).unwrap();
        assert!(vas.set_va_alloc_limit(BASE - 4096).is_err() && vas.set_va_alloc_limit(0x200_0000_0000).is_err(), "a limit outside the VAS");

        // The ceiling: one reservation reaches it exactly, the next byte does not fit.
        let all = vas.alloc_va(LIMIT - BASE, 4096).unwrap();
        assert_eq!(all, BASE);
        assert_eq!(vas.alloc_va(4096, 4096), Err(NvError::Mmu("the GPU VA space is full")), "nothing crosses the VRAM VA");
        vas.free_va(all, LIMIT - BASE);
        assert_eq!((vas.va_high_water(), vas.free_va_spans()), (BASE, 0), "everything back, the cursor rewound");

        // 200 rounds of pinned-style churn: mapped, unmapped and given back; the high-water mark
        // stays where the first round put it.
        let mut high = None;
        for round in 0..200u64 {
            let sizes = [4096u64, 3 * 4096, 64 << 10, 4096 * (1 + round % 5)];
            let mut got = Vec::new();
            for &n in &sizes {
                let va = vas.alloc_va(n, 1 << 16).unwrap();
                assert!(va % (1 << 16) == 0 && va + n <= LIMIT, "round {round}: {va:#x} +{n:#x}");
                vas.map_range(va, 0x9_0000_0000, n, GmmuAperture::SysMemCoherent, GpuPageSize::Page4K, true).unwrap();
                got.push((va, n));
            }
            for w in got.windows(2) {
                assert!(w[0].0 + w[0].1 <= w[1].0 || w[1].0 + w[1].1 <= w[0].0, "round {round}: overlapping reservations");
            }
            assert!(vas.va_high_water() <= BASE + (1 << 20), "round {round}: reservations crept up to {:#x}", vas.va_high_water());
            // Give back out of order: the middle ones first, so merging has work on both sides.
            for &i in &[1usize, 2, 0, 3] {
                let (va, n) = got[i];
                vas.unmap_range(va, n).unwrap();
                vas.free_va(va, n);
            }
            let h = vas.va_high_water();
            assert_eq!(*high.get_or_insert(h), h, "round {round}: the high-water mark grew");
            assert!(vas.free_va_spans() <= 1, "round {round}: adjacent spans did not merge ({})", vas.free_va_spans());
        }
        // Coalescing proper: three neighbours under a live one give one span back.
        let a = vas.alloc_va(4096, 4096).unwrap();
        let b = vas.alloc_va(4096, 4096).unwrap();
        let c = vas.alloc_va(4096, 4096).unwrap();
        let keep = vas.alloc_va(4096, 4096).unwrap();
        assert_eq!((b, c, keep), (a + 4096, a + 8192, a + 12288));
        vas.free_va(a, 4096);
        vas.free_va(c, 4096);
        assert_eq!(vas.free_va_spans(), 2);
        vas.free_va(b, 4096);
        assert_eq!(vas.free_va_spans(), 1, "a, b and c merged");
        assert_eq!(vas.alloc_va(3 * 4096, 4096).unwrap(), a, "the merged span is reused first-fit");
        assert_eq!(vas.table_count(), 1, "every churned table went back");
    }

    #[test]
    fn gmmu_alloc_and_free_va_overflow_safe() {
        let tx = SimNvTransport::default();
        let mut vas = GpuVas::new(&tx, 0x1_0000_0000, 0x100_0000_0000).unwrap();
        assert_eq!(vas.alloc_va(u64::MAX, 4096), Err(NvError::Mmu("the GPU VA space is full")), "a length that rounds past 2^64 is refused, not wrapped");
        assert_eq!(vas.alloc_va(u64::MAX - 4095, 4096), Err(NvError::Mmu("the GPU VA space is full")), "the largest page multiple does not fit either");
        let (high, spans) = (vas.va_high_water(), vas.free_va_spans());
        vas.free_va(0x1_0000_0000, u64::MAX);
        vas.free_va(u64::MAX - 4095, 8192);
        assert_eq!((vas.va_high_water(), vas.free_va_spans()), (high, spans), "an overflowing free is a no-op");
        let va = vas.alloc_va(4096, 4096).unwrap();
        assert_eq!(va, 0x1_0000_0000, "the VAS still hands out its first page");
        vas.free_va(va, 4096);
        assert_eq!(vas.va_high_water(), 0x1_0000_0000);
    }
}
