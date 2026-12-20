//! NVIDIA Blackwell GB202 (`sm_120`) instruction encoder and constant-bank ABI.
//!
//! Every field position and every opcode template below was read off the driver's own SM120
//! code by `examples/sm120_probe.rs` (tiny PTX kernels linked by libcuda's `cuLink*` on an
//! sm_120 board, dumped word by word and cross-checked against the toolkit disassembler).
//! `tests/unit_pipeline.rs` holds those driver words as golden vectors. Nothing here comes
//! from a third-party encoder table.
//!
//! Word layout shared by the forms used here:
//! - `lo[11:0]` opcode (bits 9..12 select the form: register / immediate),
//! - `lo[15:12]` guard predicate (index | negate << 3; 7 = PT),
//! - `lo[23:16]` Rd, `lo[31:24]` Ra, `lo[39:32]` Rb or `lo[63:32]` a 32-bit immediate,
//! - `hi[7:0]` Rc, the rest of `hi[40:0]` modifiers, `hi[63:41]` the control word.

use super::*;

pub struct Sm120Isa;

/// `c[0x0]` ABI (calibrated): ntid.{x,y,z} at 0x360, nctaid.{x,y,z} at 0x370, the stack
/// pointer at 0x37c, the global memory descriptor at 0x358 and parameters from 0x380.
pub const CBANK_NTID: u16 = 0x360;
pub const CBANK_NCTAID: u16 = 0x370;
/// The live SM120 driver launch returned zero in both descriptor DWORDs.
pub const CBANK_MEM_DESC: u16 = 0x358;
pub const CBANK_PARAMS: u16 = 0x380;
/// The CTA's reserved shared window (`.nv.reservedSmem.cap`): user shared memory starts here.
pub const SHARED_RESERVED: u32 = 0x400;
/// `e_flags` of an sm_120 CUBIN and its ABI version byte.
pub const ELF_FLAGS: u32 = 0x0600_7804;
pub const ELF_ABI_VERSION: u8 = 8;
/// The memory descriptor's uniform register (`desc[UR4]`).
pub const DESC_UR: u8 = 4;

const PT_GUARD: u64 = 0x7 << 12;

fn guard_bits(g: Option<(u8, bool)>) -> u64 {
    match g {
        None => PT_GUARD,
        Some((p, neg)) => ((p as u64 & 7) | (neg as u64) << 3) << 12,
    }
}
fn r(x: Option<u8>) -> u64 {
    x.unwrap_or(RZ) as u64
}
fn ps_bits(ps: Option<(u8, bool)>) -> u64 {
    let (p, n) = ps.unwrap_or((PT, false));
    (p as u64 & 7) << 23 | (n as u64) << 26
}
fn mem_code(w: MemWidth) -> u64 {
    match w {
        MemWidth::U8 => 0,
        MemWidth::S8 => 1,
        MemWidth::U16 => 2,
        MemWidth::S16 => 3,
        MemWidth::B32 => 4,
        MemWidth::B64 => 5,
        MemWidth::B128 => 6,
    }
}
fn sr_code(sr: SpecialReg) -> u64 {
    match sr {
        SpecialReg::LaneId => 0x00,
        SpecialReg::TidX => 0x21,
        SpecialReg::TidY => 0x22,
        SpecialReg::TidZ => 0x23,
        SpecialReg::CtaIdX => 0x25,
        SpecialReg::CtaIdY => 0x26,
        SpecialReg::CtaIdZ => 0x27,
        SpecialReg::LtMask => 0x39,
        SpecialReg::CgaCtaId => 0x88,
    }
}
fn offset24(off: i32) -> Result<u64, String> {
    if !(-(1 << 23)..(1 << 23)).contains(&off) {
        return Err(format!("memory offset {off} does not fit 24 bits"));
    }
    Ok((off as u32 as u64 & 0xff_ffff) << 40)
}

fn offset_u22(off: i32) -> Result<u64, String> {
    if !(0..1 << 22).contains(&off) {
        return Err(format!("atomic offset {off} does not fit 22 unsigned bits"));
    }
    Ok((off as u64) << 40)
}

