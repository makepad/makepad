//! Clean-room Intel Global GTT (`GGTT`) and 4-level 48-bit Per-Process GTT (`PPGTT`)
//! (`PML4 -> PDP -> PD -> PT`) with strict GPU W^X enforcement and `GFX_TLB_INV` flushing.
//!
//! Reference: `os/makepad_os/docs/hw/intel/pci-and-gtt-ppgtt.md` (`intel.pci-and-gtt-ppgtt r1`).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::forcewake::{ForcewakeDomain, ForcewakeGuard};
use crate::pci::IntelGpuGen;
use crate::regs::tlb;
use crate::{poll, GpuAlloc, GpuBuf, IntelError};

/// Standard 4 KiB GPU page size.
pub const PAGE_SIZE: usize = 4096;
/// Maximum 48-bit canonical Intel PPGTT virtual address (`256 TiB`).
pub const MAX_PPGTT_VA: u64 = 1u64 << 48;
/// Maximum GGTT virtual address (`4 GiB`, 32-bit GGTT offsets used by `RING_START` and `PLANE_SURF`).
pub const MAX_GGTT_VA: u64 = 1u64 << 32;

/// 64-bit Intel GGTT / PPGTT PTE bit layout.
pub mod pte {
    /// Page present (`bit 0`).
    pub const PRESENT: u64 = 1 << 0;
    /// Read/Write permission (`bit 1`, PPGTT).
    pub const WRITABLE: u64 = 1 << 1;
    /// Local discrete memory (`LMEM`, `bit 1` in GGTT / `bit 11` in PPGTT).
    pub const GGTT_LOCAL_MEM: u64 = 1 << 1;
    pub const PPGTT_LOCAL_MEM: u64 = 1 << 11;
    /// PAT caching attribute bits `[4:3]` (Gen12/Xe-HPG/Xe-LPG/Xe2 PAT0=WB, PAT1=WC, PAT2=UC).
    pub const PAT_WB: u64 = 0 << 3;
    pub const PAT_WC: u64 = 1 << 3;
    pub const PAT_UC: u64 = 2 << 3;
    /// Software/driver-enforced GPU W^X execution permission tag in unused high PTE bit `[58]`.
    /// Checked by [`PpgttSpace::map_4k`] and [`crate::mock_hw::MockIntelHw`] to guarantee a page
    /// is never simultaneously writable (`bit 1`) and shader-executable (`bit 58`).
    pub const EXECUTABLE: u64 = 1 << 58;
    /// 4 KiB-aligned 48-bit physical address mask (`bits [47:12]`).
    pub const ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;
}

/// High-level page permissions for Intel PPGTT mappings (GPU W^X enforced at map time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PteFlags(pub u64);

impl PteFlags {
    /// Executable EU/XVE shader code in coherent system RAM: present + executable, NEVER writable (W^X).
    pub const SHADER_RX: Self = Self(pte::PRESENT | pte::EXECUTABLE | pte::PAT_WB);
    /// Read-only GPU DMA buffer (vertex, index, uniform, sampled texture, batch buffer).
    pub const DMA_RO: Self = Self(pte::PRESENT | pte::PAT_WB);
    /// Read-write GPU DMA buffer (render target, storage buffer, fence page, HWSP), NX.
    pub const DMA_RW: Self = Self(pte::PRESENT | pte::WRITABLE | pte::PAT_WB);
    /// Write-combining read-write DMA buffer (scanout framebuffer), NX.
    pub const DMA_RW_WC: Self = Self(pte::PRESENT | pte::WRITABLE | pte::PAT_WC);
    /// Discrete Arc LMEM read-write mapping, NX.
    pub const LMEM_RW: Self = Self(pte::PRESENT | pte::WRITABLE | pte::PPGTT_LOCAL_MEM | pte::PAT_WB);
    /// Discrete Arc LMEM executable shader mapping (GPU W^X).
    pub const LMEM_RX: Self = Self(pte::PRESENT | pte::EXECUTABLE | pte::PPGTT_LOCAL_MEM | pte::PAT_WB);

    #[inline]
    pub const fn is_present(self) -> bool {
        (self.0 & pte::PRESENT) != 0
    }
    #[inline]
    pub const fn is_writable(self) -> bool {
        (self.0 & pte::WRITABLE) != 0
    }
    #[inline]
    pub const fn is_executable(self) -> bool {
        (self.0 & pte::EXECUTABLE) != 0
    }
    #[inline]
    pub const fn is_lmem(self) -> bool {
        (self.0 & pte::PPGTT_LOCAL_MEM) != 0
    }
}

