//! Clean-room SPTM I/O Dispatch: Gen3 `t8110`/`t8132` DART (`dom=0, tbl=3/4`), SART (`tbl=5`),
//! ANS3 NVMe with hardware `WRITE-BLOCK` (`tbl=6`), and AGX UAT (`tbl=7`).
//!
//! Architectural reference: `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §§5.4.3–5.4.6, §6.2, §9.3, §9.5.4.
use crate::{
    adt_live::{DartDesc, LivePlatformMap, MAX_DARTS},
    entry::{self, GuestFrame},
    hv_log,
    mmu_el2::EL2_NC_ALIAS,
    watch::{self, TRAP_CTX},
};
use core::arch::asm;
use core::ptr::{read_volatile, write_volatile};
use makepad_os_apple_core::hv_wire::TraceRecord;
use makepad_os_apple_core::{
    apple_adt::AdtView,
    apple_silicon::PAGE_SIZE_16K,
    xnu_patch::nvme_ro,
};

const PAGE_16K: u64 = PAGE_SIZE_16K as u64;
const PA_MASK_16K: u64 = 0x0000_ffff_ffff_c000;
const DART_UNAVAIL_A: u64 = 0xabad_1dea;
const DART_UNAVAIL_B: u64 = 0xffff_ffff;

const UAT_MAGIC: u64 = 0x4b1d_0000_0000_0002;
const UAT_PERM_TABLE: [[u8; 4]; 4] = [
    [0x0, 0x2, 0x6, 0xa],
    [0x1, 0x4, 0x0, 0x0],
    [0x5, 0x0, 0x8, 0x0],
    [0x9, 0xd, 0x0, 0xc],
];

#[inline]
fn nc_rd64(pa: u64) -> u64 {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { read_volatile((pa | EL2_NC_ALIAS) as *const u64) }
}

#[inline]
fn nc_wr64(pa: u64, val: u64) {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { write_volatile((pa | EL2_NC_ALIAS) as *mut u64, val) }
}

#[inline]
fn nc_rd32(pa: u64) -> u32 {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { read_volatile((pa | EL2_NC_ALIAS) as *const u32) }
}

#[inline]
fn nc_wr32(pa: u64, val: u32) {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { write_volatile((pa | EL2_NC_ALIAS) as *mut u32, val) }
}

#[inline]
fn nc_rd16(pa: u64) -> u16 {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { read_volatile((pa | EL2_NC_ALIAS) as *const u16) }
}

#[inline]
fn nc_wr16(pa: u64, val: u16) {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { write_volatile((pa | EL2_NC_ALIAS) as *mut u16, val) }
}

#[inline]
fn nc_wr8(pa: u64, val: u8) {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { write_volatile((pa | EL2_NC_ALIAS) as *mut u8, val) }
}

#[inline]
fn nc_zero(pa: u64, len: usize) {
    // SAFETY: EL2 Stage-1 maps all DRAM at `pa | EL2_NC_ALIAS` as Normal-NC.
    unsafe { core::ptr::write_bytes((pa | EL2_NC_ALIAS) as *mut u8, 0, len) }
}

#[inline]
fn tlbi_vmalle1os() {
    // SAFETY: Outer-Shareable Stage-1/UAT TLBI per spec §9.3.4.
    unsafe { asm!("dsb oshst", "sys #0, c8, c1, #0, xzr", "dsb osh", "isb", options(nostack)) };
}

#[inline]
fn tlbi_aside1os(asid: u64) {
    // SAFETY: Outer-Shareable ASID TLBI for UAT context removal per spec §9.3.4.
    unsafe { asm!("dsb oshst", "sys #0, c8, c1, #2, {}", "dsb osh", "isb", in(reg) (asid << 48), options(nostack)) };
}

#[derive(Clone, Copy)]
struct FpagRef {
    base: u64,
    slice: u32,
    count: u16,
}

impl FpagRef {
    const EMPTY: Self = Self { base: 0, slice: 0, count: 0 };
}

#[derive(Clone, Copy)]
struct DartRuntime {
    initialized: bool,
    boot_roots_seeded: bool,
    powered: bool,
    powered_once: bool,
    sid_exceptions: bool,
    sid_count: u16,
    sid_words: u8,
    irq_status_off: u32,
    tlimit_captured: bool,
    saved_tlimit: u32,
    saved_teqreserve: u32,
    saved_streams: [u32; 8],
    sid_roots: [(u16, u64); 64],
    sid_root_count: u8,
}

impl DartRuntime {
    const EMPTY: Self = Self {
        initialized: false,
        boot_roots_seeded: false,
        powered: false,
        powered_once: false,
        sid_exceptions: false,
        sid_count: 0,
        sid_words: 0,
        irq_status_off: 0,
        tlimit_captured: false,
        saved_tlimit: 0,
        saved_teqreserve: 0,
        saved_streams: [0; 8],
        sid_roots: [(0, 0); 64],
        sid_root_count: 0,
    };

    fn get_root(&self, sid: u32) -> u64 {
        let s = sid as u16;
        for i in 0..self.sid_root_count as usize {
            if self.sid_roots[i].0 == s {
                return self.sid_roots[i].1;
            }
        }
        0
    }

    fn set_root(&mut self, sid: u32, root_pa: u64) {
        let s = sid as u16;
        for i in 0..self.sid_root_count as usize {
            if self.sid_roots[i].0 == s {
                self.sid_roots[i].1 = root_pa;
                return;
            }
        }
        if (self.sid_root_count as usize) < self.sid_roots.len() {
            self.sid_roots[self.sid_root_count as usize] = (s, root_pa);
            self.sid_root_count += 1;
        }
    }
}

pub struct SptmIoState {
    darts: [DartRuntime; MAX_DARTS],
    fpag_refs: [FpagRef; 64],
    // SART state
    sart_inited: bool,
    sart_protected_mask: u16,
    sart_canary_written: bool,
    sart_slots: [(u64, u64); 16],
    // ANS3 NVMe state
    pub nvme_admin_tcbs_pa: u64,
    pub nvme_io_tcbs_pa: u64,
    pub nvme_prp_scratch_pa: u64,
    nvme_asq_pa: u64,
    nvme_iosq_pa: u64,
    nvme_first_read_logged: bool,
    nvme_admin_buf_pa: [u64; 64],
    nvme_identify_ctrl_mask: u64,
    // AGX UAT state
    pub uat_global_state_pa: u64,
    pub uat_global_root_pa: u64,
    pub uat_shared_l2_va: u64,
}

impl SptmIoState {
    pub const fn new() -> Self {
        Self {
            darts: [DartRuntime::EMPTY; MAX_DARTS],
            fpag_refs: [FpagRef::EMPTY; 64],
            sart_inited: false,
            sart_protected_mask: 0,
            sart_canary_written: false,
            sart_slots: [(0, 0); 16],
            nvme_admin_tcbs_pa: 0,
            nvme_io_tcbs_pa: 0,
            nvme_prp_scratch_pa: 0,
            nvme_asq_pa: 0,
            nvme_iosq_pa: 0,
            nvme_first_read_logged: false,
            nvme_admin_buf_pa: [0; 64],
            nvme_identify_ctrl_mask: 0,
            uat_global_state_pa: 0,
            uat_global_root_pa: 0,
            uat_shared_l2_va: 0,
        }
    }

    pub fn init_uat_globals(
        &mut self,
        live: &LivePlatformMap,
        global_state_pa: u64,
        global_root_pa: u64,
        shared_l2_va: u64,
    ) {
        self.uat_global_state_pa = global_state_pa;
        self.uat_global_root_pa = global_root_pa;
        self.uat_shared_l2_va = shared_l2_va;
        if global_state_pa != 0 && global_root_pa != 0 {
            entry::clean_invalidate_dcache(global_state_pa, PAGE_SIZE_16K);
            entry::clean_invalidate_dcache(global_root_pa, PAGE_SIZE_16K);
            nc_zero(global_state_pa, PAGE_SIZE_16K);
            nc_zero(global_root_pa, PAGE_SIZE_16K);
            let ty: u64 = if live.uat_mode == 1 { 8 } else { 2 };
            nc_wr64(global_state_pa + 0x00, ty);
            nc_wr64(global_state_pa + 0x08, 0xffff_ffff);
            nc_wr64(global_state_pa + 0x10, global_root_pa);
            nc_wr16(global_state_pa + 0x18, 0xffff);
            nc_wr8(global_state_pa + 0x1a, 2); // IDLE
            if live.sgx_shared_l2_base != 0 {
                // Global L2 slot 2 points to `gfx-shared-l2-region-base | 3` (spec §5.4.6).
                nc_wr64(global_root_pa + 2 * 8, (live.sgx_shared_l2_base & PA_MASK_16K) | 3);
            }
            if live.sgx_handoff_base != 0 {
                entry::clean_invalidate_dcache(live.sgx_handoff_base, PAGE_SIZE_16K);
                nc_wr64(live.sgx_handoff_base + 0x00, UAT_MAGIC);
                nc_wr32(live.sgx_handoff_base + 0x18, 0xffff_ffff);
            }
            tlbi_vmalle1os();
        }
    }

    fn fpag_set_bit(&mut self, base: u64, slice: u32, acquire: bool) {
        if base == 0 || slice == 0 {
            return;
        }
        let slot = self
            .fpag_refs
            .iter()
            .position(|r| r.base == base && r.slice == slice)
            .or_else(|| self.fpag_refs.iter().position(|r| r.count == 0));
        let Some(idx) = slot else { return };
        let r = &mut self.fpag_refs[idx];
        r.base = base;
        r.slice = slice;
        let reg_pa = base + 0x140 + u64::from(slice - 1) * 0x40;
        if acquire {
            let prev = r.count;
            r.count = r.count.saturating_add(1);
            if prev == 0 {
                if let Some(v) = entry::guarded_read(reg_pa, 4) {
                    if v != DART_UNAVAIL_A && v != DART_UNAVAIL_B {
                        let _ = entry::guarded_write(reg_pa, 4, v | (1 << 4));
                    }
                }
            }
        } else if r.count > 0 {
            r.count -= 1;
            if r.count == 0 {
                if let Some(v) = entry::guarded_read(reg_pa, 4) {
                    if v != DART_UNAVAIL_A && v != DART_UNAVAIL_B {
                        let _ = entry::guarded_write(reg_pa, 4, v & !(1 << 4));
                    }
                }
            }
        }
    }

