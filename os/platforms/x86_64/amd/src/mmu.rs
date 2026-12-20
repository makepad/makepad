//! Clean-room 4-level 48-bit AMD GPU Virtual Memory (`PDB2 -> PDB1 -> PDB0 -> PTB`, 4 KiB pages)
//! for `VM_CONTEXT0` (GART) and `VM_CONTEXT1..15` (per-domain isolated address spaces with GPU W^X).
//!
//! Reference: `os/docs/hw/amd/gmc-vm-and-gart.md` (`amd.gmc-vm-and-gart r1`).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::regs::{vm, RegBases};
use crate::{poll, AmdError, GpuAlloc, GpuBuf};

/// GPU page size (4 KiB).
pub const PAGE_SIZE: usize = 4096;
/// Maximum supported GPU virtual address (48-bit canonical AMD GPU VA space).
pub const MAX_GPU_VA: u64 = 1u64 << 48;
/// Maximum number of concurrent hardware VMIDs (`0` = GART, `1..=15` = isolated domain spaces).
pub const MAX_VMIDS: u8 = 16;

/// GPU VA window reserved for [`AmdVmSpace::map_external_chunks`]. Identity maps of bus
/// addresses stay far below it.
pub const EXTERNAL_VA_BASE: u64 = 1u64 << 46;
/// End (exclusive) of the external-mapping window.
pub const EXTERNAL_VA_END: u64 = 1u64 << 47;
const EXTERNAL_VA_ALIGN: u64 = 2 << 20;

/// One physically contiguous block of DMA memory owned by the caller (for example a 2 MiB or
/// 4 MiB piece of a surface larger than the largest contiguous allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalChunk {
    /// 4 KiB-aligned bus address.
    pub bus: u64,
    /// Power-of-two length of at least 4 KiB.
    pub len: usize,
}

/// Validate `chunks` and return their total length in bytes.
fn external_len(chunks: &[ExternalChunk]) -> Result<u64, AmdError> {
    let mut total = 0u64;
    for chunk in chunks {
        let len = chunk.len as u64;
        if chunk.len < PAGE_SIZE || !chunk.len.is_power_of_two() || chunk.bus & 0xFFF != 0
            || chunk.bus.checked_add(len).is_none_or(|end| end > MAX_GPU_VA)
        {
            return Err(AmdError::InvalidArg("external chunk"));
        }
        total = total.checked_add(len).ok_or(AmdError::InvalidArg("external mapping length"))?;
    }
    if total == 0 {
        return Err(AmdError::InvalidArg("empty external mapping"));
    }
    Ok(total)
}

/// 64-bit AMD GPU PDE/PTE bit constants.
pub mod pte {
    pub const VALID: u64 = 1 << 0;
    pub const SYSTEM: u64 = 1 << 1;
    pub const SNOOPED: u64 = 1 << 2;
    pub const TMZ: u64 = 1 << 3;
    pub const EXECUTABLE: u64 = 1 << 4;
    pub const READABLE: u64 = 1 << 5;
    pub const WRITEABLE: u64 = 1 << 6;
    pub const FRAGMENT_SHIFT: u32 = 7;
    pub const PRT: u64 = 1 << 51;
    pub const PDE_IS_PTE: u64 = 1 << 54;
    pub const MTYPE_SHIFT: u32 = 57;
    pub const MTYPE_NC: u64 = 0 << MTYPE_SHIFT;
    pub const MTYPE_RW: u64 = 1 << MTYPE_SHIFT;
    pub const MTYPE_CC: u64 = 2 << MTYPE_SHIFT;
    pub const MTYPE_UC: u64 = 3 << MTYPE_SHIFT;
    pub const ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;
}

/// High-level page permissions for GPU VM mappings (enforcing GPU W^X by construction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmFlags(pub u64);

