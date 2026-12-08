use super::decode::decode_insn;
use crate::{GuestRam, SoftVmError};
use alloc::{boxed::Box, vec::Vec};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    LazyDecode = 0,
    Nop,
    Undef,
    B,
    Bl,
    BCond,
    Cbz64,
    Cbnz64,
    Cbz32,
    Cbnz32,
    Tbz,
    Tbnz,
    Br,
    Blr,
    Ret,
    Adr,
    Adrp,
    AddImm32,
    AddImm64,
    AddsImm32,
    AddsImm64,
    SubImm32,
    SubImm64,
    SubsImm32,
    SubsImm64,
    AndImm32,
    AndImm64,
    OrrImm32,
    OrrImm64,
    EorImm32,
    EorImm64,
    AndsImm32,
    AndsImm64,
    Movz32,
    Movz64,
    Movn32,
    Movn64,
    Movk32,
    Movk64,
    Sbfm32,
    Sbfm64,
    Bfm32,
    Bfm64,
    Ubfm32,
    Ubfm64,
    Extr32,
    Extr64,
    AddShift32,
    AddShift64,
    AddsShift32,
    AddsShift64,
    SubShift32,
    SubShift64,
    SubsShift32,
    SubsShift64,
    AddExt32,
    AddExt64,
    AddsExt32,
    AddsExt64,
    SubExt32,
    SubExt64,
    SubsExt32,
    SubsExt64,
    Adc32,
    Adc64,
    Adcs32,
    Adcs64,
    Sbc32,
    Sbc64,
    Sbcs32,
    Sbcs64,
    AndShift32,
    AndShift64,
    BicShift32,
    BicShift64,
    OrrShift32,
    OrrShift64,
    OrnShift32,
    OrnShift64,
    EorShift32,
    EorShift64,
    EonShift32,
    EonShift64,
    AndsShift32,
    AndsShift64,
    BicsShift32,
    BicsShift64,
    CcmpReg32,
    CcmpReg64,
    CcmnReg32,
    CcmnReg64,
    CcmpImm32,
    CcmpImm64,
    CcmnImm32,
    CcmnImm64,
    Csel32,
    Csel64,
    Csinc32,
    Csinc64,
    Csinv32,
    Csinv64,
    Csneg32,
    Csneg64,
    Udiv32,
    Udiv64,
    Sdiv32,
    Sdiv64,
    Lslv32,
    Lslv64,
    Lsrv32,
    Lsrv64,
    Asrv32,
    Asrv64,
    Rorv32,
    Rorv64,
    Rbit32,
    Rbit64,
    Rev16In32,
    Rev16In64,
    Rev32,
    Rev64,
    Clz32,
    Clz64,
    Cls32,
    Cls64,
    Madd32,
    Madd64,
    Msub32,
    Msub64,
    Rev32In64,
    Smaddl,
    Smsubl,
    Smulh,
    Umaddl,
    Umsubl,
    Umulh,
    Ldr64,
    Str64,
    Ldr32,
    Str32,
    Ldrsw,
    Ldrh,
    Strh,
    Ldrsh64,
    Ldrsh32,
    Ldrb,
    Strb,
    Ldrsb64,
    Ldrsb32,
    Ldp64,
    Stp64,
    LdpPre64,
    StpPre64,
    LdpPost64,
    StpPost64,
    Ldp32,
    Stp32,
    Ldur64,
    Stur64,
    Ldur32,
    Stur32,
    LdrPrePost64,
    StrPrePost64,
    LdrReg64,
    StrReg64,
    LdrReg32,
    StrReg32,
    LdrSlow,
    StrSlow,
    LdpStpSlow,
    LdrLitSlow,
    Svc,
    Hvc,
    Brk,
    Hlt,
    Wfi,
    Eret,
    Ldadd64,
    Cas64,
    Swp64,
    AtomicSlow,
    MrsFast,
    MsrFast,
    SysSlow,
    SimdLd1,
    SimdSt1,
    SimdMovi,
    SimdCmeq,
    FpSlow,
    SimdIntSlow,
    SimdFpSlow,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedInsn {
    pub op: Op,
    pub rd: u8,
    pub rn: u8,
    pub rm: u8,
    pub aux: u32,
    pub imm: u64,
}
const _: () = assert!(core::mem::size_of::<DecodedInsn>() == 16);
impl DecodedInsn {
    pub const LAZY_DECODE: Self = Self { op: Op::LazyDecode, rd: 0, rn: 0, rm: 0, aux: 0, imm: 0 };
}

pub const INSNS_PER_PAGE: usize = 1024;
pub const INSNS_PER_LINE: usize = 16;
pub const LINES_PER_PAGE: usize = 64;
pub const DECODE_LINE_COST: u64 = 64;
pub const UNCACHED_SLOT: u32 = u32::MAX;

pub struct CacheSlot {
    pub pfn: u32,
    pub ref_bit: bool,
    pub insns: Box<[DecodedInsn; INSNS_PER_PAGE]>,
}

