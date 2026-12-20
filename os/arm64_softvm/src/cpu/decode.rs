use super::{
    insn::{
        DecodedInsn,
        Op::{self, *},
    },
    REG_SINK, REG_SP, REG_XZR,
};

// ALU descriptors retain sf and opc (subtract and set-flags for add/sub).
pub(super) const SF: u32 = 1 << 31;
pub(super) const ALU_CONTROL: u32 = 7 << 29;

pub(super) fn ones(bits: u32) -> u64 {
    u64::MAX >> (64 - bits)
}

pub fn decode_bitmask(n: u32, imms: u32, immr: u32, immediate: bool, is_64: bool) -> Option<(u64, u64)> {
    if n > 1 || imms > 63 || immr > 63 || (!is_64 && n != 0) {
        return None;
    }
    let selector = (n << 6) | (!imms & 63);
    if selector < 2 {
        return None;
    }
    let len = selector.ilog2();
    let esize = 1 << len;
    let levels = esize - 1;
    let (s, r) = (imms & levels, immr & levels);
    if immediate && s == levels {
        return None;
    }
    let element = ones(s + 1);
    let mut wmask = ((element >> r) | element.wrapping_shl(esize - r)) & ones(esize);
    let mut tmask = ones((s.wrapping_sub(r) & levels) + 1);
    let width = if is_64 { 64 } else { 32 };
    let mut shift = esize;
    while shift < width {
        wmask |= wmask << shift;
        tmask |= tmask << shift;
        shift *= 2;
    }
    Some((wmask, tmask))
}

fn sx(v: u32, bits: u32) -> u64 {
    (((v << (32 - bits)) as i32) >> (32 - bits)) as u64
}
fn sp(r: u8) -> u8 {
    if r == 31 {
        REG_SP
    } else {
        r
    }
}
fn dest(r: u8) -> u8 {
    if r == 31 {
        REG_SINK
    } else {
        r
    }
}
const UNDEF: DecodedInsn = DecodedInsn { op: Undef, ..DecodedInsn::LAZY_DECODE };
fn width(w: u32, narrow: Op, wide: Op) -> Op {
    if w >> 31 == 0 {
        narrow
    } else {
        wide
    }
}
fn raw(w: u32, op: Op) -> DecodedInsn {
    DecodedInsn { op, rd: dest((w & 31) as u8), rn: ((w >> 5) & 31) as u8, rm: ((w >> 16) & 31) as u8, aux: w, imm: 0 }
}

pub fn decode_insn(w: u32) -> DecodedInsn {
    match (w >> 25) & 15 {
        8 | 9 => immediate(w),
        10 | 11 => branch_system(w),
        5 | 13 => register(w),
        4 | 6 | 12 | 14 => load_store(w),
        7 | 15 => simd_fp(w),
        _ => UNDEF,
    }
}