    fn fpag_toggle_dart(&mut self, dart: &DartDesc, acquire: bool) {
        let fc = dart.fpag_count as usize;
        let tc = (dart.trad_count as usize).max(1);
        let sc = (dart.fpag_slice_count as usize).min(fc.saturating_mul(tc));
        if fc == 0 || sc == 0 {
            return;
        }
        for i in 0..sc {
            let fi = (i / tc).min(fc - 1);
            self.fpag_set_bit(dart.fpags[fi], dart.fpag_slices[i], acquire);
        }
    }

    /// Walks live SPTM-managed T8110 DART tables (via Normal-NC alias) to translate `iova` ->
    /// `(pa, leaf_pte, matched_dart_pa, matched_sid)`.
    ///
    /// Pass `dart_pa == 0` to scan snooped DARTs first (then any active DART), and `sid == u32::MAX`
    /// to scan all active SIDs on the matched DART.
    pub fn translate_dart_iova(
        &self,
        live: &LivePlatformMap,
        dart_pa: u64,
        sid: u32,
        iova: u64,
    ) -> Option<(u64, u64, u64, u32)> {
        let try_dart = |idx: usize| -> Option<(u64, u64, u64, u32)> {
            let dart = &live.darts[idx];
            if dart.is_port0_shielded {
                return None;
            }
            let rt = &self.darts[idx];
            let trad0 = dart.trads[0].base;
            if sid != u32::MAX {
                let root_pa = rt.get_root(sid);
                let root_lv = dart_root_level(dart, sid);
                let slot_pa = dart_walk_slot(root_pa, root_lv, iova, 2)?;
                let leaf = nc_rd64(slot_pa);
                if (leaf & 1) == 0 {
                    return None;
                }
                let pa = dart_desc_pa(leaf) | (iova & 0x3fff);
                return Some((pa, leaf, trad0, sid));
            }
            for si in 0..rt.sid_root_count as usize {
                let (s, root_pa) = rt.sid_roots[si];
                if root_pa == 0 {
                    continue;
                }
                let root_lv = dart_root_level(dart, u32::from(s));
                if let Some(slot_pa) = dart_walk_slot(root_pa, root_lv, iova, 2) {
                    let leaf = nc_rd64(slot_pa);
                    if (leaf & 1) != 0 {
                        let pa = dart_desc_pa(leaf) | (iova & 0x3fff);
                        return Some((pa, leaf, trad0, u32::from(s)));
                    }
                }
            }
            None
        };

        let count = live.dart_count.min(MAX_DARTS);
        if dart_pa != 0 {
            for idx in 0..count {
                let d = &live.darts[idx];
                let hit = (0..d.trad_count as usize).any(|t| d.trads[t].base == dart_pa);
                if hit {
                    return try_dart(idx);
                }
            }
            return None;
        }
        // Wildcard DART lookup: prefer snooped DARTs first, then any remaining active DART.
        for pass in 0..2 {
            for idx in 0..count {
                let trad0 = live.darts[idx].trads[0].base;
                let snooped = dart_snoop_enabled(trad0);
                if (pass == 0 && !snooped) || (pass == 1 && snooped) {
                    continue;
                }
                if let Some(hit) = try_dart(idx) {
                    return Some(hit);
                }
            }
        }
        None
    }
}

// -------------------------------------------------------------------------------------------------
// DART (`dom = 0, tbl = 3/4`) — Spec §9.3.1 & §9.5.4
// -------------------------------------------------------------------------------------------------

#[inline]
fn dart_desc(pa: u64) -> u64 {
    (((pa >> 14) & 0x0fff_ffff) << 10) | 1
}

#[inline]
fn dart_desc_pa(desc: u64) -> u64 {
    ((desc >> 10) & 0x0fff_ffff) << 14
}

#[inline]
fn dart_root_level(dart: &DartDesc, sid: u32) -> u8 {
    // Strictly per-SID `vm-size-<sid>` (falling back to node `vm-size`) > 64 GiB -> 3-level
    // (`L0->L1->L2`, `TCR bit 3 = 1`), else 2-level (`L1->L2`, `TCR = 1`, spec §9.3.1 & §9.6.8).
    if dart.vm_size_for_sid(sid) > (1u64 << 36) { 0 } else { 1 }
}

fn dart_trad_alive(base: u64) -> bool {
    if base == 0 {
        return false;
    }
    match entry::guarded_read(base + 0x008, 4) {
        Some(v) => v != DART_UNAVAIL_A && v != DART_UNAVAIL_B,
        None => false,
    }
}

fn dart_trad_unlocked(base: u64) -> bool {
    match entry::guarded_read(base + 0x200, 4) {
        Some(v) => v != DART_UNAVAIL_A && v != DART_UNAVAIL_B && (v & 1) == 0,
        None => false,
    }
}

fn dart_flush_op(dart: &DartDesc, cmd: u64) {
    for i in 0..dart.trad_count as usize {
        let base = dart.trads[i].base;
        if !dart_trad_alive(base) {
            continue;
        }
        let _ = entry::guarded_write(base + 0x080, 4, cmd);
        for _ in 0..4096 {
            match entry::guarded_read(base + 0x080, 4) {
                Some(v) if v != DART_UNAVAIL_A && v != DART_UNAVAIL_B && (v & (1 << 31)) == 0 => break,
                None => break,
                _ => core::hint::spin_loop(),
            }
        }
    }
}

fn dart_walk_slot(root_pa: u64, root_level: u8, dva: u64, target_level: u8) -> Option<u64> {
    const SHIFTS: [u32; 3] = [36, 25, 14];
    if root_pa == 0 || target_level < root_level || target_level > 2 {
        return None;
    }
    let mut table_pa = root_pa & PA_MASK_16K;
    let mut level = root_level;
    while level < target_level {
        let idx = (dva >> SHIFTS[level as usize]) & 0x7ff;
        let desc = nc_rd64(table_pa + idx * 8);
        if (desc & 1) == 0 {
            return None;
        }
        table_pa = dart_desc_pa(desc);
        if table_pa == 0 {
            return None;
        }
        level += 1;
    }
    let idx = (dva >> SHIFTS[target_level as usize]) & 0x7ff;
    Some(table_pa + idx * 8)
}

fn dart_snoop_enabled(trad0_base: u64) -> bool {
    if trad0_base == 0 {
        return false;
    }
    let _g = crate::smp::WATCH_LOCK.lock();
    // SAFETY: `ctx.watches` protected by leaf lock `WATCH_LOCK`.
    let ctx = unsafe { &*TRAP_CTX.get() };
    ctx.watches.dart_snoop_matches(trad0_base)
}

fn dart_apply_adt_tunables_and_dapf(live: &LivePlatformMap, dart: &DartDesc) {
    let Some(adt_bytes) = live.adt_bytes() else { return };
    let Ok(adt) = AdtView::parse(adt_bytes) else { return };
    let target_name = dart.name_str();
    let mut found_node = None;
    adt.walk(|node, ancestors| {
        if node.depth == 2 && ancestors[1].is_some_and(|p| p.name == "arm-io") && node.name == target_name {
            found_node = Some(*node);
            return true;
        }
        false
    });
    let Some(node) = found_node else { return };

    // 1. Apply `dart-tunables-instance-N` (`{u32 off, u32 sz, u64 mask, u64 val}`).
    let tun_names = ["dart-tunables-instance-0", "dart-tunables-instance-1", "dart-tunables-instance-2"];
    for inst in 0..(dart.trad_count as usize).min(tun_names.len()) {
        let base = dart.trads[inst].base;
        let max_sz = dart.trads[inst].size;
        let Some(raw) = node.prop(tun_names[inst]) else { continue };
        for chunk in raw.chunks_exact(24) {
            let off = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let sz = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            let mask = u64::from_le_bytes(chunk[8..16].try_into().unwrap_or([0; 8]));
            let val = u64::from_le_bytes(chunk[16..24].try_into().unwrap_or([0; 8]));
            if u64::from(off).saturating_add(u64::from(sz)) > max_sz {
                continue;
            }
            let width = if sz == 8 { 8u8 } else { 4u8 };
            if let Some(cur) = entry::guarded_read(base + u64::from(off), width) {
                if cur != DART_UNAVAIL_A && cur != DART_UNAVAIL_B {
                    let _ = entry::guarded_write(base + u64::from(off), width, (cur & !mask) | val);
                }
            }
        }
    }

    // 2. Apply `dapf-instance-N` onto `dart.fpads[N]` (stride 52/56/55, spec §9.3.1).
    let dapf_names = ["dapf-instance-0", "dapf-instance-1"];
    for inst in 0..dapf_names.len() {
        let fpad_base = dart.fpads[inst];
        if fpad_base == 0 {
            continue;
        }
        let Some(raw) = node.prop(dapf_names[inst]) else { continue };
        let stride = if raw.len() % 52 == 0 {
            52usize
        } else if raw.len() % 56 == 0 {
            56usize
        } else if raw.len() % 55 == 0 {
            55usize
        } else {
            continue;
        };
        for (idx, e) in raw.chunks_exact(stride).enumerate() {
            // Exact 52/55/56-byte `dapf-instance-N` record layout (spec §9.3.1 & §9.6.9):
            // `+0x00=start(u64)`, `+0x08=end(u64)`, `+0x10=r20(u32, SID allow mask)`,
            // `+0x18=r4(u32)`, `e[49]=r0_hi`, `e[50]=r0_lo`.
            let start = u64::from_le_bytes(e[0..8].try_into().unwrap_or([0; 8]));
            let end = u64::from_le_bytes(e[8..16].try_into().unwrap_or([0; 8]));
            let r20 = u32::from_le_bytes([e[16], e[17], e[18], e[19]]);
            let r4 = u32::from_le_bytes([e[24], e[25], e[26], e[27]]);
            let ctrl = (u32::from(e[49]) << 4) | u32::from(e[50]);
            let slot = fpad_base + (idx as u64) * 0x40;
            let _ = entry::guarded_write(slot + 0x04, 4, u64::from(r4));
            let _ = entry::guarded_write(slot + 0x08, 8, start);
            let _ = entry::guarded_write(slot + 0x10, 8, end);
            let _ = entry::guarded_write(slot + 0x00, 4, u64::from(ctrl));
            let _ = entry::guarded_write(slot + 0x20, 4, u64::from(r20));
        }
        // SAFETY: order DAPF MMIO window programming before W1C error clear & stream enable.
        unsafe { asm!("dsb sy", options(nostack)) };
    }
}

