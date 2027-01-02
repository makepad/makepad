//! Clean-room In-EL2 Apple Silicon `SPTM` / `TXM` Monitor & Pre-Enabled Stage-1 XNU Loader.
//!
//! Architectural reference: `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.2–§5.5 & §6.2.
//! Implements:
//! - Guest Stage-1 16 KiB page-table construction (`TCR_EL12`, `MAIR_EL12`, `SCTLR_EL12`)
//! - Live ADT pruning (`EXTRADATA`), `boot_args`, `0x340`-byte `bootstrap` + `libsptm` (ABI v10)
//! - `hvc #0` SPTM/TXM dispatch (`domain 0` pmap / DART / SART / ANS3 NVMe `WRITE-BLOCK` / AGX UAT,
//!   `domain 2` TXM developer mode)
//! - `hvc #4` `XNU_PANIC_BEGIN` latch & console flush
//! - `hvc #0x01c0..0x0abf` locked Apple IMPDEF sysreg shadows (`SPRR`, `PMCR0`, `CLPC`, `S3_6_C15_C0_{4,5}`)
use crate::{
    adt_live::{LivePlatformMap, MAX_CPUS},
    entry::{self, GuestFrame, EXIT_FAULT_PAUSED, EXIT_HVC_STOP},
    hv_log,
    mmu_el2::EL2_NC_ALIAS,
    sptm_io::{self, SptmIoState},
    watch::{self, SyncCell},
};
use core::arch::asm;
use core::ptr::{read_volatile, write_volatile};
use makepad_os_apple_core::{
    apple_adt::{hide_usb_port_and_paths, AdtView, PropOverride},
    apple_hv_s2::SysRegIss,
    apple_silicon::PAGE_SIZE_16K,
    xnu_patch::{find_fileset_kernel_vmaddr, vm_prot, xnu_stage_flags, XnuBundleHeader, XNU_BUNDLE_HDR_LEN},
};

const PAGE_16K: u64 = PAGE_SIZE_16K as u64;
const PTE_PA_MASK: u64 = 0x0000_ffff_ffff_c000;

// Pre-enabled Stage-1 MMU configuration for locked M4 XNU (spec §5.5).
const XNU_TCR_EL12: u64 = 0x0108_0033_6511_a511;
const XNU_MAIR_EL12: u64 = 0x0c0d_00ff_01a0_40ff;
const XNU_SCTLR_EL12: u64 = 0x1000_1010_3414_593d;

// Outer-Shareable Stage-1 leaf attributes (spec §5.5).
const PTE_LEAF_CODE: u64 = 0x0000_0000_0000_0603;
const PTE_LEAF_DATA: u64 = 0x0060_0000_0000_0603;
const PTE_LEAF_NC: u64 = 0x0060_0000_0000_0407;

// SPTM frame types (spec §5.4.1).
const FT_KERNEL_CODE: u8 = 6;
const FT_KERNEL_ROOT: u8 = 8;
const FT_PAGE_TABLE: u8 = 9;
const FT_DEFAULT: u8 = 11;
const FT_RO: u8 = 12;
const FT_USER_ROOT: u8 = 18;
const FT_SHARED_ROOT: u8 = 19;
const FT_XNU_ROOT: u8 = 20;
const FT_SHARED_PT: u8 = 21;
const FT_ROZONE_PT: u8 = 22;
const FT_COMMPAGE_PT: u8 = 23;
const FT_XNU_IOMMU: u8 = 24;
const FT_XNU_COMMPAGE_RW: u8 = 29;
const FT_STAGE2_ROOT: u8 = 33;
const FT_STAGE2_PT: u8 = 34;
const FT_SUBPAGE: u8 = 40;

// Place physmap, dynamic L3s, and `uat_l2_va` strictly inside TTBR1 L1 slot 0
// `[0xffff_fe00_0000_0000, 0xffff_fe10_0000_0000)`: XNU `kmem_init` reserves only L1 slot 0
// before placing randomized `Zone map` starting at `0xffff_fe10_0000_0000` (spec §9.6.7).
const SPTM_PHYSMAP_BASE: u64 = 0xffff_fe01_0000_0000;
const MAX_GUEST_DRAM: u64 = 0x1_0000_0000; // 4 GiB clean managed RAM window for fast Stage 0–2 bring-up

#[derive(Clone, Copy)]
struct S1Pool {
    base_pa: u64,
    cap_pages: usize,
    used_pages: usize,
}

impl S1Pool {
    const fn empty() -> Self {
        Self { base_pa: 0, cap_pages: 0, used_pages: 0 }
    }

    fn alloc_page(&mut self) -> Option<u64> {
        if self.used_pages >= self.cap_pages {
            return None;
        }
        let pa = self.base_pa + (self.used_pages as u64) * PAGE_16K;
        self.used_pages += 1;
        // SAFETY: dedicated SPTM Stage-1 page-table pool inside EL2-mapped DRAM.
        unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE_16K) };
        Some(pa)
    }
}

struct LineConsole {
    buf: [u8; 160],
    len: usize,
}

impl LineConsole {
    const fn new() -> Self {
        Self { buf: [0; 160], len: 0 }
    }

    fn push_byte(&mut self, b: u8, tag: &str) {
        if b == b'\r' {
            return;
        }
        if b == b'\n' || self.len >= self.buf.len() {
            self.flush(tag);
            if b == b'\n' {
                return;
            }
        }
        self.buf[self.len] = if (0x20..=0x7e).contains(&b) || b == b'\t' { b } else { b'.' };
        self.len += 1;
    }

    fn flush(&mut self, tag: &str) {
        if self.len == 0 {
            return;
        }
        let slice = &self.buf[..self.len];
        if let Ok(s) = core::str::from_utf8(slice) {
            hv_log!("[{tag}] {s}");
        }
        self.len = 0;
    }
}

#[derive(Clone, Copy)]
struct SurtEntry {
    root_pa: u64,
    attr_idx: u8,
    asid: u16,
}

impl SurtEntry {
    const EMPTY: Self = Self { root_pa: 0, attr_idx: 0, asid: 0 };
}

#[derive(Clone, Copy)]
struct RootGeom {
    desc_mask: u64,
    entries_mask: usize,
    page_shift: u32,
    start_level: u8,
    shifts: [u32; 4],
    page_ratio: usize,
}

impl RootGeom {
    const G16K: Self = Self {
        desc_mask: 0x0000_ffff_ffff_c000,
        entries_mask: 0x7ff,
        page_shift: 14,
        start_level: 1,
        shifts: [0, 36, 25, 14],
        page_ratio: 1,
    };

    const G4K: Self = Self {
        desc_mask: 0x0000_ffff_ffff_f000,
        entries_mask: 0x1ff,
        page_shift: 12,
        start_level: 0,
        shifts: [39, 30, 21, 12],
        page_ratio: 4,
    };

    #[inline]
    fn from_attr_idx(attr_idx: u8) -> Self {
        if attr_idx == 1 || attr_idx == 5 { Self::G4K } else { Self::G16K }
    }
}

#[inline]
fn s1_publish() {
    // SAFETY: Stage-1 TLBI + synchronization per spec §9.1.
    unsafe { asm!("dsb sy", "tlbi vmalle1is", "dsb ish", "isb", options(nostack)) };
}

#[inline]
fn update_mask_from_flags(flags: u64) -> u64 {
    let mut bit_mask = 0u64;
    if flags & (1 << 0) != 0 { bit_mask |= 1 << 58; }
    if flags & (1 << 1) != 0 { bit_mask |= (3 << 6) | (1 << 53) | (1 << 54) | (1 << 59); }
    if flags & (1 << 2) != 0 { bit_mask |= 1 << 11; }
    if flags & (1 << 3) != 0 { bit_mask |= 1 << 10; }
    if flags & (1 << 4) != 0 { bit_mask |= 3 << 8; }
    if flags & (1 << 5) != 0 { bit_mask |= 7 << 2; }
    bit_mask
}

#[inline]
fn is_table_frame_type(ty: u8) -> bool {
    matches!(
        ty,
        FT_KERNEL_ROOT
            | FT_PAGE_TABLE
            | FT_USER_ROOT
            | FT_SHARED_ROOT
            | FT_XNU_ROOT
            | FT_SHARED_PT
            | FT_ROZONE_PT
            | FT_COMMPAGE_PT
            | FT_STAGE2_ROOT
            | FT_STAGE2_PT
            | FT_SUBPAGE
    )
}

#[inline]
fn is_root_frame_type(ty: u8) -> bool {
    matches!(
        ty,
        FT_KERNEL_ROOT | FT_USER_ROOT | FT_SHARED_ROOT | FT_XNU_ROOT | FT_STAGE2_ROOT | FT_SUBPAGE
    )
}

pub struct SptmState {
    pub active: bool,
    pub nvme_write_block: bool,
    pub managed_start: u64,
    pub managed_end: u64,
    pub virt_base: u64,
    pub physmap_base: u64,
    pub physmap_end: u64,
    pub ttbr0_pa: u64,
    pub ttbr1_pa: u64,
    pub frame_table_pa: u64,
    pub panic_state_pa: u64,
    pub txm_info_va: u64,
    pub txm_info_pa: u64,
    pub txm_log_va: u64,
    pub per_cpu_scratch_pa: u64,
    pub bootargs_va: u64,
    pub bootstrap_va: u64,
    pub kernel_entry: u64,
    pub commpage_patched: bool,
    pub hvc_calls: u64,
    pub txm_calls: u64,
    pub sptm_putc_bytes: u32,
    pub unknown_hvc_logged: u32,
    s1_pool: S1Pool,
    // Hardware IOMMU/storage/UAT monitor runtime state (`tbl=3..7`).
    io: SptmIoState,
    // Subpage root tracking (`SURT_ALLOC`/`SURT_FREE`, §9.1).
    surt_slots: [SurtEntry; 128],
    commpage_pas: [u64; 2],
    registered_cpus: [u64; MAX_CPUS],
    registered_cpu_count: usize,
    cur_logical_cpu: usize,
    // Line-buffered serial consoles (SPTM `ep=45` + S5L vUART).
    sptm_console: LineConsole,
    vuart_console: LineConsole,
}

impl SptmState {
    pub const fn new() -> Self {
        Self {
            active: false,
            nvme_write_block: false,
            managed_start: 0,
            managed_end: 0,
            virt_base: 0,
            physmap_base: 0,
            physmap_end: 0,
            ttbr0_pa: 0,
            ttbr1_pa: 0,
            frame_table_pa: 0,
            panic_state_pa: 0,
            txm_info_va: 0,
            txm_info_pa: 0,
            txm_log_va: 0,
            per_cpu_scratch_pa: 0,
            bootargs_va: 0,
            bootstrap_va: 0,
            kernel_entry: 0,
            commpage_patched: false,
            hvc_calls: 0,
            txm_calls: 0,
            sptm_putc_bytes: 0,
            unknown_hvc_logged: 0,
            s1_pool: S1Pool::empty(),
            io: SptmIoState::new(),
            surt_slots: [SurtEntry::EMPTY; 128],
            commpage_pas: [0; 2],
            registered_cpus: [0; MAX_CPUS],
            registered_cpu_count: 0,
            cur_logical_cpu: 0,
            sptm_console: LineConsole::new(),
            vuart_console: LineConsole::new(),
        }
    }

    /// Resets `SptmState` directly in-place inside `.bss` without materializing a ~66 KiB
    /// `SptmState::new()` temporary on the EL2 boot stack.
    pub fn reset_in_place(&mut self) {
        // SAFETY: `SptmState` is plain-old-data (`bool`/`u8`/`u16`/`u32`/`u64`/fixed arrays of
        // POD) where all-zero bytes represent a valid initialized state; we then arm fail-closed
        // `nvme_write_block = true`.
        unsafe {
            core::ptr::write_bytes(self as *mut Self as *mut u8, 0, core::mem::size_of::<Self>());
        }
        self.nvme_write_block = true;
    }

    #[inline]
    fn pa_to_va_linear(&self, pa: u64) -> u64 {
        self.virt_base.wrapping_add(pa.wrapping_sub(self.managed_start))
    }

    #[inline]
    fn pa_to_physmap_va(&self, pa: u64) -> u64 {
        if pa >= self.managed_start && pa < self.managed_end {
            self.physmap_base + (pa - self.managed_start)
        } else {
            pa
        }
    }

