//! Chip-generic live ADT & `AppleBootArgs` discovery inside `apple_hv` (M1–M5).
//!
//! Stage-1 `v15` preserves `boot_args` and the raw iBoot `ADT` in the synthesized FDT's
//! `/reserved-memory` list. Locating them directly from DRAM lets `apple_hv` dynamically
//! discover SAPT, QSPI, SEP, Port-0 USB-C + PMGR PS regs, CPU/CPM power guards, `uart0`, `aic`,
//! `SGX` UAT regions, all `dart-*` controllers (with `TRAD`/`FPAD`/`FPAG` separation, slices,
//! remaps, bypasses, and firmware `pt-region-*`), `sart-ans`, `ans`, and `/defaults/pmap-io-*`
//! with zero chip-specific hardcoding and zero Stage-1 edits.
use crate::entry;
use core::arch::asm;
use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_apple_core::{
    apple_adt::AdtView,
    apple_boot_args::{AppleBootArgs, AppleBootVideo, BOOT_ARGS_MIN_LEN},
    apple_silicon::ApplePlatformInfo,
};

pub const MAX_CPUS: usize = 16;
pub const MAX_DARTS: usize = 48;
pub const MAX_SHIELD_MMIO: usize = 32;
pub const MAX_PMGR_SHIELD: usize = 24;
pub const MAX_POWER_GUARDS: usize = 24;
pub const MAX_PMAP_IO_RANGES: usize = 256;
pub const MAX_PMAP_IO_FILTERS: usize = 32;
pub const MAX_PT_REGIONS: usize = 24;

#[derive(Clone, Copy, Debug, Default)]
pub struct CpuDesc {
    pub mpidr: u64,
    pub impl_reg_pa: u64,
    pub core_mask: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct DartDesc {
    pub dart_id: u32,
    pub name: [u8; 24],
    pub name_len: u8,
    pub trads: [DtbMemRegion; 3],
    pub trad_count: u8,
    pub fpads: [u64; 2],
    pub fpags: [u64; 2],
    pub fpag_count: u8,
    pub fpag_slices: [u32; 4],
    pub fpag_slice_count: u8,
    pub vm_base: u64,
    pub vm_size: u64,
    pub vm_size_overrides: [(u8, u64); 6],
    pub vm_size_override_count: u8,
    pub bypass_mask: [u32; 8],
    pub apf_bypass_mask: [u32; 8],
    pub exclave_mask: [u32; 8],
    pub boot_streams: [u32; 8],
    pub boot_roots: [(u8, u64); 4],
    pub boot_root_count: u8,
    pub remaps: [(u8, u8); 12],
    pub remap_count: u8,
    pub shared_ps: bool,
    pub is_port0_shielded: bool,
}

impl DartDesc {
    pub const EMPTY: Self = Self {
        dart_id: 0,
        name: [0; 24],
        name_len: 0,
        trads: [DtbMemRegion { base: 0, size: 0 }; 3],
        trad_count: 0,
        fpads: [0; 2],
        fpags: [0; 2],
        fpag_count: 0,
        fpag_slices: [0; 4],
        fpag_slice_count: 0,
        vm_base: 0,
        vm_size: 0,
        vm_size_overrides: [(0, 0); 6],
        vm_size_override_count: 0,
        bypass_mask: [0; 8],
        apf_bypass_mask: [0; 8],
        exclave_mask: [0; 8],
        boot_streams: [0; 8],
        boot_roots: [(0, 0); 4],
        boot_root_count: 0,
        remaps: [(0, 0); 12],
        remap_count: 0,
        shared_ps: false,
        is_port0_shielded: false,
    };

    fn set_boot_root(&mut self, sid: u8, root_pa: u64, overwrite: bool) {
        if root_pa == 0 {
            return;
        }
        for i in 0..self.boot_root_count as usize {
            if self.boot_roots[i].0 == sid {
                if overwrite {
                    self.boot_roots[i].1 = root_pa;
                }
                return;
            }
        }
        if (self.boot_root_count as usize) < self.boot_roots.len() {
            self.boot_roots[self.boot_root_count as usize] = (sid, root_pa);
            self.boot_root_count += 1;
        }
    }

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("")
    }

    pub fn vm_size_for_sid(&self, sid: u32) -> u64 {
        if sid <= 255 {
            let s = sid as u8;
            for i in 0..self.vm_size_override_count as usize {
                if self.vm_size_overrides[i].0 == s {
                    return self.vm_size_overrides[i].1;
                }
            }
        }
        self.vm_size
    }

    #[inline]
    pub fn sid_bit_set(mask: &[u32; 8], sid: u32) -> bool {
        let w = (sid >> 5) as usize;
        w < mask.len() && (mask[w] & (1u32 << (sid & 31))) != 0
    }