pub fn handle_dart_table34(
    io: &mut SptmIoState,
    live: &LivePlatformMap,
    frame: &mut GuestFrame,
    ep: u32,
    maybe_va_to_pa: impl Fn(u64) -> u64,
) {
    let dart_id = frame.x[0] as u32;
    let sid = frame.x[1] as u32;
    let Some(dart_idx) = live.darts[..live.dart_count].iter().position(|d| d.dart_id == dart_id) else {
        frame.x[0] = 0;
        return;
    };
    let dart = &live.darts[dart_idx];
    // Hard isolation: NEVER let guest touch Port-0 USB-C / ACIOC / APCIE0 DARTs!
    if dart.is_port0_shielded {
        frame.x[0] = 0;
        return;
    }
    let trad0 = dart.trads[0].base;
    let snoop = dart_snoop_enabled(trad0);
    if !io.darts[dart_idx].boot_roots_seeded {
        let rt = &mut io.darts[dart_idx];
        for i in 0..dart.boot_root_count as usize {
            let (bsid, broot) = dart.boot_roots[i];
            if rt.get_root(u32::from(bsid)) == 0 {
                rt.set_root(u32::from(bsid), broot);
            }
        }
        rt.boot_roots_seeded = true;
    }

    match ep {
        // `0` MAP_TABLE(dart_id, sid, dva, level, table_pa)
        // `1` UNMAP_TABLE(dart_id, sid, dva, level)
        0 | 1 => {
            let dva = frame.x[2];
            let level = frame.x[3] as u8;
            let table_pa = if ep == 0 { frame.x[4] & PA_MASK_16K } else { 0 };
            let root_lv = dart_root_level(dart, sid);
            let rt = &mut io.darts[dart_idx];
            if level == root_lv {
                rt.set_root(sid, table_pa);
                if !DartDesc::sid_bit_set(&dart.exclave_mask, sid) {
                    let ttbr = if ep == 0 { ((table_pa >> 12) & 0x3fff_fffc) | 1 } else { 0 };
                    let tcr: u64 = if ep == 0 {
                        1 | if root_lv == 0 { 8 } else { 0 }
                    } else {
                        0
                    };
                    for i in 0..dart.trad_count as usize {
                        let base = dart.trads[i].base;
                        if dart_trad_unlocked(base) {
                            let _ = entry::guarded_write(base + 0x1400 + u64::from(sid) * 4, 4, ttbr);
                            if !DartDesc::sid_bit_set(&dart.bypass_mask, sid) {
                                let _ = entry::guarded_write(base + 0x1000 + u64::from(sid) * 4, 4, tcr);
                            }
                        }
                    }
                }
            } else if level > root_lv {
                let root_pa = rt.get_root(sid);
                if let Some(slot_pa) = dart_walk_slot(root_pa, root_lv, dva, level - 1) {
                    let desc = if ep == 0 { dart_desc(table_pa) } else { 0 };
                    nc_wr64(slot_pa, desc);
                    // SAFETY: ordering Normal-NC DART table update before TLB flush.
                    unsafe { asm!("dsb sy", options(nostack)) };
                }
            }
            dart_flush_op(dart, (1 << 8) | u64::from(sid));
            if snoop {
                watch::emit_trace_record(TraceRecord::DartUpdate {
                    ts_ticks: entry::cntpct(),
                    dart_pa: trad0,
                    sid: sid as u16,
                    level,
                    iova: dva,
                    pte: if ep == 0 { table_pa | 1 } else { 0 },
                });
            }
            frame.x[0] = 0;
        }
        // `2` MAP_PAGE(dart_id, sid, dva, targets_ptr, size_bytes, options)
        2 => {
            let dva = frame.x[2];
            let targets_pa = maybe_va_to_pa(frame.x[3]);
            let size = frame.x[4];
            let opts = frame.x[5];
            let root_lv = dart_root_level(dart, sid);
            let root_pa = io.darts[dart_idx].get_root(sid);
            if root_pa != 0 && size != 0 {
                let start = dva & !(PAGE_16K - 1);
                let end = dva.saturating_add(size).next_multiple_of(PAGE_16K);
                let pages = ((end - start) >> 14).min(65536);
                let flags = (0xfffu64 << 40)
                    | ((opts & 1) << 3)
                    | (((opts >> 1) & 1) << 2)
                    | (((opts >> 2) & 1) << 1)
                    | 1;
                let mut changed = false;
                for i in 0..pages {
                    let cur_dva = start + i * PAGE_16K;
                    // SAFETY: reading guest PA array entry for DART map.
                    let target_pa = unsafe { read_volatile((targets_pa + i * 8) as *const u64) };
                    if let Some(slot_pa) = dart_walk_slot(root_pa, root_lv, cur_dva, 2) {
                        let leaf = dart_desc(target_pa) | flags;
                        nc_wr64(slot_pa, leaf);
                        changed = true;
                        if snoop && i < 16 {
                            watch::emit_trace_record(TraceRecord::DartUpdate {
                                ts_ticks: entry::cntpct(),
                                dart_pa: trad0,
                                sid: sid as u16,
                                level: 2,
                                iova: cur_dva,
                                pte: leaf,
                            });
                        }
                    }
                }
                if changed {
                    // SAFETY: ordering Normal-NC DART leaf updates before TLB flush.
                    unsafe { asm!("dsb sy", options(nostack)) };
                    dart_flush_op(dart, (1 << 8) | u64::from(sid));
                }
            }
            frame.x[0] = 0;
        }
        // `3` UNMAP_PAGE(dart_id, sid, dva, size_bytes)
        3 => {
            let dva = frame.x[2];
            let size = frame.x[3];
            let root_lv = dart_root_level(dart, sid);
            let root_pa = io.darts[dart_idx].get_root(sid);
            if root_pa != 0 && size != 0 {
                let start = dva & !(PAGE_16K - 1);
                let end = dva.saturating_add(size).next_multiple_of(PAGE_16K);
                let pages = ((end - start) >> 14).min(65536);
                let mut changed = false;
                for i in 0..pages {
                    let cur_dva = start + i * PAGE_16K;
                    if let Some(slot_pa) = dart_walk_slot(root_pa, root_lv, cur_dva, 2) {
                        if (nc_rd64(slot_pa) & 1) != 0 {
                            nc_wr64(slot_pa, 0);
                            changed = true;
                            if snoop && i < 16 {
                                watch::emit_trace_record(TraceRecord::DartUpdate {
                                    ts_ticks: entry::cntpct(),
                                    dart_pa: trad0,
                                    sid: sid as u16,
                                    level: 2,
                                    iova: cur_dva,
                                    pte: 0,
                                });
                            }
                        }
                    }
                }
                if changed {
                    unsafe { asm!("dsb sy", options(nostack)) };
                    dart_flush_op(dart, (1 << 8) | u64::from(sid));
                }
            }
            frame.x[0] = 0;
        }
        // `4` POWERDOWN(dart_id)
        4 => {
            if !io.darts[dart_idx].powered {
                frame.x[0] = 0;
                return;
            }
            let sid_words = io.darts[dart_idx].sid_words.clamp(1, 8) as usize;
            if dart_trad_alive(trad0) {
                for w in 0..sid_words {
                    if let Some(en) = entry::guarded_read(trad0 + 0xc00 + (w as u64) * 4, 4) {
                        if en != DART_UNAVAIL_A && en != DART_UNAVAIL_B {
                            io.darts[dart_idx].saved_streams[w] = en as u32;
                        }
                    }
                }
                for i in 0..dart.trad_count as usize {
                    let base = dart.trads[i].base;
                    if dart_trad_alive(base) {
                        for w in 0..sid_words {
                            let disable = io.darts[dart_idx].saved_streams[w] & !dart.exclave_mask[w];
                            if disable != 0 {
                                let _ = entry::guarded_write(base + 0xc20 + (w as u64) * 4, 4, u64::from(disable));
                            }
                        }
                    }
                }
            }
            io.fpag_toggle_dart(dart, false);
            io.darts[dart_idx].powered = false;
            frame.x[0] = 0;
        }
        // `5` POWERUP(dart_id) — ordered 8-step sequence per spec §9.3.1
        5 => {
            io.fpag_toggle_dart(dart, true);
            io.darts[dart_idx].powered = true;
            if !dart_trad_alive(trad0) {
                frame.x[0] = 0;
                return;
            }
            if !io.darts[dart_idx].initialized {
                let p8 = entry::guarded_read(trad0 + 0x008, 4).unwrap_or(0x0202);
                let pc = entry::guarded_read(trad0 + 0x00c, 4).unwrap_or(16);
                let major = (p8 >> 8) & 0xff;
                let minor = p8 & 0xff;
                let sid_exc = major > 2 || (major == 2 && minor >= 2);
                let scount = (pc & 0x1ff).clamp(1, 256) as u16;
                let words = ((u32::from(scount) + 31) / 32).clamp(1, 8) as u8;
                let rt = &mut io.darts[dart_idx];
                rt.initialized = true;
                rt.sid_exceptions = sid_exc;
                rt.sid_count = scount;
                rt.sid_words = words;
                rt.irq_status_off = if sid_exc { 0x164 } else { 0x160 };
            }
            dart_apply_adt_tunables_and_dapf(live, dart);

            // Step 4: synchronize `DART_TTBR[sid]` and `DART_TCR[sid]` across ALL unlocked `TRAD*`
            // instances for EVERY non-exclave `sid in 0..sid_count` (including explicit `ttbr = 0`
            // for unmapped/bypass/remap SIDs so multi-TRAD DARTs like `dart-ane` satisfy
            // `AppleT8110DART::_recoverFromPowerDown` `TTBR[0][sid] == TTBR[i][sid]`, spec §9.6.6).
            let rt = &mut io.darts[dart_idx];
            let sid_total = if rt.sid_count == 0 { 16u32 } else { u32::from(rt.sid_count).clamp(1, 256) };
            for ti in 0..dart.trad_count as usize {
                let base = dart.trads[ti].base;
                if !dart_trad_unlocked(base) {
                    continue;
                }
                for s in 0..sid_total {
                    if DartDesc::sid_bit_set(&dart.exclave_mask, s) {
                        continue;
                    }
                    let (tcr, ttbr) = if DartDesc::sid_bit_set(&dart.bypass_mask, s) {
                        (2u64, 0u64)
                    } else if DartDesc::sid_bit_set(&dart.apf_bypass_mask, s) {
                        (4u64, 0u64)
                    } else if let Some((_, dst)) = dart.remaps[..dart.remap_count as usize]
                        .iter()
                        .copied()
                        .find(|&(src, _)| u32::from(src) == s)
                    {
                        (0x80u64 | (u64::from(dst) << 8), 0u64)
                    } else {
                        let root_pa = rt.get_root(s);
                        if root_pa != 0 {
                            let rlv = dart_root_level(dart, s);
                            (1u64 | if rlv == 0 { 8 } else { 0 }, ((root_pa >> 12) & 0x3fff_fffc) | 1)
                        } else if DartDesc::sid_bit_set(&dart.boot_streams, s) {
                            if ti == 0 {
                                continue;
                            }
                            let btcr = entry::guarded_read(trad0 + 0x1000 + u64::from(s) * 4, 4).unwrap_or(0);
                            let bttbr = entry::guarded_read(trad0 + 0x1400 + u64::from(s) * 4, 4).unwrap_or(0);
                            (btcr, bttbr)
                        } else {
                            (0u64, 0u64)
                        }
                    };
                    let _ = entry::guarded_write(base + 0x1400 + u64::from(s) * 4, 4, ttbr);
                    let _ = entry::guarded_write(base + 0x1000 + u64::from(s) * 4, 4, tcr);
                }
            }
            // SAFETY: order TTBR/TCR writes before global TLB flush across all TRAD instances.
            unsafe { asm!("dsb sy", options(nostack)) };
            dart_flush_op(dart, 0);

            // Step 5: capture TLIMIT (+0x228) & TEQRESERVE (+0x22c) once.
            if !rt.tlimit_captured {
                if let (Some(tl), Some(tq)) = (
                    entry::guarded_read(trad0 + 0x228, 4),
                    entry::guarded_read(trad0 + 0x22c, 4),
                ) {
                    if tl != DART_UNAVAIL_A && tq != DART_UNAVAIL_A {
                        rt.saved_tlimit = tl as u32;
                        rt.saved_teqreserve = tq as u32;
                        rt.tlimit_captured = true;
                    }
                }
            }

            // Step 7: W1C errors & IRQ status; Step 8: restore TLIMIT/TEQRESERVE & ENABLE_STREAMS.
            let sid_exc = rt.sid_exceptions;
            let sid_words = rt.sid_words.clamp(1, 8) as usize;
            let irq_off = u64::from(rt.irq_status_off);
            for ti in 0..dart.trad_count as usize {
                let base = dart.trads[ti].base;
                if !dart_trad_alive(base) {
                    continue;
                }
                if sid_exc {
                    for w in 0..sid_words {
                        let off = 0x4000 + (w as u64) * 4;
                        if let Some(e) = entry::guarded_read(base + off, 4) {
                            if e != 0 && e != DART_UNAVAIL_A {
                                let _ = entry::guarded_write(base + off, 4, e);
                            }
                        }
                    }
                } else if let Some(e) = entry::guarded_read(base + 0x100, 4) {
                    if e != 0 && e != DART_UNAVAIL_A {
                        let _ = entry::guarded_write(base + 0x100, 4, e);
                        if (e & (1 << 19)) != 0 {
                            if let Some(e2) = entry::guarded_read(base + 0x1c0, 4) {
                                let _ = entry::guarded_write(base + 0x1c0, 4, e2);
                            }
                        }
                    }
                }
                let _ = entry::guarded_write(base + irq_off, 4, 0xffff_ffff);
                if rt.tlimit_captured {
                    let _ = entry::guarded_write(base + 0x22c, 4, u64::from(rt.saved_teqreserve));
                    let _ = entry::guarded_write(base + 0x228, 4, u64::from(rt.saved_tlimit));
                }
                for w in 0..sid_words {
                    let streams = rt.saved_streams[w] | dart.boot_streams[w];
                    if streams != 0 {
                        let _ = entry::guarded_write(base + 0xc00 + (w as u64) * 4, 4, u64::from(streams));
                    }
                }
            }
            rt.powered_once = true;
            frame.x[0] = 0;
        }
        // `6` INIT(dart_id)
        6 => {
            if let (Some(p8), Some(pc)) = (
                entry::guarded_read(trad0 + 0x008, 4),
                entry::guarded_read(trad0 + 0x00c, 4),
            ) {
                if p8 != DART_UNAVAIL_A && p8 != DART_UNAVAIL_B && pc != DART_UNAVAIL_A {
                    let major = (p8 >> 8) & 0xff;
                    let minor = p8 & 0xff;
                    let sid_exc = major > 2 || (major == 2 && minor >= 2);
                    let scount = (pc & 0x1ff).clamp(1, 256) as u16;
                    let words = ((u32::from(scount) + 31) / 32).clamp(1, 8) as u8;
                    let rt = &mut io.darts[dart_idx];
                    rt.initialized = true;
                    rt.sid_exceptions = sid_exc;
                    rt.sid_count = scount;
                    rt.sid_words = words;
                    rt.irq_status_off = if sid_exc { 0x164 } else { 0x160 };
                    for w in 0..words as usize {
                        rt.saved_streams[w] |= dart.boot_streams[w];
                    }
                }
            }
            frame.x[0] = 0;
        }
        // `7` DISABLE_TRANSLATION / `8` ENABLE_TRANSLATION
        7 | 8 => {
            if !DartDesc::sid_bit_set(&dart.exclave_mask, sid) {
                let mut sids_to_toggle = [u32::MAX; 13];
                sids_to_toggle[0] = sid;
                let mut n_toggle = 1usize;
                for i in 0..dart.remap_count as usize {
                    let (src, dst) = dart.remaps[i];
                    if u32::from(dst) == sid && n_toggle < sids_to_toggle.len() {
                        sids_to_toggle[n_toggle] = u32::from(src);
                        n_toggle += 1;
                    }
                }
                let rt = &mut io.darts[dart_idx];
                for &tsid in &sids_to_toggle[..n_toggle] {
                    let w = (tsid >> 5) as usize;
                    let bit = 1u32 << (tsid & 31);
                    if w < rt.saved_streams.len() {
                        if ep == 8 {
                            rt.saved_streams[w] |= bit;
                        } else {
                            rt.saved_streams[w] &= !bit;
                        }
                    }
                }
                let reg_off = if ep == 8 { 0xc00 } else { 0xc20 };
                let rlv = dart_root_level(dart, sid);
                for ti in 0..dart.trad_count as usize {
                    let base = dart.trads[ti].base;
                    if !dart_trad_alive(base) {
                        continue;
                    }
                    if ep == 8
                        && dart_trad_unlocked(base)
                        && !DartDesc::sid_bit_set(&dart.bypass_mask, sid)
                        && !DartDesc::sid_bit_set(&dart.apf_bypass_mask, sid)
                    {
                        let tcr: u64 = 1 | if rlv == 0 { 8 } else { 0 };
                        let _ = entry::guarded_write(base + 0x1000 + u64::from(sid) * 4, 4, tcr);
                    }
                    for &tsid in &sids_to_toggle[..n_toggle] {
                        let w = (tsid >> 5) as usize;
                        let bit = 1u32 << (tsid & 31);
                        let _ = entry::guarded_write(base + reg_off + (w as u64) * 4, 4, u64::from(bit));
                    }
                }
                dart_flush_op(dart, (1 << 8) | u64::from(sid));
                if snoop {
                    watch::emit_trace_record(TraceRecord::DartUpdate {
                        ts_ticks: entry::cntpct(),
                        dart_pa: trad0,
                        sid: sid as u16,
                        level: 0xff,
                        iova: 0,
                        pte: u64::from(ep == 8),
                    });
                }
            }
            frame.x[0] = 0;
        }
        _ => frame.x[0] = 0,
    }
}