fn immediate(w: u32) -> DecodedInsn {
    let mut d = raw(w, Undef);
    let sf = w >> 31;
    let opc = ((w >> 29) & 3) as usize;
    let n = (w >> 22) & 1;
    let r = (w >> 16) & 63;
    let s = (w >> 10) & 63;
    let rd = (w & 31) as u8;
    match (w >> 23) & 7 {
        0 | 1 => {
            d.op = width(w, Adr, Adrp);
            d.imm = sx(((w >> 3) & 0x1f_fffc) | ((w >> 29) & 3), 21) << (sf * 12);
        }
        2 => {
            d.op = width(
                w,
                [AddImm32, AddsImm32, SubImm32, SubsImm32][opc],
                [AddImm64, AddsImm64, SubImm64, SubsImm64][opc],
            );
            d.rn = sp(d.rn);
            if opc & 1 == 0 {
                d.rd = sp(rd);
            }
            d.imm = u64::from((w >> 10) & 4095) << (n * 12);
        }
        4 => {
            let Some((mask, _)) = decode_bitmask(n, s, r, true, sf != 0) else { return UNDEF };
            d.op = width(
                w,
                [AndImm32, OrrImm32, EorImm32, AndsImm32][opc],
                [AndImm64, OrrImm64, EorImm64, AndsImm64][opc],
            );
            if opc != 3 {
                d.rd = sp(rd);
            }
            d.imm = mask;
        }
        5 => {
            let hw = (w >> 21) & 3;
            if opc == 1 || (sf == 0 && hw >= 2) {
                return UNDEF;
            }
            d.op = width(w, [Movn32, Undef, Movz32, Movk32][opc], [Movn64, Undef, Movz64, Movk64][opc]);
            d.aux = hw * 16;
            d.imm = u64::from((w >> 5) & 0xffff) << d.aux;
        }
        6 => {
            if sf != n || opc == 3 || (sf == 0 && (r | s) >= 32) {
                return UNDEF;
            }
            let Some((mask, _)) = decode_bitmask(n, s, r, false, sf != 0) else { return UNDEF };
            d.op = width(w, [Sbfm32, Bfm32, Ubfm32][opc], [Sbfm64, Bfm64, Ubfm64][opc]);
            d.imm = mask;
            d.aux = r | (s << 6) | ((s.wrapping_sub(r) & (31 + sf * 32)) << 12);
        }
        7 if opc == 0 && w & (1 << 21) == 0 && sf == n && (sf != 0 || s < 32) => {
            d.op = width(w, Extr32, Extr64);
            d.imm = u64::from(s);
        }
        _ => return UNDEF,
    }
    d.aux |= w & ALU_CONTROL;
    d
}