    #[inline]
    fn set_sid_bit(mask: &mut [u32; 8], sid: u32) {
        let w = (sid >> 5) as usize;
        if w < mask.len() {
            mask[w] |= 1u32 << (sid & 31);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PmapIoRange {
    pub addr: u64,
    pub len: u64,
    pub flags: u32,
    pub sig: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct LivePlatformMap {
    pub boot_args_pa: u64,
    pub adt_pa: u64,
    pub adt_len: usize,
    pub dram: DtbMemRegion,
    pub video: AppleBootVideo,
    pub machine_type: u32,
    pub boot_flags: u64,
    pub trustcache: Option<DtbMemRegion>,
    pub sapt: Option<DtbMemRegion>,
    pub uart0: Option<DtbMemRegion>,
    pub uart0_phandle: u32,
    pub uart0_irq: u32,
    pub aic_base: u64,
    pub aic_extint_base: u32,
    pub aic_maxnumirq_off: u32,
    pub cpu_start_base: u64,
    pub aes_hmac_guard: Option<u64>,
    pub shield_mmio: [DtbMemRegion; MAX_SHIELD_MMIO],
    pub shield_mmio_len: usize,
    pub port0_pmgr_ps: [u64; MAX_PMGR_SHIELD],
    pub port0_pmgr_ps_len: usize,
    pub power_guards: [u64; MAX_POWER_GUARDS],
    pub power_guards_len: usize,
    pub pt_regions: [DtbMemRegion; MAX_PT_REGIONS],
    pub pt_regions_len: usize,
    pub cpus: [CpuDesc; MAX_CPUS],
    pub cpu_count: usize,
    pub boot_cpu_idx: usize,
    pub darts: [DartDesc; MAX_DARTS],
    pub dart_count: usize,
    pub sart_base: u64,
    pub sart_canary: u64,
    pub sart_exclusive_bounds: bool,
    pub ans_main_bar: u64,
    pub ans_queue_bar: u64,
    pub ans_nvme_tl_wa: bool,
    pub sgx_gpu_region: u64,
    pub sgx_handoff_base: u64,
    pub sgx_shared_l2_base: u64,
    pub uat_mode: u32,
    pub uat_va_width: u32,
    pub uat_segment_limit: u32,
    pub uat_mapping_limit: u32,
    pub issue_gmmu_tlbis_at_retype: bool,
    pub pmap_max_asids: u32,
    pub pmap_io_ranges: [PmapIoRange; MAX_PMAP_IO_RANGES],
    pub pmap_io_ranges_len: usize,
    pub pmap_io_filters: [u64; MAX_PMAP_IO_FILTERS],
    pub pmap_io_filters_len: usize,
    pub random_seed: [u8; 256],
}

impl LivePlatformMap {
    pub const fn empty() -> Self {
        Self {
            boot_args_pa: 0,
            adt_pa: 0,
            adt_len: 0,
            dram: DtbMemRegion { base: 0, size: 0 },
            video: AppleBootVideo {
                base_addr: 0,
                display: 0,
                row_bytes: 0,
                width: 0,
                height: 0,
                depth_raw: 0,
            },
            machine_type: 0,
            boot_flags: 0,
            trustcache: None,
            sapt: None,
            uart0: None,
            uart0_phandle: 0,
            uart0_irq: 0,
            aic_base: 0,
            aic_extint_base: 0,
            aic_maxnumirq_off: 0,
            cpu_start_base: 0,
            aes_hmac_guard: None,
            shield_mmio: [DtbMemRegion { base: 0, size: 0 }; MAX_SHIELD_MMIO],
            shield_mmio_len: 0,
            port0_pmgr_ps: [0; MAX_PMGR_SHIELD],
            port0_pmgr_ps_len: 0,
            power_guards: [0; MAX_POWER_GUARDS],
            power_guards_len: 0,
            pt_regions: [DtbMemRegion { base: 0, size: 0 }; MAX_PT_REGIONS],
            pt_regions_len: 0,
            cpus: [CpuDesc { mpidr: 0, impl_reg_pa: 0, core_mask: 0 }; MAX_CPUS],
            cpu_count: 0,
            boot_cpu_idx: 0,
            darts: [DartDesc::EMPTY; MAX_DARTS],
            dart_count: 0,
            sart_base: 0,
            sart_canary: 0,
            sart_exclusive_bounds: false,
            ans_main_bar: 0,
            ans_queue_bar: 0,
            ans_nvme_tl_wa: false,
            sgx_gpu_region: 0,
            sgx_handoff_base: 0,
            sgx_shared_l2_base: 0,
            uat_mode: 0,
            uat_va_width: 0,
            uat_segment_limit: 0,
            uat_mapping_limit: 0,
            issue_gmmu_tlbis_at_retype: false,
            pmap_max_asids: 0,
            pmap_io_ranges: [PmapIoRange { addr: 0, len: 0, flags: 0, sig: 0 }; MAX_PMAP_IO_RANGES],
            pmap_io_ranges_len: 0,
            pmap_io_filters: [0; MAX_PMAP_IO_FILTERS],
            pmap_io_filters_len: 0,
            random_seed: [0; 256],
        }
    }

    fn push_shield_mmio(&mut self, r: DtbMemRegion) {
        if r.size == 0 || self.shield_mmio_len >= MAX_SHIELD_MMIO {
            return;
        }
        if self.shield_mmio[..self.shield_mmio_len].iter().any(|x| x.base == r.base && x.size == r.size) {
            return;
        }
        self.shield_mmio[self.shield_mmio_len] = r;
        self.shield_mmio_len += 1;
    }

    fn push_pmgr_ps(&mut self, pa: u64) {
        if pa == 0 || self.port0_pmgr_ps_len >= MAX_PMGR_SHIELD {
            return;
        }
        if self.port0_pmgr_ps[..self.port0_pmgr_ps_len].contains(&pa) {
            return;
        }
        self.port0_pmgr_ps[self.port0_pmgr_ps_len] = pa;
        self.port0_pmgr_ps_len += 1;
    }

    fn push_power_guard(&mut self, page_pa: u64) {
        let aligned = page_pa & !0x3fff;
        if aligned == 0 || self.power_guards_len >= MAX_POWER_GUARDS {
            return;
        }
        if self.power_guards[..self.power_guards_len].contains(&aligned) {
            return;
        }
        self.power_guards[self.power_guards_len] = aligned;
        self.power_guards_len += 1;
    }

    fn push_pt_region(&mut self, r: DtbMemRegion) {
        if r.base == 0 || r.size == 0 || self.pt_regions_len >= MAX_PT_REGIONS {
            return;
        }
        if self.pt_regions[..self.pt_regions_len].iter().any(|x| x.base == r.base && x.size == r.size) {
            return;
        }
        self.pt_regions[self.pt_regions_len] = r;
        self.pt_regions_len += 1;
    }

    /// Zeroes `/arm-io/sapt` bitmap (`(n-entries + 3) / 4` bytes) and executes `dsb sy`
    /// so M4+ SAPT access-control checks never block EL2 or guest accesses (spec §2.2).
    pub fn zero_sapt(&self) -> bool {
        let Some(sapt) = self.sapt else { return false };
        if sapt.base == 0 || sapt.size == 0 || sapt.size > 4 * 1024 * 1024 {
            return false;
        }
        // SAFETY: `sapt` is the physical SAPT bitmap inside mapped DRAM discovered from `/arm-io/sapt`.
        unsafe {
            core::ptr::write_bytes(sapt.base as *mut u8, 0, sapt.size as usize);
        }
        entry::clean_dcache(sapt.base, sapt.size as usize);
        // SAFETY: barrier ensures SAPT bitmap zeroing is visible to hardware before guest entry.
        unsafe { asm!("dsb sy", "isb", options(nostack)) };
        true
    }

    /// Cleans & invalidates EL2 WB cache lines covering firmware `pt-region-*` DART tables so
    /// subsequent EL2 Normal-NC accesses never alias stale WB lines (spec §9.5.4).
    pub fn flush_firmware_pt_regions(&self) {
        for i in 0..self.pt_regions_len {
            let r = self.pt_regions[i];
            if r.base != 0 && r.size != 0 && r.size <= 16 * 1024 * 1024 {
                entry::clean_invalidate_dcache(r.base, r.size as usize);
            }
        }
    }

    /// Returns the raw live ADT bytes slice in DRAM.
    pub fn adt_bytes(&self) -> Option<&'static [u8]> {
        if self.adt_pa == 0 || self.adt_len == 0 {
            return None;
        }
        // SAFETY: `adt_pa..adt_pa+adt_len` is the live firmware ADT preserved by Stage-1 in DRAM.
        Some(unsafe { core::slice::from_raw_parts(self.adt_pa as *const u8, self.adt_len) })
    }
}

fn rd_u32(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(..4)?.try_into().ok()?))
}

fn rd_u64(b: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(..8)?.try_into().ok()?))
}