// -------------------------------------------------------------------------------------------------
// SART (`dom = 0, tbl = 5`) — Spec §9.3.2
// -------------------------------------------------------------------------------------------------

pub fn handle_sart_table5(io: &mut SptmIoState, live: &LivePlatformMap, frame: &mut GuestFrame, ep: u32) {
    if live.sart_base == 0 {
        frame.x[0] = 0;
        return;
    }
    if !io.sart_inited {
        io.sart_inited = true;
        let mut prot = 0u16;
        for i in 0..16u64 {
            if let Some(f) = entry::guarded_read(live.sart_base + i * 4, 4) {
                if (f & 0xff) != 0 {
                    prot |= 1 << i;
                }
            }
        }
        io.sart_protected_mask = prot;
    }
    match ep {
        0 => frame.x[0] = 0,
        // `1` MAP(pa, size, perm, guard)
        1 => {
            let pa = frame.x[0];
            let size = frame.x[1];
            let perm = frame.x[2];
            let guard = frame.x[3];
            let pages = size >> 12;
            let enc_pages = if live.sart_exclusive_bounds {
                pages
            } else {
                pages.saturating_sub(1)
            };
            let flags: u64 = if perm != 0 { 0xff } else { 0xea };
            for i in 0..16usize {
                if (io.sart_protected_mask & (1 << i)) != 0 {
                    continue;
                }
                let cur = entry::guarded_read(live.sart_base + (i as u64) * 4, 4).unwrap_or(0xff);
                if (cur & 0xff) != 0 {
                    continue;
                }
                if guard != 0 && !io.sart_canary_written && live.sart_canary != 0 {
                    let _ = entry::guarded_write(live.sart_canary, 4, 0xabfe_deed);
                    io.sart_canary_written = true;
                }
                let _ = entry::guarded_write(live.sart_base + 0x40 + (i as u64) * 4, 4, pa >> 12);
                let _ = entry::guarded_write(live.sart_base + 0x80 + (i as u64) * 4, 4, enc_pages);
                let _ = entry::guarded_write(live.sart_base + (i as u64) * 4, 4, flags);
                io.sart_slots[i] = (pa, size);
                // SAFETY: ordering SART update.
                unsafe { asm!("dsb sy", options(nostack)) };
                frame.x[0] = 0;
                return;
            }
            frame.x[0] = 1;
        }
        // `2` UNMAP(pa, size)
        2 => {
            let pa = frame.x[0];
            let size = frame.x[1];
            for i in 0..16usize {
                if (io.sart_protected_mask & (1 << i)) != 0 {
                    continue;
                }
                if io.sart_slots[i] == (pa, size) {
                    let _ = entry::guarded_write(live.sart_base + (i as u64) * 4, 4, 0);
                    let _ = entry::guarded_write(live.sart_base + 0x80 + (i as u64) * 4, 4, 0);
                    let _ = entry::guarded_write(live.sart_base + 0x40 + (i as u64) * 4, 4, 0);
                    io.sart_slots[i] = (0, 0);
                    unsafe { asm!("dsb sy", options(nostack)) };
                    break;
                }
            }
            frame.x[0] = 0;
        }
        _ => frame.x[0] = 0,
    }
}

