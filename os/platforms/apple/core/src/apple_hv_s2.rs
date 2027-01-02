//! Pure `#![no_std]` ARMv8.4/v9.2 16 KiB Stage-2 MMU tables, `ESR_EL2` trap decoder, ARM64
//! load/store fallback decoder (`ISV == 0`), and software DART / AGX UAT walkers.
//!
//! Allocation-free and `#![forbid(unsafe_code)]`, shared identically between the bare-metal EL2
//! hypervisor (`os/platforms/apple/hv`) and host unit tests.
#![forbid(unsafe_code)]

use crate::apple_silicon::{BLOCK_SIZE_32M, ENTRIES_PER_16K_TABLE, PAGE_SIZE_16K};
use core::sync::atomic::{fence, Ordering};

const PAGE_U64: u64 = PAGE_SIZE_16K as u64;
const PAGE_MASK: u64 = !(PAGE_U64 - 1);
const BLOCK_MASK: u64 = !(BLOCK_SIZE_32M - 1);
const OA_MASK_16K: u64 = 0x0000_ffff_ffff_c000;
const OA_MASK_32M: u64 = 0x0000_ffff_fe00_0000;

const DESC_VALID: u64 = 1 << 0;
const DESC_TABLE_OR_PAGE: u64 = 1 << 1;
const DESC_AF: u64 = 1 << 10;
const DESC_SH_INNER: u64 = 0b11 << 8;
const DESC_XN_NONE_EL1_EL0: u64 = 0b10 << 53;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S2Error {
    InvalidAddressWidth,
    Misaligned,
    OutOfRange,
    PoolExhausted,
    InvalidTable,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S2MemAttr {
    DeviceNGnRnE = 0b0000,
    DeviceNGnRE = 0b0001,
    NormalNc = 0b0101,
    NormalWb = 0b1111,
}

impl S2MemAttr {
    pub const fn from_bits(v: u8) -> Self {
        match v & 0xf {
            0b0000 => Self::DeviceNGnRnE,
            0b0001 => Self::DeviceNGnRE,
            0b0101 => Self::NormalNc,
            _ => Self::NormalWb,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum S2Perm {
    None = 0b00,
    ReadOnly = 0b01,
    WriteOnly = 0b10,
    ReadWrite = 0b11,
}

impl S2Perm {
    pub const fn from_bits(v: u8) -> Self {
        match v & 0b11 {
            0b00 => Self::None,
            0b01 => Self::ReadOnly,
            0b10 => Self::WriteOnly,
            _ => Self::ReadWrite,
        }
    }
}

/// Encodes `VTCR_EL2` for 16 KiB Stage-2 translation starting at Level 1 (`SL0 = 0b10`).
///
/// Covers `ipa_bits` in `37..=47` with a single 16 KiB L1 root table (no concatenated root tables).
/// On Apple M1–M4 (`t8103`..`t8132`), DRAM sits above `0x100_0000_0000` (bit 40 set), so
/// `ipa_bits = 42` (`T0SZ = 22`, 4 TiB IPA space) is the standard minimum.
pub const fn vtcr_el2_16k(ipa_bits: u8, ps_bits: u8) -> Result<u64, S2Error> {
    if ipa_bits < 37 || ipa_bits > 47 {
        return Err(S2Error::InvalidAddressWidth);
    }
    let ps = match ps_bits {
        32 => 0b000u64,
        36 => 0b001,
        40 => 0b010,
        42 => 0b011,
        44 => 0b100,
        48 => 0b101,
        _ => return Err(S2Error::InvalidAddressWidth),
    };
    let t0sz = (64 - ipa_bits) as u64;
    let sl0 = 0b10u64 << 6; // Level 1 starting level for 16 KiB granule
    let irgn0 = 0b01u64 << 8; // WB-RA-WA
    let orgn0 = 0b01u64 << 10; // WB-RA-WA
    let sh0 = 0b11u64 << 12; // Inner Shareable
    let tg0 = 0b10u64 << 14; // 16 KiB granule
    let res1 = 1u64 << 31;
    Ok(res1 | (ps << 16) | tg0 | sh0 | orgn0 | irgn0 | sl0 | t0sz)
}

/// Decodes `ID_AA64MMFR0_EL1.PARange` (`[3:0]`) to physical address width in bits.
pub const fn parange_to_bits(parange: u64) -> u8 {
    match parange & 0xf {
        0 => 32,
        1 => 36,
        2 => 40,
        3 => 42,
        4 => 44,
        5 => 48,
        _ => 42,
    }
}

pub const fn s2_table_desc(next_table_pa: u64) -> u64 {
    (next_table_pa & OA_MASK_16K) | DESC_TABLE_OR_PAGE | DESC_VALID
}

pub const fn s2_leaf_attrs(attr: S2MemAttr, perm: S2Perm, exec: bool) -> u64 {
    let memattr = (attr as u64) << 2;
    let s2ap = (perm as u64) << 6;
    let xn = if exec { 0 } else { DESC_XN_NONE_EL1_EL0 };
    xn | DESC_AF | DESC_SH_INNER | s2ap | memattr
}

pub const fn s2_l2_block_desc(pa: u64, attr: S2MemAttr, perm: S2Perm, exec: bool) -> u64 {
    (pa & OA_MASK_32M) | s2_leaf_attrs(attr, perm, exec) | DESC_VALID
}

pub const fn s2_l3_page_desc(pa: u64, attr: S2MemAttr, perm: S2Perm, exec: bool) -> u64 {
    (pa & OA_MASK_16K) | s2_leaf_attrs(attr, perm, exec) | DESC_TABLE_OR_PAGE | DESC_VALID
}

#[inline]
pub const fn s2_l1_index(ipa: u64) -> usize {
    ((ipa >> 36) & 0x7ff) as usize
}

#[inline]
pub const fn s2_l2_index(ipa: u64) -> usize {
    ((ipa >> 25) & 0x7ff) as usize
}

#[inline]
pub const fn s2_l3_index(ipa: u64) -> usize {
    ((ipa >> 14) & 0x7ff) as usize
}

/// Backing 16 KiB table page pool for [`Stage2Tables`].
pub trait S2PagePool {
    fn alloc_zeroed(&mut self) -> Option<usize>;
    fn table_pa(&self, idx: usize) -> u64;
    fn pa_to_idx(&self, pa: u64) -> Option<usize>;
    fn table(&self, idx: usize) -> &[u64; ENTRIES_PER_16K_TABLE];
    fn table_mut(&mut self, idx: usize) -> &mut [u64; ENTRIES_PER_16K_TABLE];
    /// Writes entry `slot` of table `idx`, which another core may be walking. A core that sees
    /// `desc` must also see every store before it: the entries of the table `desc` points to.
    fn publish(&mut self, idx: usize, slot: usize, desc: u64) {
        fence(Ordering::Release);
        self.table_mut(idx)[slot] = desc;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct S2Translation {
    pub pa: u64,
    pub perm: S2Perm,
    pub attr: S2MemAttr,
    pub exec: bool,
    pub is_block_32m: bool,
}

/// 3-level (L1 -> L2 -> L3) 16 KiB Stage-2 page-table manager.
#[derive(Clone, Copy, Debug)]
pub struct Stage2Tables {
    root_idx: usize,
    ipa_bits: u8,
}

impl Stage2Tables {
    pub fn new(pool: &mut impl S2PagePool, ipa_bits: u8) -> Result<Self, S2Error> {
        if !(37..=47).contains(&ipa_bits) {
            return Err(S2Error::InvalidAddressWidth);
        }
        let root_idx = pool.alloc_zeroed().ok_or(S2Error::PoolExhausted)?;
        Ok(Self { root_idx, ipa_bits })
    }

    pub fn root_pa(&self, pool: &impl S2PagePool) -> u64 {
        pool.table_pa(self.root_idx)
    }

    pub const fn ipa_bits(&self) -> u8 {
        self.ipa_bits
    }

    const fn ipa_limit(&self) -> u64 {
        1u64 << self.ipa_bits
    }

    fn ensure_l2(&self, pool: &mut impl S2PagePool, l1_idx: usize) -> Result<usize, S2Error> {
        let entry = pool.table(self.root_idx)[l1_idx];
        if entry & 0b11 == 0b11 {
            return pool.pa_to_idx(entry & OA_MASK_16K).ok_or(S2Error::InvalidTable);
        }
        let l2_idx = pool.alloc_zeroed().ok_or(S2Error::PoolExhausted)?;
        let l2_pa = pool.table_pa(l2_idx);
        pool.publish(self.root_idx, l1_idx, s2_table_desc(l2_pa));
        Ok(l2_idx)
    }

    /// Maps one 32 MiB block at L2.
    pub fn map_block_32m(
        &self,
        pool: &mut impl S2PagePool,
        ipa: u64,
        pa: u64,
        attr: S2MemAttr,
        perm: S2Perm,
        exec: bool,
    ) -> Result<(), S2Error> {
        if ipa & !BLOCK_MASK != 0 || pa & !BLOCK_MASK != 0 {
            return Err(S2Error::Misaligned);
        }
        if ipa.checked_add(BLOCK_SIZE_32M).is_none_or(|e| e > self.ipa_limit()) {
            return Err(S2Error::OutOfRange);
        }
        let l2_idx = self.ensure_l2(pool, s2_l1_index(ipa))?;
        pool.publish(l2_idx, s2_l2_index(ipa), s2_l2_block_desc(pa, attr, perm, exec));
        Ok(())
    }

    /// Identity-maps `[base, base + size)` rounded outward to 32 MiB L2 blocks.
    pub fn identity_map_32m(
        &self,
        pool: &mut impl S2PagePool,
        base: u64,
        size: u64,
        attr: S2MemAttr,
        perm: S2Perm,
        exec: bool,
    ) -> Result<usize, S2Error> {
        if size == 0 {
            return Ok(0);
        }
        let start = base & BLOCK_MASK;
        let end = base
            .checked_add(size)
            .and_then(|e| e.checked_next_multiple_of(BLOCK_SIZE_32M))
            .ok_or(S2Error::OutOfRange)?;
        if end > self.ipa_limit() {
            return Err(S2Error::OutOfRange);
        }
        let mut cur = start;
        let mut blocks = 0usize;
        while cur < end {
            self.map_block_32m(pool, cur, cur, attr, perm, exec)?;
            cur += BLOCK_SIZE_32M;
            blocks += 1;
        }
        Ok(blocks)
    }

    /// The L3 table covering `ipa`, if there is one. Changes nothing.
    pub fn l3_table(&self, pool: &impl S2PagePool, ipa: u64) -> Option<usize> {
        if ipa >= self.ipa_limit() {
            return None;
        }
        let next = |desc: u64| if desc & 0b11 == 0b11 { pool.pa_to_idx(desc & OA_MASK_16K) } else { None };
        let l2_idx = next(pool.table(self.root_idx)[s2_l1_index(ipa)])?;
        next(pool.table(l2_idx)[s2_l2_index(ipa)])
    }

    /// Ensures the L2 entry covering `ipa` points to an L3 16 KiB page table.
    /// If it is currently a 32 MiB L2 block, splits it losslessly into 2048 × 16 KiB pages.
    pub fn split_block_to_pages(&self, pool: &mut impl S2PagePool, ipa: u64) -> Result<usize, S2Error> {
        if ipa >= self.ipa_limit() {
            return Err(S2Error::OutOfRange);
        }
        let l2_idx = self.ensure_l2(pool, s2_l1_index(ipa))?;
        let l2_slot = s2_l2_index(ipa);
        let desc = pool.table(l2_idx)[l2_slot];
        match desc & 0b11 {
            0b11 => pool.pa_to_idx(desc & OA_MASK_16K).ok_or(S2Error::InvalidTable),
            0b01 => {
                // Split existing 32 MiB block preserving OA, attributes, permissions, and XN.
                let base_pa = desc & OA_MASK_32M;
                let attrs = desc & !OA_MASK_32M & !0b11;
                let l3_idx = pool.alloc_zeroed().ok_or(S2Error::PoolExhausted)?;
                let l3 = pool.table_mut(l3_idx);
                for (i, slot) in l3.iter_mut().enumerate() {
                    let page_pa = base_pa + (i as u64) * PAGE_U64;
                    *slot = (page_pa & OA_MASK_16K) | attrs | DESC_TABLE_OR_PAGE | DESC_VALID;
                }
                let l3_pa = pool.table_pa(l3_idx);
                pool.publish(l2_idx, l2_slot, s2_table_desc(l3_pa));
                Ok(l3_idx)
            }
            _ => {
                // Empty L2 slot -> allocate an empty L3 table.
                let l3_idx = pool.alloc_zeroed().ok_or(S2Error::PoolExhausted)?;
                let l3_pa = pool.table_pa(l3_idx);
                pool.publish(l2_idx, l2_slot, s2_table_desc(l3_pa));
                Ok(l3_idx)
            }
        }
    }

    /// Updates Stage-2 permissions on every 16 KiB page overlapping `[ipa, ipa + len)`.
    /// Splits covering 32 MiB L2 blocks on demand. Returns the number of 16 KiB pages updated.
    ///
    /// For [`S2Perm::None`], clears `DESC_VALID` (`bit 0 = 0`) while retaining the L3 page metadata
    /// in bits `[63:1]` so hardware raises a Stage-2 Translation Fault (`DFSC = 0x07`, where
    /// `HPFAR_EL2` is architecturally guaranteed valid per ARM DDI 0487 D13.2.55) and a later
    /// non-`None` `set_range_perm` call can cleanly restore `DESC_VALID = 1`. Pages explicitly
    /// zeroed by [`Self::unmap_range`] (`desc == 0`) remain permanently unmapped.
    pub fn set_range_perm(
        &self,
        pool: &mut impl S2PagePool,
        ipa: u64,
        len: u64,
        perm: S2Perm,
    ) -> Result<usize, S2Error> {
        if len == 0 {
            return Ok(0);
        }
        let start = ipa & PAGE_MASK;
        let end = ipa
            .checked_add(len)
            .and_then(|e| e.checked_next_multiple_of(PAGE_U64))
            .ok_or(S2Error::OutOfRange)?;
        if end > self.ipa_limit() {
            return Err(S2Error::OutOfRange);
        }
        let mut cur = start;
        let mut touched = 0usize;
        while cur < end {
            let l3_idx = self.split_block_to_pages(pool, cur)?;
            let slot = s2_l3_index(cur);
            let old = pool.table(l3_idx)[slot];
            if (old & DESC_TABLE_OR_PAGE) != 0 {
                let cleared = old & !(0b11u64 << 6) & !DESC_VALID;
                let next = if perm == S2Perm::None {
                    cleared
                } else {
                    cleared | ((perm as u64) << 6) | DESC_VALID
                };
                pool.table_mut(l3_idx)[slot] = next;
                touched += 1;
            }
            cur += PAGE_U64;
        }
        Ok(touched)
    }

    /// Returns the raw L3 page descriptor (or L2 block descriptor) covering `ipa`, for EL2
    /// Stage-2 diagnostics.
    pub fn raw_leaf_desc(&self, pool: &impl S2PagePool, ipa: u64) -> Option<u64> {
        if ipa >= self.ipa_limit() {
            return None;
        }
        let l1 = pool.table(self.root_idx)[s2_l1_index(ipa)];
        if l1 & 0b11 != 0b11 {
            return None;
        }
        let l2_idx = pool.pa_to_idx(l1 & OA_MASK_16K)?;
        let l2 = pool.table(l2_idx)[s2_l2_index(ipa)];
        match l2 & 0b11 {
            0b01 => Some(l2),
            0b11 => {
                let l3_idx = pool.pa_to_idx(l2 & OA_MASK_16K)?;
                Some(pool.table(l3_idx)[s2_l3_index(ipa)])
            }
            _ => None,
        }
    }

    /// Unmaps every 16 KiB page overlapping `[ipa, ipa + len)` (forces Stage-2 translation fault).
    pub fn unmap_range(&self, pool: &mut impl S2PagePool, ipa: u64, len: u64) -> Result<usize, S2Error> {
        if len == 0 {
            return Ok(0);
        }
        let start = ipa & PAGE_MASK;
        let end = ipa
            .checked_add(len)
            .and_then(|e| e.checked_next_multiple_of(PAGE_U64))
            .ok_or(S2Error::OutOfRange)?;
        if end > self.ipa_limit() {
            return Err(S2Error::OutOfRange);
        }
        let mut cur = start;
        let mut unmapped = 0usize;
        while cur < end {
            let l3_idx = self.split_block_to_pages(pool, cur)?;
            let slot = s2_l3_index(cur);
            if pool.table(l3_idx)[slot] & DESC_VALID != 0 {
                pool.table_mut(l3_idx)[slot] = 0;
                unmapped += 1;
            }
            cur += PAGE_U64;
        }
        Ok(unmapped)
    }

    /// Pure software walk mirroring the ARMv8.4/v9.2 hardware 16 KiB Stage-2 walker.
    pub fn translate(&self, pool: &impl S2PagePool, ipa: u64) -> Option<S2Translation> {
        if ipa >= self.ipa_limit() {
            return None;
        }
        let l1 = pool.table(self.root_idx)[s2_l1_index(ipa)];
        if l1 & 0b11 != 0b11 {
            return None;
        }
        let l2_idx = pool.pa_to_idx(l1 & OA_MASK_16K)?;
        let l2 = pool.table(l2_idx)[s2_l2_index(ipa)];
        match l2 & 0b11 {
            0b01 => Some(S2Translation {
                pa: (l2 & OA_MASK_32M) | (ipa & (BLOCK_SIZE_32M - 1)),
                perm: S2Perm::from_bits(((l2 >> 6) & 0b11) as u8),
                attr: S2MemAttr::from_bits(((l2 >> 2) & 0xf) as u8),
                exec: (l2 & DESC_XN_NONE_EL1_EL0) == 0,
                is_block_32m: true,
            }),
            0b11 => {
                let l3_idx = pool.pa_to_idx(l2 & OA_MASK_16K)?;
                let l3 = pool.table(l3_idx)[s2_l3_index(ipa)];
                if l3 & 0b11 != 0b11 {
                    return None;
                }
                Some(S2Translation {
                    pa: (l3 & OA_MASK_16K) | (ipa & (PAGE_U64 - 1)),
                    perm: S2Perm::from_bits(((l3 >> 6) & 0b11) as u8),
                    attr: S2MemAttr::from_bits(((l3 >> 2) & 0xf) as u8),
                    exec: (l3 & DESC_XN_NONE_EL1_EL0) == 0,
                    is_block_32m: false,
                })
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// ESR_EL2 decoding (ARM DDI 0487)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataAbortIss {
    pub isv: bool,
    /// Access width in bytes (1, 2, 4, or 8) when `isv == true`.
    pub width: u8,
    pub sign_extend: bool,
    pub srt: u8,
    pub sf64: bool,
    pub acquire_release: bool,
    pub is_write: bool,
    pub s1ptw: bool,
    pub cache_maint: bool,
    pub dfsc: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysRegIss {
    pub op0: u8,
    pub op1: u8,
    pub crn: u8,
    pub crm: u8,
    pub op2: u8,
    pub rt: u8,
    pub is_read: bool,
}

impl SysRegIss {
    /// Canonical 16-bit encoding `(op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2`
    /// matching ARM `S<op0>_<op1>_C<crn>_C<crm>_<op2>`.
    pub const fn reg_key(&self) -> u16 {
        ((self.op0 as u16) << 14)
            | ((self.op1 as u16) << 11)
            | ((self.crn as u16) << 7)
            | ((self.crm as u16) << 3)
            | (self.op2 as u16)
    }

    pub const fn key(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
        ((op0 as u16) << 14)
            | ((op1 as u16) << 11)
            | ((crn as u16) << 7)
            | ((crm as u16) << 3)
            | (op2 as u16)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EsrEl2 {
    WfiWfe { is_wfe: bool },
    Hvc64 { imm16: u16 },
    Smc64 { imm16: u16 },
    SysReg(SysRegIss),
    InstrAbortLowerEl { ifsc: u8, s1ptw: bool },
    DataAbortLowerEl(DataAbortIss),
    Brk64 { imm16: u16 },
    Other { ec: u8, iss: u32 },
}

pub const fn decode_esr_el2(esr: u64) -> EsrEl2 {
    let ec = ((esr >> 26) & 0x3f) as u8;
    let iss = (esr & 0x01ff_ffff) as u32;
    match ec {
        0x01 => EsrEl2::WfiWfe { is_wfe: (iss & 1) != 0 },
        0x16 => EsrEl2::Hvc64 { imm16: (iss & 0xffff) as u16 },
        0x17 => EsrEl2::Smc64 { imm16: (iss & 0xffff) as u16 },
        0x18 => EsrEl2::SysReg(SysRegIss {
            op0: ((iss >> 20) & 0x3) as u8,
            op2: ((iss >> 17) & 0x7) as u8,
            op1: ((iss >> 14) & 0x7) as u8,
            crn: ((iss >> 10) & 0xf) as u8,
            rt: ((iss >> 5) & 0x1f) as u8,
            crm: ((iss >> 1) & 0xf) as u8,
            is_read: (iss & 1) != 0,
        }),
        0x20 => EsrEl2::InstrAbortLowerEl { ifsc: (iss & 0x3f) as u8, s1ptw: (iss & (1 << 7)) != 0 },
        0x24 => {
            let sas = ((iss >> 22) & 0x3) as u8;
            EsrEl2::DataAbortLowerEl(DataAbortIss {
                isv: (iss & (1 << 24)) != 0,
                width: 1u8 << sas,
                sign_extend: (iss & (1 << 21)) != 0,
                srt: ((iss >> 16) & 0x1f) as u8,
                sf64: (iss & (1 << 15)) != 0,
                acquire_release: (iss & (1 << 14)) != 0,
                cache_maint: (iss & (1 << 8)) != 0,
                s1ptw: (iss & (1 << 7)) != 0,
                is_write: (iss & (1 << 6)) != 0,
                dfsc: (iss & 0x3f) as u8,
            })
        }
        0x3c => EsrEl2::Brk64 { imm16: (iss & 0xffff) as u16 },
        _ => EsrEl2::Other { ec, iss },
    }
}

/// Reconstructs the exact faulting IPA from `HPFAR_EL2` and `FAR_EL2`.
/// Note: `HPFAR_EL2[43:4]` holds `FIPA[51:12]` even when the granule is 16 KiB.
pub const fn faulting_ipa(hpfar_el2: u64, far_el2: u64) -> u64 {
    ((hpfar_el2 & 0x0000_0fff_ffff_fff0) << 8) | (far_el2 & 0xfff)
}

// ---------------------------------------------------------------------------------------------
// ARM64 Load/Store instruction fallback decoder (when ESR_EL2.ISV == 0)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm64AtomicOp {
    Swp,
    Add,
    Clr,
    Eor,
    Set,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm64MemOp {
    /// Single register load/store (`ldr`/`str`/`ldur`/`stur`/pre/post/reg-offset/`ldar`/`stlr`).
    Single {
        is_write: bool,
        width: u8,
        sign_extend: bool,
        sf64: bool,
        rt: u8,
        /// Optional base-register writeback `(rn, signed_delta)`.
        writeback: Option<(u8, i64)>,
    },
    /// Pair load/store (`ldp`/`stp`/`ldnp`/`stnp`, pre/post/signed offset).
    Pair {
        is_write: bool,
        width: u8, // 4 or 8 per lane
        sign_extend: bool,
        rt: u8,
        rt2: u8,
        writeback: Option<(u8, i64)>,
    },
    /// LSE atomic (`swp`/`ldadd`/`ldclr`/`ldeor`/`ldset`).
    Atomic {
        op: Arm64AtomicOp,
        width: u8,
        rs: u8,
        rt: u8,
    },
}

const fn sign_ext(val: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((val as u64) << shift) as i64 >> shift
}

/// Decodes an AArch64 load/store instruction when `ESR_EL2.ISV == 0` (pre/post-index, pairs,
/// unscaled/register-offset, acquire/release, and LSE atomics).
pub const fn decode_arm64_ldst(insn: u32) -> Option<Arm64MemOp> {
    let rt = (insn & 0x1f) as u8;
    let rn = ((insn >> 5) & 0x1f) as u8;

    // 1. Load/Store Pair (bits [29:27] == 0b101, bit 26 == 0 (GPR, not SIMD/FP)).
    if (insn >> 26) & 0xf == 0b1010 {
        let opc = (insn >> 30) & 0x3;
        let l = ((insn >> 22) & 1) != 0;
        let rt2 = ((insn >> 10) & 0x1f) as u8;
        let mode = (insn >> 23) & 0x7; // 0=LDNP/STNP, 1=post, 2=signed, 3=pre
        if mode > 3 {
            return None;
        }
        let (width, sign_extend) = match opc {
            0b00 => (4u8, false),
            0b01 if l => (4u8, true), // LDPSW
            0b10 => (8u8, false),
            _ => return None,
        };
        let imm7 = (insn >> 15) & 0x7f;
        let delta = sign_ext(imm7, 7) * (width as i64);
        let writeback = if mode == 1 || mode == 3 { Some((rn, delta)) } else { None };
        return Some(Arm64MemOp::Pair { is_write: !l, width, sign_extend, rt, rt2, writeback });
    }

    // 2. Load/Store Register (bits [29:27] == 0b111, bit 26 == 0 (GPR)).
    if (insn >> 26) & 0xf == 0b1110 {
        let size = (insn >> 30) & 0x3;
        let opc = (insn >> 22) & 0x3;
        let width = 1u8 << size;
        let (is_write, sign_extend, sf64) = match (size, opc) {
            (_, 0b00) => (true, false, size == 3),
            (_, 0b01) => (false, false, size == 3),
            (0..=2, 0b10) => (false, true, true),  // LDRSB/H/SW X
            (0..=1, 0b11) => (false, true, false), // LDRSB/H W
            _ => return None,
        };

        // Unsigned immediate: bit 24 == 1
        if (insn >> 24) & 1 == 1 {
            return Some(Arm64MemOp::Single { is_write, width, sign_extend, sf64, rt, writeback: None });
        }
        // Bit 24 == 0: check bit 21 and bits [11:10].
        if (insn >> 21) & 1 == 0 {
            let sub = (insn >> 10) & 0x3;
            let imm9 = (insn >> 12) & 0x1ff;
            let delta = sign_ext(imm9, 9);
            let writeback = match sub {
                0b00 => None,             // LDUR / STUR
                0b01 => Some((rn, delta)), // Post-index
                0b11 => Some((rn, delta)), // Pre-index
                _ => return None,
            };
            return Some(Arm64MemOp::Single { is_write, width, sign_extend, sf64, rt, writeback });
        } else if (insn >> 10) & 0x3 == 0b10 {
            // Register offset: LDR/STR Xt, [Xn, Xm, ...]
            return Some(Arm64MemOp::Single { is_write, width, sign_extend, sf64, rt, writeback: None });
        } else if (insn >> 10) & 0x3 == 0b00 {
            // LSE Atomics: size[31:30] 111 0 00 1 A R rs[20:16] o3[15] opc[14:12] 00 rn rt
            let rs = ((insn >> 16) & 0x1f) as u8;
            let o3 = (insn >> 15) & 1;
            let aopc = (insn >> 12) & 0x7;
            let op = match (o3, aopc) {
                (1, 0b000) => Arm64AtomicOp::Swp,
                (0, 0b000) => Arm64AtomicOp::Add,
                (0, 0b001) => Arm64AtomicOp::Clr,
                (0, 0b010) => Arm64AtomicOp::Eor,
                (0, 0b011) => Arm64AtomicOp::Set,
                _ => return None,
            };
            return Some(Arm64MemOp::Atomic { op, width, rs, rt });
        }
    }

    // 3. Load-Acquire / Store-Release (non-exclusive): size 001000 1 L 0 11111 1 11111 rn rt
    if (insn & 0x3fbf_fc00) == 0x089f_fc00 {
        let size = (insn >> 30) & 0x3;
        let l = ((insn >> 22) & 1) != 0;
        return Some(Arm64MemOp::Single {
            is_write: !l,
            width: 1u8 << size,
            sign_extend: false,
            sf64: size == 3,
            rt,
            writeback: None,
        });
    }

    None
}

// ---------------------------------------------------------------------------------------------
// Software T8110 DART & AGX UAT Page-Table Walkers (for doorbell DMA dumping)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DartTranslation {
    pub pa: u64,
    pub subpage_first: u16,
    pub subpage_last: u16,
    pub leaf_raw: u64,
}

/// Walks an Apple T8110 DART (16 KiB pages, 2-level for `va_bits <= 36`, 3-level for `37..=47`).
/// `ttbr_reg` is the raw 32-bit `DART_TTBR(sid)` register (`valid = bit 0`, `pfn = bits [29:2]`).
pub fn walk_t8110_dart(
    ttbr_reg: u32,
    va_bits: u8,
    iova: u64,
    mut read_u64: impl FnMut(u64) -> Option<u64>,
) -> Option<DartTranslation> {
    if ttbr_reg & 1 == 0 || !(32..=47).contains(&va_bits) {
        return None;
    }
    let root_pa = u64::from((ttbr_reg >> 2) & 0x0fff_ffff) << 14;
    let middle_pa = if va_bits >= 37 {
        let l1_idx = (iova >> 36) & 0x7ff;
        let l1_desc = read_u64(root_pa + l1_idx * 8)?;
        if l1_desc & 1 == 0 {
            return None;
        }
        (l1_desc & 0x0000_003f_ffff_fc00) << 4
    } else {
        root_pa
    };
    let l2_idx = (iova >> 25) & 0x7ff;
    let l2_desc = read_u64(middle_pa + l2_idx * 8)?;
    if l2_desc & 1 == 0 {
        return None;
    }
    let leaf_table_pa = (l2_desc & 0x0000_003f_ffff_fc00) << 4;
    let l3_idx = (iova >> 14) & 0x7ff;
    let leaf = read_u64(leaf_table_pa + l3_idx * 8)?;
    if leaf & 1 == 0 {
        return None;
    }
    let page_pa = (leaf & 0x0000_003f_ffff_fc00) << 4;
    let subpage_last = ((leaf >> 40) & 0xfff) as u16;
    let subpage_first = ((leaf >> 52) & 0xfff) as u16;
    Some(DartTranslation {
        pa: page_pa | (iova & (PAGE_U64 - 1)),
        subpage_first,
        subpage_last,
        leaf_raw: leaf,
    })
}

/// Walks an Apple AGX UAT 3-level 16 KiB ARM64-format GPU page table (`ttbr_pa` -> L1 -> L2 -> L3).
pub fn walk_agx_uat(
    root_pa: u64,
    gpu_va: u64,
    mut read_u64: impl FnMut(u64) -> Option<u64>,
) -> Option<u64> {
    let l1_desc = read_u64((root_pa & OA_MASK_16K) + ((gpu_va >> 36) & 0x7ff) * 8)?;
    if l1_desc & 0b11 != 0b11 {
        return None;
    }
    let l2_pa = l1_desc & OA_MASK_16K;
    let l2_desc = read_u64(l2_pa + ((gpu_va >> 25) & 0x7ff) * 8)?;
    match l2_desc & 0b11 {
        0b01 => Some((l2_desc & OA_MASK_32M) | (gpu_va & (BLOCK_SIZE_32M - 1))),
        0b11 => {
            let l3_pa = l2_desc & OA_MASK_16K;
            let l3_desc = read_u64(l3_pa + ((gpu_va >> 14) & 0x7ff) * 8)?;
            if l3_desc & 0b11 != 0b11 {
                return None;
            }
            Some((l3_desc & OA_MASK_16K) | (gpu_va & (PAGE_U64 - 1)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_dart::{DartTables, DMA_IOVA_BASE};
    use alloc::vec::Vec;

    struct VecPool {
        base_pa: u64,
        tables: Vec<[u64; ENTRIES_PER_16K_TABLE]>,
        /// Each table as it was when an entry first pointed to it.
        published: Vec<(usize, [u64; ENTRIES_PER_16K_TABLE])>,
    }

    impl VecPool {
        fn new(base_pa: u64) -> Self {
            Self { base_pa, tables: Vec::new(), published: Vec::new() }
        }
    }

    impl S2PagePool for VecPool {
        fn alloc_zeroed(&mut self) -> Option<usize> {
            let idx = self.tables.len();
            self.tables.push([0u64; ENTRIES_PER_16K_TABLE]);
            Some(idx)
        }
        fn table_pa(&self, idx: usize) -> u64 {
            self.base_pa + (idx as u64) * PAGE_U64
        }
        fn pa_to_idx(&self, pa: u64) -> Option<usize> {
            let off = pa.checked_sub(self.base_pa)?;
            if off % PAGE_U64 != 0 {
                return None;
            }
            let idx = (off / PAGE_U64) as usize;
            (idx < self.tables.len()).then_some(idx)
        }
        fn table(&self, idx: usize) -> &[u64; ENTRIES_PER_16K_TABLE] {
            &self.tables[idx]
        }
        fn table_mut(&mut self, idx: usize) -> &mut [u64; ENTRIES_PER_16K_TABLE] {
            &mut self.tables[idx]
        }
        fn publish(&mut self, idx: usize, slot: usize, desc: u64) {
            if let Some(next) = self.pa_to_idx(desc & OA_MASK_16K).filter(|_| desc & 0b11 == 0b11) {
                self.published.push((next, self.tables[next]));
            }
            self.tables[idx][slot] = desc;
        }
    }

    #[test]
    fn a_table_is_complete_before_an_entry_points_to_it() {
        let mut pool = VecPool::new(0x100_1000_0000);
        let s2 = Stage2Tables::new(&mut pool, 42).unwrap();
        s2.map_block_32m(&mut pool, 0, BLOCK_SIZE_32M, S2MemAttr::NormalWb, S2Perm::ReadWrite, true).unwrap();
        assert_eq!((s2.l3_table(&pool, 0), s2.l3_table(&pool, 1 << 36), s2.l3_table(&pool, 1 << 42)), (None, None, None));
        let l3 = s2.split_block_to_pages(&mut pool, PAGE_U64).unwrap();
        let empty = s2.split_block_to_pages(&mut pool, BLOCK_SIZE_32M).unwrap();
        assert_eq!((s2.l3_table(&pool, 0), s2.l3_table(&pool, 2 * BLOCK_SIZE_32M - 1)), (Some(l3), Some(empty)));
        // An empty L2, the split block's L3 with all its pages, an empty L3. The root has no entry.
        let zero = [0; ENTRIES_PER_16K_TABLE];
        assert!(pool.published == [(1, zero), (l3, pool.tables[l3]), (empty, zero)]);
        assert!(pool.tables[l3].iter().all(|leaf| leaf & 0b11 == 0b11));
    }

    #[test]
    fn stage2_maps_m4_dram_and_mmio_and_splits_watchpoint_pages() {
        // M4 (t8132) DRAM starts at 0x100_0000_0000 (bit 40 set) -> requires 42-bit IPA!
        let vtcr = vtcr_el2_16k(42, 42).unwrap();
        assert_eq!(vtcr & 0x3f, 22); // T0SZ = 64 - 42 = 22
        assert_eq!((vtcr >> 6) & 0x3, 0b10); // SL0 = Level 1 for 16 KiB
        assert_eq!((vtcr >> 14) & 0x3, 0b10); // TG0 = 16 KiB
        assert_eq!((vtcr >> 16) & 0x7, 0b011); // PS = 42-bit

        let mut pool = VecPool::new(0x100_1000_0000);
        let s2 = Stage2Tables::new(&mut pool, 42).unwrap();

        // Map 1 GiB of M4 DRAM at 0x100_0000_0000 and 128 MiB of MMIO at 0x2_0400_0000.
        assert_eq!(
            s2.identity_map_32m(&mut pool, 0x100_0000_0000, 0x4000_0000, S2MemAttr::NormalWb, S2Perm::ReadWrite, true),
            Ok(32)
        );
        assert_eq!(
            s2.identity_map_32m(&mut pool, 0x2_0400_0000, 0x0800_0000, S2MemAttr::DeviceNGnRnE, S2Perm::ReadWrite, false),
            Ok(4)
        );

        let dram_tr = s2.translate(&pool, 0x100_1234_5678).unwrap();
        assert_eq!(dram_tr.pa, 0x100_1234_5678);
        assert_eq!(dram_tr.attr, S2MemAttr::NormalWb);
        assert_eq!(dram_tr.perm, S2Perm::ReadWrite);
        assert!(dram_tr.exec && dram_tr.is_block_32m);

        // Arm a write-only watchpoint on gfx-asc mailbox (0x2_04d0_0800, 16 KiB).
        assert_eq!(s2.set_range_perm(&mut pool, 0x2_04d0_0800, 0x1000, S2Perm::ReadOnly), Ok(1));
        let watch_tr = s2.translate(&pool, 0x2_04d0_0800).unwrap();
        assert_eq!(watch_tr.pa, 0x2_04d0_0800);
        assert_eq!(watch_tr.perm, S2Perm::ReadOnly);
        assert_eq!(watch_tr.attr, S2MemAttr::DeviceNGnRnE);
        assert!(!watch_tr.is_block_32m && !watch_tr.exec);

        // Neighboring 16 KiB page stays ReadWrite!
        let neighbor = s2.translate(&pool, 0x2_04d0_4000).unwrap();
        assert_eq!(neighbor.pa, 0x2_04d0_4000);
        assert_eq!(neighbor.perm, S2Perm::ReadWrite);

        // Arm a full-trap watchpoint (S2Perm::None) -> clears VALID so hardware raises a
        // Stage-2 Translation Fault with guaranteed HPFAR_EL2, then restoring ReadWrite re-enables it!
        assert_eq!(s2.set_range_perm(&mut pool, 0x2_04d0_0800, 0x1000, S2Perm::None), Ok(1));
        assert!(s2.translate(&pool, 0x2_04d0_0800).is_none());
        assert_eq!(s2.raw_leaf_desc(&pool, 0x2_04d0_0800).unwrap() & 0b11, 0b10);
        assert_eq!(s2.set_range_perm(&mut pool, 0x2_04d0_0800, 0x1000, S2Perm::ReadWrite), Ok(1));
        assert_eq!(s2.translate(&pool, 0x2_04d0_0800).unwrap().perm, S2Perm::ReadWrite);

        // Unmap a hidden RAM/USB-C page -> translate returns None and stays permanently unmapped.
        assert_eq!(s2.unmap_range(&mut pool, 0x2_04d0_4000, 0x4000), Ok(1));
        assert!(s2.translate(&pool, 0x2_04d0_4000).is_none());
        assert_eq!(s2.set_range_perm(&mut pool, 0x2_04d0_4000, 0x4000, S2Perm::ReadWrite), Ok(0));
        assert!(s2.translate(&pool, 0x2_04d0_4000).is_none());
    }

    #[test]
    fn decodes_esr_data_abort_sysreg_and_arm64_ldst_fallback() {
        // Data abort: EC=0x24, ISV=1, SAS=2 (4 bytes), SRT=5, WnR=1, DFSC=0x0f (L3 perm fault).
        let esr = (0x24u64 << 26) | (1 << 24) | (2 << 22) | (5 << 16) | (1 << 6) | 0x0f;
        assert_eq!(
            decode_esr_el2(esr),
            EsrEl2::DataAbortLowerEl(DataAbortIss {
                isv: true,
                width: 4,
                sign_extend: false,
                srt: 5,
                sf64: false,
                acquire_release: false,
                is_write: true,
                s1ptw: false,
                cache_maint: false,
                dfsc: 0x0f,
            })
        );
        assert_eq!(faulting_ipa(0x2_04d0_0000 >> 8, 0xffff_fe00_0000_0804), 0x2_04d0_0804);

        // Trapped MSR S3_6_C15_C1_0, x7 (SPRR_CONFIG_EL1-style encoding): EC=0x18.
        let iss = (3u64 << 20) | (0 << 17) | (6 << 14) | (15 << 10) | (7 << 5) | (1 << 1) | 0;
        match decode_esr_el2((0x18u64 << 26) | iss) {
            EsrEl2::SysReg(s) => {
                assert_eq!((s.op0, s.op1, s.crn, s.crm, s.op2, s.rt, s.is_read), (3, 6, 15, 1, 0, 7, false));
                assert_eq!(s.reg_key(), SysRegIss::key(3, 6, 15, 1, 0));
            }
            other => panic!("unexpected {other:?}"),
        }

        // STR X1, [X2, #8]!  (pre-indexed 64-bit store: 0xf800_8c41)
        assert_eq!(
            decode_arm64_ldst(0xf800_8c41),
            Some(Arm64MemOp::Single {
                is_write: true,
                width: 8,
                sign_extend: false,
                sf64: true,
                rt: 1,
                writeback: Some((2, 8)),
            })
        );
        // LDP X3, X4, [X5], #16  (post-indexed 64-bit pair load: 0xa8c1_10a3)
        assert_eq!(
            decode_arm64_ldst(0xa8c1_10a3),
            Some(Arm64MemOp::Pair {
                is_write: false,
                width: 8,
                sign_extend: false,
                rt: 3,
                rt2: 4,
                writeback: Some((5, 16)),
            })
        );
        // STLR W0, [X1] (32-bit store-release: 0x889f_fc20)
        assert_eq!(
            decode_arm64_ldst(0x889f_fc20),
            Some(Arm64MemOp::Single {
                is_write: true,
                width: 4,
                sign_extend: false,
                sf64: false,
                rt: 0,
                writeback: None,
            })
        );
    }

    #[test]
    fn walks_real_t8110_dart_tables_from_apple_dart() {
        let mut tables = DartTables::EMPTY;
        let tables_pa = 0x100_0300_0000u64;
        let slab_pa = 0x100_0400_0000u64;
        let ttbr = tables.map_dma_slab_at(tables_pa, slab_pa, u64::from(DMA_IOVA_BASE), 42).unwrap();

        let read_mem = |pa: u64| -> Option<u64> {
            let off = pa.checked_sub(tables_pa)?;
            let page = (off / PAGE_U64) as usize;
            let idx = ((off % PAGE_U64) / 8) as usize;
            let raw = match page {
                0 => tables.l0[idx],
                1 => tables.root[idx],
                2 => tables.middle[idx],
                3 => tables.leaves[idx],
                _ => return None,
            };
            Some(u64::from_le(raw))
        };

        let hit = walk_t8110_dart(ttbr, 42, u64::from(DMA_IOVA_BASE) + 0x1234, read_mem).unwrap();
        assert_eq!(hit.pa, slab_pa + 0x1234);
        assert_eq!((hit.subpage_first, hit.subpage_last), (0, 0xfff));
        assert!(walk_t8110_dart(ttbr, 42, 0x100, read_mem).is_none());
    }
}