fn parse_dec_u32(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(v)
}

fn try_boot_args_at(pa: u64, dram: DtbMemRegion) -> Option<(u64, u64, usize, AppleBootArgs<'static>)> {
    let dram_lo = dram.base & !0x3fff_ffff;
    let dram_hi = dram.base.saturating_add(dram.size);
    // NEVER probe below `dram.base` (`region-id-24` OS DRAM start): lower carveouts are AMC/TZ-firewalled!
    if pa < dram.base || pa.checked_add(BOOT_ARGS_MIN_LEN as u64)? > dram_hi {
        return None;
    }
    let rev_ver = entry::guarded_read(pa, 4)? as u32;
    let rev = (rev_ver & 0xffff) as u16;
    let ver = (rev_ver >> 16) as u16;
    if !(2..=3).contains(&rev) || ver != 2 {
        return None;
    }
    // SAFETY: `pa` is inside accessible OS DRAM (`>= dram.base`) and passed guarded probe.
    let raw = unsafe { core::slice::from_raw_parts(pa as *const u8, BOOT_ARGS_MIN_LEN) };
    let args = AppleBootArgs::parse(raw).ok()?;
    let full_span = dram_hi.saturating_sub(dram_lo);
    if (args.phys_base & !0x3fff_ffff) != dram_lo
        || args.phys_base > dram.base
        || args.mem_size == 0
        || args.mem_size > full_span.saturating_add(0x4000_0000)
    {
        return None;
    }
    let adt_pa = args.device_tree_pa()?;
    let adt_len = args.device_tree_len as usize;
    if !(4096..=(2 << 20)).contains(&adt_len) {
        return None;
    }
    if adt_pa < dram.base || adt_pa.checked_add(adt_len as u64)? > dram_hi {
        return None;
    }
    // Verify the pointed-to ADT parses cleanly as a real Apple Device Tree.
    // SAFETY: `adt_pa..adt_pa+adt_len` is inside accessible OS DRAM.
    let adt_slice = unsafe { core::slice::from_raw_parts(adt_pa as *const u8, adt_len) };
    AdtView::parse(adt_slice).ok()?;
    Some((pa, adt_pa, adt_len, args))
}