fn register(w: u32) -> DecodedInsn {
    let mut d = raw(w, Undef);
    let sf = w >> 31;
    let opc = ((w >> 29) & 3) as usize;
    let shift = (w >> 22) & 3;
    let amount = (w >> 10) & 63;
    let field = (w >> 10) & 0x3f;
    match w & 0x1f00_0000 {
        0x0a00_0000 => {
            if sf == 0 && amount >= 32 {
                return UNDEF;
            }
            let i = opc * 2 + ((w >> 21) & 1) as usize;
            d.op = width(
                w,
                [AndShift32, BicShift32, OrrShift32, OrnShift32, EorShift32, EonShift32, AndsShift32, BicsShift32][i],
                [AndShift64, BicShift64, OrrShift64, OrnShift64, EorShift64, EonShift64, AndsShift64, BicsShift64][i],
            );
            d.aux = (shift << 8) | amount;
        }
        0x0b00_0000 if w & (1 << 21) == 0 => {
            if shift == 3 || (sf == 0 && amount >= 32) {
                return UNDEF;
            }
            d.op = width(
                w,
                [AddShift32, AddsShift32, SubShift32, SubsShift32][opc],
                [AddShift64, AddsShift64, SubShift64, SubsShift64][opc],
            );
            d.aux = (shift << 8) | amount;
        }
        0x0b00_0000 => {
            if shift != 0 || amount & 7 > 4 {
                return UNDEF;
            }
            d.op = width(
                w,
                [AddExt32, AddsExt32, SubExt32, SubsExt32][opc],
                [AddExt64, AddsExt64, SubExt64, SubsExt64][opc],
            );
            d.aux = ((amount >> 3) << 8) | (amount & 7);
            d.rn = sp(d.rn);
            if opc & 1 == 0 {
                d.rd = sp((w & 31) as u8);
            }
        }
        0x1a00_0000 if w & 0x00e0_fc00 == 0 => {
            d.op = width(w, [Adc32, Adcs32, Sbc32, Sbcs32][opc], [Adc64, Adcs64, Sbc64, Sbcs64][opc]);
        }
        0x1a00_0000 if w & 0x20e0_0410 == 0x2040_0000 => {
            let i = ((w >> 30) & 1) * 2 + ((w >> 11) & 1);
            d.op = width(
                w,
                [CcmnReg32, CcmnImm32, CcmpReg32, CcmpImm32][i as usize],
                [CcmnReg64, CcmnImm64, CcmpReg64, CcmpImm64][i as usize],
            );
            d.aux = (w >> 12) & 15;
            d.imm = u64::from((w & 15) << 28);
        }
        0x1a00_0000 if w & 0x20e0_0800 == 0x0080_0000 => {
            let i = (((w >> 30) & 1) * 2 + ((w >> 10) & 1)) as usize;
            d.op = width(w, [Csel32, Csinc32, Csinv32, Csneg32][i], [Csel64, Csinc64, Csinv64, Csneg64][i]);
            d.aux = (w >> 12) & 15;
        }
        0x1a00_0000 if w & 0x60e0_0000 == 0x00c0_0000 => {
            d.op = match field {
                2 => width(w, Udiv32, Udiv64),
                3 => width(w, Sdiv32, Sdiv64),
                8 => width(w, Lslv32, Lslv64),
                9 => width(w, Lsrv32, Lsrv64),
                10 => width(w, Asrv32, Asrv64),
                11 => width(w, Rorv32, Rorv64),
                16..=23 if sf == u32::from(field & 3 == 3) => AtomicSlow,
                _ => Undef,
            };
        }
        0x1a00_0000 if w & 0x60ff_0000 == 0x40c0_0000 => {
            d.op = match field {
                0 => width(w, Rbit32, Rbit64),
                1 => width(w, Rev16In32, Rev16In64),
                2 => width(w, Rev32, Rev32In64),
                3 => width(w, Undef, Rev64),
                4 => width(w, Clz32, Clz64),
                5 => width(w, Cls32, Cls64),
                _ => Undef,
            };
        }
        0x1b00_0000 if opc == 0 => {
            let sub = (w >> 15) & 1 != 0;
            d.aux = (w >> 10) & 31; // Ra
            d.op = match ((w >> 21) & 7, sf, sub) {
                (0, _, false) => width(w, Madd32, Madd64),
                (0, _, true) => width(w, Msub32, Msub64),
                (1, 1, false) => Smaddl,
                (1, 1, true) => Smsubl,
                (5, 1, false) => Umaddl,
                (5, 1, true) => Umsubl,
                (2, 1, false) if d.aux == 31 => Smulh,
                (6, 1, false) if d.aux == 31 => Umulh,
                _ => Undef,
            };
        }
        _ => return UNDEF,
    }
    d.aux |= w & ALU_CONTROL;
    d
}

fn branch_system(w: u32) -> DecodedInsn {
    let mut d = raw(w, Undef);
    if w & 0x7c00_0000 == 0x1400_0000 {
        d.op = width(w, B, Bl);
        d.imm = sx(w & 0x03ff_ffff, 26) << 2;
    } else if w & 0xff00_0010 == 0x5400_0000 {
        d.op = BCond;
        d.rm = (w & 15) as u8;
        d.imm = sx((w >> 5) & 0x7ffff, 19) << 2;
    } else if w & 0x7e00_0000 == 0x3400_0000 {
        d.op = if w & (1 << 24) == 0 { width(w, Cbz32, Cbz64) } else { width(w, Cbnz32, Cbnz64) };
        d.rn = (w & 31) as u8;
        d.imm = sx((w >> 5) & 0x7ffff, 19) << 2;
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        d.op = if w & (1 << 24) == 0 { Tbz } else { Tbnz };
        d.rn = (w & 31) as u8;
        d.aux = ((w >> 26) & 32) | ((w >> 19) & 31);
        d.imm = sx((w >> 5) & 0x3fff, 14) << 2;
    } else {
        d.op = match w & 0xffff_fc1f {
            0xd61f_0000 => Br,
            0xd63f_0000 => Blr,
            0xd65f_0000 => Ret,
            _ => match w & 0xffe0_001f {
                0xd400_0001 => Svc,
                0xd400_0002 => Hvc,
                0xd420_0000 => Brk,
                0xd440_0000 => Hlt,
                _ => match w {
                    0xd69f_03e0 => Eret,
                    0xd503_207f => Wfi,
                    _ if w & 0xffff_f01f == 0xd503_201f => Nop,
                    _ if w & 0xffff_f0ff == 0xd503_305f => AtomicSlow,
                    _ if matches!(w & 0xffff_f0ff, 0xd503_309f | 0xd503_30bf | 0xd503_30df) => Nop,
                    _ if w & 0xffc0_0000 == 0xd500_0000 => system(w, &mut d),
                    _ => Undef,
                },
            },
        };
        d.imm = u64::from((w >> 5) & 0xffff);
    }
    d
}