    #[inline]
    fn maybe_va_to_pa(&self, addr: u64) -> u64 {
        if addr >= self.physmap_base && addr < self.physmap_end {
            return self.managed_start + (addr - self.physmap_base);
        }
        if addr >= self.virt_base && addr < self.virt_base.saturating_add(0x4000_0000) {
            return self.managed_start + (addr - self.virt_base);
        }
        if addr >= 0xffff_0000_0000_0000 {
            let par: u64;
            // SAFETY: AT S1E1R translates any guest kernel VA while preserving guest PAR_EL1.
            unsafe {
                asm!(
                    "mrs {saved}, par_el1",
                    "at s1e1r, {va}",
                    "isb",
                    "mrs {par}, par_el1",
                    "msr par_el1, {saved}",
                    saved = out(reg) _,
                    va = in(reg) addr,
                    par = out(reg) par,
                    options(nostack),
                );
            }
            if par & 1 == 0 {
                return (par & 0x0000_ffff_ffff_f000) | (addr & 0xfff);
            }
        }
        addr
    }

    #[inline]
    fn frame_entry_pa(&self, pa: u64) -> Option<u64> {
        if pa < self.managed_start || pa >= self.managed_end {
            return None;
        }
        let idx = (pa - self.managed_start) >> 14;
        Some(self.frame_table_pa + idx * 16)
    }

    fn set_frame_type(&self, pa: u64, ty: u8, level: u8, asid: u16, attr_idx: u8) {
        let Some(fpa) = self.frame_entry_pa(pa) else { return };
        // SAFETY: `frame_table_pa` covers `[managed_start..managed_end)` at 16 B per 16 KiB frame.
        unsafe {
            write_volatile((fpa + 2) as *mut u8, ty);
            write_volatile((fpa + 4) as *mut u8, level);
            write_volatile((fpa + 10) as *mut u16, asid);
            write_volatile((fpa + 12) as *mut u8, attr_idx);
        }
    }

    fn set_frame_type_only(&self, pa: u64, ty: u8) {
        let Some(fpa) = self.frame_entry_pa(pa) else { return };
        // SAFETY: inside validated frame table.
        unsafe { write_volatile((fpa + 2) as *mut u8, ty) };
    }

    fn set_frame_root_meta(&self, pa: u64, asid: u16, attr_idx: u8) {
        let Some(fpa) = self.frame_entry_pa(pa) else { return };
        // SAFETY: inside validated frame table.
        unsafe {
            write_volatile((fpa + 10) as *mut u16, asid);
            write_volatile((fpa + 12) as *mut u8, attr_idx);
        }
    }

    fn reset_valid_count(&self, pa: u64) {
        let Some(fpa) = self.frame_entry_pa(pa) else { return };
        // SAFETY: inside validated frame table.
        unsafe { write_volatile((fpa + 8) as *mut u16, 0) };
    }

    fn get_frame_type(&self, pa: u64) -> u8 {
        let Some(fpa) = self.frame_entry_pa(pa) else { return 26 };
        // SAFETY: inside validated frame table.
        unsafe { read_volatile((fpa + 2) as *const u8) }
    }

    fn get_frame_asid(&self, pa: u64) -> u16 {
        let Some(fpa) = self.frame_entry_pa(pa) else { return 0 };
        // SAFETY: inside validated frame table.
        unsafe { read_volatile((fpa + 10) as *const u16) }
    }

    fn get_frame_attr_idx(&self, pa: u64) -> u8 {
        let Some(fpa) = self.frame_entry_pa(pa) else { return 0 };
        // SAFETY: inside validated frame table.
        unsafe { read_volatile((fpa + 12) as *const u8) }
    }

    fn resolve_root_meta(&self, root_pa: u64) -> (u8, u16, RootGeom) {
        if let Some(s) = self.surt_slots.iter().find(|s| s.root_pa == root_pa && root_pa != 0) {
            return (FT_SUBPAGE, s.asid, RootGeom::from_attr_idx(s.attr_idx));
        }
        let page_pa = root_pa & PTE_PA_MASK;
        let ty = self.get_frame_type(page_pa);
        let asid = self.get_frame_asid(page_pa);
        let attr_idx = self.get_frame_attr_idx(page_pa);
        (ty, asid, RootGeom::from_attr_idx(attr_idx))
    }

    fn adjust_valid_count(&self, pa: u64, delta: i32) {
        let Some(fpa) = self.frame_entry_pa(pa & PTE_PA_MASK) else { return };
        // SAFETY: inside validated frame table.
        unsafe {
            let cur = read_volatile((fpa + 8) as *const u16) as i32;
            let next = (cur + delta).clamp(0, u16::MAX as i32) as u16;
            write_volatile((fpa + 8) as *mut u16, next);
        }
    }

    #[inline]
    fn logical_cpu_for_mpidr(&self, mpidr: u64) -> usize {
        let phys = mpidr & 0xffff;
        self.registered_cpus[..self.registered_cpu_count]
            .iter()
            .position(|&p| (p & 0xffff) == phys)
            .unwrap_or(0)
    }

    #[inline]
    fn write_scratch(&self, idx: usize, val: u64) {
        if idx < 2048 && self.per_cpu_scratch_pa != 0 {
            let page_off = (self.cur_logical_cpu.min(MAX_CPUS - 1) as u64) * PAGE_16K;
            // SAFETY: per-CPU 16 KiB scratch page in managed DRAM (`MAX_CPUS * 16 KiB` allocated).
            unsafe { write_volatile((self.per_cpu_scratch_pa + page_off + (idx as u64) * 8) as *mut u64, val) };
        }
    }

    /// Walks a 16 KiB or 4 KiB Stage-1 table from `geom.start_level` to `target_level`,
    /// aborting if any intermediate descriptor is invalid (`bit 0 == 0`) or condemned (`bit 2 == 1`).
    fn walk_to_level(&self, root_pa: u64, va: u64, target_level: u8) -> Option<(u64, RootGeom)> {
        if root_pa == 0 || target_level > 3 {
            return None;
        }
        let (_, _, geom) = self.resolve_root_meta(root_pa);
        if target_level < geom.start_level {
            return None;
        }
        let mut table_pa = root_pa;
        let mut level = geom.start_level;
        while level < target_level {
            let idx = ((va >> geom.shifts[level as usize]) as usize) & geom.entries_mask;
            // SAFETY: walking validated Stage-1 page tables in DRAM.
            let desc = unsafe { read_volatile((table_pa as *const u64).add(idx)) };
            // Abort if invalid (bit 0 == 0) OR condemned (bit 2 == 1) per §9.1.
            if (desc & 1) == 0 || (desc & (1 << 2)) != 0 {
                return None;
            }
            table_pa = desc & geom.desc_mask;
            if table_pa == 0 {
                return None;
            }
            level += 1;
        }
        let idx = ((va >> geom.shifts[target_level as usize]) as usize) & geom.entries_mask;
        Some((table_pa + (idx as u64) * 8, geom))
    }

    /// Maps one 16 KiB page in a 3-level 16 KiB Stage-1 table (`T0SZ=T1SZ=17`), allocating
    /// intermediate L2/L3 tables from `self.s1_pool`.
    fn map_s1_16k(&mut self, root_pa: u64, va: u64, pte: u64) -> bool {
        let l1i = ((va >> 36) & 0x7ff) as usize;
        let l2i = ((va >> 25) & 0x7ff) as usize;
        let l3i = ((va >> 14) & 0x7ff) as usize;
        let l1_ptr = root_pa as *mut u64;
        // SAFETY: `root_pa` and pool pages are 16 KiB-aligned EL2-mapped tables.
        unsafe {
            let mut l1d = read_volatile(l1_ptr.add(l1i));
            let l2_pa = if l1d & 0b11 == 0b11 {
                l1d & PTE_PA_MASK
            } else {
                let Some(p) = self.s1_pool.alloc_page() else { return false };
                self.set_frame_type(p, FT_PAGE_TABLE, 2, 0, 0);
                l1d = p | 0b11;
                write_volatile(l1_ptr.add(l1i), l1d);
                p
            };
            let l2_ptr = l2_pa as *mut u64;
            let mut l2d = read_volatile(l2_ptr.add(l2i));
            let l3_pa = if l2d & 0b11 == 0b11 {
                l2d & PTE_PA_MASK
            } else {
                let Some(p) = self.s1_pool.alloc_page() else { return false };
                self.set_frame_type(p, FT_PAGE_TABLE, 3, 0, 0);
                l2d = p | 0b11;
                write_volatile(l2_ptr.add(l2i), l2d);
                p
            };
            let l3_ptr = l3_pa as *mut u64;
            write_volatile(l3_ptr.add(l3i), pte);
        }
        true
    }

    /// Walks an existing 3-level 16 KiB Stage-1 table and returns a pointer to the L3 PTE slot.
    fn lookup_s1_l3_slot(&self, root_pa: u64, va: u64) -> Option<*mut u64> {
        if root_pa == 0 {
            return None;
        }
        let l1i = ((va >> 36) & 0x7ff) as usize;
        let l2i = ((va >> 25) & 0x7ff) as usize;
        let l3i = ((va >> 14) & 0x7ff) as usize;
        // SAFETY: walking validated 16 KiB-aligned Stage-1 page tables in DRAM.
        unsafe {
            let l1d = read_volatile((root_pa as *const u64).add(l1i));
            if l1d & 0b11 != 0b11 {
                return None;
            }
            let l2_pa = l1d & PTE_PA_MASK;
            let l2d = read_volatile((l2_pa as *const u64).add(l2i));
            if l2d & 0b11 != 0b11 {
                return None;
            }
            let l3_pa = l2d & PTE_PA_MASK;
            Some((l3_pa as *mut u64).add(l3i))
        }
    }

    /// Updates XNU's physmap leaf attribute between Normal-WB (`AttrIdx=0`) and Normal-NC (`AttrIdx=1`)
    /// with break-before-make + cache clean/invalidate (critical for `XNU_IOMMU` coherency, §5.4.1).
    fn set_physmap_nc(&self, pa: u64, nc: bool) {
        if pa < self.managed_start || pa >= self.managed_end {
            return;
        }
        let pm_va = self.physmap_base + (pa - self.managed_start);
        if let Some(slot) = self.lookup_s1_l3_slot(self.ttbr1_pa, pm_va) {
            let new_pte = (pa & PTE_PA_MASK) | if nc { PTE_LEAF_NC } else { PTE_LEAF_DATA };
            // SAFETY: break-before-make update on EL1 physmap L3 entry + cache clean/invalidate.
            unsafe {
                write_volatile(slot, 0);
                asm!("dsb oshst", "sys #0, c8, c1, #0, xzr", "dsb osh", "isb", options(nostack));
            }
            entry::clean_invalidate_dcache(pa & PTE_PA_MASK, PAGE_SIZE_16K);
            unsafe {
                write_volatile(slot, new_pte);
                asm!("dsb oshst", "sys #0, c8, c1, #0, xzr", "dsb osh", "isb", options(nostack));
            }
        }
    }

    /// Ensures the L3 table covering `va` exists under `self.ttbr1_pa` (preallocated empty L3).
    fn prealloc_l3(&mut self, va: u64) -> bool {
        let l1i = ((va >> 36) & 0x7ff) as usize;
        let l2i = ((va >> 25) & 0x7ff) as usize;
        // SAFETY: `self.ttbr1_pa` is initialized in `prepare_xnu_boot`.
        unsafe {
            let l1_ptr = self.ttbr1_pa as *mut u64;
            let l1d = read_volatile(l1_ptr.add(l1i));
            let l2_pa = if l1d & 0b11 == 0b11 {
                l1d & PTE_PA_MASK
            } else {
                let Some(p) = self.s1_pool.alloc_page() else { return false };
                self.set_frame_type(p, FT_PAGE_TABLE, 2, 0, 0);
                write_volatile(l1_ptr.add(l1i), p | 0b11);
                p
            };
            let l2_ptr = l2_pa as *mut u64;
            let l2d = read_volatile(l2_ptr.add(l2i));
            if l2d & 0b11 != 0b11 {
                let Some(p) = self.s1_pool.alloc_page() else { return false };
                self.set_frame_type(p, FT_PAGE_TABLE, 3, 0, 0);
                write_volatile(l2_ptr.add(l2i), p | 0b11);
            }
        }
        true
    }

    /// Receives one byte written to the emulated S5L `uart0` TX register (`UTXH +0x20`).
    pub fn vuart_tx_byte(&mut self, b: u8) {
        self.vuart_console.push_byte(b, "xnu");
    }

    pub fn flush_consoles(&mut self) {
        self.sptm_console.flush("xnu-sptm");
        self.vuart_console.flush("xnu");
    }
}

pub static SPTM: SyncCell<SptmState> = SyncCell::new(SptmState::new());

