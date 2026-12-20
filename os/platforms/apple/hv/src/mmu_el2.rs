//! EL2 Stage-1 identity MMU (VHE `E2H=1`, 16 KiB granule) and Stage-2 guest MMU (`VTCR_EL2`,
//! `VTTBR_EL2`, `HCR_EL2`) backed by a static 16 KiB-aligned page-table pool.
use core::arch::asm;
use makepad_os_core::{
    arm64::{PteFlags, MAIR_EL1_VALUE},
    dtb::DtbMemRegion,
};
use makepad_os_apple_core::{
    apple_hv_s2::{
        parange_to_bits, vtcr_el2_16k, S2Error, S2MemAttr, S2PagePool, S2Perm, Stage2Tables,
    },
    apple_silicon::{
        l1_index_16k, l2_block_desc_16k, l2_index_16k, BLOCK_SIZE_32M, ENTRIES_PER_16K_TABLE,
        PAGE_SIZE_16K,
    },
};

/// 256 × 16 KiB = 4 MiB Stage-2 table pool in BSS (1 L1 + ~8 L2s + 240+ split L3 watchpoint tables).
pub const S2_POOL_PAGES: usize = 256;
/// 48 × 16 KiB = 768 KiB EL2 Stage-1 identity + Normal-NC alias table pool.
const S1_POOL_PAGES: usize = 48;
/// High-bit Normal Non-Cacheable alias for EL2 direct access to DART/UAT/XNU_IOMMU tables (bit 45, within 47-bit VA).
pub const EL2_NC_ALIAS: u64 = 1u64 << 45;

#[repr(C, align(16384))]
pub struct StaticS2Pool {
    tables: [[u64; ENTRIES_PER_16K_TABLE]; S2_POOL_PAGES],
    used: usize,
}

impl StaticS2Pool {
    pub const fn new() -> Self {
        Self { tables: [[0; ENTRIES_PER_16K_TABLE]; S2_POOL_PAGES], used: 0 }
    }

    pub fn base_pa(&self) -> u64 {
        self.tables.as_ptr() as u64
    }

    pub fn reset(&mut self) {
        for i in 0..self.used {
            self.tables[i].fill(0);
        }
        self.used = 0;
    }
}

impl S2PagePool for StaticS2Pool {
    fn alloc_zeroed(&mut self) -> Option<usize> {
        if self.used >= S2_POOL_PAGES {
            return None;
        }
        let idx = self.used;
        self.used += 1;
        self.tables[idx].fill(0);
        Some(idx)
    }

    fn table_pa(&self, idx: usize) -> u64 {
        self.base_pa() + (idx as u64) * (PAGE_SIZE_16K as u64)
    }

    fn pa_to_idx(&self, pa: u64) -> Option<usize> {
        let off = pa.checked_sub(self.base_pa())?;
        if off % (PAGE_SIZE_16K as u64) != 0 {
            return None;
        }
        let idx = (off / (PAGE_SIZE_16K as u64)) as usize;
        (idx < self.used).then_some(idx)
    }

    fn table(&self, idx: usize) -> &[u64; ENTRIES_PER_16K_TABLE] {
        &self.tables[idx]
    }

    fn table_mut(&mut self, idx: usize) -> &mut [u64; ENTRIES_PER_16K_TABLE] {
        &mut self.tables[idx]
    }
}

#[repr(C, align(16384))]
pub struct El2S1Pool {
    tables: [[u64; ENTRIES_PER_16K_TABLE]; S1_POOL_PAGES],
    used: usize,
}

impl El2S1Pool {
    pub const fn new() -> Self {
        Self { tables: [[0; ENTRIES_PER_16K_TABLE]; S1_POOL_PAGES], used: 0 }
    }

    fn alloc(&mut self) -> Option<usize> {
        if self.used >= S1_POOL_PAGES {
            return None;
        }
        let idx = self.used;
        self.used += 1;
        self.tables[idx].fill(0);
        Some(idx)
    }

    fn table_pa(&self, idx: usize) -> u64 {
        self.tables.as_ptr() as u64 + (idx as u64) * (PAGE_SIZE_16K as u64)
    }