impl VmFlags {
    /// Executable shader code in coherent system RAM: readable + executable, NOT writable (GPU W^X).
    pub const SHADER_RX: Self = Self(
        pte::VALID | pte::SYSTEM | pte::SNOOPED | pte::READABLE | pte::EXECUTABLE | pte::MTYPE_NC,
    );
    /// Read-only DMA buffer (vertex, index, uniform, sampled texture, command ring): readable only.
    pub const DMA_RO: Self = Self(
        pte::VALID | pte::SYSTEM | pte::SNOOPED | pte::READABLE | pte::MTYPE_NC,
    );
    /// Read-write DMA buffer (render target, storage buffer, fence page): readable + writable, NX.
    pub const DMA_RW: Self = Self(
        pte::VALID | pte::SYSTEM | pte::SNOOPED | pte::READABLE | pte::WRITEABLE | pte::MTYPE_NC,
    );
    /// Local VRAM read-write mapping (`SYSTEM = 0`).
    pub const VRAM_RW: Self = Self(
        pte::VALID | pte::READABLE | pte::WRITEABLE | pte::MTYPE_RW,
    );
    /// Local VRAM executable shader mapping (`SYSTEM = 0`, GPU W^X).
    pub const VRAM_RX: Self = Self(
        pte::VALID | pte::READABLE | pte::EXECUTABLE | pte::MTYPE_NC,
    );

    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.0 & pte::VALID) != 0
    }
    #[inline]
    pub const fn is_readable(self) -> bool {
        (self.0 & pte::READABLE) != 0
    }
    #[inline]
    pub const fn is_writeable(self) -> bool {
        (self.0 & pte::WRITEABLE) != 0
    }
    #[inline]
    pub const fn is_executable(self) -> bool {
        (self.0 & pte::EXECUTABLE) != 0
    }
    #[inline]
    pub const fn is_system(self) -> bool {
        (self.0 & pte::SYSTEM) != 0
    }
}

/// One 4-level 48-bit AMD GPU address space bound to `VM_CONTEXT{vmid}` (`0..=15`).
pub struct AmdVmSpace {
    pub vmid: u8,
    pub(crate) retiring: bool,
    root_pdb2: GpuBuf,
    /// All allocated page-table pages (including `root_pdb2` at index 0) for lookup & clean free.
    tables: Vec<GpuBuf>,
    /// `(va, len)` of external mappings, sorted by VA. A range stays reserved until its
    /// invalidation is acknowledged.
    external: Vec<(u64, u64)>,
}

impl AmdVmSpace {
    /// Allocate a new empty 4-level page-table hierarchy (`root_pdb2`) for `vmid` (`0..=15`).
    pub fn new(vmid: u8, alloc: &mut impl GpuAlloc) -> Result<Self, AmdError> {
        if vmid >= MAX_VMIDS {
            return Err(AmdError::InvalidArg("vmid out of 0..=15"));
        }
        let root_pdb2 = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(AmdError::OutOfMemory)?;
        let mut tables = Vec::new();
        tables.push(root_pdb2);
        Ok(Self { vmid, retiring: false, root_pdb2, tables, external: Vec::new() })
    }