/// Prepares a full pre-enabled-MMU XNU cold boot from an uploaded `MKXN` bundle located at
/// `bundle_pa` (where the flat kernelcache starts at `bundle_pa + XNU_BUNDLE_HDR_LEN == kernel_phys_base`).
pub fn prepare_xnu_boot(
    live: &LivePlatformMap,
    managed_start: u64,
    managed_end_limit: u64,
    bundle_pa: u64,
    bundle_len: usize,
    frame: &mut GuestFrame,
) -> Result<u64, &'static str> {
    if bundle_len < XNU_BUNDLE_HDR_LEN {
        return Err("MKXN bundle too short");
    }
    // SAFETY: `bundle_pa..bundle_pa+XNU_BUNDLE_HDR_LEN` is the uploaded header in DRAM.
    let hdr_bytes = unsafe { core::slice::from_raw_parts(bundle_pa as *const u8, XNU_BUNDLE_HDR_LEN) };
    let hdr = XnuBundleHeader::decode(hdr_bytes).ok_or("invalid MKXN bundle header")?;
    let kernel_phys_base = bundle_pa + (XNU_BUNDLE_HDR_LEN as u64);
    if kernel_phys_base & (PAGE_16K - 1) != 0 {
        return Err("kernel_phys_base must be 16 KiB aligned");
    }
    let extradata_span = kernel_phys_base
        .checked_sub(managed_start)
        .filter(|&s| s >= 0x10_0000)
        .ok_or("insufficient EXTRADATA window below kernel")?;
    if hdr.flat_len == 0 || (bundle_len as u64) < (XNU_BUNDLE_HDR_LEN as u64) + hdr.flat_len {
        return Err("truncated MKXN kernel payload");
    }

    let avail = managed_end_limit.saturating_sub(managed_start) & !0x1ff_ffff; // 32 MiB aligned
    let guest_mem_size = avail.min(MAX_GUEST_DRAM);
    if guest_mem_size < 0x2000_0000 {
        return Err("less than 512 MiB available for guest DRAM");
    }
    let managed_end = managed_start + guest_mem_size;
    let virt_base = hdr.kernel_vmin.wrapping_sub(extradata_span);

    // 1. Place pruned guest ADT in a fixed 512 KiB 16 KiB-aligned EXTRADATA slot at `managed_start`,
    //    and place `TrustCache` immediately at `extradata_pa + ADT_SLOT_LEN`: its VA must equal
    //    `boot_args.devtree + boot_args.devtree_size` to the byte, inside the EXTRADATA window
    //    (`docs/hw-specs/apple-m4-el2-gxf-sptm.md` section 9.8.4).
    const ADT_SLOT_LEN: u64 = 0x8_0000; // 512 KiB (plenty for ~410 KiB pruned ADT + trailing zero pad)
    let extradata_pa = managed_start;
    let tc_pa = extradata_pa + ADT_SLOT_LEN;
    let tc_size = live.trustcache.map(|r| r.size).unwrap_or(0);
    if tc_pa.saturating_add(tc_size) > kernel_phys_base {
        return Err("TrustCache overflows EXTRADATA window");
    }

    let raw_adt = live.adt_bytes().ok_or("live firmware ADT unavailable")?;
    let adt_view = AdtView::parse(raw_adt).map_err(|_| "live ADT parse failed")?;
    let mut prune_paths: [&str; 4] = ["", "", "", ""];
    let mut prune_n = 0usize;
    if hdr.stage_flags & xnu_stage_flags::PRUNE_QSPI != 0 {
        prune_paths[prune_n] = "/arm-io/qspi";
        prune_n += 1;
    }
    if hdr.stage_flags & xnu_stage_flags::PRUNE_SEP != 0 {
        prune_paths[prune_n] = "/arm-io/sep";
        prune_n += 1;
    }
    if hdr.stage_flags & xnu_stage_flags::PRUNE_ANS != 0 {
        prune_paths[prune_n] = "/arm-io/ans";
        prune_n += 1;
        prune_paths[prune_n] = "/arm-io/sart-ans";
        prune_n += 1;
    }
    let mut cmd_nul = [0u8; 257];
    let cmd_str = hdr.cmdline_str();
    cmd_nul[..cmd_str.len()].copy_from_slice(cmd_str.as_bytes());
    let mut dt_prop = [0u8; 16];
    dt_prop[0..8].copy_from_slice(&extradata_pa.to_le_bytes());
    dt_prop[8..16].copy_from_slice(&ADT_SLOT_LEN.to_le_bytes());
    let mut tc_prop = [0u8; 16];
    tc_prop[0..8].copy_from_slice(&tc_pa.to_le_bytes());
    tc_prop[8..16].copy_from_slice(&tc_size.to_le_bytes());
    let mut kmh_prop = [0u8; 16];
    kmh_prop[0..8].copy_from_slice(&kernel_phys_base.to_le_bytes());
    let uart0_phandle_bytes = live.uart0_phandle.to_le_bytes();
    let debug_enabled_bytes = 1u32.to_le_bytes();
    let ctrr_disabled_bytes = 0u32.to_le_bytes();
    let lp_sip0_bytes = 0x7fu64.to_le_bytes();
    let iuos_enabled_bytes = 1u32.to_le_bytes();
    let mut boot_uuid_nul = [0u8; 37];
    let has_boot_uuid = if let Some(u) = makepad_os_apple_core::xnu_patch::extract_cmdline_boot_uuid(cmd_str) {
        boot_uuid_nul[..36].copy_from_slice(u.as_bytes());
        true
    } else {
        false
    };
    let mut overrides_buf = [
        PropOverride {
            path: "/chosen",
            key: "boot-args",
            value: &cmd_nul[..cmd_str.len() + 1],
        },
        PropOverride {
            path: "/chosen",
            key: "debug-enabled",
            value: &debug_enabled_bytes,
        },
        PropOverride {
            // Exact 4-byte `u32(0)` disables XNU's `rorgn` (`S3_0_C11_C1_{2,3}`) check against
            // host EL2's iBoot-locked CTRR bounds so `pid 1: init` `zalloc_ro_mut` passes (§9.8.5).
            path: "/chosen",
            key: "kernel-ctrr-to-be-enabled",
            value: &ctrr_disabled_bytes,
        },
        PropOverride {
            // Exact 8-byte `u64(0x7f)` (`csrutil disable` + `CSR_ALLOW_APPLE_INTERNAL` in guest
            // RAM ADT only — zero NAND/LocalPolicy writes) allows AMFI's `amfi_get_out_of_my_way=1`
            // and `os.dmg` cryptex graft (`§9.8.6`, `§9.8.8`).
            path: "/chosen/asmb",
            key: "lp-sip0",
            value: &lp_sip0_bytes,
        },
        PropOverride {
            // Exact 4-byte `u32(1)` keeps `csr_init` from clearing bit 4 (`CSR_ALLOW_APPLE_INTERNAL`)
            // in `csr_active_config` (`§9.8.8`; read exclusively by `csr_init`).
            path: "/chosen/manifest-properties",
            key: "iuos",
            value: &iuos_enabled_bytes,
        },
        PropOverride {
            path: "/chosen/memory-map",
            key: "DeviceTree",
            value: &dt_prop,
        },
        PropOverride {
            path: "/chosen/memory-map",
            key: "TrustCache",
            value: &tc_prop,
        },
        PropOverride {
            path: "/chosen/memory-map",
            key: "Kernel-mach_header",
            value: &kmh_prop,
        },
        PropOverride {
            path: "",
            key: "",
            value: &[],
        },
        PropOverride {
            path: "",
            key: "",
            value: &[],
        },
        PropOverride {
            path: "",
            key: "",
            value: &[],
        },
    ];
    let mut overrides_len = 8usize;
    if live.uart0_phandle != 0 {
        overrides_buf[overrides_len] = PropOverride {
            path: "/defaults",
            key: "serial-device",
            value: &uart0_phandle_bytes,
        };
        overrides_len += 1;
    }
    if has_boot_uuid {
        overrides_buf[overrides_len] = PropOverride {
            path: "/chosen",
            key: "boot-uuid",
            value: &boot_uuid_nul,
        };
        overrides_len += 1;
        overrides_buf[overrides_len] = PropOverride {
            path: "/chosen",
            key: "apfs-preboot-uuid",
            value: &boot_uuid_nul,
        };
        overrides_len += 1;
    }
    let overrides = &overrides_buf[..overrides_len];

    // Zero the old 4 KiB MKXN header + the entire ADT_SLOT_LEN window before writing pruned ADT.
    // SAFETY: header has already been decoded into `hdr`; EXTRADATA is below kernel_phys_base.
    unsafe {
        core::ptr::write_bytes(bundle_pa as *mut u8, 0, XNU_BUNDLE_HDR_LEN);
        core::ptr::write_bytes(extradata_pa as *mut u8, 0, ADT_SLOT_LEN as usize);
    }

    // SAFETY: `[extradata_pa..extradata_pa+ADT_SLOT_LEN)` is free guest EXTRADATA RAM below kernel.
    let adt_dst = unsafe { core::slice::from_raw_parts_mut(extradata_pa as *mut u8, ADT_SLOT_LEN as usize) };
    let adt_summary = hide_usb_port_and_paths(&adt_view, 0, &prune_paths[..prune_n], &overrides, adt_dst)
        .map_err(|_| "guest ADT pruning failed")?;
    let pruned_adt_len = ADT_SLOT_LEN as usize;
    if let Some(tc) = live.trustcache {
        // SAFETY: copying firmware TrustCache right at `extradata_pa + ADT_SLOT_LEN`.
        unsafe {
            core::ptr::copy_nonoverlapping(tc.base as *const u8, tc_pa as *mut u8, tc.size as usize);
        }
    }

    // 2. Bump-allocate SPTM auxiliary structures right above the kernelcache.
    let mut bump = (kernel_phys_base + hdr.flat_len).next_multiple_of(PAGE_16K);
    let mut alloc_aux = |bytes: u64| -> Result<u64, &'static str> {
        let aligned = bytes.next_multiple_of(PAGE_16K);
        if bump.checked_add(aligned).is_none_or(|e| e > managed_end) {
            return Err("SPTM aux allocation out of guest DRAM");
        }
        let pa = bump;
        // SAFETY: zero-initializing SPTM auxiliary memory inside managed guest DRAM.
        unsafe { core::ptr::write_bytes(pa as *mut u8, 0, aligned as usize) };
        bump += aligned;
        Ok(pa)
    };

    // Always size SPTM/TXM per-CPU arrays for the full ADT CPU count (even when `cpus=1` is in
    // boot-args), because `txm_init` iterates all hardware CPU slots in `bootstrap+0x30`!
    let cpu_count = live.cpu_count.clamp(1, MAX_CPUS);

    let bootargs_pa = alloc_aux(PAGE_16K)?;
    let bootstrap_pa = alloc_aux(PAGE_16K)?;
    let aux_meta_pa = alloc_aux(PAGE_16K)?; // papt_count, papt_ranges[3], pt_attrs[6], DEBG, panic_state, txm_info
    let sk_args_pa = alloc_aux(PAGE_16K)?; // dedicated zeroed 16 KiB physmap page for bootstrap+0x308 (§9.2)
    let txm_log_pa = alloc_aux(PAGE_16K)?; // dedicated zeroed 16 KiB page for TXM log ring/index/lock
    let per_cpu_scratch_pa = alloc_aux((MAX_CPUS as u64) * PAGE_16K)?;
    let txm_stacks_arr_pa = alloc_aux(PAGE_16K)?;
    let txm_stacks_pa = alloc_aux((MAX_CPUS as u64) * PAGE_16K)?;
    let boot_stack_pa = alloc_aux(0x10_0000)?; // 1 MiB kernel boot stack
    let frame_params_pa = alloc_aux(256 * 0x90)?;
    let dispatch_states_pa = alloc_aux((MAX_CPUS as u64) * 0x1000)?;
    let saved_states_pa = alloc_aux((MAX_CPUS as u64) * 0x1000)?;
    let trace_buf_pa = alloc_aux(0x1_0000)?;
    let event_counters_pa = alloc_aux(PAGE_16K)?;
    let pmap_io_ranges_pa = alloc_aux(PAGE_16K)?;
    let pmap_io_filters_pa = alloc_aux(PAGE_16K)?;
    let uat_global_state_pa = alloc_aux(PAGE_16K)?;
    let uat_global_root_pa = alloc_aux(PAGE_16K)?;
    let nvme_admin_tcbs_pa = alloc_aux(PAGE_16K)?;
    let nvme_io_tcbs_pa = alloc_aux(PAGE_16K)?;
    let nvme_prp_scratch_pa = alloc_aux(0x2_0000)?; // 64 tags x 2 KiB PRP scratch
    let frame_count = (guest_mem_size >> 14) as u64;
    let frame_table_pa = alloc_aux(frame_count * 16)?;
    let s1_pool_pages: usize = 512; // 8 MiB -> covers kernel + 4 GiB physmap (128 L3s) + dynamic tables!
    let s1_pool_pa = alloc_aux((s1_pool_pages as u64) * PAGE_16K)?;
    let aux_end = bump;

    // SAFETY: single boot-CPU EL2 owner.
    let st = unsafe { &mut *SPTM.get() };
    st.reset_in_place();
    st.active = true;
    st.nvme_write_block = (hdr.stage_flags & xnu_stage_flags::NVME_WRITE_BLOCK) != 0;
    st.managed_start = managed_start;
    st.managed_end = managed_end;
    st.virt_base = virt_base;
    st.physmap_base = SPTM_PHYSMAP_BASE;
    st.physmap_end = SPTM_PHYSMAP_BASE + guest_mem_size;
    st.frame_table_pa = frame_table_pa;
    st.per_cpu_scratch_pa = per_cpu_scratch_pa;
    st.kernel_entry = hdr.kernel_entry;
    st.s1_pool = S1Pool { base_pa: s1_pool_pa, cap_pages: s1_pool_pages, used_pages: 0 };

    // Initialize frame table defaults: every managed page starts as FT_DEFAULT (11).
    for i in 0..frame_count {
        // SAFETY: `frame_table_pa` holds `frame_count * 16` bytes.
        unsafe { write_volatile((frame_table_pa + i * 16 + 2) as *mut u8, FT_DEFAULT) };
    }

    // Allocate TTBR0 (empty user root) and TTBR1 (kernel root).
    let ttbr0_pa = st.s1_pool.alloc_page().ok_or("OOM allocating TTBR0")?;
    let ttbr1_pa = st.s1_pool.alloc_page().ok_or("OOM allocating TTBR1")?;
    st.ttbr0_pa = ttbr0_pa;
    st.ttbr1_pa = ttbr1_pa;
    st.set_frame_type(ttbr0_pa, FT_USER_ROOT, 1, 0, 0);
    st.set_frame_type(ttbr1_pa, FT_KERNEL_ROOT, 1, 0, 0);

    // 3. Map EXTRADATA + Kernelcache + SPTM aux into TTBR1 at 16 KiB granularity.
    let mut cur_pa = managed_start;
    while cur_pa < aux_end {
        let va = st.pa_to_va_linear(cur_pa);
        let mut is_exec = false;
        let mut frame_ty = FT_DEFAULT;
        if cur_pa >= kernel_phys_base && cur_pa < kernel_phys_base + hdr.flat_len {
            for seg in &hdr.segs[..hdr.seg_count as usize] {
                if va >= seg.vmaddr && va < seg.vmaddr.saturating_add(seg.vmsize) {
                    if (seg.initprot & vm_prot::EXEC) != 0
                        || matches!(seg.name_str(), "__TEXT_EXEC" | "__TEXT_BOOT_EXEC")
                    {
                        is_exec = true;
                        frame_ty = FT_KERNEL_CODE;
                    } else if (seg.initprot & vm_prot::WRITE) == 0 {
                        frame_ty = FT_RO;
                    }
                    break;
                }
            }
        }
        let pte = (cur_pa & PTE_PA_MASK) | if is_exec { PTE_LEAF_CODE } else { PTE_LEAF_DATA };
        if !st.map_s1_16k(ttbr1_pa, va, pte) {
            return Err("OOM mapping kernel/aux Stage-1 tables");
        }
        if cur_pa < s1_pool_pa {
            st.set_frame_type(cur_pa, frame_ty, 0, 0, 0);
        }
        cur_pa += PAGE_16K;
    }

    // 4. Map `physmap_base..physmap_end` -> `[managed_start..managed_end)` at 16 KiB granularity.
    let mut pm_pa = managed_start;
    while pm_pa < managed_end {
        let pm_va = st.physmap_base + (pm_pa - managed_start);
        if !st.map_s1_16k(ttbr1_pa, pm_va, (pm_pa & PTE_PA_MASK) | PTE_LEAF_DATA) {
            return Err("OOM mapping physmap Stage-1 tables");
        }
        pm_pa += PAGE_16K;
    }

    // 5. Preallocate 64 clean dynamic L3 tables (2 GiB VA window) starting right at `physmap_end`
    //    for XNU `pmap_bootstrap` / `ml_io_map`, plus the topmost 32 MiB L3 ending at
    //    `0xffff_fecf_ffff_ffff + 1` (§5.5). Place optional `uat_l2_va` (`gfx-shared-l2-region-base`,
    //    Normal-NC) ABOVE `dynamic_l3_end` (§9.3.4 key 9) so it NEVER collides with `ml_io_map`
    //    (which allocates `uart0` right at `physmap_end`!).
    for i in 0..64u64 {
        let _ = st.prealloc_l3(st.physmap_end + i * 0x200_0000);
    }
    let _ = st.prealloc_l3(0xffff_fecf_fe00_0000); // topmost 32 MiB L3 ending at 0xffff_fecf_ffff_ffff + 1
    let uat_l2_va = st.physmap_end + 64 * 0x200_0000;
    let has_uat_l2 = live.sgx_shared_l2_base != 0;
    if has_uat_l2 {
        let _ = st.map_s1_16k(ttbr1_pa, uat_l2_va, (live.sgx_shared_l2_base & PTE_PA_MASK) | PTE_LEAF_NC);
    }
    st.io.nvme_admin_tcbs_pa = nvme_admin_tcbs_pa;
    st.io.nvme_io_tcbs_pa = nvme_io_tcbs_pa;
    st.io.nvme_prp_scratch_pa = nvme_prp_scratch_pa;
    st.io.init_uat_globals(live, uat_global_state_pa, uat_global_root_pa, uat_l2_va);

    // 6. Populate `boot_args` (`0x480`-byte `rv3` layout for macOS 26 / `xnu-12377`, §9.2).
    const BOOT_ARGS_RV3_LEN: usize = 0x480;
    let devtree_va = st.pa_to_va_linear(extradata_pa);
    // SAFETY: `bootargs_pa` is a zeroed 16 KiB page in managed DRAM.
    unsafe {
        let b = core::slice::from_raw_parts_mut(bootargs_pa as *mut u8, BOOT_ARGS_RV3_LEN);
        b[0x00..0x02].copy_from_slice(&3u16.to_le_bytes()); // revision = 3 (1024-byte CommandLine)
        b[0x02..0x04].copy_from_slice(&2u16.to_le_bytes()); // version = 2
        b[0x08..0x10].copy_from_slice(&virt_base.to_le_bytes());
        b[0x10..0x18].copy_from_slice(&managed_start.to_le_bytes());
        b[0x18..0x20].copy_from_slice(&guest_mem_size.to_le_bytes());
        b[0x20..0x28].copy_from_slice(&aux_end.to_le_bytes()); // top_of_kernel_data (PA)
        b[0x28..0x30].copy_from_slice(&live.video.base_addr.to_le_bytes());
        b[0x30..0x38].copy_from_slice(&live.video.display.to_le_bytes());
        b[0x38..0x40].copy_from_slice(&live.video.row_bytes.to_le_bytes());
        b[0x40..0x48].copy_from_slice(&live.video.width.to_le_bytes());
        b[0x48..0x50].copy_from_slice(&live.video.height.to_le_bytes());
        b[0x50..0x58].copy_from_slice(&live.video.depth_raw.to_le_bytes());
        b[0x58..0x5c].copy_from_slice(&live.machine_type.to_le_bytes());
        b[0x60..0x68].copy_from_slice(&devtree_va.to_le_bytes());
        b[0x68..0x6c].copy_from_slice(&(pruned_adt_len as u32).to_le_bytes());
        let cn = cmd_str.len().min(1023);
        b[0x6c..0x6c + cn].copy_from_slice(&cmd_str.as_bytes()[..cn]);
        b[0x470..0x478].copy_from_slice(&live.boot_flags.to_le_bytes());
        b[0x478..0x480].copy_from_slice(&guest_mem_size.to_le_bytes());
    }

    // 7. Populate `aux_meta_pa` sub-records:
    //    +0x000: papt_count (u32)
    //    +0x010: papt_ranges[3] (3 x 24 B = 72 B)
    //    +0x080: pt_attrs[6] (6 x 8 B = 48 B)
    //    +0x0c0: DEBG header (64 B)
    //    +0x100: panic_state (64 B: +0=0, +8=0xffffu16, +12=0xffu32)
    //    +0x400: txm_info (1024 B: +0x190=txm_info_va, +0x318=1u8 dev/unsigned mode)
    let papt_count_pa = aux_meta_pa;
    let papt_ranges_pa = aux_meta_pa + 0x010;
    let pt_attrs_pa = aux_meta_pa + 0x080;
    let debg_pa = aux_meta_pa + 0x0c0;
    let panic_state_pa = aux_meta_pa + 0x100;
    let txm_info_pa = aux_meta_pa + 0x400;
    let txm_info_va = st.pa_to_va_linear(txm_info_pa);
    st.panic_state_pa = panic_state_pa;
    st.txm_info_pa = txm_info_pa;
    st.txm_info_va = txm_info_va;
    st.txm_log_va = st.pa_to_va_linear(txm_log_pa);

    // Resolve the inner `"com.apple.kernel"` `MH_EXECUTE` header VA for `DEBG` (§9.6.7) so
    // `OSKext` scopes synthetic `com.apple.sptm`/`com.apple.txm` entries strictly to core XNU
    // `__TEXT_EXEC` instead of the entire fileset span.
    let kc_hdr_len = (hdr.flat_len as usize).min(0x2_0000);
    // SAFETY: `kernel_phys_base..kernel_phys_base + kc_hdr_len` is the loaded Mach-O header in DRAM.
    let kc_hdr_bytes = unsafe { core::slice::from_raw_parts(kernel_phys_base as *const u8, kc_hdr_len) };
    let xnu_text_va = find_fileset_kernel_vmaddr(kc_hdr_bytes).unwrap_or(hdr.kernel_vmin);

    let papt_n: u32 = if has_uat_l2 { 3 } else { 2 };
    // SAFETY: writing structured metadata inside `aux_meta_pa` (16 KiB zeroed page).
    unsafe {
        write_volatile(papt_count_pa as *mut u32, papt_n);
        // `papt_range_t` layout (verified from xnu-12377 `0xfffffe000c07ffb8`):
        //   +0x00: u64 pa_start, +0x08: u64 va_start, +0x10: u32 page_count, +0x14: u32 pad
        let write_papt = |idx: u64, pa: u64, va: u64, pages: u32| {
            let p = papt_ranges_pa + idx * 24;
            write_volatile(p as *mut u64, pa);
            write_volatile((p + 8) as *mut u64, va);
            write_volatile((p + 16) as *mut u32, pages);
            write_volatile((p + 20) as *mut u32, 0);
        };
        write_papt(0, managed_start, virt_base, ((aux_end - managed_start) >> 14) as u32);
        write_papt(1, managed_start, st.physmap_base, (guest_mem_size >> 14) as u32);
        if has_uat_l2 {
            write_papt(2, live.sgx_shared_l2_base, uat_l2_va, 1);
        }
        for (i, &attr_va) in hdr.pt_attrs.iter().enumerate() {
            write_volatile((pt_attrs_pa + (i as u64) * 8) as *mut u64, attr_va);
        }
        // DEBG header: "DEBG", 2, 3, 3 x inner `com.apple.kernel` Mach-O header VA (§9.6.7)
        write_volatile(debg_pa as *mut u32, u32::from_le_bytes(*b"DEBG"));
        write_volatile((debg_pa + 4) as *mut u32, 2);
        write_volatile((debg_pa + 8) as *mut u64, 3);
        write_volatile((debg_pa + 16) as *mut u64, xnu_text_va);
        write_volatile((debg_pa + 24) as *mut u64, xnu_text_va);
        write_volatile((debg_pa + 32) as *mut u64, xnu_text_va);
        // panic_state: +8 = 0xffff (unclaimed CPU), +12 = 0xff (no panic domain)
        write_volatile((panic_state_pa + 8) as *mut u16, 0xffff);
        write_volatile((panic_state_pa + 12) as *mut u32, 0xff);
        // txm_info: developer/unsigned mode (+0x190 = self, +0x318 = 1)
        write_volatile((txm_info_pa + 0x190) as *mut u64, txm_info_va);
        write_volatile((txm_info_pa + 0x318) as *mut u8, 1);
    }

    // 8. Populate `frame_params` (256 x 0x90 B; +1 byte = 2 for table types, 5 for data types),
    //    `dispatch_states` (+0xa30 = 5, +0xa60 = 5), `txm_stacks_arr`, and `pmap-io-ranges/filters`.
    // SAFETY: writing inside zeroed SPTM aux allocations.
    unsafe {
        for ty in 0..=255u8 {
            let kind = if is_table_frame_type(ty) { 2u8 } else { 5u8 };
            write_volatile((frame_params_pa + (ty as u64) * 0x90 + 1) as *mut u8, kind);
        }
        for c in 0..MAX_CPUS {
            let ds = dispatch_states_pa + (c as u64) * 0x1000;
            write_volatile((ds + 0xa30) as *mut u64, 5);
            write_volatile((ds + 0xa60) as *mut u64, 5);
            // `txm_init` uses `txm_stacks_arr[c]` as the BASE of each 16 KiB TXM stack/channel page
            // and indexes the response record at `txm_stacks_arr[c] + 0x3c00`!
            let base = st.pa_to_va_linear(txm_stacks_pa + (c as u64) * PAGE_16K);
            write_volatile((txm_stacks_arr_pa + (c as u64) * 8) as *mut u64, base);
        }
        for i in 0..live.pmap_io_ranges_len {
            let r = live.pmap_io_ranges[i];
            let p = pmap_io_ranges_pa + (i as u64) * 24;
            write_volatile(p as *mut u64, r.addr);
            write_volatile((p + 8) as *mut u64, r.len);
            write_volatile((p + 16) as *mut u32, r.flags);
            write_volatile((p + 20) as *mut u32, r.sig);
        }
        for i in 0..live.pmap_io_filters_len {
            write_volatile((pmap_io_filters_pa + (i as u64) * 8) as *mut u64, live.pmap_io_filters[i]);
        }
    }

    // 9. Populate `0x340`-byte `bootstrap` + nested `+0x1a0` `libsptm` record (spec §5.5, verified on xnu-12377!).
    let bootargs_va = st.pa_to_va_linear(bootargs_pa);
    let bootstrap_va = st.pa_to_va_linear(bootstrap_pa);
    st.bootargs_va = bootargs_va;
    st.bootstrap_va = bootstrap_va;
    // SAFETY: `bootstrap_pa` is a zeroed 16 KiB page.
    unsafe {
        let bs = bootstrap_pa;
        let put64 = |off: u64, v: u64| write_volatile((bs + off) as *mut u64, v);
        let put32 = |off: u64, v: u32| write_volatile((bs + off) as *mut u32, v);

        put64(0x00, st.pa_to_va_linear(per_cpu_scratch_pa));
        put64(0x08, st.physmap_base);
        put64(0x10, st.physmap_end);
        put64(0x18, aux_end);
        put64(0x30, st.pa_to_va_linear(txm_stacks_arr_pa));
        put32(0x38, cpu_count as u32);
        put64(0x40, st.pa_to_va_linear(boot_stack_pa));
        put64(0x48, st.pa_to_va_linear(boot_stack_pa + 0x10_0000));
        put64(0x50, hdr.kernel_vmin);
        put64(0x58, hdr.kernel_vmax);
        put64(0x60, st.pa_to_va_linear(debg_pa));
        put32(0x68, live.pmap_max_asids);
        core::ptr::copy_nonoverlapping(b"randseed".as_ptr(), (bs + 0x6c) as *mut u8, 8);
        core::ptr::copy_nonoverlapping(live.random_seed.as_ptr(), (bs + 0x74) as *mut u8, 256);
        put64(0x178, 0x108);
        put64(0x198, st.pa_to_va_linear(panic_state_pa));

        // Nested `libsptm` at `bootstrap + 0x1a0` (ABI version 10 — verified against xnu-12377 libsptm_init!)
        let ls = bs + 0x1a0;
        let ls64 = |off: u64, v: u64| write_volatile((ls + off) as *mut u64, v);
        let ls32 = |off: u64, v: u32| write_volatile((ls + off) as *mut u32, v);
        ls64(0x00, 10); // ABI version 10
        ls64(0x08, st.pa_to_va_linear(papt_count_pa)); // pointer to u32 papt_count!
        ls64(0x10, st.pa_to_va_linear(papt_ranges_pa));
        ls64(0x18, managed_start);
        ls64(0x20, managed_end);
        ls64(0x28, st.physmap_base);
        ls64(0x30, st.physmap_end);
        ls64(0x38, ttbr1_pa);
        ls64(0x40, st.pa_to_va_linear(frame_table_pa));
        ls64(0x48, st.pa_to_va_linear(frame_params_pa));
        ls64(0x50, st.pa_to_va_linear(pt_attrs_pa));
        ls64(0x80, st.pa_to_va_linear(panic_state_pa + 8));
        ls64(0x88, st.pa_to_va_linear(trace_buf_pa));
        ls64(0x90, st.pa_to_va_linear(dispatch_states_pa));
        ls32(0x98, cpu_count as u32);
        ls64(0xa0, st.pa_to_va_linear(saved_states_pa));
        ls64(0xa8, 8);
        ls64(0xb0, st.pa_to_va_linear(pmap_io_filters_pa));
        ls32(0xb8, live.pmap_io_filters_len as u32);
        ls64(0xc0, st.pa_to_va_linear(pmap_io_ranges_pa));
        ls32(0xc8, live.pmap_io_ranges_len as u32);
        ls64(0xd0, st.pa_to_va_linear(panic_state_pa + 12));
        ls64(0xd8, st.pa_to_va_linear(event_counters_pa));

        put64(0x2e8, hdr.kernel_vmax);
        // `xnu-12377` Exclaves/Conclave descriptor pointer: dedicated zeroed 16 KiB physmap page (§9.2).
        put64(0x308, st.pa_to_physmap_va(sk_args_pa));
        put64(0x318, st.pa_to_va_linear(pmap_io_ranges_pa));
        put32(0x320, live.pmap_io_ranges_len as u32);
        put64(0x328, st.pa_to_va_linear(pmap_io_filters_pa));
        put32(0x330, live.pmap_io_filters_len as u32);
        put64(0x338, 0x10);
    }

    // 10. Clean caches across all guest kernel + aux + page tables and configure pre-enabled EL12 MMU.
    entry::clean_dcache(managed_start, (aux_end - managed_start) as usize);
    // SAFETY: VHE `E2H=1` active; programming guest EL12 MMU registers prior to eret (spec §5.5).
    unsafe {
        asm!(
            "dsb ish",
            "ic ialluis",
            "msr S3_5_C10_C2_0, {mair}",   // MAIR_EL12
            "msr S3_5_C10_C3_0, xzr",      // AMAIR_EL12
            "msr S3_5_C13_C0_1, xzr",      // CONTEXTIDR_EL12
            "msr S3_5_C12_C0_0, xzr",      // VBAR_EL12
            "msr S3_5_C2_C0_2, {tcr}",     // TCR_EL12
            "msr S3_5_C2_C0_0, {ttbr0}",   // TTBR0_EL12
            "msr S3_5_C2_C0_1, {ttbr1}",   // TTBR1_EL12
            "msr S3_5_C1_C0_2, {cpacr}",   // CPACR_EL12
            "msr cntvoff_el2, xzr",
            "msr cnthctl_el2, {cnthctl}",
            "msr sp_el1, xzr",
            "isb",
            "tlbi vmalle1is",
            "dsb ish",
            "msr S3_5_C1_C0_0, {sctlr}",   // SCTLR_EL12 (MMU ON!)
            "isb",
            mair = in(reg) XNU_MAIR_EL12,
            tcr = in(reg) XNU_TCR_EL12,
            ttbr0 = in(reg) ttbr0_pa,
            ttbr1 = in(reg) ttbr1_pa,
            cpacr = in(reg) (3u64 << 20),
            cnthctl = in(reg) 0xc03u64,
            sctlr = in(reg) XNU_SCTLR_EL12,
            options(nostack),
        );
    }

    // 11. Set cold-boot guest registers (`x0=0, x1=bootargs_va, x2=bootstrap_va, x3=0, ELR=entry, SPSR=0x3c5`).
    *frame = GuestFrame::ZERO;
    frame.x[0] = 0;
    frame.x[1] = bootargs_va;
    frame.x[2] = bootstrap_va;
    frame.x[3] = 0;
    frame.elr_el2 = hdr.kernel_entry;
    frame.spsr_el2 = 0x3c5;

    hv_log!(
        "[sptm] XNU prepared: entry={:#x} xnu_text={:#x} pm={:#x} bootargs={:#x}(rv3) dram={:#x}+{:#x} adt={}B(-{} nodes) ro_nvme={}",
        hdr.kernel_entry,
        xnu_text_va,
        st.physmap_base,
        bootargs_va,
        managed_start,
        guest_mem_size,
        pruned_adt_len,
        adt_summary.nodes_removed,
        st.nvme_write_block,
    );
    Ok(hdr.kernel_entry)
}