// -------------------------------------------------------------------------------------------------
// ANS3 NVMe (`dom = 0, tbl = 6`) with Dual Hardware `WRITE-BLOCK` — Spec §6.2 & §9.3.3
// -------------------------------------------------------------------------------------------------

pub fn handle_ans3_nvme_table6(
    io: &mut SptmIoState,
    live: &LivePlatformMap,
    nvme_write_block: bool,
    frame: &mut GuestFrame,
    ep: u32,
    maybe_va_to_pa: impl Fn(u64) -> u64,
) {
    if live.ans_main_bar == 0 {
        frame.x[0] = 0;
        return;
    }
    let nvmmu = live.ans_main_bar + 0x28000;
    let qbar = live.ans_queue_bar;
    match ep {
        // `0` INIT: program NVMMU TCB bases & 64 hardware tags (`63`).
        0 => {
            if io.nvme_admin_tcbs_pa != 0 && io.nvme_io_tcbs_pa != 0 {
                let _ = entry::guarded_write(nvmmu + 0x108, 4, io.nvme_admin_tcbs_pa & 0xffff_ffff);
                let _ = entry::guarded_write(nvmmu + 0x10c, 4, io.nvme_admin_tcbs_pa >> 32);
                let _ = entry::guarded_write(nvmmu + 0x110, 4, io.nvme_io_tcbs_pa & 0xffff_ffff);
                let _ = entry::guarded_write(nvmmu + 0x114, 4, io.nvme_io_tcbs_pa >> 32);
            }
            let _ = entry::guarded_write(nvmmu + 0x100, 4, 63);
            frame.x[0] = 0;
        }
        // `1` MAP_PAGES(qid, cid, tcb_template_ptr, pa_list_ptr, count)
        1 => {
            let qid = frame.x[0];
            let cid = frame.x[1] & 0x3f;
            let tpl_pa = maybe_va_to_pa(frame.x[2]);
            let pa_list = maybe_va_to_pa(frame.x[3]);
            let count = (frame.x[4] as usize).min(0x101);
            let tcb_base = if qid != 0 { io.nvme_io_tcbs_pa } else { io.nvme_admin_tcbs_pa };
            if nvme_write_block {
                // Defense-in-depth TCB gate (spec §9.8.1–9.8.3): xnu-12377 ignores `ep=1`'s return
                // value, so on any disallowed opcode or I/O `DMA_TO_DEVICE` write we rewrite
                // `TCB[cid]` to a zero-DMA header preserving `cid` (so ANS3 never posts `cid=0`),
                // and let the Stage-2 doorbell hook defang `SQE[cid]` in-place.
                let tcb_op = entry::guarded_read(tpl_pa, 1).unwrap_or(0xff) as u8;
                let dma_flags = entry::guarded_read(tpl_pa + 1, 1).unwrap_or(0xff) as u8;
                let is_io = qid != 0;
                if !nvme_ro::is_allowed_tcb_map(is_io, tcb_op, dma_flags, count) {
                    if tcb_base != 0 {
                        let dst = tcb_base + cid * 0x80;
                        let mut defanged_tcb = [0u8; 128];
                        nvme_ro::defang_tcb_in_place(&mut defanged_tcb, is_io, cid as u16);
                        // SAFETY: writing 128-byte zero-DMA NVMMU TCB slot preserving `cid`.
                        unsafe {
                            core::ptr::copy_nonoverlapping(defanged_tcb.as_ptr(), dst as *mut u8, 0x80);
                        }
                        entry::clean_invalidate_dcache(dst, 0x80);
                        unsafe { asm!("dsb sy", options(nostack)) };
                    }
                    hv_log!(
                        "[sptm-safety] DEFANGED NVMe TCB in MAP_PAGES (qid={} cid={} op={:#x} dma={:#x} cnt={})",
                        qid,
                        cid,
                        tcb_op,
                        dma_flags,
                        count,
                    );
                    frame.x[0] = 0;
                    return;
                }
                if is_io && !io.nvme_first_read_logged {
                    io.nvme_first_read_logged = true;
                    let hdr = entry::guarded_read(tpl_pa, 4).unwrap_or(0);
                    hv_log!("[sptm-nvme] first RO I/O Read MAP_PAGES cid={} tcb0..3={:#010x}", cid, hdr);
                }
            }
            if tcb_base != 0 && io.nvme_prp_scratch_pa != 0 {
                let dst = tcb_base + cid * 0x80;
                // SAFETY: copying 128-byte TCB template into NVMMU TCB slot.
                unsafe { core::ptr::copy_nonoverlapping(tpl_pa as *const u8, dst as *mut u8, 0x80) };
                if nvme_write_block && qid != 0 {
                    // Strip `DMA_TO_DEVICE` (bit 1) on bidirectional APFS cache-pool reads (`0x03 -> 0x01`)
                    // so ANS3 NVMMU hardware physically forbids H2F writes on every I/O slot (`§9.8.2`).
                    let cur_dma = unsafe { read_volatile((dst + 1) as *const u8) };
                    let ro_dma = nvme_ro::sanitize_ro_tcb_dma_flags(true, cur_dma);
                    if ro_dma != cur_dma {
                        unsafe { write_volatile((dst + 1) as *mut u8, ro_dma) };
                    }
                }
                let prp1 = if count >= 1 {
                    unsafe { read_volatile(pa_list as *const u64) }
                } else {
                    0
                };
                if nvme_write_block && qid == 0 {
                    io.nvme_admin_buf_pa[cid as usize] = if count == 1 { prp1 } else { 0 };
                    io.nvme_identify_ctrl_mask &= !(1u64 << cid);
                }
                let prp2 = if count == 2 {
                    unsafe { read_volatile((pa_list + 8) as *const u64) }
                } else if count > 2 {
                    let slot = io.nvme_prp_scratch_pa + cid * 0x800;
                    for i in 1..count {
                        let p = unsafe { read_volatile((pa_list + (i as u64) * 8) as *const u64) };
                        unsafe { write_volatile((slot + ((i - 1) as u64) * 8) as *mut u64, p) };
                    }
                    entry::clean_dcache(slot, (count - 1) * 8);
                    slot
                } else {
                    0
                };
                unsafe {
                    write_volatile((dst + 0x18) as *mut u64, prp1);
                    write_volatile((dst + 0x20) as *mut u64, prp2);
                }
                entry::clean_dcache(dst, 0x80);
                unsafe { asm!("dsb sy", options(nostack)) };
            }
            frame.x[0] = 0;
        }
        // `2` UNMAP_PAGES(qid, cid, retry)
        2 => {
            let qid = frame.x[0];
            let cid = frame.x[1] & 0x3f;
            let retry = frame.x[2] != 0;
            let tcb_base = if qid != 0 { io.nvme_io_tcbs_pa } else { io.nvme_admin_tcbs_pa };
            if !retry {
                if tcb_base != 0 {
                    let dst = tcb_base + cid * 0x80;
                    unsafe { core::ptr::write_bytes(dst as *mut u8, 0, 0x80) };
                    entry::clean_dcache(dst, 0x80);
                    unsafe { asm!("dsb sy", options(nostack)) };
                }
                let _ = entry::guarded_write(nvmmu + 0x118, 4, cid);
            }
            let st_word = entry::guarded_read(nvmmu + 0x1120 + (cid / 4) * 4, 4).unwrap_or(0);
            let pending = (st_word >> ((cid % 4) * 5)) & 0xf;
            if pending == 0 {
                if nvme_write_block && qid == 0 && ((io.nvme_identify_ctrl_mask >> cid) & 1) != 0 {
                    io.nvme_identify_ctrl_mask &= !(1u64 << cid);
                    let buf_pa = io.nvme_admin_buf_pa[cid as usize];
                    io.nvme_admin_buf_pa[cid as usize] = 0;
                    if buf_pa != 0 {
                        let oncs_pa = buf_pa + nvme_ro::IDENTIFY_CTRL_ONCS_OFF;
                        entry::clean_invalidate_dcache(oncs_pa & !63, 64);
                        // SAFETY: `buf_pa` is the guest 4 KiB Identify Controller DMA page (`§9.8.8`).
                        let old_oncs = unsafe { read_volatile(oncs_pa as *const u16) };
                        let new_oncs = nvme_ro::mask_identify_controller_oncs(old_oncs);
                        if new_oncs != old_oncs {
                            unsafe { write_volatile(oncs_pa as *mut u16, new_oncs) };
                            entry::clean_invalidate_dcache(oncs_pa & !63, 64);
                            unsafe { asm!("dsb sy", options(nostack)) };
                            hv_log!(
                                "[sptm-nvme] masked Identify Controller ONCS DSM/TRIM: {:#06x} -> {:#06x}",
                                old_oncs,
                                new_oncs,
                            );
                        }
                    }
                } else if qid == 0 {
                    io.nvme_admin_buf_pa[cid as usize] = 0;
                }
                if io.nvme_prp_scratch_pa != 0 {
                    let slot = io.nvme_prp_scratch_pa + cid * 0x800;
                    unsafe { core::ptr::write_bytes(slot as *mut u8, 0, 0x800) };
                }
                frame.x[0] = 1; // done
            } else {
                frame.x[0] = 0; // retry
            }
        }
        // `4` Admin queues(ASQ_pa, ASQ_size, ACQ_pa, ACQ_size)
        4 => {
            io.nvme_asq_pa = frame.x[0];
            let aqa = (frame.x[1] & 0xffff) | ((frame.x[3] & 0xffff) << 16);
            let _ = entry::guarded_write(qbar + 0x24, 4, aqa);
            let _ = entry::guarded_write(qbar + 0x28, 8, frame.x[0]);
            let _ = entry::guarded_write(qbar + 0x30, 8, frame.x[2]);
            frame.x[0] = 0;
        }
        // `5` IOQA(IOSQ_size, IOCQ_size)
        5 => {
            let ioqa = (frame.x[0] & 0xffff) | ((frame.x[1] & 0xffff) << 16);
            let _ = entry::guarded_write(qbar + 0x1210, 4, ioqa);
            frame.x[0] = 0;
        }
        // `6` IOSQ(IOSQ_pa)
        6 => {
            io.nvme_iosq_pa = frame.x[0];
            let _ = entry::guarded_write(qbar + 0x1200, 8, frame.x[0]);
            frame.x[0] = 0;
        }
        // `7` IOCQ(IOCQ_pa)
        7 => {
            let _ = entry::guarded_write(qbar + 0x1208, 8, frame.x[0]);
            frame.x[0] = 0;
        }
        _ => frame.x[0] = 0,
    }
}