/// Global GTT (`GGTT`) 64-bit PTE manager over the upper half of BAR0 (`GTTMMADR`).
///
/// Allocates 4 KiB-aligned 32-bit GGTT offsets for ring buffers, HWSPs, LRCs, GuC CTBs,
/// and display scanout surfaces (`PLANE_SURF`). Reserves the first 16 MiB (`0x0000_0000..0x0100_0000`)
/// so firmware/UEFI GOP stolen scanout allocations at low GGTT offsets are never clobbered.
pub struct Ggtt {
    /// Number of 4 KiB GGTT PTE slots available in the BAR0 GGTT window.
    total_pages: u32,
    /// Next free GGTT page index for driver bump allocation.
    next_page: u32,
    /// First page available for driver allocations (above reserved UEFI GOP region).
    alloc_base_page: u32,
}

impl Ggtt {
    /// Create a GGTT manager covering `ggtt_pte_bytes` (each 8 bytes maps one 4 KiB page).
    /// Reserves lower `reserved_bytes` (e.g. 16 MiB for UEFI GOP, capped to 1/4 of aperture).
    pub fn new(ggtt_pte_bytes: u64, reserved_bytes: u64) -> Result<Self, IntelError> {
        let total_pages = (ggtt_pte_bytes / 8).min(MAX_GGTT_VA / PAGE_SIZE as u64) as u32;
        if total_pages < 64 {
            return Err(IntelError::InvalidBar("GGTT window too small (< 64 pages)"));
        }
        let max_reserved = total_pages / 4;
        let reserved_pages = ((reserved_bytes / PAGE_SIZE as u64) as u32).min(max_reserved).max(16);
        Ok(Self {
            total_pages,
            next_page: reserved_pages,
            alloc_base_page: reserved_pages,
        })
    }

    /// Total GGTT aperture capacity in bytes (`total_pages * 4 KiB`).
    pub const fn aperture_bytes(&self) -> u64 {
        (self.total_pages as u64) * (PAGE_SIZE as u64)
    }

    /// First GGTT byte offset used by driver allocations.
    pub const fn alloc_base(&self) -> u32 {
        self.alloc_base_page * (PAGE_SIZE as u32)
    }

    /// Write one 64-bit GGTT PTE mapping `ggtt_va` -> `phys_pa`.
    pub fn map_4k(
        &self,
        ggtt_mmio: &impl Mmio,
        ggtt_va: u32,
        phys_pa: u64,
        lmem: bool,
    ) -> Result<(), IntelError> {
        if (ggtt_va & 0xFFF) != 0 || (phys_pa & 0xFFF) != 0 {
            return Err(IntelError::InvalidArg("unaligned GGTT VA or PA"));
        }
        let page = ggtt_va >> 12;
        if page >= self.total_pages {
            return Err(IntelError::GgttOutOfSpace);
        }
        let mut entry = (phys_pa & pte::ADDR_MASK) | pte::PRESENT | pte::PAT_WC;
        if lmem {
            entry |= pte::GGTT_LOCAL_MEM;
        }
        let pte_off = page * 8;
        ggtt_mmio.w64(pte_off, entry);
        Ok(())
    }

    /// Read back a 64-bit GGTT PTE and translate `ggtt_va` to its physical address.
    pub fn translate(&self, ggtt_mmio: &impl Mmio, ggtt_va: u32) -> Option<u64> {
        let page = ggtt_va >> 12;
        if page >= self.total_pages {
            return None;
        }
        let entry = ggtt_mmio.r64(page * 8);
        if (entry & pte::PRESENT) == 0 {
            return None;
        }
        Some((entry & pte::ADDR_MASK) | u64::from(ggtt_va & 0xFFF))
    }

    /// Allocate a contiguous GGTT range and map `[phys_pa, phys_pa + len)` into it.
    /// Returns the 4 KiB-aligned 32-bit GGTT offset.
    pub fn alloc_and_map(
        &mut self,
        ggtt_mmio: &impl Mmio,
        phys_pa: u64,
        len: usize,
        lmem: bool,
    ) -> Result<u32, IntelError> {
        if (phys_pa & 0xFFF) != 0 || len == 0 {
            return Err(IntelError::InvalidArg("GGTT mapping requires 4K-aligned PA and non-zero len"));
        }
        let pages = len.div_ceil(PAGE_SIZE) as u32;
        let start_page = self.next_page;
        let end_page = start_page.checked_add(pages).ok_or(IntelError::GgttOutOfSpace)?;
        if end_page > self.total_pages {
            return Err(IntelError::GgttOutOfSpace);
        }
        for i in 0..pages {
            let va = (start_page + i) * (PAGE_SIZE as u32);
            let pa = phys_pa + u64::from(i) * (PAGE_SIZE as u64);
            self.map_4k(ggtt_mmio, va, pa, lmem)?;
        }
        self.next_page = end_page;
        Ok(start_page * (PAGE_SIZE as u32))
    }