    /// Staging only. The caller discards the entire unpublished VM on any error.
    pub(crate) fn alloc_ring_buffers(
        &mut self,
        alloc: &mut impl GpuAlloc,
        ring_dwords: usize,
    ) -> Result<(GpuBuf, GpuBuf), AmdError> {
        let bytes = ring_dwords.checked_mul(4).ok_or(AmdError::InvalidArg("ring size"))?;
        let ring = alloc.alloc_gpu(bytes.max(PAGE_SIZE), PAGE_SIZE).ok_or(AmdError::OutOfMemory)?;
        let Some(wb) = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE) else {
            alloc.free_gpu(ring);
            return Err(AmdError::OutOfMemory);
        };
        if let Err(e) = self.map_buf_identity(alloc, &ring, VmFlags::DMA_RO)
            .and_then(|_| self.map_buf_identity(alloc, &wb, VmFlags::DMA_RW))
        {
            alloc.free_gpu(wb);
            alloc.free_gpu(ring);
            return Err(e);
        }
        Ok((ring, wb))
    }

    /// Physical address of the root `PDB2` page table.
    pub const fn root_pa(&self) -> u64 {
        self.root_pdb2.pa
    }

    /// Number of allocated 4 KiB page-table pages in this address space.
    pub fn table_count(&self) -> usize {
        self.tables.len()
    }

    fn find_table(&self, pa: u64) -> Option<GpuBuf> {
        self.tables.iter().copied().find(|b| b.pa == pa)
    }

    fn get_or_alloc_child(
        &mut self,
        alloc: &mut impl GpuAlloc,
        parent: GpuBuf,
        idx: usize,
    ) -> Result<GpuBuf, AmdError> {
        let entry = alloc.read_u64(&parent, idx * 8);
        if (entry & pte::VALID) != 0 {
            let child_pa = entry & pte::ADDR_MASK;
            return self
                .find_table(child_pa)
                .ok_or(AmdError::InvalidArg("page table child PA not tracked"));
        }
        let child = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(AmdError::OutOfMemory)?;
        let pde = (child.pa & pte::ADDR_MASK) | pte::VALID | pte::SYSTEM | pte::SNOOPED;
        alloc.write_u64(&parent, idx * 8, pde);
        self.tables.push(child);
        Ok(child)
    }

    fn get_or_alloc_leaf(&mut self, alloc: &mut impl GpuAlloc, va: u64) -> Result<GpuBuf, AmdError> {
        let mut table = self.root_pdb2;
        for shift in [39, 30, 21] {
            table = self.get_or_alloc_child(alloc, table, ((va >> shift) & 0x1FF) as usize)?;
        }
        Ok(table)
    }

    /// Map discontiguous `chunks` back to back into one free range of the external window and
    /// return its base VA. Pages are system memory and never executable. `non_cached` selects
    /// unsnooped `MTYPE_UC` for write-combined scanout memory.
    ///
    /// All page tables are allocated before the first leaf PTE, so an error maps nothing.
    /// The caller flushes the TLB before using the range and keeps the chunks allocated until
    /// [`Self::unmap_external_chunks`] succeeds.
    pub fn map_external_chunks(
        &mut self,
        alloc: &mut impl GpuAlloc,
        chunks: &[ExternalChunk],
        writable: bool,
        non_cached: bool,
    ) -> Result<u64, AmdError> {
        let total = external_len(chunks)?;
        let mut base = EXTERNAL_VA_BASE;
        let mut slot = 0;
        for &(va, len) in &self.external {
            if va - base >= total {
                break;
            }
            base = (va + len).next_multiple_of(EXTERNAL_VA_ALIGN);
            slot += 1;
        }
        if base >= EXTERNAL_VA_END || total > EXTERNAL_VA_END - base {
            return Err(AmdError::OutOfMemory);
        }
        self.external.try_reserve(1).map_err(|_| AmdError::OutOfMemory)?;
        let mut va = base;
        while va < base + total {
            self.get_or_alloc_leaf(alloc, va)?;
            va += EXTERNAL_VA_ALIGN;
        }
        let mut flags = if writable { VmFlags::DMA_RW } else { VmFlags::DMA_RO };
        if non_cached {
            flags.0 = (flags.0 & !(pte::SNOOPED | (7 << pte::MTYPE_SHIFT))) | pte::MTYPE_UC;
        }
        let mut va = base;
        for chunk in chunks {
            self.map_range(alloc, va, chunk.bus, chunk.len, flags)?;
            va += chunk.len as u64;
        }
        self.external.insert(slot, (base, total));
        Ok(base)
    }

    /// Clear an external mapping and invalidate its TLB entries. On error the VA range stays
    /// reserved and the caller must keep the chunks allocated; calling again retries.
    pub fn unmap_external_chunks(
        &mut self,
        alloc: &mut impl GpuAlloc,
        mmio: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        va: u64,
        total_len: usize,
    ) -> Result<(), AmdError> {
        let range = (va, total_len as u64);
        let Some(slot) = self.external.iter().position(|&m| m == range) else {
            return Err(AmdError::InvalidArg("unknown external mapping"));
        };
        self.unmap_range(alloc, va, total_len)?;
        self.flush_tlb(mmio, clock, bases)?;
        self.external.remove(slot);
        Ok(())
    }

    /// Map one 4 KiB page `gpu_va -> phys_pa` with `flags`.
    /// Rejects W+X mappings (`WRITEABLE | EXECUTABLE`) to enforce GPU W^X!
    pub fn map_4k(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        phys_pa: u64,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        if gpu_va >= MAX_GPU_VA || (gpu_va & 0xFFF) != 0 || (phys_pa & 0xFFF) != 0 {
            return Err(AmdError::InvalidArg("unaligned or out-of-range 4K GPU VM address"));
        }
        if flags.is_writeable() && flags.is_executable() {
            return Err(AmdError::InvalidArg("GPU W^X violation: page cannot be both W and X"));
        }
        let it = ((gpu_va >> 12) & 0x1FF) as usize;
        let ptb = self.get_or_alloc_leaf(alloc, gpu_va)?;
        let pte_val = (phys_pa & pte::ADDR_MASK) | flags.0;
        alloc.write_u64(&ptb, it * 8, pte_val);
        Ok(())
    }

    /// Unmap one 4 KiB page at `gpu_va` (clears leaf PTE to 0).
    pub fn unmap_4k(&mut self, alloc: &mut impl GpuAlloc, gpu_va: u64) -> Result<(), AmdError> {
        if gpu_va >= MAX_GPU_VA || (gpu_va & 0xFFF) != 0 {
            return Err(AmdError::InvalidArg("unaligned GPU VA"));
        }
        self.unmap_range(alloc, gpu_va, PAGE_SIZE)
    }

    /// Clear the pages touched by a mapping, including any prefix installed before an OOM.
    /// Walk each leaf table once. Absent subtrees need no allocation or invalidation writes.
    pub fn unmap_range(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        len: usize,
    ) -> Result<(), AmdError> {
        let mut va = gpu_va & !0xFFF;
        let end = gpu_va.saturating_add(len as u64).min(MAX_GPU_VA);
        while va < end && len != 0 {
            let first = ((va >> 12) & 0x1FF) as usize;
            let count = (512 - first).min((end - va).div_ceil(PAGE_SIZE as u64) as usize);
            if let Some(table) = self.leaf_table(alloc, va)? {
                alloc.write_buf(&table, first * 8, &[0; PAGE_SIZE][..count * 8]);
            }
            va += (count * PAGE_SIZE) as u64;
        }
        Ok(())
    }

    fn leaf_table(&self, alloc: &impl GpuAlloc, va: u64) -> Result<Option<GpuBuf>, AmdError> {
        let mut table = self.root_pdb2;
        for shift in [39, 30, 21] {
            let idx = ((va >> shift) & 0x1FF) as usize;
            let entry = alloc.read_u64(&table, idx * 8);
            if entry & pte::VALID == 0 {
                return Ok(None);
            }
            table = self.find_table(entry & pte::ADDR_MASK)
                .ok_or(AmdError::InvalidArg("page table child PA not tracked"))?;
        }
        Ok(Some(table))
    }

    /// Map a contiguous physical range `[phys_pa, phys_pa + len)` at `[gpu_va, gpu_va + len)`.
    pub fn map_range(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        phys_pa: u64,
        len: usize,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        let base_va = gpu_va & !0xFFF;
        let base_pa = phys_pa & !0xFFF;
        let offset = (gpu_va & 0xFFF) as usize;
        let total = offset.checked_add(len).ok_or(AmdError::InvalidArg("map_range overflow"))?;
        let pages = total.div_ceil(PAGE_SIZE);
        for p in 0..pages {
            let off = (p * PAGE_SIZE) as u64;
            self.map_4k(alloc, base_va + off, base_pa + off, flags)?;
        }
        Ok(())
    }

    /// Identity-map `[pa, pa + len)` (`gpu_va == pa`).
    pub fn map_range_identity(
        &mut self,
        alloc: &mut impl GpuAlloc,
        pa: u64,
        len: usize,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        self.map_range(alloc, pa, pa, len, flags)
    }

    /// Identity-map an entire [`GpuBuf`].
    pub fn map_buf_identity(
        &mut self,
        alloc: &mut impl GpuAlloc,
        buf: &GpuBuf,
        flags: VmFlags,
    ) -> Result<(), AmdError> {
        self.map_range_identity(alloc, buf.pa, buf.len, flags)
    }

    /// Walk the 4-level page tables in software and translate `gpu_va` to `(phys_pa, flags)`.
    pub fn translate(&self, alloc: &impl GpuAlloc, gpu_va: u64) -> Option<(u64, VmFlags)> {
        if gpu_va >= MAX_GPU_VA {
            return None;
        }
        let ptb = self.leaf_table(alloc, gpu_va).ok()??;
        let it = ((gpu_va >> 12) & 0x1FF) as usize;
        let leaf = alloc.read_u64(&ptb, it * 8);
        if (leaf & pte::VALID) == 0 {
            return None;
        }
        let pa = (leaf & pte::ADDR_MASK) | (gpu_va & 0xFFF);
        Some((pa, VmFlags(leaf & !pte::ADDR_MASK)))
    }

    /// Program `VM_CONTEXT{vmid}_*` registers on both GCVM and MMHUB so hardware uses `root_pdb2`.
    pub fn program_context(&self, mmio: &impl Mmio, bases: &RegBases) {
        let v = u32::from(self.vmid);
        let root_val = (self.root_pdb2.pa & pte::ADDR_MASK) | pte::SYSTEM | pte::SNOOPED;
        let end_page = (MAX_GPU_VA >> 12) - 1;

        for hub_base in [bases.mmhub_seg0, bases.gc_seg0 + 0x2000] {
            mmio.w32(RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_START_LO_DW + v), 0);
            mmio.w32(RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_START_HI_DW + v), 0);
            mmio.w32(
                RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_END_LO_DW + v),
                end_page as u32,
            );
            mmio.w32(
                RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_END_HI_DW + v),
                (end_page >> 32) as u32,
            );
            mmio.w32(
                RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_BASE_LO_DW + v),
                root_val as u32,
            );
            mmio.w32(
                RegBases::reg(hub_base, vm::VM_CONTEXT0_PAGE_TABLE_BASE_HI_DW + v),
                (root_val >> 32) as u32,
            );
            mmio.w32(
                RegBases::reg(hub_base, vm::VM_CONTEXT0_CNTL_DW + v),
                vm::CNTL_4LEVEL_FULL_PROTECTION,
            );
        }
    }

    /// Disable `VM_CONTEXT{vmid}` in hardware before releasing its page tables.
    pub fn disable_context(&self, mmio: &impl Mmio, bases: &RegBases) -> bool {
        let v = u32::from(self.vmid);
        let mut disabled = true;
        for hub_base in [bases.mmhub_seg0, bases.gc_seg0 + 0x2000] {
            let cntl = RegBases::reg(hub_base, vm::VM_CONTEXT0_CNTL_DW + v);
            mmio.w32(cntl, 0);
            disabled &= mmio.r32(cntl) & vm::CNTL_ENABLE_CONTEXT == 0;
        }
        disabled
    }

    /// Flush GPU TLBs for `self.vmid` via `VM_INVALIDATE_ENG0_REQ` and wait for `ACK`.
    pub fn flush_tlb(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
    ) -> Result<(), AmdError> {
        let req = vm::inv_req_for_vmid(self.vmid);
        let ack_bit = 1u32 << self.vmid;
        let hubs = [bases.mmhub_seg0, bases.gc_seg0 + 0x2000];
        for hub in hubs {
            mmio.w32(RegBases::reg(hub, vm::VM_INVALIDATE_ENG0_REQ_DW), req);
        }
        if !poll(clock, 50_000_000, 1_000, || {
            hubs.iter().all(|&hub| {
                let ack = mmio.r32(RegBases::reg(hub, vm::VM_INVALIDATE_ENG0_ACK_DW));
                ack != u32::MAX && ack & ack_bit != 0
            })
        }) {
            return Err(AmdError::Timeout("VM_INVALIDATE_ENG0_ACK"));
        }
        Ok(())
    }

    /// Release all allocated page-table buffers back to `alloc`.
    pub(crate) fn free_tables(&mut self, alloc: &mut impl GpuAlloc) {
        for tbl in self.tables.drain(..) {
            alloc.free_gpu(tbl);
        }
    }
}
