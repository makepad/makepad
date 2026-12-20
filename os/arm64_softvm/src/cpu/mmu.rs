//! ARMv8.0 Stage-1 translation for the EL1&0 regime: 4 KiB granule only,
//! 2/3/4-level tables, 1 GiB and 2 MiB blocks, TBI, ASIDs and a split
//! direct-mapped TLB whose block entries are tracked per VA half so a
//! single `TLBI VA*` can remove every 4 KiB slice of a block.
use super::Cpu;
use crate::{GuestRam, SoftVmError};
use alloc::{boxed::Box, vec::Vec};

pub const TLB_ENTRIES: usize = 512;
pub const PERM_EL1_R: u8 = 1 << 0;
pub const PERM_EL1_W: u8 = 1 << 1;
pub const PERM_EL1_X: u8 = 1 << 2;
pub const PERM_EL0_R: u8 = 1 << 3;
pub const PERM_EL0_W: u8 = 1 << 4;
pub const PERM_EL0_X: u8 = 1 << 5;
pub const PERM_GLOBAL: u8 = 1 << 6;
pub const PERM_IS_RAM: u8 = 1 << 7;

const OA_MASK: u64 = 0x0000_ffff_ffff_f000;
const PAGE_NUMBER_BITS: u32 = 52;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessKind {
    Read,
    Write,
    Fetch,
}