/// The register/immediate form of a binary op: `(reg form opcode, imm form opcode)`.
fn rb_form(b: Src<u8>, reg_op: u64, imm_op: u64) -> (u64, u64) {
    match b {
        Src::Reg(x) => (reg_op, (x as u64) << 32),
        Src::Zero => (reg_op, (RZ as u64) << 32),
        Src::Imm(v) => (imm_op, (v as u64) << 32),
    }
}

/// The `b` slot of a form whose immediate variant is not calibrated.
fn reg_only(b: Src<u8>, name: &str) -> Result<u64, String> {
    match b {
        Src::Reg(x) => Ok((x as u64) << 32),
        Src::Zero => Ok((RZ as u64) << 32),
        Src::Imm(_) => Err(format!("{name} takes a register (its immediate form is not calibrated)")),
    }
}

/// Encodes a branch displacement (bytes from the next instruction, a multiple of 4): the low
/// 8 bits of disp/4 sit at lo[23:16], the rest at lo[63:34] and hi[17:0].
fn bra_disp(lo: &mut u64, hi: &mut u64, disp: i64) {
    let d4 = (disp >> 2) as u64;
    *lo |= (d4 & 0xff) << 16 | ((d4 >> 8) & 0x3fff_ffff) << 34;
    *hi |= (d4 >> 38) & 0x3ffff;
}

pub(crate) fn decode_bra_disp(lo: u64, hi: u64) -> i64 {
    let d4 = ((lo >> 16) & 0xff) | ((lo >> 34) & 0x3fff_ffff) << 8 | (hi & 0x3ffff) << 38;
    // sign-extend from 56 bits
    (((d4 << 8) as i64) >> 8) << 2
}

impl SassIsa for Sm120Isa {
    fn arch(&self) -> SassArch {
        SassArch::Sm120
    }
    fn param_cbank_offset(&self) -> u16 {
        CBANK_PARAMS
    }
    fn nctaid_cbank_offset(&self, axis: usize) -> u16 {
        CBANK_NCTAID + 4 * axis as u16
    }
    fn ntid_cbank_offset(&self, axis: usize) -> u16 {
        CBANK_NTID + 4 * axis as u16
    }
    fn mem_desc_cbank_offset(&self) -> u16 {
        CBANK_MEM_DESC
    }
    fn shared_base(&self) -> u32 {
        SHARED_RESERVED
    }
    fn reg_alloc_granularity(&self) -> u8 {
        8
    }
    fn reserved_top_regs(&self) -> u8 {
        // A kernel touching either of the top two registers of its declared count faults with
        // CUDA_ERROR_ILLEGAL_INSTRUCTION (live bisection); the driver's own images agree.
        2
    }
    fn fixed_latency(&self, op: &Opc) -> u8 {
        match op {
            Opc::Hmma { .. } => 30,
            Opc::IMadWide { .. } => 7,
            _ => 6,
        }
    }
    fn pred_sel_latency(&self) -> u8 { 6 }
    fn pred_guard_latency(&self) -> u8 { 14 }