/// Stage-2 ANS3 doorbell filter enforcing strict Read-Only allowlist + zero-desync in-place SQE
/// defanging across all namespaces (`docs/hw-specs/apple-m4-el2-gxf-sptm.md` §9.8).
///
/// Returns `true` if the guest MMIO write should be forwarded to hardware (either an allowed
/// command/control write, or a defanged SQE that hardware will immediately reject with a genuine
/// NVMe error CQE), or `false` to swallow the write completely (legacy SQ doorbells / invalid CID).
pub fn filter_ans3_doorbell_write(
    io: &mut SptmIoState,
    live: &LivePlatformMap,
    nvme_write_block: bool,
    managed_start: u64,
    managed_end: u64,
    ipa: u64,
    width: u8,
    val: u64,
) -> bool {
    if !nvme_write_block {
        return true;
    }
    let main_bar = live.ans_main_bar;
    let qbar = live.ans_queue_bar;
    if main_bar == 0 {
        return false;
    }

    // 1. `LINEAR_SQ_CTRL` (`+0x24908`, 32-bit) passes through so controller reset/init works cleanly.
    if ipa == main_bar + nvme_ro::ANS3_LINEAR_SQ_CTRL_OFF && width == 4 {
        return true;
    }

    // 2. Completion queue head doorbells (`+0x1004` ACQ_HEAD, `+0x100c` IOCQ_HEAD) always pass through.
    let is_cq_head = ipa == main_bar + nvme_ro::ANS3_LEGACY_ACQ_HEAD_OFF
        || ipa == main_bar + nvme_ro::ANS3_LEGACY_IOCQ_HEAD_OFF
        || (qbar != 0
            && (ipa == qbar + nvme_ro::ANS3_LEGACY_ACQ_HEAD_OFF
                || ipa == qbar + nvme_ro::ANS3_LEGACY_IOCQ_HEAD_OFF));
    if is_cq_head && width == 4 {
        return true;
    }

    // 3. Linear Admin/I/O SQ submission doorbells (`+0x2490c` ASQ_DB, `+0x24910` IOSQ_DB).
    let is_lin_asq = ipa == main_bar + nvme_ro::ANS3_LINEAR_ASQ_DB_OFF && width == 4;
    let is_lin_iosq = ipa == main_bar + nvme_ro::ANS3_LINEAR_IOSQ_DB_OFF && width == 4;
    if is_lin_asq || is_lin_iosq {
        let is_io = is_lin_iosq;
        let cid = val;
        let sq_pa = if is_io { io.nvme_iosq_pa } else { io.nvme_asq_pa };
        let tcb_base = if is_io { io.nvme_io_tcbs_pa } else { io.nvme_admin_tcbs_pa };
        if cid >= nvme_ro::ANS3_MAX_CID || sq_pa == 0 {
            hv_log!(
                "[sptm-safety] BLOCKED NVMe linear DB (uninit/oob is_io={} cid={} sq={:#x})",
                is_io,
                cid,
                sq_pa,
            );
            return false;
        }
        let sqe_pa = sq_pa.saturating_add(cid * 64);
        if managed_start != 0 && (sqe_pa < managed_start || sqe_pa.saturating_add(64) > managed_end) {
            hv_log!(
                "[sptm-safety] BLOCKED NVMe linear DB (SQE outside guest DRAM sqe_pa={:#x})",
                sqe_pa,
            );
            return false;
        }
        let mut sqe = [0u8; 64];
        for (i, dst) in sqe.iter_mut().enumerate() {
            // SAFETY: `sqe_pa` is validated inside guest DRAM (WB cache-coherent with EL1 writes).
            *dst = unsafe { read_volatile((sqe_pa + i as u64) as *const u8) };
        }
        if nvme_ro::is_allowed_sqe(is_io, &sqe) {
            if !is_io && nvme_ro::is_identify_controller_sqe(&sqe) {
                io.nvme_identify_ctrl_mask |= 1u64 << cid;
            }
            return true;
        }
        let orig_op = sqe[0];
        let sqe_cid = u16::from_le_bytes([sqe[2], sqe[3]]);
        let orig_nsid = u32::from_le_bytes([sqe[4], sqe[5], sqe[6], sqe[7]]);
        let cdw10 = u32::from_le_bytes([sqe[40], sqe[41], sqe[42], sqe[43]]);
        let cdw11 = u32::from_le_bytes([sqe[44], sqe[45], sqe[46], sqe[47]]);
        let cdw12 = u32::from_le_bytes([sqe[48], sqe[49], sqe[50], sqe[51]]);

        // Surgical read-only allowlist & zero-touch virtualization for Apple ANS3 Admin `0xd8`
        // (`Tunnel`) subcommands (`§9.8.3`):
        // - `0x38` (`GET_NAND_ID`), `0x37` (`GET_NAND_GEOM`), `0xba` (geometry v2): strictly
        //   read-only queries passed through to hardware.
        // - `0x06` (`SET_TIME`), `0x120` (`SET_OS_BUILD_STR`), `0x121` (with `buf2 == NULL`):
        //   virtualized to zero-DMA read-only `Get Features (0x0a) fid=0x07` (`Success`) +
        //   `buf1[+0x4c] = 0` so ANS3 firmware never receives telemetry writes while controller
        //   bring-up succeeds cleanly with zero CQ desync!
        let mut tunnel_subcmd: Option<u32> = None;
        let mut virtualize_admin_success = false;
        if !is_io && orig_op == nvme_ro::ADMIN_TUNNEL {
            let buf1_pa = nvme_ro::tunnel_buf1_pa(&sqe);
            let buf1_in_dram = buf1_pa != 0
                && (buf1_pa & 3) == 0
                && (managed_start == 0
                    || (buf1_pa >= managed_start
                        && buf1_pa.saturating_add(nvme_ro::TUNNEL_STATUS_OFF + 4) <= managed_end));
            if cdw10 == 1 && buf1_in_dram {
                // SAFETY: `buf1_pa` is 4-byte aligned and validated inside guest DRAM.
                let subcmd = unsafe { read_volatile((buf1_pa + nvme_ro::TUNNEL_SUBCMD_OFF) as *const u32) };
                tunnel_subcmd = Some(subcmd);
                if nvme_ro::is_allowed_tunnel_subcmd(subcmd) {
                    hv_log!(
                        "[sptm-nvme] ALLOWED RO NVMe ADMIN tunnel cid={} subcmd={:#x} buf1={:#x}",
                        cid,
                        subcmd,
                        buf1_pa,
                    );
                    return true;
                }
                if nvme_ro::is_virtual_success_tunnel_subcmd(subcmd) && nvme_ro::tunnel_has_no_buf2(&sqe) {
                    let status_pa = buf1_pa + nvme_ro::TUNNEL_STATUS_OFF;
                    // SAFETY: `status_pa` lies inside validated guest DRAM `buf1`.
                    unsafe { write_volatile(status_pa as *mut u32, 0) };
                    entry::clean_invalidate_dcache(status_pa, 4);
                    virtualize_admin_success = true;
                }
            }
        }

        // Preserve the effective command ID (`sqe_cid`, falling back to linear slot `cid`) in BOTH
        // `TCB[cid]+0x02` and `SQE[cid]+0x02` so ANS3 hardware posts a genuine CQE for the exact
        // `cid` instead of `cid=0` (`Illegal CID/index`, spec §9.8.3).
        let eff_cid = if sqe_cid != 0 || cid == 0 { sqe_cid } else { cid as u16 };

        // Rewrite NVMMU TCB[cid] to a strictly zero-DMA header preserving `cid`.
        if tcb_base != 0 {
            let tcb_dst = tcb_base + cid * 0x80;
            let mut defanged_tcb = [0u8; 128];
            nvme_ro::defang_tcb_in_place(&mut defanged_tcb, is_io, eff_cid);
            // SAFETY: writing EL2-allocated 128-byte zero-DMA NVMMU TCB slot.
            unsafe { core::ptr::copy_nonoverlapping(defanged_tcb.as_ptr(), tcb_dst as *mut u8, 0x80) };
            entry::clean_invalidate_dcache(tcb_dst, 0x80);
        }
        // Rewrite SQE[cid] in-place (preserving `eff_cid`) to either zero-DMA read-only Success
        // (`Get Features fid=0x07` for virtualized boot telemetry) or rejected zero-DMA Error.
        sqe[2..4].copy_from_slice(&eff_cid.to_le_bytes());
        if virtualize_admin_success {
            nvme_ro::defang_admin_sqe_to_success(&mut sqe);
        } else {
            nvme_ro::defang_sqe_in_place(&mut sqe, is_io);
        }
        for (i, &b) in sqe.iter().enumerate() {
            // SAFETY: writing defanged 64-byte SQE back to validated guest SQ slot.
            unsafe { write_volatile((sqe_pa + i as u64) as *mut u8, b) };
        }
        entry::clean_invalidate_dcache(sqe_pa, 64);
        // SAFETY: ensure defanged TCB and defanged SQE are visible to ANS3 before ringing doorbell.
        unsafe { asm!("dsb sy", options(nostack)) };

        if let Some(sub) = tunnel_subcmd {
            hv_log!(
                "[sptm-safety] {} NVMe ADMIN tunnel cid={} sqe_cid={} subcmd={:#x} cdw10={:#x} cdw11={:#x} cdw12={:#x}",
                if virtualize_admin_success { "VIRTUALIZED(OK)" } else { "DEFANGED(ERR)" },
                cid,
                eff_cid,
                sub,
                cdw10,
                cdw11,
                cdw12,
            );
        } else {
            hv_log!(
                "[sptm-safety] DEFANGED NVMe {} cmd cid={} sqe_cid={} op={:#x} nsid={} cdw10={:#x} cdw11={:#x} cdw12={:#x}",
                if is_io { "IO" } else { "ADMIN" },
                cid,
                eff_cid,
                orig_op,
                orig_nsid,
                cdw10,
                cdw11,
                cdw12,
            );
        }
        return true;
    }

    // 4. Fail-closed on legacy SQ doorbells (`+0x1000`/`+0x1008`) or wide/straddling writes.
    hv_log!(
        "[sptm-safety] BLOCKED legacy/straddling NVMe DB write ipa={:#x} width={} val={:#x}",
        ipa,
        width,
        val,
    );
    false
}