fn system(w: u32, d: &mut DecodedInsn) -> Op {
    if (w >> 19) & 3 == 0 {
        // MSR (immediate) SPSel, DAIFSet, DAIFClr.
        return match w & 0xffff_f0ff {
            0xd500_40bf | 0xd503_40df | 0xd503_40ff => SysSlow,
            _ => Undef,
        };
    }
    let read = w & (1 << 21) != 0;
    d.rm = match w & 0x001f_ffe0 {
        0x184100 => 0,         // SP_EL0
        0x1bd040 => 1,         // TPIDR_EL0
        0x1b4200 => 2,         // NZCV
        0x1be040 if read => 3, // CNTVCT_EL0
        _ => return SysSlow,
    };
    if read {
        MrsFast
    } else {
        d.rd = (w & 31) as u8;
        MsrFast
    }
}

fn exclusive(w: u32) -> Op {
    let size = w >> 30;
    let load = w & (1 << 22) != 0;
    let rs = (w >> 16) & 31;
    let rt2 = (w >> 10) & 31;
    match ((w >> 23) & 1, (w >> 21) & 1) {
        (1, 1) if rt2 == 31 => {
            if size == 3 {
                Cas64
            } else {
                AtomicSlow
            }
        }
        (1, 0) if rs == 31 && rt2 == 31 && w & (1 << 15) != 0 => AtomicSlow, // LDAR/STLR
        (0, 1) if size < 2 && rt2 == 31 && (rs | w) & 1 == 0 => AtomicSlow,  // CASP
        (0, 1) if size >= 2 && (!load || rs == 31) => AtomicSlow,            // LDXP/STXP
        (0, 0) if rt2 == 31 && (!load || rs == 31) => AtomicSlow,            // LDXR/STXR
        _ => Undef,
    }
}

// Compact transfer descriptor for the promoted memory instructions. Escape
// instructions retain the original word and reconstruct this same descriptor.
pub(super) const POST: u32 = 1;
pub(super) const PRE: u32 = 3;
pub(super) const REG_OFF: u32 = 4;
pub(super) const LITERAL: u32 = 5;
pub(super) const PAIR: u32 = 1 << 7;

pub(super) fn transfer_format(w: u32) -> u32 {
    let size = w >> 30;
    let opc = (w >> 22) & 3;
    if w & 0x3b00_0000 == 0x1800_0000 {
        return (if size == 1 { 3 } else { 2 }) | (if size == 2 { 2 } else { 1 }) << 2 | LITERAL << 4;
    }
    if w & 0x3a00_0000 == 0x2800_0000 {
        let kind = if opc & 1 == 0 {
            0
        } else if size == 1 {
            2
        } else {
            1
        };
        let wb = match (w >> 23) & 3 {
            POST => POST,
            PRE => PRE,
            _ => 0,
        };
        return (if size == 2 { 3 } else { 2 }) | kind << 2 | wb << 4 | PAIR;
    }
    let mode = if w & (1 << 24) != 0 {
        0
    } else if w & (1 << 21) != 0 {
        REG_OFF
    } else {
        match (w >> 10) & 3 {
            1 => POST,
            3 => PRE,
            _ => 0,
        }
    };
    size | opc << 2 | mode << 4
}