// -------------------------------------------------------------------------------------------------
// HVC Dispatch (`hvc #0`, `hvc #4`, `hvc #0x01c0..0x0abf`)
// -------------------------------------------------------------------------------------------------

fn handle_sptm_domain0_table0(st: &mut SptmState, live: &LivePlatformMap, frame: &mut GuestFrame, ep: u32) {
    match ep {
        // No-op success endpoints (spec §5.4.1 & §9.1).
        0 | 12 | 15 | 18 | 20 | 23 | 28 | 29 | 30 | 31 | 32 | 37 | 38 | 39 | 48 | 49 => {
            frame.x[0] = 0;
        }
        // `1` RETYPE(pa, old_type, new_type, opts) (§9.1 exact contract)
        1 => {
            let pa = frame.x[0] & PTE_PA_MASK;
            let new_ty = (frame.x[2] & 0xff) as u8;
            let opts = frame.x[3];
            let old_ty = st.get_frame_type(pa);
            let old_tbl = is_table_frame_type(old_ty);
            let new_tbl = is_table_frame_type(new_ty);
            let iommu_trans = (old_ty == FT_XNU_IOMMU) != (new_ty == FT_XNU_IOMMU);
            let in_managed = pa >= st.managed_start && pa + PAGE_16K <= st.managed_end;

            if old_tbl || new_tbl {
                st.reset_valid_count(pa);
            }
            st.set_frame_type_only(pa, new_ty);
            if new_tbl && new_ty != FT_XNU_IOMMU && in_managed {
                // SAFETY: newly retyped page-table frame inside managed guest DRAM.
                unsafe { core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE_16K) };
            }
            if is_root_frame_type(new_ty) {
                let asid = ((opts >> 32) & 0xffff) as u16;
                let attr_idx = (opts & 0xff) as u8;
                st.set_frame_root_meta(pa, asid, attr_idx);
            }
            if new_ty == FT_XNU_COMMPAGE_RW {
                if !st.commpage_pas.contains(&pa) {
                    if let Some(slot) = st.commpage_pas.iter_mut().find(|p| **p == 0) {
                        *slot = pa;
                    }
                }
            }
            if iommu_trans && in_managed {
                let entering = new_ty == FT_XNU_IOMMU;
                st.set_physmap_nc(pa, entering);
                if entering {
                    let nc_ptr = (pa | EL2_NC_ALIAS) as *mut u8;
                    // SAFETY: zeroing IOMMU page via EL2 Normal-NC alias (§9.1).
                    unsafe {
                        core::ptr::write_bytes(nc_ptr, 0, PAGE_SIZE_16K);
                        asm!("dsb sy", "sys #0, c8, c1, #0, xzr", "dsb osh", "isb", options(nostack));
                    }
                }
            } else if old_tbl || new_tbl || matches!(new_ty, 24 | 26 | 27 | 28 | 38 | 39 | 65) {
                s1_publish();
            } else {
                // SAFETY: ordering frame-table update.
                unsafe { asm!("dsb ishst", options(nostack)) };
            }
            frame.x[0] = 0;
        }
        // `2` MAP_PAGE(root_pa, va, pte) -> x0=0|1|6|7, scratch[0]=old, scratch[1]=physmap_va(slot_pa)
        2 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let va = frame.x[1];
            let pte = frame.x[2];
            let pte_pa = pte & PTE_PA_MASK;
            let is_uart0 = live.uart0.is_some_and(|u| pte_pa == (u.base & PTE_PA_MASK));
            if is_uart0 || pte_pa == 0x3_8812_8000 || pte_pa == 0x3_8810_c000 {
                hv_log!("[sptm] MAP_PAGE serial pa={:#x} va={:#x} pte={:#x}", pte_pa, va, pte);
            }
            if let Some((slot_pa, geom)) = st.walk_to_level(root_pa, va, 3) {
                let slot = slot_pa as *mut u64;
                // SAFETY: validated Stage-1 L3 slot.
                let old = unsafe { read_volatile(slot) };
                st.write_scratch(0, old);
                st.write_scratch(1, st.pa_to_physmap_va(slot_pa));
                if (old & 1) != 0 && (old & geom.desc_mask) != (pte & geom.desc_mask) {
                    if st.unknown_hvc_logged < 24 {
                        st.unknown_hvc_logged += 1;
                        hv_log!(
                            "[sptm] MAP_PADDR_CONFLICT va={:#x} old={:#x} new={:#x}",
                            va,
                            old,
                            pte
                        );
                    }
                    // SAFETY: barrier before returning conflict status.
                    unsafe { asm!("dsb sy", options(nostack)) };
                    frame.x[0] = 6; // MAP_PADDR_CONFLICT
                    return;
                }
                if (old & 1) == 0 && (pte & 1) != 0 {
                    st.adjust_valid_count(slot_pa, 1);
                }
                // SAFETY: writing validated Stage-1 L3 PTE.
                unsafe { write_volatile(slot, pte) };
                if (old & 1) != 0 && old != pte {
                    s1_publish();
                } else {
                    unsafe { asm!("dsb sy", options(nostack)) };
                }
                frame.x[0] = if (old & 1) != 0 { 1 } else { 0 };
            } else {
                frame.x[0] = 7; // TABLE_NOT_PRESENT
            }
        }
        // `3` MAP_TABLE(root_pa, va, target_level, tte) -> x0=0|7|8 (§9.1 exact!)
        3 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let va = frame.x[1];
            let target_level = frame.x[2] as u8;
            let tte = frame.x[3];
            let Some((slot_pa, geom)) = st.walk_to_level(root_pa, va, target_level) else {
                frame.x[0] = 7; // TABLE_NOT_PRESENT
                return;
            };
            let ratio_bytes = (geom.page_ratio as u64) * 8;
            let aligned_pa = slot_pa & !(ratio_bytes - 1);
            let page_sz = 1u64 << geom.page_shift;
            let child_base = tte & geom.desc_mask;
            let tte_flags = tte & !geom.desc_mask;
            // SAFETY: checking and writing `page_ratio` aligned Stage-1 table descriptors.
            unsafe {
                for i in 0..geom.page_ratio {
                    let s = (aligned_pa as *const u64).add(i);
                    if read_volatile(s) & 1 != 0 {
                        frame.x[0] = 8; // TABLE_PRESENT
                        return;
                    }
                }
                for i in 0..geom.page_ratio {
                    let s = (aligned_pa as *mut u64).add(i);
                    let d = ((child_base + (i as u64) * page_sz) & geom.desc_mask) | tte_flags;
                    write_volatile(s, d);
                }
                asm!("dsb sy", options(nostack));
            }
            frame.x[0] = 0;
        }
        // `4` UNMAP_TABLE(root_pa, va, target_level) -> x0=0
        4 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let va = frame.x[1];
            let target_level = frame.x[2] as u8;
            if let Some((slot_pa, geom)) = st.walk_to_level(root_pa, va, target_level) {
                let ratio_bytes = (geom.page_ratio as u64) * 8;
                let aligned_pa = slot_pa & !(ratio_bytes - 1);
                // SAFETY: clearing `page_ratio` Stage-1 table descriptors + TLBI.
                unsafe {
                    for i in 0..geom.page_ratio {
                        write_volatile((aligned_pa as *mut u64).add(i), 0);
                    }
                }
                s1_publish();
            }
            frame.x[0] = 0;
        }
        // `5` UPDATE_REGION(root_pa, start_va, count, templates_ptr, flags) -> x0=0|5, scratch[0..count-1]
        5 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let start_va = frame.x[1];
            let count = (frame.x[2] as usize).min(2048);
            let templates_pa = st.maybe_va_to_pa(frame.x[3]);
            let flags = frame.x[4];
            let bit_mask = update_mask_from_flags(flags);
            let (_, _, geom) = st.resolve_root_meta(root_pa);
            let page_sz = 1u64 << geom.page_shift;
            for i in 0..count {
                let va = start_va.wrapping_add((i as u64) * page_sz);
                // SAFETY: reading `u64` template from guest `templates_ptr` array.
                let tpl = unsafe { read_volatile((templates_pa + (i as u64) * 8) as *const u64) };
                let mut old = 0u64;
                if let Some((slot_pa, _)) = st.walk_to_level(root_pa, va, 3) {
                    let slot = slot_pa as *mut u64;
                    // SAFETY: updating Stage-1 L3 PTE bits.
                    unsafe {
                        old = read_volatile(slot);
                        if old & 1 != 0 {
                            write_volatile(slot, (old & !bit_mask) | (tpl & bit_mask));
                        }
                    }
                }
                st.write_scratch(i, old);
            }
            if flags & (1 << 8) != 0 {
                unsafe { asm!("dsb sy", options(nostack)) };
                frame.x[0] = 5; // UPDATE_DELAYED_TLBI
            } else {
                if count > 0 {
                    s1_publish();
                }
                frame.x[0] = 0;
            }
        }
        // `6` UPDATE_DISJOINT(unused, ops_ptr, count, flags) -> x0=0|5, scratch[0..count-1]
        6 => {
            let ops_pa = st.maybe_va_to_pa(frame.x[1]);
            let count = (frame.x[2] as usize).min(2048);
            let flags = frame.x[3];
            let bit_mask = update_mask_from_flags(flags);
            for i in 0..count {
                let op_base = ops_pa + (i as u64) * 24;
                // SAFETY: reading 24-byte `{root_pa, va, pte_template}` entry (§9.1).
                let (root_pa, va, tpl) = unsafe {
                    (
                        read_volatile(op_base as *const u64) & 0x0000_ffff_ffff_ffff,
                        read_volatile((op_base + 8) as *const u64),
                        read_volatile((op_base + 16) as *const u64),
                    )
                };
                let mut old = 0u64;
                if let Some((slot_pa, _)) = st.walk_to_level(root_pa, va, 3) {
                    let slot = slot_pa as *mut u64;
                    // SAFETY: updating Stage-1 L3 PTE bits.
                    unsafe {
                        old = read_volatile(slot);
                        if old & 1 != 0 {
                            write_volatile(slot, (old & !bit_mask) | (tpl & bit_mask));
                        }
                    }
                }
                st.write_scratch(i, old);
            }
            if flags & (1 << 8) != 0 {
                unsafe { asm!("dsb sy", options(nostack)) };
                frame.x[0] = 5;
            } else {
                if count > 0 {
                    s1_publish();
                }
                frame.x[0] = 0;
            }
        }
        // `7` UNMAP_REGION(root_pa, start_va, count, options) -> x0=0|5, scratch[0..count-1]
        7 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let start_va = frame.x[1];
            let count = (frame.x[2] as usize).min(2048);
            let opts = frame.x[3];
            let (_, _, geom) = st.resolve_root_meta(root_pa);
            let page_sz = 1u64 << geom.page_shift;
            let mut changed = false;
            for i in 0..count {
                let va = start_va.wrapping_add((i as u64) * page_sz);
                let mut old = 0u64;
                if let Some((slot_pa, _)) = st.walk_to_level(root_pa, va, 3) {
                    let slot = slot_pa as *mut u64;
                    // SAFETY: clearing Stage-1 L3 PTE.
                    unsafe {
                        old = read_volatile(slot);
                        if old & 1 != 0 {
                            write_volatile(slot, 0);
                            st.adjust_valid_count(slot_pa, -1);
                            changed = true;
                        }
                    }
                }
                st.write_scratch(i, old);
            }
            if changed && (opts & (1 << 8)) != 0 {
                unsafe { asm!("dsb sy", options(nostack)) };
                frame.x[0] = 5;
            } else {
                if changed {
                    s1_publish();
                }
                frame.x[0] = 0;
            }
        }
        // `8` UNMAP_DISJOINT(unused, ops_ptr, count) -> x0=0, scratch[0..count-1]
        8 => {
            let ops_pa = st.maybe_va_to_pa(frame.x[1]);
            let count = (frame.x[2] as usize).min(2048);
            let mut changed = false;
            for i in 0..count {
                let op_base = ops_pa + (i as u64) * 24;
                // SAFETY: reading 24-byte `{root_pa, va, unused}` entry (§9.1).
                let (root_pa, va) = unsafe {
                    (
                        read_volatile(op_base as *const u64) & 0x0000_ffff_ffff_ffff,
                        read_volatile((op_base + 8) as *const u64),
                    )
                };
                let mut old = 0u64;
                if let Some((slot_pa, _)) = st.walk_to_level(root_pa, va, 3) {
                    let slot = slot_pa as *mut u64;
                    // SAFETY: clearing Stage-1 L3 PTE.
                    unsafe {
                        old = read_volatile(slot);
                        if old & 1 != 0 {
                            write_volatile(slot, 0);
                            st.adjust_valid_count(slot_pa, -1);
                            changed = true;
                        }
                    }
                }
                st.write_scratch(i, old);
            }
            if changed {
                s1_publish();
            }
            frame.x[0] = 0;
        }
        // `9` CONFIGURE_SHAREDREGION(root_pa)
        9 => {
            let root_pa = frame.x[0] & PTE_PA_MASK;
            st.set_frame_type_only(root_pa, FT_SHARED_ROOT);
            st.set_frame_root_meta(root_pa, 0, 0);
            unsafe { asm!("dsb ishst", options(nostack)) };
            frame.x[0] = 0;
        }
        // `10` NEST_REGION / `11` UNNEST_REGION(user_root, shared_root, start_va, page_count)
        10 | 11 => {
            let user_root = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let shared_root = frame.x[1] & 0x0000_ffff_ffff_ffff;
            let start_va = frame.x[2];
            let page_count = frame.x[3];
            let (_, _, geom) = st.resolve_root_meta(user_root);
            if page_count > 0 {
                let l2_shift = if geom.page_shift == 12 { 21u32 } else { 25u32 };
                let bytes = page_count << geom.page_shift;
                let first_blk = start_va >> l2_shift;
                let last_blk = start_va.wrapping_add(bytes - 1) >> l2_shift;
                let mut changed = false;
                let mut blk = first_blk;
                while blk <= last_blk {
                    let va = blk << l2_shift;
                    if let Some((u_slot, _)) = st.walk_to_level(user_root, va, 2) {
                        let new_val = if ep == 10 {
                            st.walk_to_level(shared_root, va, 2)
                                .map(|(s_slot, _)| unsafe { read_volatile(s_slot as *const u64) })
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        // SAFETY: copying/clearing L2 descriptor in nested shared region.
                        unsafe { write_volatile(u_slot as *mut u64, new_val) };
                        changed = true;
                    }
                    blk = blk.wrapping_add(1);
                }
                if changed {
                    s1_publish();
                }
            }
            if ep == 10 && !st.commpage_patched {
                st.commpage_patched = true;
                for &pa in &st.commpage_pas {
                    if pa == 0 {
                        continue;
                    }
                    // SAFETY: patching recorded XNU_COMMPAGE_RW frames per §9.1 & §9.8.5.
                    let is_ro = unsafe {
                        let magic = core::slice::from_raw_parts(pa as *const u8, 15);
                        if magic == b"commpage 64-bit" {
                            let c10 = read_volatile((pa + 0x10) as *const u64) & !(3u64 << 28);
                            let c20 = read_volatile((pa + 0x20) as *const u32) & !(3u32 << 28);
                            write_volatile((pa + 0x10) as *mut u64, c10);
                            write_volatile((pa + 0x20) as *mut u32, c20);
                            write_volatile((pa + 0xfe1) as *mut u8, 0);
                            true
                        } else {
                            false
                        }
                    };
                    unsafe {
                        write_volatile((pa + 0x90) as *mut u8, 0);
                        write_volatile((pa + 0x91) as *mut u8, 0);
                        write_volatile((pa + 0x10c) as *mut u8, 0);
                    }
                    entry::clean_invalidate_dcache(pa, PAGE_SIZE_16K);
                    hv_log!("[sptm] patched commpage pa={:#x} is_ro={}", pa, is_ro);
                }
                unsafe { asm!("dsb sy", options(nostack)) };
            }
            frame.x[0] = 0;
        }
        // `13` SWITCH_ROOT(root_pa)
        13 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let (ty, asid, _) = st.resolve_root_meta(root_pa);
            // SAFETY: updating guest TTBR0_EL12 or TTBR1_EL12 via VHE encodings.
            unsafe {
                if ty == FT_KERNEL_ROOT {
                    asm!("msr S3_5_C2_C0_1, {}", "isb", in(reg) root_pa, options(nostack));
                } else {
                    let val = root_pa | ((asid as u64) << 48);
                    asm!("msr S3_5_C2_C0_0, {}", "isb", in(reg) val, options(nostack));
                }
            }
            s1_publish();
            frame.x[0] = 0;
        }
        // `14` REGISTER_CPU(phys_id) / `19` CPU_ID(phys_id)
        14 => {
            let phys_id = frame.x[0];
            if !st.registered_cpus[..st.registered_cpu_count].contains(&phys_id)
                && st.registered_cpu_count < MAX_CPUS
            {
                st.registered_cpus[st.registered_cpu_count] = phys_id;
                st.registered_cpu_count += 1;
            }
            frame.x[0] = 0;
        }
        19 => {
            let phys_id = frame.x[0];
            let id = st.registered_cpus[..st.registered_cpu_count]
                .iter()
                .position(|&p| p == phys_id)
                .or_else(|| {
                    let req = phys_id & 0xffff;
                    live.cpus[..live.cpu_count].iter().position(|c| (c.mpidr & 0xffff) == req)
                })
                .unwrap_or(0);
            frame.x[0] = id as u64;
        }
        // `16` SIGN_USER_POINTER / `17` AUTH_USER_POINTER: passthrough `x0`.
        16 | 17 => {}
        // `21` UPDATE_DISJOINT_MULTIPAGE(stream_ptr, total_24B_slots) -> x0=0|5, scratch[...] (§9.1)
        21 => {
            let stream_pa = st.maybe_va_to_pa(frame.x[0]);
            let total_slots = (frame.x[1] as usize).min(2048);
            let mut pos = 0usize;
            let mut scratch_idx = 0usize;
            let mut deferred = false;
            while pos < total_slots {
                let hdr_pa = stream_pa + (pos as u64) * 24;
                // SAFETY: reading 24-byte header `{paddr, papt_template, inner_count, options}`.
                let (paddr, papt_tpl, inner_count, opts) = unsafe {
                    (
                        read_volatile(hdr_pa as *const u64) & PTE_PA_MASK,
                        read_volatile((hdr_pa + 8) as *const u64),
                        read_volatile((hdr_pa + 16) as *const u32) as usize,
                        read_volatile((hdr_pa + 20) as *const u32) as u64,
                    )
                };
                pos += 1;
                if opts & (1 << 8) != 0 {
                    deferred = true;
                }
                // Update kernel physmap L3 PTE bits `[9:8] | [4:2]` (`0x31c`) unless `SKIP_PAPT (bit 9)`.
                if (opts & (1 << 9)) == 0 && paddr >= st.managed_start && paddr < st.managed_end {
                    let pm_va = st.physmap_base + (paddr - st.managed_start);
                    if let Some((pm_slot, _)) = st.walk_to_level(st.ttbr1_pa, pm_va, 3) {
                        if (papt_tpl & 0x1c) == 0x04 {
                            entry::clean_invalidate_dcache(paddr, PAGE_SIZE_16K);
                        }
                        // SAFETY: updating physmap memory attribute bits.
                        unsafe {
                            let cur = read_volatile(pm_slot as *const u64);
                            if cur & 1 != 0 {
                                write_volatile(pm_slot as *mut u64, (cur & !0x31cu64) | (papt_tpl & 0x31cu64));
                            }
                        }
                    }
                }
                let bit_mask = update_mask_from_flags(opts);
                let ops_n = inner_count.min(total_slots.saturating_sub(pos));
                for _ in 0..ops_n {
                    let op_pa = stream_pa + (pos as u64) * 24;
                    pos += 1;
                    // SAFETY: reading 24-byte inner op `{root_pa, va, pte_template}`.
                    let (root_pa, va, tpl) = unsafe {
                        (
                            read_volatile(op_pa as *const u64) & 0x0000_ffff_ffff_ffff,
                            read_volatile((op_pa + 8) as *const u64),
                            read_volatile((op_pa + 16) as *const u64),
                        )
                    };
                    let mut old = 0u64;
                    if let Some((slot_pa, _)) = st.walk_to_level(root_pa, va, 3) {
                        let slot = slot_pa as *mut u64;
                        // SAFETY: updating Stage-1 L3 PTE bits.
                        unsafe {
                            old = read_volatile(slot);
                            if old & 1 != 0 {
                                write_volatile(slot, (old & !bit_mask) | (tpl & bit_mask));
                            }
                        }
                    }
                    st.write_scratch(scratch_idx, old);
                    scratch_idx += 1;
                }
            }
            if deferred {
                unsafe { asm!("dsb sy", options(nostack)) };
                frame.x[0] = 5;
            } else {
                s1_publish();
                frame.x[0] = 0;
            }
        }
        // `22` REG_READ
        22 => frame.x[0] = 0,
        // `24` GUEST_VA_TO_IPA
        24 => frame.x[0] = !0u64,
        // `25` GUEST_STAGE1_TLBOP / `26` GUEST_STAGE2_TLBOP
        25 => {
            s1_publish();
            frame.x[0] = 0;
        }
        26 => {
            unsafe { asm!("dsb ishst", "tlbi vmalls12e1is", "dsb ish", "isb", options(nostack)) };
            frame.x[0] = 0;
        }
        // `40` BATCH_SIGN_USER_POINTER(ops_va, count)
        40 => {
            let ops_pa = st.maybe_va_to_pa(frame.x[0]);
            let count = (frame.x[1] as usize).min(2048);
            // SAFETY: copies 8-byte pointers from stride-24 input ops into per-CPU scratch page.
            unsafe {
                for i in 0..count {
                    let ptr_val = read_volatile((ops_pa + (i as u64) * 24) as *const u64);
                    st.write_scratch(i, ptr_val);
                }
            }
            frame.x[0] = 0;
        }
        // `41` SURT_ALLOC(frame_pa, slot_idx, attr_idx, _, asid) / `42` SURT_FREE(frame_pa, slot_idx)
        41 => {
            let root = (frame.x[0] & PTE_PA_MASK) + frame.x[1] * 128;
            let attr_idx = (frame.x[2] & 0xff) as u8;
            let asid = (frame.x[4] & 0xffff) as u16;
            if let Some(slot) = st.surt_slots.iter_mut().find(|s| s.root_pa == 0 || s.root_pa == root) {
                *slot = SurtEntry { root_pa: root, attr_idx, asid };
                if root >= st.managed_start && root + 128 <= st.managed_end {
                    // SAFETY: zeroing 128-byte SURT subpage root in managed DRAM.
                    unsafe {
                        core::ptr::write_bytes(root as *mut u8, 0, 128);
                        asm!("dsb sy", options(nostack));
                    }
                }
                frame.x[0] = 0;
            } else {
                frame.x[0] = 1;
            }
        }
        42 => {
            let root = (frame.x[0] & PTE_PA_MASK) + frame.x[1] * 128;
            if let Some(slot) = st.surt_slots.iter_mut().find(|s| s.root_pa == root) {
                *slot = SurtEntry::EMPTY;
            }
            if root >= st.managed_start && root + 128 <= st.managed_end {
                unsafe {
                    core::ptr::write_bytes(root as *mut u8, 0, 128);
                    asm!("dsb sy", options(nostack));
                }
            }
            frame.x[0] = 0;
        }
        // `43` CONDEMN_LEAF_TABLE / `44` UNCONDEMN_LEAF_TABLE(root_pa, va) -> x0=0|7
        43 | 44 => {
            let root_pa = frame.x[0] & 0x0000_ffff_ffff_ffff;
            let va = frame.x[1];
            let Some((l2_slot, _)) = st.walk_to_level(root_pa, va, 2) else {
                frame.x[0] = 7;
                return;
            };
            // SAFETY: toggling condemned bit 2 on L2 table descriptor (§9.1).
            unsafe {
                let d = read_volatile(l2_slot as *const u64);
                if d & 1 == 0 {
                    frame.x[0] = 7;
                    return;
                }
                if ep == 43 {
                    if d & (1 << 2) != 0 {
                        frame.x[0] = 7;
                        return;
                    }
                    write_volatile(l2_slot as *mut u64, d | (1 << 2));
                } else {
                    if d & (1 << 2) == 0 {
                        frame.x[0] = 0;
                        return;
                    }
                    write_volatile(l2_slot as *mut u64, d & !(1 << 2));
                }
            }
            s1_publish();
            frame.x[0] = 0;
        }
        // `45` SPTM_SERIAL_PUTC(ch) / `46` SPTM_SERIAL_DISABLE
        45 => {
            st.sptm_putc_bytes = st.sptm_putc_bytes.wrapping_add(1);
            st.sptm_console.push_byte((frame.x[0] & 0xff) as u8, "xnu-sptm");
            frame.x[0] = 0;
        }
        46 => {
            st.flush_consoles();
            frame.x[0] = 0;
        }
        other => {
            if st.unknown_hvc_logged < 32 {
                st.unknown_hvc_logged += 1;
                hv_log!("[sptm] unhandled dom=0 tbl=0 ep={other} x0={:#x} x1={:#x} pc={:#x}", frame.x[0], frame.x[1], frame.elr_el2);
            }
            frame.x[0] = 0;
        }
    }
}