    fn map_32m_range(&mut self, root: usize, base: u64, size: u64, flags: PteFlags, exec: bool) -> bool {
        self.map_32m_aliased(root, base, base, size, flags, exec)
    }

    fn map_32m_aliased(
        &mut self,
        root: usize,
        va_base: u64,
        pa_base: u64,
        size: u64,
        flags: PteFlags,
        exec: bool,
    ) -> bool {
        if size == 0 {
            return true;
        }
        let mask = !(BLOCK_SIZE_32M - 1);
        let pa_start = pa_base & mask;
        let va_start = va_base & mask;
        let Some(pa_end) = pa_base.checked_add(size).and_then(|e| e.checked_next_multiple_of(BLOCK_SIZE_32M)) else {
            return false;
        };
        let mut cur_pa = pa_start;
        let mut cur_va = va_start;
        while cur_pa < pa_end {
            let l1i = l1_index_16k(cur_va);
            let l2_idx = if self.tables[root][l1i] & 0b11 == 0b11 {
                let pa = self.tables[root][l1i] & 0x0000_ffff_ffff_c000;
                ((pa - self.tables.as_ptr() as u64) / (PAGE_SIZE_16K as u64)) as usize
            } else {
                let Some(idx) = self.alloc() else { return false };
                self.tables[root][l1i] = self.table_pa(idx) | 0b11;
                idx
            };
            let mut desc = l2_block_desc_16k(cur_pa, flags);
            if exec {
                desc &= !(3u64 << 53); // clear PXN/UXN so EL2 code & JitExec pages execute
            }
            self.tables[l2_idx][l2_index_16k(cur_va)] = desc;
            cur_pa += BLOCK_SIZE_32M;
            cur_va += BLOCK_SIZE_32M;
        }
        true
    }

    /// Splits a single 32 MiB L2 block covering `va` into 2048 × 16 KiB L3 pages preserving attributes.
    fn split_32m_to_l3(&mut self, root: usize, va: u64) -> bool {
        let page = PAGE_SIZE_16K as u64;
        let l1_desc = self.tables[root][l1_index_16k(va)];
        if l1_desc & 0b11 != 0b11 {
            return true;
        }
        let l2_pa = l1_desc & 0x0000_ffff_ffff_c000;
        let l2_idx = ((l2_pa - self.tables.as_ptr() as u64) / page) as usize;
        let l2_slot = l2_index_16k(va);
        let l2_desc = self.tables[l2_idx][l2_slot];
        if l2_desc & 0b11 != 0b01 {
            return true;
        }
        let base_pa = l2_desc & 0x0000_ffff_fe00_0000;
        let attrs = l2_desc & !0x0000_ffff_fe00_0000 & !0b11;
        let Some(idx) = self.alloc() else { return false };
        for i in 0..ENTRIES_PER_16K_TABLE {
            self.tables[idx][i] = (base_pa + (i as u64) * page) | attrs | 0b11;
        }
        self.tables[l2_idx][l2_slot] = self.table_pa(idx) | 0b11;
        true
    }

    /// Splits any 32 MiB L2 block overlapping `[ro_start, ro_end)` into 16 KiB L3 pages and marks
    /// the overlapping pages read-only (`KernelRo`), honoring M4 CTRR invariants (spec §2.2).
    fn protect_ro_l3(&mut self, root: usize, ro_start: u64, ro_end: u64) -> bool {
        if ro_start == 0 || ro_end <= ro_start {
            return true;
        }
        let page = PAGE_SIZE_16K as u64;
        let start = ro_start & !(page - 1);
        let end = ro_end.next_multiple_of(page);
        let mut cur = start;
        while cur < end {
            let l1_desc = self.tables[root][l1_index_16k(cur)];
            if l1_desc & 0b11 != 0b11 {
                cur += page;
                continue;
            }
            let l2_pa = l1_desc & 0x0000_ffff_ffff_c000;
            let l2_idx = ((l2_pa - self.tables.as_ptr() as u64) / page) as usize;
            let l2_slot = l2_index_16k(cur);
            let l2_desc = self.tables[l2_idx][l2_slot];
            let l3_idx = match l2_desc & 0b11 {
                0b11 => {
                    let l3_pa = l2_desc & 0x0000_ffff_ffff_c000;
                    ((l3_pa - self.tables.as_ptr() as u64) / page) as usize
                }
                0b01 => {
                    let base_pa = l2_desc & 0x0000_ffff_fe00_0000;
                    let attrs = l2_desc & !0x0000_ffff_fe00_0000 & !0b11;
                    let Some(idx) = self.alloc() else { return false };
                    for i in 0..ENTRIES_PER_16K_TABLE {
                        self.tables[idx][i] = (base_pa + (i as u64) * page) | attrs | 0b11;
                    }
                    self.tables[l2_idx][l2_slot] = self.table_pa(idx) | 0b11;
                    idx
                }
                _ => {
                    cur += page;
                    continue;
                }
            };
            let l3_slot = ((cur >> 14) & 0x7ff) as usize;
            self.tables[l3_idx][l3_slot] = (cur & 0x0000_ffff_ffff_c000) | PteFlags::KernelRo.attrs() | 0b11;
            cur += page;
        }
        true
    }
}