fn load_store(w: u32) -> DecodedInsn {
    let mut d = raw(w, Undef);
    let size = (w >> 30) as usize;
    let opc = ((w >> 22) & 3) as usize;
    let vector = w & (1 << 26) != 0;
    let rt = (w & 31) as u8;
    d.rn = sp(d.rn);
    if w & 0x3e00_0000 == 0x0c00_0000 {
        return structure(w);
    }
    if w & 0x3f00_0000 == 0x0800_0000 {
        d.op = exclusive(w);
        d.rm = ((w >> 16) & 31) as u8;
        d.rd = rt;
        return d;
    }
    if w & 0x3f20_0c00 == 0x3820_0000 {
        d.op = match (size, (w >> 12) & 15) {
            (3, 0) => Ldadd64,
            (3, 8) => Swp64,
            (_, 0..=8) => AtomicSlow,
            _ => Undef,
        };
        return d;
    }
    if w & 0x3b00_0000 == 0x1800_0000 {
        if vector {
            return vector_mem(w, if size == 3 { Undef } else { FpSlow });
        }
        d.op = if size == 3 { Nop } else { LdrLitSlow };
        d.imm = sx((w >> 5) & 0x7ffff, 19) << 2;
        d.rn = REG_XZR;
        return d;
    }
    if w & 0x3a00_0000 == 0x2800_0000 {
        let mode = (w >> 23) & 3;
        let load = opc & 1 != 0;
        if size == 3 {
            return UNDEF;
        }
        if vector {
            return vector_mem(w, FpSlow);
        }
        if size == 1 && (!load || mode == 0) {
            return UNDEF;
        }
        d.op = match (size, mode, load) {
            (2, 1, false) => StpPost64,
            (2, 1, true) => LdpPost64,
            (2, 2, false) => Stp64,
            (2, 2, true) => Ldp64,
            (2, 3, false) => StpPre64,
            (2, 3, true) => LdpPre64,
            (0, 2, false) => Stp32,
            (0, 2, true) => Ldp32,
            _ => LdpStpSlow,
        };
        d.rm = ((w >> 10) & 31) as u8;
        if load {
            d.rm = dest(d.rm);
        } else {
            d.rd = rt;
        }
        d.imm = sx((w >> 15) & 127, 7) << (if size == 2 { 3 } else { 2 });
    } else if w & 0x3a00_0000 == 0x3800_0000 {
        let scaled = w & (1 << 24) != 0;
        let index = !scaled && w & (1 << 21) != 0;
        let mode = (w >> 10) & 3;
        let option = (w >> 13) & 7;
        if index && (mode != 2 || option & 2 == 0) {
            return UNDEF;
        }
        if vector {
            return vector_mem(
                w,
                if (size != 0 && opc >= 2) || (!scaled && !index && mode == 2) { Undef } else { FpSlow },
            );
        }
        if size == 3 && opc == 2 {
            return raw(w, if scaled || index || mode == 0 { Nop } else { Undef });
        }
        if size >= 2 && opc == 3 {
            return UNDEF;
        }
        if opc == 0 {
            d.rd = rt;
        }
        if scaled {
            d.op = [
                [Strb, Ldrb, Ldrsb64, Ldrsb32],
                [Strh, Ldrh, Ldrsh64, Ldrsh32],
                [Str32, Ldr32, Ldrsw, Undef],
                [Str64, Ldr64, Undef, Undef],
            ][size][opc];
            d.imm = u64::from((w >> 10) & 4095) << size;
        } else if index {
            d.op = match (size, opc) {
                (3, 0) => StrReg64,
                (3, 1) => LdrReg64,
                (2, 0) => StrReg32,
                (2, 1) => LdrReg32,
                (_, 0) => StrSlow,
                _ => LdrSlow,
            };
            d.imm = u64::from(option << 8) | (if w & (1 << 12) != 0 { size as u64 } else { 0 });
        } else {
            d.op = match (size, opc, mode) {
                (3, 0, 0) => Stur64,
                (3, 1, 0) => Ldur64,
                (2, 0, 0) => Stur32,
                (2, 1, 0) => Ldur32,
                (3, 0, 1 | 3) => StrPrePost64,
                (3, 1, 1 | 3) => LdrPrePost64,
                (_, 0, _) => StrSlow,
                _ => LdrSlow,
            };
            d.imm = sx((w >> 12) & 511, 9);
        }
    } else {
        return UNDEF;
    }
    if !matches!(d.op, LdrSlow | StrSlow | LdpStpSlow) {
        d.aux = transfer_format(w);
    }
    d
}