fn handle_txm_domain2(st: &mut SptmState, frame: &mut GuestFrame, ep: u32) {
    st.txm_calls = st.txm_calls.wrapping_add(1);
    let resp_pa = st.maybe_va_to_pa(frame.x[0].wrapping_add(0x3c00));
    if resp_pa < st.managed_start || resp_pa.saturating_add(0x58) > st.managed_end {
        frame.x[0] = 0;
        return;
    }
    let mut status: u64 = 0;
    let mut word_count: u64 = 0;
    let mut words = [0u64; 6];
    match ep {
        0 => status = 1, // GENERIC
        1 => {
            // Dedicated 16 KiB TXM log ring pointers: [ring_va, index_va, lock_va].
            word_count = 3;
            words[0] = st.txm_log_va;
            words[1] = st.txm_log_va + 0x3800;
            words[2] = st.txm_log_va + 0x3c00;
        }
        2 => {
            word_count = 6;
            words[0] = st.txm_info_va;
            words[1] = st.txm_info_va + 0x318;
            words[5] = st.txm_info_va;
        }
        12 | 35 => {
            word_count = 1;
            words[0] = 1;
        }
        14 | 16 | 30 | 44 => status = 8, // NOT_FOUND
        7 | 11 | 17 | 22 | 24 | 34 | 38 | 41 => status = 41, // NOT_SUPPORTED
        46..=51 => status = 38, // NOT_PERMITTED
        _ => {
            status = 0;
            word_count = 6;
        }
    }
    // SAFETY: writing 0x58-byte TXM response record inside guest managed DRAM + cache clean (§5.4.2).
    unsafe {
        core::ptr::write_bytes(resp_pa as *mut u8, 0, 0x58);
        write_volatile((resp_pa + 0x08) as *mut u64, status);
        write_volatile((resp_pa + 0x18) as *mut u64, word_count);
        for (i, &w) in words.iter().take(word_count as usize).enumerate() {
            write_volatile((resp_pa + 0x20 + (i as u64) * 8) as *mut u64, w);
        }
    }
    entry::clean_invalidate_dcache(resp_pa, 0x58);
    // SAFETY: barrier before returning to guest.
    unsafe { asm!("dsb sy", options(nostack)) };
    frame.x[0] = 0;
}