/// Reads hardware `ID_AA64MMFR0_EL1.PARange` and returns supported PA width in bits (`42` on M1–M4).
pub fn hw_pa_bits() -> u8 {
    let mmfr0: u64;
    // SAFETY: read-only feature ID register.
    unsafe { asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack, preserves_flags)) };
    parange_to_bits(mmfr0)
}

/// Saved EL2 Stage-1 identity MMU registers configured by the boot CPU and reused by all secondary CPUs.
#[derive(Clone, Copy, Debug)]
pub struct El2MmuConfig {
    pub mair: u64,
    pub tcr: u64,
    pub ttbr0: u64,
    pub sctlr: u64,
}

/// Enables EL2 Stage-1 identity translation (`E2H=1` VHE layout, 16 KiB granule, 47-bit VA) so
/// EL2 executes with caches enabled while VA == PA across all DRAM and Apple MMIO ranges.
pub fn enable_el2_stage1_identity(
    pool: &mut El2S1Pool,
    dram: &[DtbMemRegion],
    mmio: &[DtbMemRegion],
) -> Option<El2MmuConfig> {
    let root = pool.alloc()?;
    // Map MMIO windows as Device-nGnRnE (non-executable), then DRAM as Normal WB RWX.
    for &r in mmio {
        if !pool.map_32m_range(root, r.base, r.size, PteFlags::DeviceMmio, false) {
            return None;
        }
    }
    for &r in dram {
        if !pool.map_32m_range(root, r.base, r.size, PteFlags::KernelRw, true) {
            return None;
        }
        // Also map a Normal-NC alias at `pa | EL2_NC_ALIAS` for coherent DART/UAT/XNU_IOMMU access.
        if !pool.map_32m_aliased(root, r.base | EL2_NC_ALIAS, r.base, r.size, PteFlags::NormalNcDma, false) {
            return None;
        }
    }
    // Honor Apple CTRR hardware read-only text bounds & L2 block-crossing restriction (§2.2, §9.6.8).
    let (ctrr_lo, ctrr_hi): (u64, u64);
    // SAFETY: CTRR_LOWER_EL1 / CTRR_UPPER_EL1 are readable at EL2 on Apple Silicon.
    unsafe {
        asm!(
            "mrs {lo}, S3_0_C11_C0_0",
            "mrs {hi}, S3_0_C11_C0_1",
            lo = out(reg) ctrr_lo,
            hi = out(reg) ctrr_hi,
            options(nomem, nostack, preserves_flags),
        );
    }
    if let Some(first) = dram.first() {
        let base_32m = first.base & !(BLOCK_SIZE_32M - 1);
        for off in [0u64, BLOCK_SIZE_32M] {
            let _ = pool.split_32m_to_l3(root, base_32m + off);
            let _ = pool.split_32m_to_l3(root, (base_32m + off) | EL2_NC_ALIAS);
        }
    }
    if ctrr_lo != 0 && ctrr_hi >= ctrr_lo {
        let _ = pool.protect_ro_l3(root, ctrr_lo, ctrr_hi.saturating_add(0x4000));
    }
    let root_pa = pool.table_pa(root);
    let parange: u64;
    // SAFETY: read-only ID register.
    unsafe { asm!("mrs {}, id_aa64mmfr0_el1", out(reg) parange, options(nomem, nostack, preserves_flags)) };
    let ips = (parange & 0x7) << 32;
    // VHE (E2H=1) TCR_EL2 layout: T0SZ=17 (47-bit VA), IRGN0=WBWA, ORGN0=WBWA, SH0=IS, TG0=16K, EPD1=1.
    let tcr_el2: u64 = ips | (1u64 << 23) | (0b10u64 << 14) | (0b11u64 << 12) | (0b01u64 << 10) | (0b01u64 << 8) | 17u64;
    // SCTLR_EL2: M=1, C=1, I=1, plus ARMv8/v9 RES1 bits (SPAN, EOS, EIS, TSCXT, nTWE, nTWI).
    let sctlr_el2: u64 = 0x30c5_0838 | (1 << 0) | (1 << 2) | (1 << 12);
    // SAFETY: identity map covers the executing code, stack, and MMIO; TLBs invalidated before M=1.
    unsafe {
        asm!(
            "msr mair_el2, {mair}",
            "msr tcr_el2, {tcr}",
            "msr ttbr0_el2, {ttbr}",
            "isb",
            "tlbi alle2",
            "dsb sy",
            "isb",
            "msr sctlr_el2, {sctlr}",
            "isb",
            mair = in(reg) MAIR_EL1_VALUE,
            tcr = in(reg) tcr_el2,
            ttbr = in(reg) root_pa,
            sctlr = in(reg) sctlr_el2,
            options(nostack),
        );
    }
    Some(El2MmuConfig { mair: MAIR_EL1_VALUE, tcr: tcr_el2, ttbr0: root_pa, sctlr: sctlr_el2 })
}