fn structure(w: u32) -> DecodedInsn {
    let single = w & (1 << 24) != 0;
    let post = w & (1 << 23) != 0;
    let load = w & (1 << 22) != 0;
    let r = (w >> 21) & 1;
    let opcode = (w >> 12) & 15;
    if w >> 31 != 0 || (!post && w & 0x1f0000 != 0) {
        return UNDEF;
    }
    let one = if single {
        // Bits 15:14 select byte, halfword, word/dword or replicate.
        let scale = opcode >> 2;
        let size = (w >> 10) & 3;
        if (scale == 1 && size & 1 != 0)
            || (scale == 2 && (size >= 2 || (size == 1 && opcode & 1 != 0)))
            || (scale == 3 && (!load || opcode & 1 != 0))
        {
            return UNDEF;
        }
        scale != 3 && opcode & 2 == 0 && r == 0
    } else {
        if r != 0 || !matches!(opcode, 0 | 2 | 4 | 6 | 7 | 8 | 10) {
            return UNDEF;
        }
        let one = matches!(opcode, 2 | 6 | 7 | 10);
        if !one && (w >> 30) & 1 == 0 && (w >> 10) & 3 == 3 {
            return UNDEF;
        }
        one
    };
    vector_mem(
        w,
        if !one {
            FpSlow
        } else if load {
            SimdLd1
        } else {
            SimdSt1
        },
    )
}

fn vector_mem(w: u32, op: Op) -> DecodedInsn {
    let mut d = raw(w, op);
    d.rd = (w & 31) as u8;
    d.rn = sp(d.rn);
    d
}

fn scalar_fp(w: u32) -> Op {
    let sf = w >> 31;
    let ty = (w >> 22) & 3;
    let opcode = (w >> 16) & 31;
    let scale = (w >> 10) & 63;
    let allocated = if w & (1 << 24) != 0 {
        sf == 0 && ty < 2 // FP three-source
    } else if w & (1 << 21) == 0 {
        ty < 2 && (sf == 1 || scale >= 32) && matches!(opcode, 2 | 3 | 24 | 25)
    } else if scale == 0 {
        match opcode {
            0..=5 | 8 | 9 | 16 | 17 | 24 | 25 => ty < 2,
            6 | 7 => ty == sf,             // FMOV between GPR and FP
            14 | 15 => sf == 1 && ty == 2, // FMOV upper D lane
            _ => false,
        }
    } else if sf != 0 {
        false
    } else if scale & 31 == 16 {
        let op = (w >> 15) & 63;
        match op {
            4 | 5 | 7 => ty != 2 && op - 4 != ty, // FCVT S/D/H
            0..=3 | 8..=12 | 14 | 15 => ty < 2,
            _ => false,
        }
    } else {
        ty < 2
            && match scale & 3 {
                1 | 3 => true, // FCCMP(E), FCSEL
                2 => (w >> 12) & 15 <= 8,
                _ if scale == 8 => w & 7 == 0 && (w & 8 == 0 || opcode == 0), // FCMP(E)
                _ if scale & 7 == 4 => w & 0x3e0 == 0,                        // FMOV immediate
                _ => false,
            }
    };
    if allocated {
        FpSlow
    } else {
        Undef
    }
}