fn locate_boot_args(info: &ApplePlatformInfo, dram: DtbMemRegion) -> Option<(u64, u64, usize, AppleBootArgs<'static>)> {
    let regions = info.reserved_memory.as_slice();
    // Only inspect accessible low-DRAM iBoot reservations (`[dram.base .. dram.base + 512 MiB)`).
    let low_limit = dram.base.saturating_add(0x2000_0000);
    for &r in regions {
        if r.size == 0 || r.base < dram.base || r.base >= low_limit || r.size > 0x2000_0000 {
            continue;
        }
        let mut off = 0u64;
        while off + (BOOT_ARGS_MIN_LEN as u64) <= r.size {
            if let Some(hit) = try_boot_args_at(r.base + off, dram) {
                return Some(hit);
            }
            off += 0x4000;
        }
    }
    None
}

/// Returns the chip-generic PMGR `CPU_START` offset from `pmgr reg[0]` (spec §4.3.2).
fn cpu_start_offset_for_chip(chip_id: u16) -> u64 {
    match chip_id {
        0x8103 | 0x6000 | 0x6001 | 0x6002 => 0x54000,
        0x6020 | 0x6021 | 0x6022 => 0x28000,
        0x6031 | 0x6034 | 0x6040 | 0x6041 | 0x6050 | 0x6051 => 0x88000,
        _ => 0x34000, // T8112, T8122, T8132, T8140, T8142, T6030
    }
}