/// Translates a DART IOVA to physical DRAM PA using SPTM's live T8110 DART table state.
pub fn translate_dart_iova(
    live: &LivePlatformMap,
    dart_pa: u64,
    sid: u32,
    iova: u64,
) -> Option<(u64, u64, u64, u32)> {
    let _g = crate::smp::SPTM_LOCK.lock();
    // SAFETY: serialized by `SPTM_LOCK`.
    let st = unsafe { &*SPTM.get() };
    if !st.active {
        return None;
    }
    st.io.translate_dart_iova(live, dart_pa, sid, iova)
}

/// Returns true if `[pa, pa + len)` lies inside the guest's managed DRAM window.
pub fn is_guest_dram_pa(pa: u64, len: u64) -> bool {
    let _g = crate::smp::SPTM_LOCK.lock();
    // SAFETY: serialized by `SPTM_LOCK`.
    let st = unsafe { &*SPTM.get() };
    st.active
        && pa >= st.managed_start
        && pa.checked_add(len).is_some_and(|end| end <= st.managed_end)
}

/// Handles trapped MRS/MSR sysregs that share per-CPU state with locked-M4 HVC fast paths (`SPRR`,
/// `CLPC`, and `S3_6_C15_C0_{4,5}`), keeping HVC and trap views 100% coherent and lock-free (§9.6.5).
pub fn try_handle_shared_sysreg(frame: &mut GuestFrame, sr: SysRegIss, cpu_id: usize) -> bool {
    if sr.op0 != 3 || sr.crn != 15 {
        return false;
    }
    // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
    let p = unsafe { crate::smp::pcpu_mut(cpu_id) };
    // 1. SPRR (`SPRR_PERM_EL0`, `SPRR_PERM_EL1`, `SPRR_UMPRR_EL1`) & `S3_6_C15_C0_{4,5}`
    if sr.op1 == 6 {
        let sprr_idx = match (sr.crm, sr.op2) {
            (1, 5) => Some(0usize),
            (1, 6) => Some(1usize),
            (2, 0) | (3, 0) => Some(2usize),
            _ => None,
        };
        if let Some(idx) = sprr_idx {
            if sr.is_read {
                frame.write_gpr(sr.rt, p.sprr_regs[idx]);
            } else {
                let mut v = frame.read_gpr(sr.rt);
                if idx == 2 {
                    v &= 0xffff_ffff;
                }
                p.sprr_regs[idx] = v;
            }
            return true;
        }
        if sr.crm == 0 && (sr.op2 == 4 || sr.op2 == 5) {
            let idx = (sr.op2 - 4) as usize;
            if sr.is_read {
                frame.write_gpr(sr.rt, p.s36_c15_c0[idx]);
            } else {
                p.s36_c15_c0[idx] = frame.read_gpr(sr.rt);
            }
            return true;
        }
    }
    // 2. Per-CPU CLPC shadows & synthetic monotonic counters (`PERF0..7`, `ENABLE0..7`, `CTRL2`, `ACC0..4`, `MEM_STALL_CFG0..2`)
    let clpc_reg = match (sr.op1, sr.crm, sr.op2) {
        (7, c, 3) => Some(c as usize),
        (7, 5, 0) => Some(16),
        (1, c @ 8..=12, 3) => Some(17 + (c - 8) as usize),
        (1, c @ 0..=2, 3) => Some(22 + c as usize),
        _ => None,
    };
    if let Some(reg) = clpc_reg {
        if sr.is_read {
            let val = if (reg <= 14 && reg % 2 == 0) || (17..=21).contains(&reg) {
                entry::cntpct().wrapping_add((reg as u64) * 0x100_0000).wrapping_add(p.clpc_regs[reg])
            } else {
                p.clpc_regs[reg]
            };
            frame.write_gpr(sr.rt, val);
        } else {
            p.clpc_regs[reg] = frame.read_gpr(sr.rt);
        }
        return true;
    }
    false
}