// -------------------------------------------------------------------------------------------------
// AGX UAT (`dom = 0, tbl = 7`, `ep = 0..12`) — Spec §5.4.6 & §9.3.4
// -------------------------------------------------------------------------------------------------

fn uat_select_root(state_pa: u64, va: u64, va_width: u32) -> u64 {
    let ty = nc_rd64(state_pa + 0x00);
    let high = (va >> (va_width - 1)) & 1 != 0;
    if ty == 2 || ty == 8 || (ty == 4 && high) {
        nc_rd64(state_pa + 0x10) // ROOT1
    } else {
        nc_rd64(state_pa + 0x08) // ROOT0
    }
}

fn uat_walk_slot(root_pa: u64, va_raw: u64, va_width: u32, target_level: u8) -> Option<u64> {
    if root_pa == 0 || root_pa == 0xffff_ffff || root_pa == !0u64 || target_level < 1 || target_level > 3 {
        return None;
    }
    let va = va_raw & ((1u64 << va_width) - 1);
    let l1_mask = (1u64 << va_width.saturating_sub(37)) - 1;
    let l1_idx = (va >> 36) & l1_mask;
    let mut table_pa = root_pa & PA_MASK_16K;
    if target_level == 1 {
        return Some(table_pa + l1_idx * 8);
    }
    let l1_desc = nc_rd64(table_pa + l1_idx * 8);
    if (l1_desc & 0b11) != 0b11 {
        return None;
    }
    table_pa = l1_desc & PA_MASK_16K;
    let l2_idx = (va >> 25) & 0x7ff;
    if target_level == 2 {
        return Some(table_pa + l2_idx * 8);
    }
    let l2_desc = nc_rd64(table_pa + l2_idx * 8);
    if (l2_desc & 0b11) != 0b11 {
        return None;
    }
    table_pa = l2_desc & PA_MASK_16K;
    let l3_idx = (va >> 14) & 0x7ff;
    Some(table_pa + l3_idx * 8)
}

fn uat_make_leaf(pa: u64, options: u64, per_ctx: bool) -> u64 {
    let row = (options & 3) as usize;
    let col = ((options >> 8) & 3) as usize;
    let perm = u64::from(UAT_PERM_TABLE[row][col]);
    let attr: u64 = if (options & 4) != 0 {
        1
    } else if (options & 8) != 0 {
        2
    } else {
        0
    };
    let mut leaf = (pa & PA_MASK_16K)
        | (1u64 << 55) // Outer-Shareable / GPU shared
        | (1u64 << 10) // AF
        | 3u64         // L3 page
        | (attr << 2)
        | ((perm & 3) << 6);
    if per_ctx {
        leaf |= 1u64 << 11; // nG
    }
    if (perm & 4) != 0 {
        leaf |= 1u64 << 53; // PXN
    }
    if (perm & 8) != 0 {
        leaf |= 1u64 << 54; // UXN
    }
    leaf
}

fn uat_map_cont(live: &LivePlatformMap, state_pa: u64) -> u64 {
    let va_width = live.uat_va_width.clamp(36, 48);
    let ty = nc_rd64(state_pa + 0x00);
    let per_ctx = ty == 1 || ty == 4;
    let mut cur_va = nc_rd64(state_pa + 0x20);
    let seg_count = nc_rd64(state_pa + 0x28);
    let mut seg_idx = nc_rd64(state_pa + 0x30);
    let mut page_in_seg = nc_rd64(state_pa + 0x38);
    let options = nc_rd64(state_pa + 0x40);
    let budget = u64::from(live.uat_mapping_limit.clamp(1, 256));
    let mut done = 0u64;
    let mut replaced = false;

    while seg_idx < seg_count && done < budget {
        let seg_off = state_pa + 0x48 + seg_idx * 16;
        let first_pa = nc_rd64(seg_off);
        let page_count = nc_rd64(seg_off + 8);
        if page_in_seg >= page_count {
            seg_idx += 1;
            page_in_seg = 0;
            continue;
        }
        let root_pa = uat_select_root(state_pa, cur_va, va_width);
        if let Some(slot) = uat_walk_slot(root_pa, cur_va, va_width, 3) {
            if (nc_rd64(slot) & 1) != 0 {
                replaced = true;
            }
            let pa = first_pa + page_in_seg * PAGE_16K;
            nc_wr64(slot, uat_make_leaf(pa, options, per_ctx));
        }
        cur_va = cur_va.wrapping_add(PAGE_16K);
        page_in_seg += 1;
        done += 1;
        if page_in_seg >= page_count {
            seg_idx += 1;
            page_in_seg = 0;
        }
    }

    nc_wr64(state_pa + 0x20, cur_va);
    nc_wr64(state_pa + 0x30, seg_idx);
    nc_wr64(state_pa + 0x38, page_in_seg);
    if replaced {
        tlbi_vmalle1os();
    } else {
        unsafe { asm!("dsb oshst", options(nostack)) };
    }
    if seg_idx >= seg_count {
        nc_wr8(state_pa + 0x1a, 2); // IDLE
        0
    } else {
        nc_wr8(state_pa + 0x1a, 3); // MAP
        1
    }
}

fn uat_prepare_unmap_cont(live: &LivePlatformMap, state_pa: u64) -> u64 {
    let va_width = live.uat_va_width.clamp(36, 48);
    let mut cur_va = nc_rd64(state_pa + 0x20);
    let mut rem = nc_rd64(state_pa + 0x28);
    let start_va = nc_rd64(state_pa + 0x30);
    let slot_plus1 = nc_rd64(state_pa + 0x38);
    let budget = u64::from(live.uat_mapping_limit.clamp(1, 256));
    let mut done = 0u64;
    let mut fw_owned = false;

    while rem > 0 && done < budget {
        let root_pa = uat_select_root(state_pa, cur_va, va_width);
        if let Some(slot) = uat_walk_slot(root_pa, cur_va, va_width, 3) {
            let pte = nc_rd64(slot);
            if (pte & 1) != 0 {
                let attr = (pte >> 2) & 7;
                let ap = (pte >> 6) & 3;
                let pxn = (pte >> 53) & 1 != 0;
                let uxn = (pte >> 54) & 1 != 0;
                if attr == 0 && ((ap == 0 && uxn) || (ap == 1 && pxn && uxn)) {
                    nc_wr64(slot, pte | (1 << 3)); // FIRMWARE_OWNED
                    fw_owned = true;
                }
            }
        }
        cur_va = cur_va.wrapping_add(PAGE_16K);
        rem -= 1;
        done += 1;
    }
    nc_wr64(state_pa + 0x20, cur_va);
    nc_wr64(state_pa + 0x28, rem);
    unsafe { asm!("dsb oshst", options(nostack)) };
    if rem > 0 {
        return 1;
    }
    let total_pages = cur_va.wrapping_sub(start_va) >> 14;
    if live.sgx_handoff_base != 0 && slot_plus1 > 0 && total_pages > 0 {
        let hslot = (slot_plus1 - 1).min(0x40);
        let entry_pa = live.sgx_handoff_base + 0x20 + hslot * 0x18;
        let magic_fw = nc_rd64(live.sgx_handoff_base + 0x08);
        let cur_ctx = nc_rd32(live.sgx_handoff_base + 0x18);
        let active = hslot == 0x40 || u64::from(cur_ctx) == hslot;
        if fw_owned && magic_fw == UAT_MAGIC && active {
            nc_wr64(entry_pa + 0x08, start_va);
            nc_wr64(entry_pa + 0x10, total_pages * PAGE_16K);
            nc_wr64(entry_pa + 0x00, 1); // flush requested
            unsafe { asm!("dsb oshst", options(nostack)) };
            return 2;
        }
        nc_wr64(entry_pa + 0x08, 0xdead_0000_0000_0000 | (start_va & 0x0000_ffff_ffff_ffff));
        nc_wr64(entry_pa + 0x10, total_pages * PAGE_16K);
        nc_wr64(entry_pa + 0x00, 2);
        unsafe { asm!("dsb oshst", options(nostack)) };
    }
    0
}