    /// Allocate and map a [`GpuBuf`] into GGTT, returning its 32-bit GGTT offset.
    pub fn alloc_and_map_buf(
        &mut self,
        ggtt_mmio: &impl Mmio,
        buf: &GpuBuf,
    ) -> Result<u32, IntelError> {
        self.alloc_and_map(ggtt_mmio, buf.pa, buf.len, false)
    }

    /// Flush posted GGTT writes via `GFX_FLSH_CNTL_GEN6`.
    pub fn flush(&self, mmio: &impl Mmio) {
        mmio.w32(tlb::GFX_FLSH_CNTL_GEN6, 1);
        let _ = mmio.r32(tlb::GFX_FLSH_CNTL_GEN6);
    }
}

/// 4-level 48-bit Intel Per-Process GTT (`PML4 -> PDP -> PD -> PT`) with strict GPU W^X.
pub struct PpgttSpace {
    pub domain_id: u16,
    root_pml4: GpuBuf,
    /// All allocated 4 KiB page-table pages (with `root_pml4` at index 0) for walk & cleanup.
    tables: Vec<GpuBuf>,
}

impl PpgttSpace {
    /// Allocate a new empty 4-level 48-bit PPGTT (`root_pml4`) for `domain_id`.
    pub fn new(domain_id: u16, alloc: &mut impl GpuAlloc) -> Result<Self, IntelError> {
        let root_pml4 = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(IntelError::OutOfMemory)?;
        let mut tables = Vec::new();
        tables.push(root_pml4);
        Ok(Self { domain_id, root_pml4, tables })
    }

    /// 4 KiB-aligned physical address of the root `PML4` table.
    #[inline]
    pub const fn root_pa(&self) -> u64 {
        self.root_pml4.pa
    }

