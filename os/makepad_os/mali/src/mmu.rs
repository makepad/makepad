//! Midgard AArch64-48-bit LPAE (4-level, 4 KiB pages) GPU MMU for `AS0..AS7`.
//!
//! ## Mali LPAE vs CPU ARMv8 Stage-1 PTE Format
//!
//! Mali Midgard GPUs (`ARM_MALI_LPAE`) walk 4-level 4 KiB page tables (9 bits per level:
//! L0 `[47:39]`, L1 `[38:30]`, L2 `[29:21]`, L3 `[20:12]`, offset `[11:0]`):
//!
//! - **Level 0..2 table entry:** `(next_table_pa & 0x0000_FFFF_FFFF_F000) | 0x3`
//! - **Level 3 page entry (Mali LPAE):**
//!   - `[1:0]`   = `0b11` (valid L3 page entry)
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
    let end = va.saturating_add(size.max(PAGE_SIZE as u64)).saturating_sub(1);
    let diff = va ^ end;
    let width = if diff == 0 {
        11u64
    } else {
        (63 - diff.leading_zeros()).clamp(11, 47) as u64
    };
    let mask = !((1u64 << (width + 1)) - 1);
    (va & mask) | width
}

/// A 4-level Mali LPAE address space page table tree.
pub struct MaliMmu {
    /// Root Level-0 page table (4 KiB, 512 × `u64`).
    l0: GpuBuf,
    /// Map from table physical address -> `GpuBuf` handle so `map_page`/`translate` can
    /// read/write intermediate tables cleanly through `GpuAlloc` without raw pointers.
    tables: BTreeMap<u64, GpuBuf>,
    /// All allocated page-table buffers (for cleanup).
    owned_tables: Vec<GpuBuf>,
    /// `AS_MEMATTR` value programmed when activating this AS.
    pub memattr: u64,
}

impl MaliMmu {
    /// Allocate a fresh, empty 4-level LPAE root page table.
    pub fn new(alloc: &mut impl GpuAlloc) -> Result<Self, MaliError> {
        let l0 = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if l0.pa & !PAGE_MASK != 0 {
            alloc.free_gpu(l0);
            return Err(MaliError::InvalidArg("L0 page table not 4 KiB aligned"));
        }
        zero_page(alloc, &l0);
        let mut tables = BTreeMap::new();
        tables.insert(l0.pa, l0);
        let mut owned_tables = Vec::new();
        owned_tables.push(l0);
        Ok(Self {
            l0,
            tables,
            owned_tables,
            memattr: reg::MEMATTR_DEFAULT,
        })
    }

    /// Physical address of the Level-0 root page table.
    #[inline]
    pub fn l0_pa(&self) -> u64 {
        self.l0.pa
    }

    /// Number of 4 KiB page-table pages currently allocated (including L0).
    #[inline]
    pub fn table_count(&self) -> usize {
        self.owned_tables.len()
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
        if gpu_va >= MAX_GPU_VA {
            return Err(MaliError::InvalidArg("gpu_va exceeds 48-bit Midgard VA space"));
        }
        let idx = va_indices(gpu_va);
        let mut cur_buf = self.l0;

        for &level_idx in &idx[..3] {
            let entry_off = level_idx * 8;
            let entry = alloc.read_u64(&cur_buf, entry_off);
            let next_pa = if entry & 0x3 == PTE_TYPE_TABLE {
                entry & PA_MASK
            } else {
                let next_buf = alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
                if next_buf.pa & !PAGE_MASK != 0 {
                    alloc.free_gpu(next_buf);
                    return Err(MaliError::InvalidArg("page table not 4 KiB aligned"));
                }
                zero_page(alloc, &next_buf);
                let pte = encode_table_pte(next_buf.pa);
                alloc.write_u64(&cur_buf, entry_off, pte);
                self.tables.insert(next_buf.pa, next_buf);
                self.owned_tables.push(next_buf);
                next_buf.pa
            };
            cur_buf = *self.tables.get(&next_pa).ok_or(MaliError::MmuFault("missing intermediate table"))?;
        }

        let l3_off = idx[3] * 8;
        alloc.write_u64(&cur_buf, l3_off, flags.encode_l3_pte(pa));
        Ok(())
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
        let base_va = gpu_va & PAGE_MASK;
        let base_pa = pa & PAGE_MASK;
        if (gpu_va & !PAGE_MASK) != (pa & !PAGE_MASK) {
            return Err(MaliError::InvalidArg("map_range VA/PA page offsets differ"));
        }
        let offset = (gpu_va - base_va) as usize;
        let total = offset.checked_add(len).ok_or(MaliError::InvalidArg("map_range overflow"))?;
        let pages = total.div_ceil(PAGE_SIZE);
        for p in 0..pages {
            let delta = (p * PAGE_SIZE) as u64;
            self.map_page(alloc, base_va + delta, base_pa + delta, flags)?;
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

    /// Identity-map a whole [`GpuBuf`].
    pub fn map_buf_identity(
        &mut self,
        alloc: &mut impl GpuAlloc,
        buf: &GpuBuf,
        flags: MapFlags,
    ) -> Result<(), MaliError> {
        self.map_range_identity(alloc, buf.pa, buf.len, flags)
    }

    /// Clear the L3 leaf entry for `gpu_va` (returns `Ok(())` if already unmapped).
    pub fn unmap_page(&mut self, alloc: &mut impl GpuAlloc, gpu_va: u64) -> Result<(), MaliError> {
        if gpu_va & !PAGE_MASK != 0 || gpu_va >= MAX_GPU_VA {
            return Err(MaliError::InvalidArg("unmap_page invalid gpu_va"));
        }
        let idx = va_indices(gpu_va);
        let mut cur_buf = self.l0;
        for &level_idx in &idx[..3] {
            let entry = alloc.read_u64(&cur_buf, level_idx * 8);
            if entry & 0x3 != PTE_TYPE_TABLE {
                return Ok(());
            }
            let next_pa = entry & PA_MASK;
            let Some(&next_buf) = self.tables.get(&next_pa) else {
                return Ok(());
            };
            cur_buf = next_buf;
        }
        alloc.write_u64(&cur_buf, idx[3] * 8, 0);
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
            let next_pa = entry & PA_MASK;
            cur_buf = *self.tables.get(&next_pa)?;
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
        if as_nr >= crate::regs::NUM_AS {
            return Err(MaliError::InvalidArg("AS index out of range 0..7"));
        }
        wait_as_idle(mmio, clock, as_nr)?;
        let transtab = self.as_transtab();
        mmio.w64(reg::as_reg(as_nr, reg::AS_TRANSTAB_LO), transtab);
        mmio.w64(reg::as_reg(as_nr, reg::AS_MEMATTR_LO), self.memattr);
        mmio.w32(reg::as_reg(as_nr, reg::AS_COMMAND), reg::CMD_UPDATE);
        wait_as_idle(mmio, clock, as_nr)?;

        // Full-AS page-table + cache flush so stale TLB/L2 entries never linger.
        self.flush_as(mmio, clock, as_nr, 0, MAX_GPU_VA, true)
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

    /// Release all page-table buffers back to `alloc`.
    pub fn destroy(self, alloc: &mut impl GpuAlloc) {
        for buf in self.owned_tables {
            alloc.free_gpu(buf);
        }
    }
}

fn zero_page(alloc: &mut impl GpuAlloc, buf: &GpuBuf) {
    let zeros = [0u8; 256];
    let mut off = 0;
    while off < PAGE_SIZE {
        alloc.write_buf(buf, off, &zeros);
        off += zeros.len();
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