impl CacheSlot {
    fn empty() -> Result<Self, SoftVmError> {
        let mut entries = Vec::new();
        entries.try_reserve_exact(INSNS_PER_PAGE).map_err(|_| SoftVmError::OutOfMemory)?;
        entries.resize(INSNS_PER_PAGE, DecodedInsn::LAZY_DECODE);
        let insns = entries.into_boxed_slice().try_into().map_err(|_| SoftVmError::OutOfMemory)?;
        Ok(Self { pfn: UNCACHED_SLOT, ref_bit: false, insns })
    }
}

pub struct CodeCache {
    page_to_slot: Vec<u32>,
    slots: Vec<CacheSlot>,
    max_slots: usize,
    clock_hand: usize,
}

impl CodeCache {
    pub fn new(valid_pages: usize, max_slots: usize) -> Result<Self, SoftVmError> {
        if max_slots == 0 || max_slots > UNCACHED_SLOT as usize {
            return Err(SoftVmError::InvalidConfig("cache slot count"));
        }
        let mut page_to_slot = Vec::new();
        page_to_slot.try_reserve_exact(valid_pages).map_err(|_| SoftVmError::OutOfMemory)?;
        page_to_slot.resize(valid_pages, UNCACHED_SLOT);
        let mut slots = Vec::new();
        slots.try_reserve_exact(max_slots).map_err(|_| SoftVmError::OutOfMemory)?;
        slots.push(CacheSlot::empty()?);
        Ok(Self { page_to_slot, slots, max_slots, clock_hand: 0 })
    }

    pub fn lookup_slot(&self, pfn: u32) -> Option<usize> {
        let idx = *self.page_to_slot.get(pfn as usize)?;
        (idx != UNCACHED_SLOT).then_some(idx as usize)
    }

    pub fn slot_insns(&self, slot: usize) -> &[DecodedInsn; INSNS_PER_PAGE] {
        static EMPTY: [DecodedInsn; INSNS_PER_PAGE] = [DecodedInsn::LAZY_DECODE; INSNS_PER_PAGE];
        self.slots.get(slot).map_or(&EMPTY, |s| &s.insns)
    }

    pub fn is_line_decoded(&self, pfn: u32, line_idx: usize) -> bool {
        self.lookup_slot(pfn).is_some_and(|s| self.slots[s].insns[(line_idx & 63) * 16].op != Op::LazyDecode)
    }

    /// Returns usize::MAX for a PFN outside the RAM/cache map.
    pub fn get_or_alloc_slot(&mut self, pfn: u32, ram: &mut GuestRam) -> usize {
        if pfn as usize >= ram.valid_pages() || pfn as usize >= self.page_to_slot.len() {
            return usize::MAX;
        }
        if let Some(idx) = self.lookup_slot(pfn) {
            self.slots[idx].ref_bit = true;
            return idx;
        }
        // Only the initial slot can be unused. Invalidation retains ownership.
        let idx = if self.slots[0].pfn == UNCACHED_SLOT {
            0
        } else if let Some(slot) = (self.slots.len() < self.max_slots).then(CacheSlot::empty).and_then(Result::ok) {
            self.slots.push(slot);
            self.slots.len() - 1
        } else {
            loop {
                let idx = self.clock_hand;
                self.clock_hand = (idx + 1) % self.slots.len();
                let victim = &mut self.slots[idx];
                if victim.ref_bit {
                    victim.ref_bit = false;
                    continue;
                }
                if victim.pfn != UNCACHED_SLOT {
                    self.page_to_slot[victim.pfn as usize] = UNCACHED_SLOT;
                    ram.clear_code_page(victim.pfn as usize);
                }
                victim.insns.fill(DecodedInsn::LAZY_DECODE);
                break idx;
            }
        };
        self.slots[idx].pfn = pfn;
        self.slots[idx].ref_bit = true;
        self.page_to_slot[pfn as usize] = idx as u32;
        ram.mark_code_page(pfn as usize);
        idx
    }

    pub fn decode_line(&mut self, slot: usize, line_idx: usize, ram: &GuestRam) {
        let Some(slot) = self.slots.get_mut(slot) else { return };
        if slot.pfn == UNCACHED_SLOT {
            return;
        }
        let first = (line_idx & 63) * INSNS_PER_LINE;
        let bytes = &ram.read_page(slot.pfn as usize)[first * 4..(first + 16) * 4];
        for (out, word) in slot.insns[first..first + 16].iter_mut().zip(bytes.chunks_exact(4)) {
            *out = decode_insn(u32::from_le_bytes([word[0], word[1], word[2], word[3]]));
        }
    }

    pub fn invalidate_line(&mut self, pfn: u32, line_idx: Option<u8>) {
        if let Some(idx) = self.lookup_slot(pfn) {
            let insns = &mut self.slots[idx].insns;
            if let Some(line) = line_idx {
                let first = (usize::from(line) & 63) * INSNS_PER_LINE;
                insns[first..first + 16].fill(DecodedInsn::LAZY_DECODE);
            } else {
                insns.fill(DecodedInsn::LAZY_DECODE);
            }
        }
    }
}