/// Dispatches all `HVC #imm16` traps from EL1/EL0 guests (`EC = 0x16`).
/// Returns `0` to immediately resume guest, or non-zero `EXIT_*` to yield to the EL2 loop.
pub fn handle_hvc(live: &LivePlatformMap, frame: &mut GuestFrame, imm16: u16, cpu_id: usize) -> u64 {
    if imm16 == 0x4856 {
        return EXIT_HVC_STOP;
    }
    // Fast lock-free per-CPU HVC paths: `SPRR` (`0x01c0..=0x027f`), `PMCR0` (`0x0380..=0x03df`),
    // `CLPC` (`0x0400..=0x0a3f`), and `S3_6_C15_C0_{4,5}` (`0x0a40..=0x0abf`).
    if (0x01c0..=0x027f).contains(&imm16) {
        // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
        let p = unsafe { crate::smp::pcpu_mut(cpu_id) };
        let op = ((imm16 - 0x01c0) >> 5) as usize;
        let rt = (imm16 & 0x1f) as u8;
        let idx = (op >> 1).min(2);
        let is_write = (op & 1) != 0;
        if is_write {
            let mut v = frame.read_gpr(rt);
            if idx == 2 {
                v &= 0xffff_ffff;
            }
            p.sprr_regs[idx] = v;
        } else {
            frame.write_gpr(rt, p.sprr_regs[idx]);
        }
        return 0;
    }
    if (0x0380..=0x03df).contains(&imm16) {
        let rt = (imm16 & 0x1f) as u8;
        if imm16 >= 0x03c0 {
            frame.write_gpr(rt, watch::handle_pmcr0_read_cpu(cpu_id));
        } else {
            watch::handle_pmcr0_write_cpu(cpu_id, frame.read_gpr(rt));
        }
        return 0;
    }
    if (0x0400..=0x0a3f).contains(&imm16) {
        // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
        let p = unsafe { crate::smp::pcpu_mut(cpu_id) };
        let op = ((imm16 - 0x0400) >> 5) as usize;
        let rt = (imm16 & 0x1f) as u8;
        let is_read = (op & 1) != 0;
        let reg = (op >> 1).min(p.clpc_regs.len() - 1);
        if is_read {
            let val = if (reg <= 14 && reg % 2 == 0) || (17..=21).contains(&reg) {
                entry::cntpct().wrapping_add((reg as u64) * 0x100_0000).wrapping_add(p.clpc_regs[reg])
            } else {
                p.clpc_regs[reg]
            };
            frame.write_gpr(rt, val);
        } else {
            p.clpc_regs[reg] = frame.read_gpr(rt);
        }
        return 0;
    }
    if (0x0a40..=0x0abf).contains(&imm16) {
        // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
        let p = unsafe { crate::smp::pcpu_mut(cpu_id) };
        let op = ((imm16 - 0x0a40) >> 5) as usize;
        let rt = (imm16 & 0x1f) as u8;
        let is_read = (op & 1) != 0;
        let idx = (op >> 1).min(1);
        if is_read {
            frame.write_gpr(rt, p.s36_c15_c0[idx]);
        } else {
            p.s36_c15_c0[idx] = frame.read_gpr(rt);
        }
        return 0;
    }

    let _g = crate::smp::SPTM_LOCK.lock();
    // SAFETY: serialized by `SPTM_LOCK` across all active cores.
    let st = unsafe { &mut *SPTM.get() };
    let cur_mpidr: u64;
    // SAFETY: read-only affinity ID register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) cur_mpidr, options(nomem, nostack, preserves_flags)) };
    st.cur_logical_cpu = st.logical_cpu_for_mpidr(cur_mpidr);
    st.hvc_calls = st.hvc_calls.wrapping_add(1);

    // 1. `hvc #0`: SPTM / TXM ABI dispatch keyed by `x16`.
    if imm16 == 0x0000 {
        let x16 = frame.x[16];
        if x16 & 0xff00_ff00_0000_0000 != 0 {
            hv_log!("[sptm] rejected invalid x16={:#x} pc={:#x}", x16, frame.elr_el2);
            return EXIT_FAULT_PAUSED;
        }
        let domain = ((x16 >> 48) & 0xff) as u8;
        let table = ((x16 >> 32) & 0xff) as u8;
        let ep = (x16 & 0xffff_ffff) as u32;
        let pm_base = st.physmap_base;
        let pm_end = st.physmap_end;
        let m_start = st.managed_start;
        let v_base = st.virt_base;
        let to_pa = move |addr: u64| -> u64 {
            if addr >= pm_base && addr < pm_end {
                return m_start + (addr - pm_base);
            }
            if addr >= v_base && addr < v_base.saturating_add(0x4000_0000) {
                return m_start + (addr - v_base);
            }
            if addr >= 0xffff_0000_0000_0000 {
                let par: u64;
                // SAFETY: AT S1E1R translates any guest kernel VA while preserving guest PAR_EL1.
                unsafe {
                    asm!(
                        "mrs {saved}, par_el1",
                        "at s1e1r, {va}",
                        "isb",
                        "mrs {par}, par_el1",
                        "msr par_el1, {saved}",
                        saved = out(reg) _,
                        va = in(reg) addr,
                        par = out(reg) par,
                        options(nostack),
                    );
                }
                if par & 1 == 0 {
                    return (par & 0x0000_ffff_ffff_f000) | (addr & 0xfff);
                }
            }
            addr
        };
        let nvme_ro = st.nvme_write_block;
        match (domain, table) {
            (0, 0) => handle_sptm_domain0_table0(st, live, frame, ep),
            (2, 0) => handle_txm_domain2(st, frame, ep),
            (0, 3) | (0, 4) => sptm_io::handle_dart_table34(&mut st.io, live, frame, ep, to_pa),
            (0, 5) => sptm_io::handle_sart_table5(&mut st.io, live, frame, ep),
            (0, 6) => sptm_io::handle_ans3_nvme_table6(&mut st.io, live, nvme_ro, frame, ep, to_pa),
            (0, 7) => sptm_io::handle_uat_table7(&mut st.io, live, frame, ep, to_pa),
            (0, 9) | (0, 10) | (0, 11) | (0, 13) | (3, 0) => {
                if st.unknown_hvc_logged < 24 {
                    st.unknown_hvc_logged += 1;
                    hv_log!("[sptm] stub dom={domain} tbl={table} ep={ep} pc={:#x}", frame.elr_el2);
                }
                frame.x[0] = 0;
            }
            _ => {
                if st.unknown_hvc_logged < 24 {
                    st.unknown_hvc_logged += 1;
                    hv_log!("[sptm] unknown dom={domain} tbl={table} ep={ep} pc={:#x}", frame.elr_el2);
                }
                frame.x[0] = 0;
            }
        }
        return 0;
    }

    // 2. `hvc #4`: `XNU_PANIC_BEGIN` (spec §5.3).
    //    Latch panic_state and RETURN 0 so XNU proceeds to format & print its full panic message
    //    via `SPTM_SERIAL_PUTC` (ep=45) and/or `uart0` vUART!
    if imm16 == 0x0004 {
        if st.panic_state_pa != 0 {
            // SAFETY: latching XNU panic state in managed DRAM.
            unsafe {
                let cpu_slot = (st.panic_state_pa + 8) as *mut u16;
                if read_volatile(cpu_slot) == 0xffff {
                    write_volatile(cpu_slot, st.cur_logical_cpu as u16);
                    write_volatile((st.panic_state_pa + 12) as *mut u32, 1);
                    write_volatile(st.panic_state_pa as *mut u32, 1);
                }
            }
        }
        st.flush_consoles();
        let (elr1, esr1, far1, sp1): (u64, u64, u64, u64);
        // SAFETY: VHE `E2H=1` active; reading guest EL12 exception registers for panic diagnostics.
        unsafe {
            asm!(
                "mrs {elr}, S3_5_C4_C0_1",
                "mrs {esr}, S3_5_C5_C2_0",
                "mrs {far}, S3_5_C6_C0_0",
                "mrs {sp1}, sp_el1",
                elr = out(reg) elr1,
                esr = out(reg) esr1,
                far = out(reg) far1,
                sp1 = out(reg) sp1,
                options(nomem, nostack),
            );
        }
        let (vuart_acc, vuart_tx) = watch::vuart_stats();
        hv_log!(
            "[sptm] XNU_PANIC_BEGIN cpu={} pc={:#x} x0={:#x} x1={:#x} x2={:#x} sp1={:#x} elr1={:#x} esr1={:#x} far1={:#x} hvc={} txm={} putc={} vuart=({},{})",
            cpu_id,
            frame.elr_el2,
            frame.x[0],
            frame.x[1],
            frame.x[2],
            sp1,
            elr1,
            esr1,
            far1,
            st.hvc_calls,
            st.txm_calls,
            st.sptm_putc_bytes,
            vuart_acc,
            vuart_tx,
        );
        frame.x[0] = 0;
        return 0;
    }

    // 3. `hvc #1..#3`: auxiliary GXF monitor traps -> log and return 0.
    if imm16 <= 0x0003 {
        hv_log!("[sptm] aux genter #{imm16} pc={:#x} x0={:#x}", frame.elr_el2, frame.x[0]);
        frame.x[0] = 0;
        return 0;
    }

    hv_log!("[sptm] unknown HVC #{imm16:#x} cpu={cpu_id} pc={:#x}", frame.elr_el2);
    frame.x[0] = 0;
    0
}

/// SMP-safe wrapper around [`sptm_io::filter_ans3_doorbell_write`] for Stage-2 `NVME_RO_GUARD` traps.
pub fn filter_nvme_doorbell_write(live: &LivePlatformMap, ipa: u64, width: u8, val: u64) -> bool {
    let _g = crate::smp::SPTM_LOCK.lock();
    // SAFETY: serialized by `SPTM_LOCK`.
    let st = unsafe { &mut *SPTM.get() };
    sptm_io::filter_ans3_doorbell_write(
        &mut st.io,
        live,
        st.nvme_write_block,
        st.managed_start,
        st.managed_end,
        ipa,
        width,
        val,
    )
}
