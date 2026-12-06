//! Clean-room 4-level 48-bit AMD GPU Virtual Memory (`PDB2 -> PDB1 -> PDB0 -> PTB`, 4 KiB pages)
//! for `VM_CONTEXT0` (GART) and `VM_CONTEXT1..15` (per-domain isolated address spaces with GPU W^X).
//!
//! Reference: `os/makepad_os/docs/hw/amd/gmc-vm-and-gart.md` (`amd.gmc-vm-and-gart r1`).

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
    root_pdb2: GpuBuf,
    /// All allocated page-table pages (including `root_pdb2` at index 0) for lookup & clean free.
    tables: Vec<GpuBuf>,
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
        Ok(Self { vmid, root_pdb2, tables })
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
        let i2 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i1 = ((gpu_va >> 30) & 0x1FF) as usize;
        let i0 = ((gpu_va >> 21) & 0x1FF) as usize;
        let it = ((gpu_va >> 12) & 0x1FF) as usize;

        let pdb1 = self.get_or_alloc_child(alloc, self.root_pdb2, i2)?;
        let pdb0 = self.get_or_alloc_child(alloc, pdb1, i1)?;
        let ptb = self.get_or_alloc_child(alloc, pdb0, i0)?;
        let pte_val = (phys_pa & pte::ADDR_MASK) | flags.0;
        alloc.write_u64(&ptb, it * 8, pte_val);
        Ok(())
    }

    /// Unmap one 4 KiB page at `gpu_va` (clears leaf PTE to 0).
    pub fn unmap_4k(&mut self, alloc: &mut impl GpuAlloc, gpu_va: u64) -> Result<(), AmdError> {
        if gpu_va >= MAX_GPU_VA || (gpu_va & 0xFFF) != 0 {
            return Err(AmdError::InvalidArg("unaligned GPU VA"));
        }
        let i2 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i1 = ((gpu_va >> 30) & 0x1FF) as usize;
        let i0 = ((gpu_va >> 21) & 0x1FF) as usize;
        let it = ((gpu_va >> 12) & 0x1FF) as usize;

        let step = |table: GpuBuf, idx: usize| -> Option<GpuBuf> {
            let e = alloc.read_u64(&table, idx * 8);
            if (e & pte::VALID) == 0 {
                return None;
            }
            self.find_table(e & pte::ADDR_MASK)
        };
        let Some(pdb1) = step(self.root_pdb2, i2) else { return Ok(()) };
        let Some(pdb0) = step(pdb1, i1) else { return Ok(()) };
        let Some(ptb) = step(pdb0, i0) else { return Ok(()) };
        alloc.write_u64(&ptb, it * 8, 0);
        Ok(())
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
        let i2 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i1 = ((gpu_va >> 30) & 0x1FF) as usize;
        let i0 = ((gpu_va >> 21) & 0x1FF) as usize;
        let it = ((gpu_va >> 12) & 0x1FF) as usize;

        let step = |table: GpuBuf, idx: usize| -> Option<GpuBuf> {
            let e = alloc.read_u64(&table, idx * 8);
            if (e & pte::VALID) == 0 {
                return None;
            }
            self.find_table(e & pte::ADDR_MASK)
        };
        let pdb1 = step(self.root_pdb2, i2)?;
        let pdb0 = step(pdb1, i1)?;
        let ptb = step(pdb0, i0)?;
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
    pub fn disable_context(&self, mmio: &impl Mmio, bases: &RegBases) {
        let v = u32::from(self.vmid);
        for hub_base in [bases.mmhub_seg0, bases.gc_seg0 + 0x2000] {
            mmio.w32(RegBases::reg(hub_base, vm::VM_CONTEXT0_CNTL_DW + v), 0);
        }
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
        for hub_base in [bases.mmhub_seg0, bases.gc_seg0 + 0x2000] {
            mmio.w32(RegBases::reg(hub_base, vm::VM_INVALIDATE_ENG0_REQ_DW), req);
            let ok = poll(clock, 50_000_000, 1_000, || {
                (mmio.r32(RegBases::reg(hub_base, vm::VM_INVALIDATE_ENG0_ACK_DW)) & ack_bit) != 0
            });
            if !ok {
                return Err(AmdError::Timeout("VM_INVALIDATE_ENG0_ACK"));
            }
        }
        Ok(())
    }

    /// Release all allocated page-table buffers back to `alloc`.
    pub fn free_tables(&mut self, alloc: &mut impl GpuAlloc) {
        for tbl in self.tables.drain(..) {
            alloc.free_gpu(tbl);
        }
    }
}