/// Builds identity-mapped Stage-2 tables covering `dram` and `mmio` with Normal-WB (`0b1111`)
/// pass-through attributes so guest Stage-1 selects Device vs Normal-NC vs Normal-WB cleanly
/// (per docs/hw-specs/apple-m4-el2-gxf-sptm.md §2.5), unmapping `shielded_ram` and setting
/// `S2Perm::None` on `shielded_mmio`, then loads `VTCR_EL2` and `VTTBR_EL2`.
pub fn init_stage2(
    pool: &mut StaticS2Pool,
    dram: &[DtbMemRegion],
    mmio: &[DtbMemRegion],
    shielded_ram: &[DtbMemRegion],
    shielded_mmio: &[DtbMemRegion],
) -> Result<Stage2Tables, S2Error> {
    pool.reset();
    let pa_bits = hw_pa_bits().clamp(40, 44);
    let ipa_bits = pa_bits; // 42-bit on M4 (covers DRAM >= 0x100_0000_0000)
    let vtcr = vtcr_el2_16k(ipa_bits, pa_bits)?;
    let s2 = Stage2Tables::new(pool, ipa_bits)?;

    for &r in mmio {
        // MemAttr = 0b1111 (NormalWb) acts as Stage-2 attribute pass-through for guest Stage-1 Device/NC!
        s2.identity_map_32m(pool, r.base, r.size, S2MemAttr::NormalWb, S2Perm::ReadWrite, false)?;
    }
    for &r in dram {
        s2.identity_map_32m(pool, r.base, r.size, S2MemAttr::NormalWb, S2Perm::ReadWrite, true)?;
    }
    // Apple Silicon CPU MMUs forbid 32 MiB Stage-2 L2 block descriptors that straddle a CTRR
    // boundary (raising `ESR_EL2` `DFSC = 0x02` when guests read low firmware carveouts like
    // `sio.segment-ranges`, spec §9.6.8). Split the low 64 MiB DRAM window and any L2 block
    // overlapping `[CTRR_LOWER_EL1, CTRR_UPPER_EL1]` into 16 KiB L3 pages.
    let (ctrr_lo, ctrr_hi): (u64, u64);
    // SAFETY: CTRR_LOWER_EL1 / CTRR_UPPER_EL1 are readable at EL2 on Apple Silicon.
    unsafe {
        asm!(
            "mrs {lo}, S3_0_C11_C0_0",
            "mrs {hi}, S3_0_C11_C0_1",
            lo = out(reg) ctrr_lo,
            hi = out(reg) ctrr_hi,
            options(nomem, nostack, preserves_flags),
        );
    }
    if let Some(first) = dram.first() {
        let base_32m = first.base & !(BLOCK_SIZE_32M - 1);
        for off in [0u64, BLOCK_SIZE_32M] {
            let _ = s2.split_block_to_pages(pool, base_32m + off);
        }
    }
    if ctrr_lo != 0 && ctrr_hi >= ctrr_lo {
        let mut blk = ctrr_lo & !(BLOCK_SIZE_32M - 1);
        let end_blk = ctrr_hi.saturating_add(0x4000).next_multiple_of(BLOCK_SIZE_32M);
        while blk < end_blk {
            let _ = s2.split_block_to_pages(pool, blk);
            blk = blk.saturating_add(BLOCK_SIZE_32M);
        }
    }
    for &r in shielded_ram {
        s2.unmap_range(pool, r.base, r.size)?;
    }
    for &r in shielded_mmio {
        s2.set_range_perm(pool, r.base, r.size, S2Perm::None)?;
    }

    let vttbr = s2.root_pa(pool);
    // SAFETY: Stage-2 tables are complete and aligned in StaticS2Pool; flushed before enabling VM.
    unsafe {
        asm!(
            "dsb ishst",
            "msr vtcr_el2, {vtcr}",
            "msr vttbr_el2, {vttbr}",
            "isb",
            "tlbi alle1is",
            "tlbi vmalls12e1is",
            "dsb ish",
            "isb",
            vtcr = in(reg) vtcr,
            vttbr = in(reg) vttbr,
            options(nostack),
        );
    }
    Ok(s2)
}