    /// Number of allocated 4 KiB page-table pages in this PPGTT.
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
    ) -> Result<GpuBuf, IntelError> {
        let entry = alloc.read_u64(&parent, idx * 8);
        if (entry & pte::PRESENT) != 0 {
            let child_pa = entry & pte::ADDR_MASK;
            return self
                .find_table(child_pa)
                .ok_or(IntelError::InvalidArg("PPGTT child table PA not tracked"));
        }
        let child = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(IntelError::OutOfMemory)?;
        let pde = (child.pa & pte::ADDR_MASK) | pte::PRESENT | pte::WRITABLE | pte::PAT_WB;
        alloc.write_u64(&parent, idx * 8, pde);
        self.tables.push(child);
        Ok(child)
    }

    /// Map one 4 KiB page `gpu_va -> phys_pa` with `flags`.
    /// Strictly enforces GPU W^X: rejects any page with both `WRITABLE` and `EXECUTABLE`.
    pub fn map_4k(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        phys_pa: u64,
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        if gpu_va >= MAX_PPGTT_VA || (gpu_va & 0xFFF) != 0 || (phys_pa & 0xFFF) != 0 {
            return Err(IntelError::InvalidArg("unaligned or out-of-range 48-bit PPGTT address"));
        }
        if !flags.is_present() {
            return Err(IntelError::InvalidArg("PPGTT map_4k requires PRESENT flag"));
        }
        if flags.is_writable() && flags.is_executable() {
            return Err(IntelError::WxViolation { va: gpu_va });
        }

        let i_pml4 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i_pdp = ((gpu_va >> 30) & 0x1FF) as usize;
        let i_pd = ((gpu_va >> 21) & 0x1FF) as usize;
        let i_pt = ((gpu_va >> 12) & 0x1FF) as usize;

        let pdp = self.get_or_alloc_child(alloc, self.root_pml4, i_pml4)?;
        let pd = self.get_or_alloc_child(alloc, pdp, i_pdp)?;
        let pt = self.get_or_alloc_child(alloc, pd, i_pd)?;
        let leaf = (phys_pa & pte::ADDR_MASK) | flags.0;
        alloc.write_u64(&pt, i_pt * 8, leaf);
        Ok(())
    }

    /// Unmap one 4 KiB page at `gpu_va` (zeroes the leaf PTE).
    pub fn unmap_4k(&mut self, alloc: &mut impl GpuAlloc, gpu_va: u64) -> Result<(), IntelError> {
        if gpu_va >= MAX_PPGTT_VA || (gpu_va & 0xFFF) != 0 {
            return Err(IntelError::InvalidArg("unaligned PPGTT VA"));
        }
        let i_pml4 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i_pdp = ((gpu_va >> 30) & 0x1FF) as usize;
        let i_pd = ((gpu_va >> 21) & 0x1FF) as usize;
        let i_pt = ((gpu_va >> 12) & 0x1FF) as usize;

        let step = |table: GpuBuf, idx: usize| -> Option<GpuBuf> {
            let e = alloc.read_u64(&table, idx * 8);
            if (e & pte::PRESENT) == 0 {
                return None;
            }
            self.find_table(e & pte::ADDR_MASK)
        };
        let Some(pdp) = step(self.root_pml4, i_pml4) else { return Ok(()) };
        let Some(pd) = step(pdp, i_pdp) else { return Ok(()) };
        let Some(pt) = step(pd, i_pd) else { return Ok(()) };
        alloc.write_u64(&pt, i_pt * 8, 0);
        Ok(())
    }

    /// Map a contiguous physical range `[phys_pa, phys_pa + len)` at `[gpu_va, gpu_va + len)`.
    pub fn map_range(
        &mut self,
        alloc: &mut impl GpuAlloc,
        gpu_va: u64,
        phys_pa: u64,
        len: usize,
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        let base_va = gpu_va & !0xFFF;
        let base_pa = phys_pa & !0xFFF;
        let offset = (gpu_va & 0xFFF) as usize;
        let total = offset.checked_add(len).ok_or(IntelError::InvalidArg("map_range overflow"))?;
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
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        self.map_range(alloc, pa, pa, len, flags)
    }

    /// Identity-map an entire [`GpuBuf`].
    pub fn map_buf_identity(
        &mut self,
        alloc: &mut impl GpuAlloc,
        buf: &GpuBuf,
        flags: PteFlags,
    ) -> Result<(), IntelError> {
        self.map_range_identity(alloc, buf.pa, buf.len, flags)
    }

    /// Walk the 4-level `PML4 -> PDP -> PD -> PT` tables in software and translate `gpu_va`.
    pub fn translate(&self, alloc: &impl GpuAlloc, gpu_va: u64) -> Option<(u64, PteFlags)> {
        if gpu_va >= MAX_PPGTT_VA {
            return None;
        }
        let i_pml4 = ((gpu_va >> 39) & 0x1FF) as usize;
        let i_pdp = ((gpu_va >> 30) & 0x1FF) as usize;
        let i_pd = ((gpu_va >> 21) & 0x1FF) as usize;
        let i_pt = ((gpu_va >> 12) & 0x1FF) as usize;

        let step = |table: GpuBuf, idx: usize| -> Option<GpuBuf> {
            let e = alloc.read_u64(&table, idx * 8);
            if (e & pte::PRESENT) == 0 {
                return None;
            }
            self.find_table(e & pte::ADDR_MASK)
        };
        let pdp = step(self.root_pml4, i_pml4)?;
        let pd = step(pdp, i_pdp)?;
        let pt = step(pd, i_pd)?;
        let leaf = alloc.read_u64(&pt, i_pt * 8);
        if (leaf & pte::PRESENT) == 0 {
            return None;
        }
        let pa = (leaf & pte::ADDR_MASK) | (gpu_va & 0xFFF);
        Some((pa, PteFlags(leaf & !pte::ADDR_MASK)))
    }

    /// Invalidate GPU PPGTT TLBs via `GEN12_GFX_TLB_INV_CR` / `XEHP_GFX_TLB_INV_CR` under Forcewake GT.
    pub fn flush_tlb(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        gen: IntelGpuGen,
    ) -> Result<(), IntelError> {
        let _fw = ForcewakeGuard::acquire_one(mmio, clock, ForcewakeDomain::Gt)?;
        if gen.uses_xehp_tlb_inv() {
            // HARDWARE VERIFY: on multi-DSS Battlemage, confirm multicast steering on 0xCEF8.
            mmio.w32(tlb::XEHP_GFX_TLB_INV_CR, 1);
            let ok = poll(clock, 50_000_000, 1_000, || (mmio.r32(tlb::XEHP_GFX_TLB_INV_CR) & 1) == 0);
            if !ok {
                return Err(IntelError::Timeout("XEHP_GFX_TLB_INV_CR"));
            }
        } else {
            mmio.w32(tlb::GEN12_GFX_TLB_INV_CR, 1);
            mmio.w32(tlb::GEN12_BLT_TLB_INV_CR, 1);
            let ok_gfx = poll(clock, 50_000_000, 1_000, || (mmio.r32(tlb::GEN12_GFX_TLB_INV_CR) & 1) == 0);
            let ok_blt = poll(clock, 50_000_000, 1_000, || (mmio.r32(tlb::GEN12_BLT_TLB_INV_CR) & 1) == 0);
            if !ok_gfx || !ok_blt {
                return Err(IntelError::Timeout("GEN12_GFX_TLB_INV_CR"));
            }
        }
        Ok(())
    }

    /// Release all allocated page-table pages back to `alloc`.
    pub fn free_tables(&mut self, alloc: &mut impl GpuAlloc) {
        for tbl in self.tables.drain(..) {
            alloc.free_gpu(tbl);
        }
    }
}