// ARMv8 AdvSIMD allocation maps. Rows are vector U:Q (00,01,10,11),
// then scalar U (0,1). Columns are element size. A set bit admits that
// group's opcode. Registers and lane selectors are checked separately.
const THREE_SAME: [[u32; 4]; 6] = [
    [0xdfbfffff, 0x00ffffff, 0xc7ffffff, 0x00000008],
    [0xdfbfffff, 0xdfffffff, 0xc7ffffff, 0xc7830fea],
    [0xfd3fffff, 0x0077ffff, 0x7577ffff, 0x00000008],
    [0xfd3fffff, 0xfd77ffff, 0x7577ffff, 0x75030fea],
    [0x98000a22, 0x98400a22, 0x80400a22, 0x80030fe2],
    [0x30000a22, 0x30400a22, 0x34400a22, 0x34030fe2],
];
const THREE_DIFFERENT: [[u32; 4]; 6] = [
    [0x000055ff, 0x00003fff, 0x00003fff, 0x00000000],
    [0x000055ff, 0x00003fff, 0x00003fff, 0x00000000],
    [0x000015ff, 0x000015ff, 0x000015ff, 0x00000000],
    [0x000015ff, 0x000015ff, 0x000015ff, 0x00000000],
    [0x00000000, 0x00002a00, 0x00002a00, 0x00000000],
    [0x00000000, 0x00000000, 0x00000000, 0x00000000],
];
const TWO_MISC: [[u32; 4]; 6] = [
    [0x3fd40fff, 0x00d40fdd, 0x3f14ffdd, 0x00000000],
    [0x3fd40fff, 0x3fd40fdd, 0x3f14ffdd, 0x2f00ff88],
    [0x3f1c0bfd, 0x005c0bfd, 0xbe1cbbdc, 0x00000000],
    [0x3f1c0bfd, 0x3f5c0bfd, 0xbe1cbbdc, 0xae00bb88],
    [0x3c100088, 0x3c100088, 0xac107088, 0xac007f88],
    [0x3c140088, 0x3c540088, 0x2c143088, 0x2c003b88],
];
const REDUCE: [[u32; 4]; 6] = [
    [0x0c000408, 0x0c000408, 0x00000000, 0x00000000],
    [0x0c000408, 0x0c000408, 0x0c000408, 0x00000000],
    [0x04000408, 0x04000408, 0x00000000, 0x00000000],
    [0x04009408, 0x04000408, 0x04009408, 0x00000000],
    [0x00000000, 0x00000000, 0x00000000, 0x08000000],
    [0x0000b000, 0x0000b000, 0x00009000, 0x00009000],
];
const INDEXED: [[u32; 4]; 6] = [
    [0x00000000, 0x00003dcc, 0x00003fee, 0x00000000],
    [0x00000000, 0x00003dcc, 0x00003fee, 0x00000222],
    [0x00000000, 0x00000455, 0x00000655, 0x00000000],
    [0x00000000, 0x00000455, 0x00000655, 0x00000200],
    [0x00000000, 0x00003888, 0x00003aaa, 0x00000222],
    [0x00000000, 0x00000000, 0x00000200, 0x00000200],
];
const SHIFT: [[u32; 4]; 6] = [
    [0x001f4455, 0x001f4455, 0x901f4455, 0x00000000],
    [0x001f4455, 0x001f4455, 0x901f4455, 0x90004455],
    [0x001f5555, 0x001f5555, 0x901f5555, 0x00000000],
    [0x001f5555, 0x001f5555, 0x901f5555, 0x90005555],
    [0x000c4000, 0x000c4000, 0x900c4000, 0x90004455],
    [0x000f5000, 0x000f5000, 0x900f5000, 0x90005555],
];

fn simd_copy(w: u32, scalar: bool, q: bool, u: bool) -> Op {
    let size = ((w >> 16) & 31).trailing_zeros();
    if size > 3 || w & 0x00c0_8000 != 0 {
        return Undef;
    }
    let op = (w >> 11) & 15;
    let valid = if u {
        q && !scalar
    } else {
        match op {
            0 => q || size < 3,                                     // DUP element, including scalar
            1 => !scalar && (q || size < 3),                        // DUP general
            3 => !scalar && q,                                      // INS general
            5 => !scalar && size < 2 + u32::from(q),                // SMOV
            7 => !scalar && (if q { size == 3 } else { size < 3 }), // UMOV
            _ => false,
        }
    };
    if valid {
        SimdIntSlow
    } else {
        Undef
    }
}