impl AccessKind {
    pub fn perm(self, el: u8) -> u8 {
        let el1 = match self {
            AccessKind::Read => PERM_EL1_R,
            AccessKind::Write => PERM_EL1_W,
            AccessKind::Fetch => PERM_EL1_X,
        };
        if el == 0 {
            el1 << 3
        } else {
            el1
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TlbEntry {
    /// 4 KiB aligned PA of the page that `va_page` maps (one slice of a block).
    pub pa_base: u64,
    /// VA[55:12], sign-extended from bit 43 through bit 51.
    pub va_page: u64,
    /// Zero is never live; otherwise live while equal to `Cpu::tlb_gen`.
    pub gen: u32,
    pub asid: u16,
    pub perms: u8,
    /// 12, 21 or 30: the size of the leaf this slice came from.
    pub log2_size: u8,
    pub mair_attr: u8,
    pub sh: u8,
}

impl TlbEntry {
    pub fn is_global(&self) -> bool {
        self.perms & PERM_GLOBAL != 0
    }
    pub fn level(&self) -> u32 {
        leaf_level(self.log2_size)
    }
    fn is_high(&self) -> bool {
        (self.va_page >> 43) & 1 != 0
    }
}

pub fn leaf_level(log2_size: u8) -> u32 {
    match log2_size {
        30 => 1,
        21 => 2,
        _ => 3,
    }
}

/// Page-number mask that keeps the bits naming one leaf of `log2_size`.
pub fn block_mask_pages(log2_size: u8) -> u64 {
    !((1u64 << (log2_size.clamp(12, 30) - 12)) - 1)
}

/// Canonical page number of an untagged VA, or of TLBI's `Xt[43:0]` (VA[55:12]).
pub fn canonical_page(va_55_12: u64) -> u64 {
    (((va_55_12 << 20) as i64 >> 20) as u64) & ((1 << PAGE_NUMBER_BITS) - 1)
}

/// The translation regime that a VA selects: untagged VA, table base and TxSZ.
struct Regime {
    untagged: u64,
    ttbr: u64,
    txsz: u32,
}

fn regime(cpu: &Cpu, va: u64) -> Result<Regime, u32> {
    let tcr = cpu.tcr_el1;
    let high = (va >> 55) & 1 != 0;
    let (tbi, epd, txsz, granule_ok, ttbr) = if high {
        ((tcr >> 38) & 1 != 0, (tcr >> 23) & 1 != 0, ((tcr >> 16) & 63) as u32, (tcr >> 30) & 3 == 2, cpu.ttbr1_el1)
    } else {
        ((tcr >> 37) & 1 != 0, (tcr >> 7) & 1 != 0, (tcr & 63) as u32, (tcr >> 14) & 3 == 0, cpu.ttbr0_el1)
    };
    let untagged = if tbi { ((va << 8) as i64 >> 8) as u64 } else { va };
    if epd || !(16..=39).contains(&txsz) || !granule_ok {
        return Err(0x04);
    }
    // Every bit from the top of the VA range up must repeat the half selector.
    let top = (untagged as i64) >> (64 - txsz);
    if top != if high { -1 } else { 0 } {
        return Err(0x04);
    }
    Ok(Regime { untagged, ttbr, txsz })
}

fn oa_bits(cpu: &Cpu) -> u32 {
    match (cpu.tcr_el1 >> 32) & 7 {
        0 => 32,
        1 => 36,
        _ => 40,
    }
}

/// Walks the tables for `r`. Returns the leaf as a TLB entry (without `gen`)
/// or a fault status code that already carries its level.
fn walk(cpu: &Cpu, ram: &GuestRam, r: &Regime) -> Result<TlbEntry, u32> {
    let va_bits = 64 - r.txsz;
    let oa = oa_bits(cpu);
    let root = r.ttbr & 0x0000_ffff_ffff_fffe;
    if root >> oa != 0 {
        return Err(0x00);
    }
    let start: u32 = match va_bits {
        40..=48 => 0,
        31..=39 => 1,
        _ => 2,
    };
    let entries = 1u64 << (va_bits - (39 - 9 * start));
    let align = (entries * 8).max(64);
    let mut table = root & !(align - 1);
    let (mut ap_table, mut pxn_table, mut uxn_table) = (0u8, false, false);
    let mut level = start;
    let (desc, pa, log2_size) = loop {
        let shift = 39 - 9 * level;
        let idx = (r.untagged >> shift) & if level == start { entries - 1 } else { 511 };
        let desc = ram.try_read_u64(table + idx * 8).map_err(|_| 0x14 | level)?;
        if desc & 1 == 0 {
            return Err(0x04 | level);
        }
        let out = desc & OA_MASK;
        if level < 3 && desc & 2 != 0 {
            if out >> oa != 0 {
                return Err(level);
            }
            ap_table |= ((desc >> 61) & 3) as u8;
            pxn_table |= (desc >> 59) & 1 != 0;
            uxn_table |= (desc >> 60) & 1 != 0;
            table = out;
            level += 1;
            continue;
        }
        if level == 0 || (level == 3 && desc & 2 == 0) {
            return Err(0x04 | level);
        }
        if out >> oa != 0 {
            return Err(level);
        }
        let block_mask = (1u64 << shift) - 1;
        break (desc, (out & !block_mask) | (r.untagged & block_mask), shift as u8);
    };
    if desc & (1 << 10) == 0 {
        return Err(0x08 | level);
    }
    let el0_data = (desc >> 6) & 1 != 0 && ap_table & 1 == 0;
    let ro = (desc >> 7) & 1 != 0 || ap_table & 2 != 0;
    let pxn = (desc >> 53) & 1 != 0 || pxn_table;
    let uxn = (desc >> 54) & 1 != 0 || uxn_table;
    let wxn = (cpu.sctlr_el1 >> 19) & 1 != 0;
    let el0_w = el0_data && !ro;
    let writable_xn = wxn && !ro;
    let pa_base = pa & !4095;
    let flags = [
        (true, PERM_EL1_R),
        (!ro, PERM_EL1_W),
        (!pxn && !el0_w && !writable_xn, PERM_EL1_X),
        (el0_data, PERM_EL0_R),
        (el0_w, PERM_EL0_W),
        (!uxn && !writable_xn, PERM_EL0_X),
        (desc & (1 << 11) == 0, PERM_GLOBAL),
        (ram.contains_range(pa_base, 4096), PERM_IS_RAM),
    ];
    let perms = flags.iter().filter(|(on, _)| *on).fold(0, |acc, (_, bit)| acc | bit);
    Ok(TlbEntry {
        pa_base,
        va_page: canonical_page(r.untagged >> 12),
        gen: 0,
        asid: cpu.cur_asid,
        perms,
        log2_size,
        mair_attr: ((cpu.mair_el1 >> (((desc >> 2) & 7) * 8)) & 0xff) as u8,
        sh: ((desc >> 8) & 3) as u8,
    })
}

pub struct SoftTlb {
    pub itlb: Box<[TlbEntry; TLB_ENTRIES]>,
    pub dtlb: Box<[TlbEntry; TLB_ENTRIES]>,
    /// Live entries with `log2_size > 12` in the low (bit 43 clear) VA half.
    pub large_entries_lo: u16,
    /// Live entries with `log2_size > 12` in the high VA half.
    pub large_entries_hi: u16,
}

fn alloc_tlb() -> Result<Box<[TlbEntry; TLB_ENTRIES]>, SoftVmError> {
    let mut entries = Vec::new();
    entries.try_reserve_exact(TLB_ENTRIES).map_err(|_| SoftVmError::OutOfMemory)?;
    entries.resize(TLB_ENTRIES, TlbEntry::default());
    entries.into_boxed_slice().try_into().map_err(|_| SoftVmError::OutOfMemory)
}

impl SoftTlb {
    pub fn new() -> Result<Self, SoftVmError> {
        Ok(Self { itlb: alloc_tlb()?, dtlb: alloc_tlb()?, large_entries_lo: 0, large_entries_hi: 0 })
    }

    fn large_counter(&mut self, high: bool) -> &mut u16 {
        if high {
            &mut self.large_entries_hi
        } else {
            &mut self.large_entries_lo
        }
    }

    pub fn large_entries(&self, high: bool) -> u16 {
        if high {
            self.large_entries_hi
        } else {
            self.large_entries_lo
        }
    }

    pub fn insert(&mut self, fetch: bool, entry: TlbEntry, cur_gen: u32) {
        let slot = (entry.va_page & (TLB_ENTRIES as u64 - 1)) as usize;
        let old = if fetch { self.itlb[slot] } else { self.dtlb[slot] };
        if old.gen == cur_gen && old.gen != 0 && old.log2_size > 12 {
            let counter = self.large_counter(old.is_high());
            *counter = counter.saturating_sub(1);
        }
        if entry.log2_size > 12 {
            let counter = self.large_counter(entry.is_high());
            *counter = counter.saturating_add(1);
        }
        let new = TlbEntry { gen: cur_gen, ..entry };
        if fetch {
            self.itlb[slot] = new;
        } else {
            self.dtlb[slot] = new;
        }
    }

    /// Clears every live entry in `slots` that `kill` selects, keeping the counters exact.
    fn retain(&mut self, cur_gen: u32, slots: core::ops::Range<usize>, kill: impl Fn(&TlbEntry) -> bool) {
        let (mut lo, mut hi) = (0u16, 0u16);
        for tlb in [&mut self.itlb, &mut self.dtlb] {
            for entry in &mut tlb[slots.clone()] {
                if entry.gen == cur_gen && entry.gen != 0 && kill(entry) {
                    if entry.log2_size > 12 {
                        if entry.is_high() {
                            hi += 1;
                        } else {
                            lo += 1;
                        }
                    }
                    entry.gen = 0;
                }
            }
        }
        self.large_entries_lo = self.large_entries_lo.saturating_sub(lo);
        self.large_entries_hi = self.large_entries_hi.saturating_sub(hi);
    }

    /// `TLBI VMALLE1*` and every TCR/SCTLR write: drops all entries.
    pub fn flush_all(&mut self, cpu: &mut Cpu) {
        if cpu.tlb_gen == u32::MAX {
            for tlb in [&mut self.itlb, &mut self.dtlb] {
                for entry in tlb.iter_mut() {
                    entry.gen = 0;
                }
            }
        }
        cpu.bump_tlb_gen();
        self.large_entries_lo = 0;
        self.large_entries_hi = 0;
    }

    /// `TLBI ASIDE1*`: drops the non-global entries of one ASID.
    pub fn flush_asid(&mut self, asid: u16, cur_gen: u32) {
        self.retain(cur_gen, 0..TLB_ENTRIES, |e| !e.is_global() && e.asid == asid);
    }

    /// `TLBI VA(A)(L)E1*`: `xt[43:0]` is VA[55:12]. Any slice of a block that
    /// contains the page is removed with the page.
    pub fn flush_va(&mut self, xt: u64, match_asid: Option<u16>, cur_gen: u32) {
        let va_page = canonical_page(xt);
        let asid_ok = |e: &TlbEntry| match_asid.is_none_or(|asid| e.is_global() || e.asid == asid);
        if self.large_entries((va_page >> 43) & 1 != 0) > 0 {
            self.retain(cur_gen, 0..TLB_ENTRIES, |e| {
                let mask = block_mask_pages(e.log2_size);
                asid_ok(e) && e.va_page & mask == va_page & mask
            });
        } else {
            let slot = (va_page & (TLB_ENTRIES as u64 - 1)) as usize;
            self.retain(cur_gen, slot..slot + 1, |e| asid_ok(e) && e.va_page == va_page);
        }
    }

    fn lookup(&self, cpu: &Cpu, fetch: bool, va_page: u64) -> Option<TlbEntry> {
        let tlb = if fetch { &self.itlb } else { &self.dtlb };
        let e = tlb[(va_page & (TLB_ENTRIES as u64 - 1)) as usize];
        (e.gen == cpu.tlb_gen && e.gen != 0 && e.va_page == va_page && (e.is_global() || e.asid == cpu.cur_asid))
            .then_some(e)
    }

    /// Translates `va` for an access of `kind` with the permissions of `el`.
    /// With the MMU off the PA is the VA. Errors are fault status codes.
    #[inline]
    pub fn translate(&mut self, cpu: &Cpu, ram: &GuestRam, va: u64, kind: AccessKind, el: u8) -> Result<u64, u32> {
        if cpu.sctlr_el1 & 1 == 0 {
            return Ok(va);
        }
        let r = regime(cpu, va)?;
        let fetch = kind == AccessKind::Fetch;
        let page = canonical_page(r.untagged >> 12);
        let entry = match self.lookup(cpu, fetch, page) {
            Some(entry) => entry,
            None => {
                let entry = walk(cpu, ram, &r)?;
                self.insert(fetch, entry, cpu.tlb_gen);
                entry
            }
        };
        if entry.perms & kind.perm(el) == 0 {
            return Err(0x0c | entry.level());
        }
        Ok(entry.pa_base | (r.untagged & 4095))
    }

    pub fn translate_fetch(&mut self, cpu: &Cpu, ram: &GuestRam, va: u64) -> Result<u64, u32> {
        self.translate(cpu, ram, va, AccessKind::Fetch, cpu.el)
    }
}

/// `AT S1E{0,1}{R,W}`: the `PAR_EL1` value. Never raises an exception.
pub fn address_translate(cpu: &Cpu, ram: &GuestRam, va: u64, el: u8, write: bool) -> u64 {
    if cpu.sctlr_el1 & 1 == 0 {
        return if va >> 40 != 0 { 1 } else { (va & 0x0000_00ff_ffff_f000) | (2 << 7) };
    }
    let kind = if write { AccessKind::Write } else { AccessKind::Read };
    let result = regime(cpu, va).and_then(|r| {
        let entry = walk(cpu, ram, &r)?;
        if entry.perms & kind.perm(el) == 0 {
            Err(0x0c | entry.level())
        } else {
            Ok(entry)
        }
    });
    match result {
        Ok(e) => (u64::from(e.mair_attr) << 56) | (e.pa_base & OA_MASK) | (u64::from(e.sh) << 7),
        Err(fsc) => 1 | ((u64::from(fsc) & 0x3f) << 1),
    }
}