    fn encode_inst(&self, i: &PhysInst, pc: u32, block_offsets: &[u32]) -> Result<SassWord, String> {
        if i.scales.is_some() != matches!(i.opc, Opc::Hmma { kind: HmmaKind::Omma(_) }) {
            return Err("only OMMA requires block scales".into());
        }
        let g = guard_bits(i.guard);
        let d = r(i.d) << 16;
        let a = r(i.a) << 24;
        let c = r(i.c);
        let target_addr = |t: u32| -> Result<i64, String> {
            block_offsets.get(t as usize).map(|&x| x as i64).ok_or_else(|| format!("branch to unknown block {t}"))
        };
        let (lo, hi): (u64, u64) = match i.opc {
            Opc::IAdd3 | Opc::Prmt => {
                let (op, b, hi) = if i.opc == Opc::Prmt {
                    let (op, b) = rb_form(i.b, 0x216, 0x816);
                    (op, b, c)
                } else {
                    let (op, b) = rb_form(i.b, 0x210, 0x810);
                    (op, b, 0x07ff_e000 | c)
                };
                (op | g | d | a | b, hi)
            }
            Opc::Idp4a { sign } => (0x226 | g | d | a | reg_only(i.b, "IDP.4A")?,
                c | match sign { IdpSign::U8U8 => 0, IdpSign::U8S8 => 0x400, IdpSign::S8S8 => 0x600 }),
            Opc::Popc => (0x309 | g | d | reg_only(i.b, "POPC")?, 0),
            Opc::F2F16 { half } => (0x230 | g | d | (0xff << 24) | reg_only(i.b, "HADD2.F32")?
                | ((2 + half as u64) << 60), 0x4100),
            Opc::F2Fp { kind } => (0x23e | g | d | a | reg_only(i.b, "F2FP")?, 0xff | ((kind == F16PackKind::Bf16x2) as u64) << 12),
            Opc::HMul2 => (0x232 | g | d | a | reg_only(i.b, "HMUL2")?, 0),
            Opc::Ldsm { count, trans, offset } => (0x83b | g | d | a | offset24(offset)?,
                ((count as u8).trailing_zeros() as u64) << 8 | (trans as u64) << 14),
            Opc::Hmma { kind } => {
                let widths = i.opc.widths();
                for (reg, words) in [(i.d, widths.d), (i.a, widths.a), (i.b.reg().copied(), widths.b), (i.c, widths.c)] {
                    if reg.is_some_and(|r| r != RZ && (r % words != 0 || u16::from(r) + u16::from(words) > u16::from(RZ))) {
                        return Err("invalid matrix multiply register tuple".into());
                    }
                }
                let (op, modifier) = match kind {
                    HmmaKind::F16 => (0x23c, 0x1800),
                    HmmaKind::Bf16 => (0x23c, 0x41800),
                    HmmaKind::F16Acc => (0x23c, 0x0800),
                    HmmaKind::ImmaS8 => (0x237, 0x405c00),
                    HmmaKind::ImmaS8K16 => (0x237, 0x405400),
                    // sm120_probe narrow, PTX 8.7. K32 on both targets and
                    // block-scaled K64 on sm_120a. No scale register reuse.
                    HmmaKind::Qmma { a, b } => (0x27a, 0x2c00
                        | (u64::from(a == Fp8::E5M2) << 14) | (u64::from(b == Fp8::E5M2) << 15)),
                    HmmaKind::Omma(fmt) => {
                        let s = i.scales.unwrap();
                        let (lo, hi) = match s.selector {
                            ScaleSelector::Zero => (0x7000_0000_0000_047f, 0x3e00),
                            ScaleSelector::Ur6 => (0x6000_0000_0000_047f, 0),
                        };
                        let format = match fmt { BlockScale::Ue4M3 => 0x40000, BlockScale::Ue8M0 => 0x80000 };
                        (lo | (u64::from(s.a) << 40) | (u64::from(s.b) << 52), hi | format)
                    }
                };
                (op | g | d | a | reg_only(i.b, "matrix multiply")?, modifier | c)
            }
            Opc::Mov => {
                let (op, b) = rb_form(i.b, 0x202, 0x802);
                (op | g | d | b, 0xf00)
            }
            Opc::S2R(sr) => (0x919 | g | d, sr_code(sr) << 8),
            Opc::Ldc { offset, wide } => {
                if offset % 4 != 0 {
                    return Err(format!("LDC offset {offset:#x} is not word aligned"));
                }
                (0xb82 | g | d | a | (offset as u64) << 38, if wide { 5 << 9 } else { 4 << 9 })
            }
            Opc::LdcuDesc { offset } => (0x7ac | g | (DESC_UR as u64) << 16 | 0xff << 24 | (offset as u64) << 37, 0x0800_0a00),
            Opc::IAdd { neg_a, neg_b, wide } => {
                let (op, b) = rb_form(i.b, 0x235, 0x835);
                let b = match i.b {
                    Src::Imm(v) if neg_b => (v.wrapping_neg() as u64) << 32,
                    _ => b | if neg_b { 1 << 63 } else { 0 },
                };
                if wide && op != 0x235 {
                    return Err("IADD.64 takes registers only".into());
                }
                (op | g | d | a | b, 0x078e_0000 | (neg_a as u64) << 8 | (wide as u64) << 9)
            }
            Opc::IMad { signed } => {
                let (op, b) = rb_form(i.b, 0x224, 0x824);
                (op | g | d | a | b, 0x078e_0000 | (signed as u64) << 9 | c)
            }
            Opc::IMadWide { signed } => {
                let (op, b) = rb_form(i.b, 0x225, 0x825);
                (op | g | d | a | b, 0x078e_0000 | (signed as u64) << 9 | c)
            }
            Opc::IMadHi { signed } => {
                let (op, b) = rb_form(i.b, 0x227, 0x827);
                (op | g | d | a | b, 0x078e_0000 | (signed as u64) << 9 | c)
            }
            Opc::Lop3 { lut } => {
                let (op, b) = rb_form(i.b, 0x212, 0x812);
                (op | g | d | a | b, 0x078e_0000 | (lut as u64) << 8 | c)
            }
            Opc::Shf(kind) => {
                if kind == ShfKind::LeftU32 && matches!(i.b, Src::Imm(_)) {
                    return Err("SHF.L by an immediate is not calibrated (use IMAD by the power of two)".into());
                }
                let (op, b) = rb_form(i.b, 0x219, 0x819);
                let m = match kind {
                    ShfKind::LeftU32 => 0x0600,
                    ShfKind::RightU32 => 0x0001_1600,
                    ShfKind::RightS32 => 0x0001_1400,
                };
                (op | g | d | a | b, m | c)
            }
            Opc::IMnmx { signed, max } => {
                let (op, b) = (0x248, reg_only(i.b, "VIMNMX")?);
                (op | g | d | a | b, 0x03fe_0000 | (signed as u64) << 8 | (max as u64) << 26)
            }
            Opc::Sel => {
                let (op, b) = rb_form(i.b, 0x207, 0x807);
                (op | g | d | a | b, ps_bits(i.ps))
            }
            Opc::ISetp { cmp, signed, logic } => {
                let (op, b) = rb_form(i.b, 0x20c, 0x80c);
                let pd = i.pd.unwrap_or(PT) as u64;
                (op | g | a | b, 0x70 | (signed as u64) << 9 | (logic as u64) << 10 | (cmp as u64) << 12 | pd << 17 | 7 << 20 | ps_bits(i.ps))
            }
            Opc::FAdd { neg_a, neg_b, abs_a } => {
                let (op, b) = rb_form(i.b, 0x221, 0x421);
                if neg_b && op != 0x221 {
                    return Err("FADD negation of an immediate (fold it into the constant)".into());
                }
                (op | g | d | a | b | (neg_b as u64) << 63, (neg_a as u64) << 8 | (abs_a as u64) << 9)
            }
            Opc::FMul { rz } => {
                let (op, b) = rb_form(i.b, 0x220, 0x820);
                (op | g | d | a | b, 0x0040_0000 | if rz { 3 << 14 } else { 0 })
            }
            Opc::FFma { neg } => {
                // 0x223: a * b + c; 0x823: a * imm + c (c in hi[7:0] either way)
                let (op, b) = rb_form(i.b, 0x223, 0x823);
                (op | g | d | a | b, c | (neg as u64) << 8)
            }
            Opc::FMnmx { max } => {
                let (op, b) = (0x209, reg_only(i.b, "FMNMX")?);
                (op | g | d | a | b, 0x0380_0000 | (max as u64) << 26)
            }
            Opc::FSetp { cmp, logic, abs_a } => {
                let (op, b) = rb_form(i.b, 0x20b, 0x80b);
                let pd = i.pd.unwrap_or(PT) as u64;
                (op | g | a | b, (abs_a as u64) << 9 | (logic as u64) << 10 | (cmp as u64) << 12 | pd << 17 | 7 << 20 | ps_bits(i.ps))
            }
            Opc::FSel => {
                let (op, b) = (0x208, reg_only(i.b, "FSEL")?);
                (op | g | d | a | b, ps_bits(i.ps))
            }
            Opc::I2F { signed } => {
                let (op, b) = (0x245, reg_only(i.b, "I2FP")?);
                (op | g | d | b, 0x0020_1000 | (signed as u64) << 10)
            }
            Opc::F2I { signed, rnd } => {
                let (op, b) = (0x305, reg_only(i.b, "F2I")?);
                (op | g | d | b, 0x0020_3000 | (rnd as u64) << 14 | (signed as u64) << 8)
            }
            Opc::Frnd(rnd) => {
                let (op, b) = (0x307, reg_only(i.b, "FRND")?);
                (op | g | d | b, 0x0020_1000 | (rnd as u64) << 14)
            }
            Opc::Mufu(f) => {
                let (op, b) = (0x308, reg_only(i.b, "MUFU")?);
                (op | g | d | b, (f as u64) << 10)
            }
            Opc::Ldg { width, offset } => {
                (0x981 | g | d | a | (DESC_UR as u64) << 32 | offset24(offset)?, 0x0c1e_1100 | mem_code(width) << 9)
            }
            Opc::Stg { width, offset } => {
                let (_, b) = rb_form(i.b, 0, 0);
                (0x986 | g | a | b | offset24(offset)?, 0x0c10_1100 | mem_code(width) << 9 | DESC_UR as u64)
            }
            Opc::Lds { width, offset } => (0x984 | g | d | a | offset24(offset)?, mem_code(width) << 9),
            Opc::Sts { width, offset } => {
                let (_, b) = rb_form(i.b, 0, 0);
                (0x388 | g | a | b | offset24(offset)?, mem_code(width) << 9)
            }
            Opc::Ldgsts { width, bypass, mode, sm_off, gm_off } => {
                let wcode = match width {
                    MemWidth::B32 => 0, MemWidth::B64 => 1, MemWidth::B128 => 2,
                    _ => return Err(format!("invalid LDGSTS width {width:?}")),
                };
                if !(-2048..2048).contains(&gm_off) || !(-(1 << 19)..1 << 19).contains(&sm_off) {
                    return Err(format!("LDGSTS offsets out of range: shared {sm_off}, global {gm_off}"));
                }
                let Src::Reg(smem) = i.b else { return Err("LDGSTS requires a shared address in b".into()) };
                if !i.a.is_some_and(|r| r % 2 == 0 && r < 254) || i.d.is_some() || i.c.is_some() || i.pd.is_some()
                    || (mode != LdgstsMode::ZFill && i.ps.is_some()) {
                    return Err("invalid LDGSTS operand slots".into());
                }
                let pred = match mode {
                    LdgstsMode::Full => None,
                    LdgstsMode::ZeroAll => Some((PT, true)),
                    LdgstsMode::ZFill => i.ps,
                };
                let lo = 0xfae | g | u64::from(smem) << 16 | a | (gm_off as u64 & 0xfff) << 32 | (sm_off as u64 & 0xfffff) << 44;
                let hi = 0x0818_1000 | u64::from(!bypass) << 17 | u64::from(mode == LdgstsMode::ZFill) << 18
                    | wcode << 10 | ps_bits(pred) | u64::from(DESC_UR);
                (lo, hi)
            }
            Opc::Ldgdepbar | Opc::Depbar { .. } if i.d.is_some() || i.a.is_some() || i.b != Src::Zero
                || i.c.is_some() || i.ps.is_some() || i.pd.is_some() => return Err(format!("invalid {:?} operand slots", i.opc)),
            Opc::Ldgdepbar => (0x9af | g, 0),
            Opc::Depbar { bar: 0, count: count @ 0..=63 } => (0x0000_8000_0000_091a | g | u64::from(count) << 38, 0),
            Opc::Depbar { .. } => return Err("DEPBAR.LE requires SB0 and a 6-bit count".into()),
            Opc::Atomg { op, signed, offset } | Opc::Atoms { op, signed, offset } => {
                let global = matches!(i.opc, Opc::Atomg { .. });
                if i.a.is_none() || global && !i.a.is_some_and(|r| r % 2 == 0 && r < 254) || i.c.is_some() || i.ps.is_some() || i.pd.is_some() {
                    return Err("invalid atomic address or operand slots".into());
                }
                let operands = g | d | a | reg_only(i.b, "atomic")? | offset_u22(offset)?;
                if op == AtomOp::Cas {
                    let Src::Reg(rb) = i.b else { return Err("CAS requires a register pair".into()) };
                    if rb % 2 != 0 || rb >= 254 { return Err(format!("invalid CAS pair R{rb}")); }
                    let (opc, hi) = if global { (0x3a9, 0x001e_e100) } else { (0x38d, 0) };
                    (opc | operands, hi | u64::from(rb + 1))
                } else {
                    let operation = match op {
                        AtomOp::Add => 0,
                        AtomOp::Min => 0x0080_0000,
                        AtomOp::Max => 0x0100_0000,
                        AtomOp::Exch | AtomOp::FAdd => 0x0400_0000,
                        AtomOp::Cas => unreachable!(),
                    };
                    let sign = u64::from((signed && op != AtomOp::Exch) || op == AtomOp::FAdd) << 9;
                    if global {
                        let opcode = if op == AtomOp::FAdd { 0x9a3 } else { 0x9a8 };
                        (opcode | operands | (1 << 63), 0x081e_f100 | operation | sign | u64::from(DESC_UR))
                    } else {
                        if op == AtomOp::FAdd { return Err("shared FP32 atomic add requires a CAS loop".into()); }
                        (0x38c | operands, operation | sign)
                    }
                }
            }
            Opc::Warpsync { all } => {
                if all == i.a.is_some() || i.d.is_some() || i.b != Src::Zero || i.c.is_some() || i.pd.is_some() || i.ps.is_some() {
                    return Err("invalid WARPSYNC operands".into());
                }
                (if all { 0x948 | g } else { 0x348 | g | a }, 0x0380_0000)
            }
            Opc::Shfl { mode, lane, clamp } => {
                let (op, lanef) = match (lane, i.b) {
                    (Some(l), _) => (0xf89, (l as u64 & 31) << 53),
                    (None, Src::Reg(x)) => (0x589, (x as u64) << 32),
                    (None, _) => (0x589, (RZ as u64) << 32),
                };
                (op | g | d | a | lanef | (clamp as u64 & 0x1fff) << 40 | (mode as u64) << 58, 0x000e_0000)
            }
            // The graphics forms below follow the SM70+ layout as extended for SM100+ (bindless
            // texture handles in a general register, the zero uniform register 255 in the two
            // uniform slots, the split level-of-detail field); the mock decodes them and the
            // round-trip test pins every field.
            Opc::Ald { offset, comps } | Opc::Ast { offset, comps } => {
                if !matches!(comps, 1 | 2 | 4) || offset % 4 != 0 || offset >= 0x400 {
                    return Err(format!("attribute access of {comps} words at {offset:#x}"));
                }
                let fields = (u64::from(offset) << 40, u64::from(comps - 1) << 10);
                if matches!(i.opc, Opc::Ald { .. }) {
                    if i.a.is_some() || i.b != Src::Zero || i.c.is_some() || i.d.is_none() {
                        return Err("invalid ALD operand slots".into());
                    }
                    (0x321 | g | d | a | (RZ as u64) << 32 | fields.0, fields.1)
                } else {
                    if i.a.is_some() || i.c.is_some() || i.d.is_some() || i.b.reg().is_none() {
                        return Err("invalid AST operand slots".into());
                    }
                    (0x322 | g | a | reg_only(i.b, "AST")? | fields.0, c | fields.1)
                }
            }
            Opc::Ipa { offset, mode } => {
                if offset % 4 != 0 || offset >= 0x400 || i.a.is_some() || i.b != Src::Zero || i.c.is_some() || i.d.is_none() {
                    return Err(format!("invalid IPA at {offset:#x}"));
                }
                (0x326 | g | d | (RZ as u64) << 32, u64::from(offset >> 2) | (mode as u64) << 14 | 7 << 17)
            }
            Opc::Tex { dim, lod, shadow } => {
                if i.d.is_none_or(|d| d % 4 != 0 || d > 248) || i.a.is_none() || i.b.reg().is_none() || i.c.is_some() {
                    return Err("invalid TEX operand slots".into());
                }
                // Results: the first two channels at d, the last two at d + 2.
                let lo = 0xd61 | g | d | a | reg_only(i.b, "TEX")? | 0xff << 40 | 0xff << 48 | (lod as u64 & 1) << 59 | (dim as u64) << 61;
                let derivs = if lod == TexLod::Zero { 0 } else { 3 };
                let hi = (r(i.d) + 2) | 0xf << 8 | derivs << 12 | u64::from(shadow) << 14 | 7 << 17 | 1 << 20 | (lod as u64 >> 1) << 23 | 1 << 27;
                (lo, hi)
            }
            Opc::Txd { dim } => {
                if i.d.is_none_or(|d| d % 4 != 0 || d > 248) || i.a.is_none() || i.b.reg().is_none() || i.c.is_some() {
                    return Err("invalid TXD operand slots".into());
                }
                let lo = 0xd6d | g | d | a | reg_only(i.b, "TXD")? | 0xff << 40 | 0xff << 48 | (dim as u64) << 61;
                (lo, (r(i.d) + 2) | 0xf << 8 | 7 << 17 | 1 << 20 | 1 << 27)
            }
            Opc::Kill => {
                if i.d.is_some() || i.a.is_some() || i.b != Src::Zero || i.c.is_some() || i.pd.is_some() || i.ps.is_some() {
                    return Err("invalid KILL operand slots".into());
                }
                (0x95b | g, 0x0380_0000)
            }
            Opc::FSwzAdd { ops } => {
                if i.d.is_none() || i.a.is_none() || i.c.is_none() || i.b != Src::Zero {
                    return Err("invalid FSWZADD operand slots".into());
                }
                let sub = ops.iter().enumerate().fold(0u64, |v, (k, &op)| v | (op as u64) << (2 * (3 - k)));
                // `.NDV`: the lanes of a quad are never treated as divergent.
                (0x822 | g | d | a | sub << 32, c | 1 << 13)
            }
            Opc::Vote => (0x806 | g | d, 0x000e_0100 | ps_bits(i.ps)),
            Opc::BarSync => (0xb1d | g, 0x0001_0000),
            Opc::Bssy { bar, target } => {
                // the target is the instruction after the merge block's leading BSYNC
                let disp = target_addr(target)? + 16 - (pc as i64 + 16);
                (0x945 | g | (bar as u64 & 15) << 16 | (disp as u32 as u64) << 32, 0x0380_0200)
            }
            Opc::Bsync { bar } => (0x941 | g | (bar as u64 & 15) << 16, 0x0380_0200),
            Opc::Bra { target } => {
                let disp = target_addr(target)? - (pc as i64 + 16);
                let (mut lo, mut hi) = (0x947 | g, 0x0380_0000);
                bra_disp(&mut lo, &mut hi, disp);
                (lo, hi)
            }
            Opc::Exit => (0x94d | g, 0x0380_0000),
            Opc::Nop => (0x918 | g, 0),
        };
        Ok(SassWord { lo, hi })
    }

    fn encode_self_bra(&self, _pc: u32) -> SassWord {
        let (mut lo, mut hi) = (0x947 | PT_GUARD, 0x0380_0000);
        bra_disp(&mut lo, &mut hi, -16);
        SassWord { lo, hi }
    }

    fn encode_nop(&self, ctrl: CtrlWord) -> SassWord {
        SassWord { lo: 0x918 | PT_GUARD, hi: 0 }.with_ctrl(ctrl)
    }

    fn elf_abi_version(&self) -> u8 {
        ELF_ABI_VERSION
    }
    fn elf_flags(&self) -> u32 {
        ELF_FLAGS
    }
}