fn uat_unmap_cont(live: &LivePlatformMap, state_pa: u64) -> u64 {
    let va_width = live.uat_va_width.clamp(36, 48);
    let seg_count = nc_rd64(state_pa + 0x28);
    let mut seg_idx = nc_rd64(state_pa + 0x30);
    let mut page_in_seg = nc_rd64(state_pa + 0x38);
    let budget = u64::from(live.uat_mapping_limit.clamp(1, 256));
    let mut done = 0u64;

    while seg_idx < seg_count && done < budget {
        let seg_off = state_pa + 0x250 + seg_idx * 16;
        let first_va = nc_rd64(seg_off);
        let page_count = nc_rd64(seg_off + 8);
        if page_in_seg >= page_count {
            seg_idx += 1;
            page_in_seg = 0;
            continue;
        }
        let va = first_va.wrapping_add(page_in_seg * PAGE_16K);
        let root_pa = uat_select_root(state_pa, va, va_width);
        if let Some(slot) = uat_walk_slot(root_pa, va, va_width, 3) {
            let pte = nc_rd64(slot);
            nc_wr64(slot, pte & !0b11);
        }
        page_in_seg += 1;
        done += 1;
        if page_in_seg >= page_count {
            seg_idx += 1;
            page_in_seg = 0;
        }
    }
    nc_wr64(state_pa + 0x30, seg_idx);
    nc_wr64(state_pa + 0x38, page_in_seg);
    tlbi_vmalle1os();
    if seg_idx >= seg_count {
        if live.sgx_handoff_base != 0 {
            let ctx_id = nc_rd16(state_pa + 0x18);
            let hslot = if ctx_id == 0xffff { 0x40u64 } else { u64::from(ctx_id).min(0x3f) };
            nc_wr64(live.sgx_handoff_base + 0x20 + hslot * 0x18, 0);
        }
        nc_wr8(state_pa + 0x1a, 2); // IDLE
        0
    } else {
        1
    }
}

pub fn handle_uat_table7(
    io: &mut SptmIoState,
    live: &LivePlatformMap,
    frame: &mut GuestFrame,
    ep: u32,
    maybe_va_to_pa: impl Fn(u64) -> u64,
) {
    let va_width = live.uat_va_width.clamp(36, 48);
    match ep {
        // `0` INIT_STATE(state_pa, root0, root1)
        0 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let root0 = frame.x[1];
            let root1 = frame.x[2];
            if state_pa != 0 {
                nc_zero(state_pa, PAGE_SIZE_16K);
                let ty: u64 = if root1 != 0xffff_ffff && root1 != !0u64 { 4 } else { 1 };
                nc_wr64(state_pa + 0x00, ty);
                nc_wr64(state_pa + 0x08, root0);
                nc_wr64(state_pa + 0x10, root1);
                nc_wr16(state_pa + 0x18, 0xffff);
                nc_wr8(state_pa + 0x1a, 2); // IDLE
                unsafe { asm!("dsb osh", options(nostack)) };
            }
            frame.x[0] = 0;
        }
        // `1` DESTROY_STATE(state_pa)
        1 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            if state_pa != 0 {
                nc_zero(state_pa, PAGE_SIZE_16K);
                nc_wr64(state_pa + 0x08, 0xffff_ffff);
                nc_wr64(state_pa + 0x10, 0xffff_ffff);
                nc_wr16(state_pa + 0x18, 0xffff);
                unsafe { asm!("dsb osh", options(nostack)) };
            }
            frame.x[0] = 0;
        }
        // `2` MAP_TABLE(state_pa, va, level, table_pa) / `3` UNMAP_TABLE(state_pa, va, level)
        2 | 3 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let va = frame.x[1];
            let level = frame.x[2] as u8;
            let root_pa = uat_select_root(state_pa, va, va_width);
            if let Some(slot) = uat_walk_slot(root_pa, va, va_width, level) {
                if ep == 2 {
                    let table_pa = frame.x[3] & PA_MASK_16K;
                    nc_wr64(slot, table_pa | 3);
                    unsafe { asm!("dsb oshst", options(nostack)) };
                } else {
                    nc_wr64(slot, 0);
                    tlbi_vmalle1os();
                }
            }
            frame.x[0] = 0;
        }
        // `4` MAP_BEGIN(state_pa, va, segs_pa, seg_count, options)
        4 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let va = frame.x[1];
            let segs_pa = maybe_va_to_pa(frame.x[2]);
            let seg_count = (frame.x[3] as usize).min(live.uat_segment_limit as usize).min(64);
            let options = frame.x[4];
            for i in 0..seg_count {
                // SAFETY: reading guest `{first_pa, page_count}` segment pair.
                let first_pa = unsafe { read_volatile((segs_pa + (i as u64) * 16) as *const u64) };
                let page_count = unsafe { read_volatile((segs_pa + (i as u64) * 16 + 8) as *const u64) };
                nc_wr64(state_pa + 0x48 + (i as u64) * 16, first_pa);
                nc_wr64(state_pa + 0x48 + (i as u64) * 16 + 8, page_count);
            }
            nc_wr64(state_pa + 0x20, va);
            nc_wr64(state_pa + 0x28, seg_count as u64);
            nc_wr64(state_pa + 0x30, 0);
            nc_wr64(state_pa + 0x38, 0);
            nc_wr64(state_pa + 0x40, options);
            nc_wr8(state_pa + 0x1a, 3);
            frame.x[0] = uat_map_cont(live, state_pa);
        }
        // `5` MAP_CONT(state_pa)
        5 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            frame.x[0] = uat_map_cont(live, state_pa);
        }
        // `6` PREPARE_UNMAP_BEGIN(state_pa, va, page_count)
        6 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let va = frame.x[1];
            let page_count = frame.x[2];
            let ctx_id = nc_rd16(state_pa + 0x18);
            let hslot = if ctx_id == 0xffff { 0x40u64 } else { u64::from(ctx_id).min(0x3f) };
            nc_wr8(state_pa + 0x1a, 4);
            nc_wr64(state_pa + 0x20, va);
            nc_wr64(state_pa + 0x28, page_count);
            nc_wr64(state_pa + 0x30, va);
            nc_wr64(state_pa + 0x38, if page_count != 0 { hslot + 1 } else { 0 });
            frame.x[0] = uat_prepare_unmap_cont(live, state_pa);
        }
        // `7` PREPARE_UNMAP_CONT(state_pa)
        7 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            frame.x[0] = uat_prepare_unmap_cont(live, state_pa);
        }
        // `8` UNMAP_BEGIN(state_pa, segs_pa, seg_count)
        8 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let segs_pa = maybe_va_to_pa(frame.x[1]);
            let seg_count = (frame.x[2] as usize).min(live.uat_segment_limit as usize).min(64);
            for i in 0..seg_count {
                let first_va = unsafe { read_volatile((segs_pa + (i as u64) * 16) as *const u64) };
                let page_count = unsafe { read_volatile((segs_pa + (i as u64) * 16 + 8) as *const u64) };
                nc_wr64(state_pa + 0x250 + (i as u64) * 16, first_va);
                nc_wr64(state_pa + 0x250 + (i as u64) * 16 + 8, page_count);
            }
            nc_wr64(state_pa + 0x28, seg_count as u64);
            nc_wr64(state_pa + 0x30, 0);
            nc_wr64(state_pa + 0x38, 0);
            nc_wr8(state_pa + 0x1a, 5);
            frame.x[0] = uat_unmap_cont(live, state_pa);
        }
        // `9` UNMAP_CONT(state_pa)
        9 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            frame.x[0] = uat_unmap_cont(live, state_pa);
        }
        // `10` SET_CONTEXT(state_pa, ctx_id)
        10 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            let ctx_id = frame.x[1] & 0x3f;
            if state_pa != 0 && live.sgx_gpu_region != 0 {
                let ty = nc_rd64(state_pa + 0x00);
                let root0 = nc_rd64(state_pa + 0x08);
                let root1 = if ty == 1 { io.uat_global_root_pa } else { nc_rd64(state_pa + 0x10) };
                let slot = live.sgx_gpu_region + ctx_id * 16;
                let t0 = if root0 != 0 && root0 != 0xffff_ffff && root0 != !0u64 {
                    (root0 & PA_MASK_16K) | (ctx_id << 48) | 1
                } else {
                    0
                };
                let t1 = if root1 != 0 && root1 != 0xffff_ffff && root1 != !0u64 {
                    (root1 & PA_MASK_16K) | (ctx_id << 48) | 1
                } else {
                    0
                };
                nc_wr64(slot, t0);
                nc_wr64(slot + 8, t1);
                nc_wr16(state_pa + 0x18, ctx_id as u16);
                tlbi_vmalle1os();
            }
            frame.x[0] = 0;
        }
        // `11` REMOVE_CONTEXT(state_pa)
        11 => {
            let state_pa = maybe_va_to_pa(frame.x[0]) & PA_MASK_16K;
            if state_pa != 0 && live.sgx_gpu_region != 0 {
                let ctx_id = u64::from(nc_rd16(state_pa + 0x18));
                if ctx_id < 64 {
                    let slot = live.sgx_gpu_region + ctx_id * 16;
                    nc_wr64(slot, 0);
                    nc_wr64(slot + 8, 0);
                    tlbi_aside1os(ctx_id);
                }
                nc_wr16(state_pa + 0x18, 0xffff);
            }
            frame.x[0] = 0;
        }
        // `12` GET_INFO(key 0..9) — exact table per spec §9.3.4
        12 => {
            let key = frame.x[0];
            let l1_bits = va_width.saturating_sub(37);
            frame.x[0] = match key {
                0 => u64::from(live.uat_mode),
                1 => if live.uat_mode == 0 { io.uat_global_state_pa } else { !0u64 },
                2 => if live.uat_mode == 1 { io.uat_global_state_pa } else { !0u64 },
                3 => u64::from(va_width - 1),
                4 => ((1u64 << l1_bits) - 1) << 36,
                5 => u64::from(live.uat_segment_limit),
                6 => 0,
                7 => 1u64 << va_width,
                8 => 0x250 + u64::from(live.uat_segment_limit) * 16,
                9 => io.uat_shared_l2_va,
                _ => 0,
            };
        }
        _ => frame.x[0] = 0,
    }
}