/// Invalidates Stage-2 TLB entries for `[ipa, ipa + len)` across the Inner Shareable domain.
pub fn tlbi_stage2_range(ipa: u64, len: u64) {
    let start = ipa & !(PAGE_SIZE_16K as u64 - 1);
    let end = ipa.saturating_add(len).next_multiple_of(PAGE_SIZE_16K as u64);
    // SAFETY: inner-shareable Stage-2 IPA TLBI after table update.
    unsafe {
        asm!("dsb ishst", options(nostack, preserves_flags));
        let mut cur = start;
        while cur < end {
            let arg = cur >> 12;
            asm!("tlbi ipas2e1is, {}", in(reg) arg, options(nostack, preserves_flags));
            cur += PAGE_SIZE_16K as u64;
        }
        asm!("dsb ish", "tlbi vmalle1is", "dsb ish", "isb", options(nostack, preserves_flags));
    }
}

/// Programs `HCR_EL2` per docs/hw-specs/apple-m4-el2-gxf-sptm.md §2.3:
/// `API[41] | APK[40] | TEA[37] | E2H[34] | RW[31] | TIDCP[20] | AMO[5] | FMO[3] | VM[0]`.
/// Leaves `IMO[4] = 0` so external hardware IRQs route directly to the EL1 guest at zero latency.
pub fn enable_hcr_guest_vm(trap_wfi: bool, intercept_fiq: bool) {
    let mut hcr: u64 = (1 << 41) // API
        | (1 << 40)              // APK
        | (1 << 37)              // TEA (route external aborts to EL2)
        | (1 << 34)              // E2H (VHE, RES1 on M4)
        | (1 << 31)              // RW (AArch64 EL1)
        | (1 << 20)              // TIDCP (trap locked Apple IMPDEF S3_*_C15_* sysregs cleanly!)
        | (1 << 5)               // AMO (route SErrors to EL2)
        | (1 << 0);              // VM (enable Stage-2 translation)
    if trap_wfi {
        hcr |= 1 << 13;          // TWI
    }
    if intercept_fiq {
        hcr |= 1 << 3;           // FMO (route physical FIQ to EL2; inject virtual FIQ via VF[6])
    }
    // SAFETY: configures EL2 guest virtualization controls prior to eret.
    unsafe {
        asm!("msr hcr_el2, {}", "isb", in(reg) hcr, options(nostack));
    }
}