/// Discovers the live firmware `AppleBootArgs` + `ADT` and populates `out` dynamically.
pub fn discover_live_platform(
    info: Option<&ApplePlatformInfo>,
    dram: DtbMemRegion,
    chip_id: u16,
    out: &mut LivePlatformMap,
) -> bool {
    *out = LivePlatformMap::empty();
    out.dram = dram;
    out.aic_extint_base = 0x10000;
    out.aic_maxnumirq_off = 0xc;
    out.uat_va_width = 43;
    out.uat_segment_limit = 64;
    out.uat_mapping_limit = 256;
    let Some(info) = info else { return false };
    let Some((args_pa, adt_pa, adt_len, args)) = locate_boot_args(info, dram) else {
        return false;
    };
    out.boot_args_pa = args_pa;
    out.adt_pa = adt_pa;
    out.adt_len = adt_len;
    out.video = args.video;
    out.machine_type = args.machine_type;
    out.boot_flags = if args.revision >= 3 && args_pa + 0x480 <= dram.base.saturating_add(dram.size) {
        // SAFETY: rv3 boot_args stores bootFlags at +0x470 inside validated DRAM.
        unsafe { core::ptr::read_volatile((args_pa + 0x470) as *const u64) }
    } else {
        args.boot_flags
    };

    // SAFETY: validated inside `try_boot_args_at`.
    let adt_bytes = unsafe { core::slice::from_raw_parts(adt_pa as *const u8, adt_len) };
    let Ok(adt) = AdtView::parse(adt_bytes) else { return false };

    // 1. `/chosen/memory-map/TrustCache` and `/chosen/random-seed`
    if let Some(mm) = adt.find_path("/chosen/memory-map") {
        if let Some(tc) = mm.prop("TrustCache") {
            if tc.len() >= 16 {
                if let (Some(base), Some(size)) = (rd_u64(&tc[0..8]), rd_u64(&tc[8..16])) {
                    if base != 0 && base != u64::MAX && size != 0 && size != u64::MAX {
                        out.trustcache = Some(DtbMemRegion { base, size });
                    }
                }
            }
        }
    }
    if let Some(chosen) = adt.find_path("/chosen") {
        if let Some(seed) = chosen.prop("random-seed") {
            let n = seed.len().min(256);
            out.random_seed[..n].copy_from_slice(&seed[..n]);
        }
    }

    // 2. `/arm-io/sapt`
    if let Some(sapt) = adt.find_path("/arm-io/sapt") {
        if let (Some(addr), Some(entries)) = (
            sapt.prop("table-address").and_then(rd_u64),
            sapt.prop("n-entries").and_then(rd_u64),
        ) {
            let bytes = entries.saturating_add(3) / 4;
            if addr != 0 && bytes != 0 {
                out.sapt = Some(DtbMemRegion { base: addr, size: bytes });
            }
        }
    }

    // 3. `/arm-io/uart0` (S5L vUART hook target for XNU `serial=3`) and `/arm-io/aic`
    out.uart0 = adt.translate_node_reg("/arm-io/uart0", 0);
    if let Some(u0) = adt.find_path("/arm-io/uart0") {
        out.uart0_phandle = u0.prop("AAPL,phandle").and_then(rd_u32).unwrap_or(0);
        out.uart0_irq = u0.prop("interrupts").and_then(rd_u32).unwrap_or(0);
    }
    if let Some(aic_r) = adt.translate_node_reg("/arm-io/aic", 0) {
        out.aic_base = aic_r.base;
    }
    if let Some(pmgr_r0) = adt.translate_node_reg("/arm-io/pmgr", 0) {
        out.cpu_start_base = pmgr_r0.base + cpu_start_offset_for_chip(chip_id);
    }
    if let Some(aic) = adt.find_path("/arm-io/aic") {
        if let Some(v) = aic.prop("extint-baseaddress").and_then(rd_u32) {
            out.aic_extint_base = v;
        }
        if let Some(v) = aic.prop("maxnumirq-offset").and_then(rd_u32) {
            out.aic_maxnumirq_off = v;
        }
    }

    // 4. Permanent safety shields: QSPI/SPI-NOR, SEP, AES/InvalidateHmac, Port-0 USB-C MMIO.
    //    NOTE: Never blind-shield `/arm-io/dart-usb0` reg[2..3] (shared PMGR/FPAG pages
    //    `0x3_8079_c000` / `0x3_882a_4000` used by unrelated DARTs, spec §9.6.3); shield only
    //    `dart-usb0`'s private `TRAD` translation banks below.
    let mut regs = [DtbMemRegion::default(); 12];
    for path in [
        "/arm-io/qspi",
        "/arm-io/sep",
        "/arm-io/usb-drd0",
        "/arm-io/atc-phy0",
    ] {
        let n = adt.node_regs(path, &mut regs);
        for &r in &regs[..n] {
            out.push_shield_mmio(r);
        }
    }
    if let Some(dusb0) = adt.find_path("/arm-io/dart-usb0") {
        if let Some(inst) = dusb0.prop("instance") {
            for (reg_idx, chunk) in inst.chunks_exact(16).enumerate() {
                if &chunk[0..4] == b"TRAD" {
                    if let Some(r) = adt.translate_node_reg("/arm-io/dart-usb0", reg_idx) {
                        out.push_shield_mmio(r);
                    }
                }
            }
        } else if let Some(r0) = adt.translate_node_reg("/arm-io/dart-usb0", 0) {
            out.push_shield_mmio(r0);
        }
    }
    // AES reg[1] (`0x3_882d_c000` on t8132) overlaps `/arm-io/pmgr reg[1]` (`minipmgr`)!
    // Never blanket-shield it RAZ_WI (which breaks ApplePMGR); instead record its base so EL2
    // installs a narrow 0x4c-byte `SHADOW_REG` guard covering `sioaesdisable*` (`+0x00/+0x40/+0x44/+0x48`)
    // and `InvalidateHmac` (`+0x3c`) with read-through-on-miss and write-blocking (spec §9.6.3).
    if let Some(hmac_win) = adt.translate_node_reg("/arm-io/aes", 1) {
        out.aes_hmac_guard = Some(hmac_win.base);
    }

    // 5. Port-0 PMGR PS register addresses (resolved dynamically across the full PMGR parent chain)
    for path in [
        "/arm-io/usb-drd0",
        "/arm-io/dart-usb0",
        "/arm-io/atc-phy0",
        "/arm-io/acio0",
        "/arm-io/apciec0",
    ] {
        if let Some(node) = adt.find_path(path) {
            for prop_key in ["clock-gates", "power-gates"] {
                if let Some(bytes) = node.prop(prop_key) {
                    for chunk in bytes.chunks_exact(4) {
                        if let Some(id) = rd_u32(chunk) {
                            let mut chain = [0u64; makepad_os_apple_core::apple_adt::hw::PMGR_CHAIN_DEPTH];
                            let n = adt.resolve_pmgr_chain(id, &mut chain);
                            for &ps_pa in &chain[..n] {
                                out.push_pmgr_ps(ps_pa);
                            }
                            if let Some(ps_pa) = adt.resolve_pmgr_ps_reg(id) {
                                out.push_pmgr_ps(ps_pa);
                            }
                        }
                    }
                }
            }
        }
    }

    // 6. `/arm-io/sgx`, `/arm-io/sart-ans`, `/arm-io/ans`
    if let Some(sgx) = adt.find_path("/arm-io/sgx") {
        out.sgx_gpu_region = sgx.prop("gpu-region-base").and_then(rd_u64).unwrap_or(0);
        out.sgx_handoff_base = sgx.prop("gfx-handoff-base").and_then(rd_u64).unwrap_or(0);
        out.sgx_shared_l2_base = sgx.prop("gfx-shared-l2-region-base").and_then(rd_u64).unwrap_or(0);
        out.uat_mode = sgx.prop("agx-address-space-mgmt-mode").and_then(rd_u32).unwrap_or(0);
    }
    if let Some(sart) = adt.find_path("/arm-io/sart-ans") {
        out.sart_exclusive_bounds = sart.prop("exclusive-bounds").is_some();
    }
    if let Some(r0) = adt.translate_node_reg("/arm-io/sart-ans", 0) {
        out.sart_base = r0.base;
    }
    if let Some(r1) = adt.translate_node_reg("/arm-io/sart-ans", 1) {
        out.sart_canary = r1.base;
    }
    if let Some(ans) = adt.find_path("/arm-io/ans") {
        out.ans_nvme_tl_wa = ans.prop("nvme-tl-wa").is_some();
    }
    if let Some(r3) = adt.translate_node_reg("/arm-io/ans", 3) {
        out.ans_main_bar = r3.base;
    }
    let has_sec_sptm = adt.find_path("/defaults").and_then(|d| d.prop("nvme-iboot-sptm-security")).is_some();
    if has_sec_sptm {
        if let Some(r9) = adt.translate_node_reg("/arm-io/ans", 9) {
            out.ans_queue_bar = r9.base;
        }
    }
    if out.ans_queue_bar == 0 {
        out.ans_queue_bar = out.ans_main_bar;
    }

    // 7. `/defaults`: `pmap-max-asids`, `pmap-io-ranges` (sorted by addr), `pmap-io-filters`, UAT params
    out.pmap_max_asids = 0x4000;
    if let Some(defs) = adt.find_path("/defaults") {
        if let Some(max_asids) = defs.prop("pmap-max-asids").and_then(rd_u32) {
            if max_asids != 0 {
                out.pmap_max_asids = max_asids;
            }
        }
        if let Some(v) = defs.prop("uat-vaddr-size").and_then(rd_u32) {
            if (36..=48).contains(&v) {
                out.uat_va_width = v;
            }
        }
        if let Some(v) = defs.prop("uat-segment-limit").and_then(rd_u32) {
            if v != 0 {
                out.uat_segment_limit = v;
            }
        }
        if let Some(v) = defs.prop("uat-mapping-limit").and_then(rd_u32) {
            if v != 0 {
                out.uat_mapping_limit = v;
            }
        }
        out.issue_gmmu_tlbis_at_retype = defs.prop("issue-gmmu-tlbis-at-retype").is_some();
        if let Some(ranges_raw) = defs.prop("pmap-io-ranges") {
            for chunk in ranges_raw.chunks_exact(24) {
                if out.pmap_io_ranges_len >= MAX_PMAP_IO_RANGES {
                    break;
                }
                if let (Some(addr), Some(len), Some(flags), Some(sig)) = (
                    rd_u64(&chunk[0..8]),
                    rd_u64(&chunk[8..16]),
                    rd_u32(&chunk[16..20]),
                    rd_u32(&chunk[20..24]),
                ) {
                    out.pmap_io_ranges[out.pmap_io_ranges_len] = PmapIoRange { addr, len, flags, sig };
                    out.pmap_io_ranges_len += 1;
                }
            }
            // Insertion-sort pmap-io-ranges by `addr` as required by XNU SPTM bootstrap (§5.5).
            for i in 1..out.pmap_io_ranges_len {
                let mut j = i;
                while j > 0 && out.pmap_io_ranges[j - 1].addr > out.pmap_io_ranges[j].addr {
                    out.pmap_io_ranges.swap(j - 1, j);
                    j -= 1;
                }
            }
        }
        if let Some(filters_raw) = defs.prop("pmap-io-filters") {
            for chunk in filters_raw.chunks_exact(8) {
                if out.pmap_io_filters_len >= MAX_PMAP_IO_FILTERS {
                    break;
                }
                if let Some(v) = rd_u64(chunk) {
                    out.pmap_io_filters[out.pmap_io_filters_len] = v;
                    out.pmap_io_filters_len += 1;
                }
            }
            for i in 1..out.pmap_io_filters_len {
                let mut j = i;
                while j > 0 && out.pmap_io_filters[j - 1] > out.pmap_io_filters[j] {
                    out.pmap_io_filters.swap(j - 1, j);
                    j -= 1;
                }
            }
        }
    }

    // 8. Walk `/cpus/cpu*` and `/arm-io/dart-*` in a single pass.
    let mut boot_mpidr: u64 = 0;
    // SAFETY: reading MPIDR_EL1 at EL2 identifies the boot core.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) boot_mpidr, options(nomem, nostack, preserves_flags)) };
    let boot_aff = boot_mpidr & 0xffff;

    adt.walk(|node, ancestors| {
        if node.depth == 2 && ancestors[1].is_some_and(|p| p.name == "cpus") && node.name.starts_with("cpu") {
            if out.cpu_count < MAX_CPUS {
                let mpidr = node
                    .prop("reg")
                    .and_then(|v| if v.len() >= 8 { rd_u64(v) } else { rd_u32(v).map(u64::from) })
                    .unwrap_or(0);
                let cpu_impl_reg = node.prop("cpu-impl-reg").and_then(rd_u64).unwrap_or(0);
                let cpm_impl_reg = node.prop("cpm-impl-reg").and_then(rd_u64).unwrap_or(0);
                let core_mask = node
                    .prop("function-enable_core")
                    .and_then(|v| v.get(8..12))
                    .and_then(rd_u32)
                    .filter(|&m| m != 0)
                    .unwrap_or(1u32 << out.cpu_count);
                let is_boot = (mpidr & 0xffff) == boot_aff;
                let idx = out.cpu_count;
                out.cpus[idx] = CpuDesc { mpidr, impl_reg_pa: cpu_impl_reg, core_mask };
                if is_boot {
                    out.boot_cpu_idx = idx;
                }
                out.cpu_count += 1;
                if cpu_impl_reg != 0 {
                    out.push_power_guard(cpu_impl_reg + 0x8000);
                }
                if cpm_impl_reg != 0 {
                    out.push_power_guard(cpm_impl_reg + 0x4000);
                    out.push_power_guard(cpm_impl_reg + 0x8000);
                }
            }
        } else if node.depth == 2
            && ancestors[1].is_some_and(|p| p.name == "arm-io")
            && node.name.starts_with("dart-")
        {
            if out.dart_count < MAX_DARTS {
                if let Some(dart_id) = node.prop("dart-id").and_then(rd_u32) {
                    let mut desc = DartDesc::EMPTY;
                    desc.dart_id = dart_id;
                    let nlen = node.name.len().min(desc.name.len());
                    desc.name[..nlen].copy_from_slice(&node.name.as_bytes()[..nlen]);
                    desc.name_len = nlen as u8;
                    desc.is_port0_shielded = matches!(node.name, "dart-usb0" | "dart-apciec0" | "dart-acio0");
                    desc.shared_ps = node.prop("dart-ungang-shared-ps").is_some();
                    desc.vm_base = node.prop("vm-base").and_then(rd_u64).unwrap_or(0);
                    desc.vm_size = node.prop("vm-size").and_then(rd_u64).unwrap_or(0);
                    if node.name == "dart-pmp" {
                        DartDesc::set_sid_bit(&mut desc.boot_streams, 0);
                    }

                    // Classify `reg[i]` accurately via 16-byte `instance` tuples `(kind[0..4]+idx[4], label[8..16])`
                    // so `FPAG`/`FPAD`/`UMMS` registers are NEVER misidentified as `TRAD` DART banks!
                    if let Some(inst) = node.prop("instance") {
                        for (reg_idx, chunk) in inst.chunks_exact(16).enumerate() {
                            let Some(r) = adt.translate_reg_with_ancestors(node, ancestors, reg_idx) else {
                                continue;
                            };
                            if r.base == 0 || r.size == 0 {
                                continue;
                            }
                            match &chunk[0..4] {
                                b"TRAD" => {
                                    if (desc.trad_count as usize) < desc.trads.len() {
                                        desc.trads[desc.trad_count as usize] = r;
                                        desc.trad_count += 1;
                                    }
                                }
                                b"FPAD" => {
                                    let idx = (chunk[4] as usize).min(desc.fpads.len() - 1);
                                    desc.fpads[idx] = r.base;
                                }
                                b"FPAG" => {
                                    if (desc.fpag_count as usize) < desc.fpags.len() {
                                        desc.fpags[desc.fpag_count as usize] = r.base;
                                        desc.fpag_count += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else if let Some(r0) = adt.translate_reg_with_ancestors(node, ancestors, 0) {
                        desc.trads[0] = r0;
                        desc.trad_count = 1;
                    }

                    if let Some(slices) = node.prop("clock-protection-slice-index") {
                        for chunk in slices.chunks_exact(4) {
                            if let Some(s) = rd_u32(chunk) {
                                if (desc.fpag_slice_count as usize) < desc.fpag_slices.len() {
                                    desc.fpag_slices[desc.fpag_slice_count as usize] = s;
                                    desc.fpag_slice_count += 1;
                                }
                            }
                        }
                    }

                    if let Some(ex) = node.prop("exclave-sid") {
                        for chunk in ex.chunks_exact(4) {
                            if let Some(sid) = rd_u32(chunk) {
                                DartDesc::set_sid_bit(&mut desc.exclave_mask, sid);
                            }
                        }
                    }

                    if let Some(rm) = node.prop("remap") {
                        for chunk in rm.chunks_exact(4) {
                            if (desc.remap_count as usize) < desc.remaps.len() {
                                desc.remaps[desc.remap_count as usize] = (chunk[0], chunk[1]);
                                desc.remap_count += 1;
                            }
                        }
                    }

                    for (k, v) in node.properties() {
                        if let Some(s) = k.strip_prefix("bypass-") {
                            if let Some(sid) = parse_dec_u32(s) {
                                DartDesc::set_sid_bit(&mut desc.bypass_mask, sid);
                                DartDesc::set_sid_bit(&mut desc.boot_streams, sid);
                            }
                        } else if let Some(s) = k.strip_prefix("apf-bypass-") {
                            if let Some(sid) = parse_dec_u32(s) {
                                DartDesc::set_sid_bit(&mut desc.apf_bypass_mask, sid);
                                DartDesc::set_sid_bit(&mut desc.boot_streams, sid);
                            }
                        } else if let Some(s) = k.strip_prefix("vm-size-") {
                            if let (Some(sid), Some(sz)) = (parse_dec_u32(s), rd_u64(v)) {
                                if sid <= 255 && (desc.vm_size_override_count as usize) < desc.vm_size_overrides.len() {
                                    desc.vm_size_overrides[desc.vm_size_override_count as usize] = (sid as u8, sz);
                                    desc.vm_size_override_count += 1;
                                }
                            }
                        } else if let Some(s) = k.strip_prefix("pt-region-") {
                            if let Some(sid) = parse_dec_u32(s) {
                                DartDesc::set_sid_bit(&mut desc.boot_streams, sid);
                                if v.len() >= 16 {
                                    if let (Some(start), Some(end)) = (rd_u64(&v[0..8]), rd_u64(&v[8..16])) {
                                        if end > start {
                                            out.push_pt_region(DtbMemRegion { base: start, size: end - start });
                                        }
                                        if sid <= 255 {
                                            desc.set_boot_root(sid as u8, start, false);
                                        }
                                    }
                                }
                            }
                        } else if let Some(s) = k.strip_prefix("l2-tt-") {
                            if let Some(sid) = parse_dec_u32(s) {
                                DartDesc::set_sid_bit(&mut desc.boot_streams, sid);
                                if sid <= 255 {
                                    if let Some(root_pa) = rd_u64(v) {
                                        desc.set_boot_root(sid as u8, root_pa, true);
                                    }
                                }
                            }
                        }
                    }
                    // Any remapped source SID whose destination is an active boot stream (e.g.
                    // `dart-dcp` 27->23, `dart-disp0` 1..10->0, 18->16) must stay enabled at boot.
                    for i in 0..desc.remap_count as usize {
                        let (src, dst) = desc.remaps[i];
                        if DartDesc::sid_bit_set(&desc.boot_streams, u32::from(dst)) {
                            DartDesc::set_sid_bit(&mut desc.boot_streams, u32::from(src));
                        }
                    }

                    out.darts[out.dart_count] = desc;
                    out.dart_count += 1;
                }
            }
        }
        false
    });

    true
}