fn simd(w: u32) -> Op {
    let scalar = w & (1 << 28) != 0;
    let q = w & (1 << 30) != 0;
    let u = w & (1 << 29) != 0;
    let mut size = (w >> 22) & 3;
    let row = if scalar { 4 + usize::from(u) } else { 2 * usize::from(u) + usize::from(q) };
    let group;
    let opcode;
    let floating;
    let mut promoted = None;
    if w & (1 << 24) != 0 {
        if w & (1 << 10) == 0 {
            if size == 3 && w & (1 << 21) != 0 {
                return Undef;
            }
            group = &INDEXED;
            opcode = (w >> 12) & 15;
            floating = matches!(opcode, 1 | 5 | 9);
        } else {
            if w & (1 << 23) != 0 {
                return Undef;
            }
            let immh = (w >> 19) & 15;
            if immh == 0 {
                if scalar || w & (1 << 11) != 0 {
                    return Undef;
                }
                let cmode = (w >> 12) & 15;
                return match cmode {
                    15 if !u || q => SimdFpSlow,
                    15 => Undef,
                    14 => SimdMovi,
                    0 | 2 | 4 | 6 | 8 | 10 | 12 | 13 if !u => SimdMovi,
                    _ => SimdIntSlow,
                };
            }
            group = &SHIFT;
            size = immh.ilog2();
            opcode = (w >> 11) & 31;
            floating = matches!(opcode, 28 | 31);
        }
    } else if w & (1 << 21) != 0 {
        if w & (1 << 10) != 0 {
            group = &THREE_SAME;
            opcode = (w >> 11) & 31;
            floating = opcode >= 24;
            if u && opcode == 17 {
                promoted = Some(SimdCmeq);
            }
        } else if w & (1 << 11) == 0 {
            group = &THREE_DIFFERENT;
            opcode = (w >> 12) & 15;
            floating = false;
        } else {
            opcode = (w >> 12) & 31;
            match (w >> 17) & 15 {
                0 => {
                    group = &TWO_MISC;
                    floating = (0xbfc0_f000 & (1u32 << opcode)) != 0 && !(opcode == 28 && size == 2);
                    if !u && opcode == 9 {
                        promoted = Some(SimdCmeq);
                    }
                }
                8 => {
                    group = &REDUCE;
                    floating = matches!(opcode, 12 | 13 | 15);
                }
                _ => return Undef,
            }
        }
    } else if w & (1 << 10) != 0 {
        return simd_copy(w, scalar, q, u);
    } else if !scalar && w & (1 << 15) == 0 {
        let op = (w >> 12) & 7;
        let valid = if u {
            size == 0 && (q || op < 4)
        }
        // EXT
        else if w & (1 << 11) == 0 {
            size == 0
        }
        // TBL/TBX
        else {
            op & 3 != 0 && (q || size < 3)
        }; // ZIP/UZP/TRN
        return if valid { SimdIntSlow } else { Undef };
    } else {
        return Undef;
    }
    if group[row][size as usize] & (1 << opcode) == 0 {
        Undef
    } else {
        promoted.unwrap_or(if floating { SimdFpSlow } else { SimdIntSlow })
    }
}

fn simd_fp(w: u32) -> DecodedInsn {
    let op = if w & 0x7000_0000 == 0x1000_0000 {
        scalar_fp(w)
    } else if w >> 31 == 0 && (w & (1 << 28) == 0 || w & (1 << 30) != 0) {
        simd(w)
    } else {
        Undef
    };
    let mut d = raw(w, op);
    d.rd = (w & 31) as u8; // V31 is a real register
    d
}
