//! Decoder and listing for the SM120 instruction forms `sm120.rs` writes (the inverse of its
//! field layout; `tests/unit_pipeline.rs` round-trips every form against the driver's words).

use super::sm120::decode_bra_disp;
use super::*;

/// One decoded instruction. A `BRA`'s `target` is the absolute byte address it jumps to, a
/// `BSSY`'s the address of the `BSYNC` it pairs with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub inst: PhysInst,
    pub ctrl: CtrlWord,
}

fn opt(r: u64) -> Option<u8> {
    let r = (r & 0xff) as u8;
    (r != RZ).then_some(r)
}
fn src_reg(r: u64) -> Src<u8> {
    match opt(r) {
        Some(r) => Src::Reg(r),
        None => Src::Zero,
    }
}
fn guard_of(lo: u64) -> Option<(u8, bool)> {
    let g = ((lo >> 12) & 0xf) as u8;
    let (p, neg) = (g & 7, g >> 3 == 1);
    (p != PT || neg).then_some((p, neg))
}
fn ps_of(hi: u64) -> Option<(u8, bool)> {
    let (p, neg) = (((hi >> 23) & 7) as u8, (hi >> 26) & 1 == 1);
    (p != PT || neg).then_some((p, neg))
}
fn width_of(code: u64) -> Result<MemWidth, String> {
    Ok(match code & 7 {
        0 => MemWidth::U8,
        1 => MemWidth::S8,
        2 => MemWidth::U16,
        3 => MemWidth::S16,
        4 => MemWidth::B32,
        5 => MemWidth::B64,
        6 => MemWidth::B128,
        c => return Err(format!("memory width code {c}")),
    })
}
fn round_of(code: u64) -> Round {
    match code & 3 {
        0 => Round::Rn,
        1 => Round::Floor,
        2 => Round::Ceil,
        _ => Round::Trunc,
    }
}
fn icmp_of(c: u64) -> Result<ICmp, String> {
    Ok(match c & 7 {
        1 => ICmp::Lt,
        2 => ICmp::Eq,
        3 => ICmp::Le,
        4 => ICmp::Gt,
        5 => ICmp::Ne,
        6 => ICmp::Ge,
        c => return Err(format!("integer compare code {c}")),
    })
}
fn fcmp_of(c: u64) -> Result<FCmp, String> {
    use FCmp::*;
    Ok(match c & 0xf {
        1 => Lt,
        2 => Eq,
        3 => Le,
        4 => Gt,
        5 => Ne,
        6 => Ge,
        7 => Num,
        8 => Nan,
        9 => Ltu,
        10 => Equ,
        11 => Leu,
        12 => Gtu,
        13 => Neu,
        14 => Geu,
        c => return Err(format!("float compare code {c}")),
    })
}
fn logic_of(c: u64) -> Result<PredLogic, String> {
    Ok(match c & 3 {
        0 => PredLogic::And,
        1 => PredLogic::Or,
        2 => PredLogic::Xor,
        c => return Err(format!("predicate logic code {c}")),
    })
}
fn sr_of(c: u64) -> Result<SpecialReg, String> {
    Ok(match c & 0xff {
        0x00 => SpecialReg::LaneId,
        0x21 => SpecialReg::TidX,
        0x22 => SpecialReg::TidY,
        0x23 => SpecialReg::TidZ,
        0x25 => SpecialReg::CtaIdX,
        0x26 => SpecialReg::CtaIdY,
        0x27 => SpecialReg::CtaIdZ,
        0x39 => SpecialReg::LtMask,
        0x88 => SpecialReg::CgaCtaId,
        c => return Err(format!("special register {c:#x}")),
    })
}
fn mufu_of(c: u64) -> Result<MufuFn, String> {
    Ok(match c & 0xf {
        0 => MufuFn::Cos,
        1 => MufuFn::Sin,
        2 => MufuFn::Ex2,
        3 => MufuFn::Lg2,
        4 => MufuFn::Rcp,
        5 => MufuFn::Rsq,
        8 => MufuFn::Sqrt,
        9 => MufuFn::Tanh,
        c => return Err(format!("MUFU function {c}")),
    })
}
fn off24(lo: u64) -> i32 {
    (((lo >> 40) as u32) << 8) as i32 >> 8
}

/// Decodes the word at byte address `pc`.
pub fn decode(w: SassWord, pc: u32) -> Result<Decoded, String> {
    let (lo, hi) = (w.lo, w.hi & SassWord::HI_OP_MASK);
    let op = lo & 0xfff;
    let mut i = PhysInst::new(Opc::Nop);
    i.guard = guard_of(lo);
    let (d, a, rb, c) = (opt(lo >> 16), opt(lo >> 24), lo >> 32, opt(hi));
    let imm = Src::Imm((lo >> 32) as u32);
    let form = |reg_op: u64| if op == reg_op { src_reg(rb) } else { imm };
    let b_reg_only = || src_reg(rb);
    macro_rules! set {
        ($opc:expr, d=$d:expr, a=$a:expr, b=$b:expr, c=$c:expr) => {{
            i.opc = $opc;
            i.d = $d;
            i.a = $a;
            i.b = $b;
            i.c = $c;
        }};
    }
    match op {
        0x210 | 0x810 if hi & !0xff == 0x07ff_e000 => set!(Opc::IAdd3, d=d, a=a, b=form(0x210), c=c),
        0x216 | 0x816 if hi <= 0xff => set!(Opc::Prmt, d=d, a=a, b=form(0x216), c=c),
        0x226 => {
            let sign = match hi & !0xff { 0 => IdpSign::U8U8, 0x400 => IdpSign::U8S8, 0x600 => IdpSign::S8S8, _ => return Err("unsupported IDP modifiers".into()) };
            set!(Opc::Idp4a { sign }, d=d, a=a, b=b_reg_only(), c=c);
        }
        0x309 if hi == 0 => set!(Opc::Popc, d=d, a=None, b=b_reg_only(), c=None),
        0x230 if hi == 0x4100 && a.is_none() && matches!(lo >> 60, 2 | 3) => {
            let half = if lo >> 60 == 2 { HalfSel::H0 } else { HalfSel::H1 };
            set!(Opc::F2F16 { half }, d=d, a=None, b=b_reg_only(), c=None);
        }
        0x23e if matches!(hi, 0xff | 0x10ff) => {
            let kind = if hi == 0xff { F16PackKind::F16x2 } else { F16PackKind::Bf16x2 };
            set!(Opc::F2Fp { kind }, d=d, a=a, b=b_reg_only(), c=None);
        }
        0x232 if hi == 0 => set!(Opc::HMul2, d=d, a=a, b=b_reg_only(), c=None),
        0x83b if hi & !0x4300 == 0 => {
            let count = match (hi >> 8) & 3 { 0 => LdsmCount::X1, 1 => LdsmCount::X2, 2 => LdsmCount::X4, _ => return Err("invalid LDSM count".into()) };
            set!(Opc::Ldsm { count, trans: hi & 0x4000 != 0, offset: off24(lo) }, d=d, a=a, b=Src::Zero, c=None);
        }
        0x237 if matches!(hi & !0xff, 0x405c00 | 0x405400) => {
            let kind = if hi & 0x800 != 0 { HmmaKind::ImmaS8 } else { HmmaKind::ImmaS8K16 };
            set!(Opc::Hmma { kind }, d=d, a=a, b=b_reg_only(), c=c);
        }
        0x27a if lo >> 40 == 0 && hi & !0xc0ff == 0x2c00 => {
            let fp = |mask| if hi & mask == 0 { Fp8::E4M3 } else { Fp8::E5M2 };
            let kind = HmmaKind::Qmma { a: fp(0x4000), b: fp(0x8000) };
            set!(Opc::Hmma { kind }, d=d, a=a, b=b_reg_only(), c=c);
        }
        0x47f if (lo >> 48) & 15 == 0 => {
            let selector = match (lo >> 60, hi & 0x3e00) {
                (7, 0x3e00) => ScaleSelector::Zero,
                (6, 0) => ScaleSelector::Ur6,
                _ => return Err("uncalibrated OMMA scale selector".into()),
            };
            let format = match hi & !0x3eff {
                0x40000 => BlockScale::Ue4M3,
                0x80000 => BlockScale::Ue8M0,
                _ => return Err("unsupported OMMA modifiers".into()),
            };
            i.scales = Some(MmaScales { a: (lo >> 40) as u8, b: (lo >> 52) as u8, selector });
            set!(Opc::Hmma { kind: HmmaKind::Omma(format) }, d=d, a=a, b=b_reg_only(), c=c);
        }
        0x23c => {
            let kind = match hi & !0xff {
                0x0800 => HmmaKind::F16Acc,
                0x1800 => HmmaKind::F16,
                0x41800 => HmmaKind::Bf16,
                _ => return Err("unsupported HMMA modifiers".into()),
            };
            set!(Opc::Hmma { kind }, d=d, a=a, b=b_reg_only(), c=c);
        }
        0x202 | 0x802 => set!(Opc::Mov, d = d, a = None, b = form(0x202), c = None),
        0x919 => set!(Opc::S2R(sr_of(hi >> 8)?), d = d, a = None, b = Src::Zero, c = None),
        0xb82 => set!(Opc::Ldc { offset: ((lo >> 38) & 0xffff) as u16, wide: (hi >> 9) & 7 == 5 }, d = d, a = None, b = Src::Zero, c = None),
        0x7ac => set!(Opc::LdcuDesc { offset: ((lo >> 37) & 0xffff) as u16 }, d = None, a = None, b = Src::Zero, c = None),
        0x235 | 0x835 => {
            let neg_b = op == 0x235 && lo >> 63 == 1;
            let b = if op == 0x235 { src_reg(rb) } else { imm };
            set!(Opc::IAdd { neg_a: (hi >> 8) & 1 == 1, neg_b, wide: (hi >> 9) & 1 == 1 }, d = d, a = a, b = b, c = None)
        }
        0x224 | 0x824 => set!(Opc::IMad { signed: (hi >> 9) & 1 == 1 }, d = d, a = a, b = form(0x224), c = c),
        0x225 | 0x825 => set!(Opc::IMadWide { signed: (hi >> 9) & 1 == 1 }, d = d, a = a, b = form(0x225), c = c),
        0x227 | 0x827 => set!(Opc::IMadHi { signed: (hi >> 9) & 1 == 1 }, d = d, a = a, b = form(0x227), c = c),
        0x212 | 0x812 => set!(Opc::Lop3 { lut: (hi >> 8) as u8 }, d = d, a = a, b = form(0x212), c = c),
        0x219 | 0x819 => {
            let kind = match hi & 0x1ff00 {
                0x0600 => ShfKind::LeftU32,
                0x1_1600 => ShfKind::RightU32,
                0x1_1400 => ShfKind::RightS32,
                m => return Err(format!("SHF mode {m:#x}")),
            };
            set!(Opc::Shf(kind), d = d, a = a, b = form(0x219), c = c)
        }
        0x248 => set!(Opc::IMnmx { signed: (hi >> 8) & 1 == 1, max: (hi >> 26) & 1 == 1 }, d = d, a = a, b = b_reg_only(), c = None),
        0x207 | 0x807 => {
            set!(Opc::Sel, d = d, a = a, b = form(0x207), c = None);
            i.ps = ps_of(hi);
        }
        0x20c | 0x80c => {
            set!(Opc::ISetp { cmp: icmp_of(hi >> 12)?, signed: (hi >> 9) & 1 == 1, logic: logic_of(hi >> 10)? }, d = None, a = a, b = form(0x20c), c = None);
            i.pd = Some(((hi >> 17) & 7) as u8);
            i.ps = ps_of(hi);
        }
        0x221 | 0x421 => {
            let neg_b = op == 0x221 && lo >> 63 == 1;
            let b = if op == 0x221 { src_reg(rb & 0xff) } else { imm };
            set!(Opc::FAdd { neg_a: (hi >> 8) & 1 == 1, neg_b, abs_a: (hi >> 9) & 1 == 1 }, d = d, a = a, b = b, c = None)
        }
        0x220 | 0x820 => set!(Opc::FMul { rz: (hi >> 14) & 3 == 3 }, d = d, a = a, b = form(0x220), c = None),
        0x223 | 0x823 => set!(Opc::FFma { neg: (hi >> 8) & 1 == 1 }, d = d, a = a, b = form(0x223), c = c),
        0x209 => set!(Opc::FMnmx { max: (hi >> 26) & 1 == 1 }, d = d, a = a, b = b_reg_only(), c = None),
        0x20b | 0x80b => {
            set!(Opc::FSetp { cmp: fcmp_of(hi >> 12)?, logic: logic_of(hi >> 10)?, abs_a: (hi >> 9) & 1 == 1 }, d = None, a = a, b = form(0x20b), c = None);
            i.pd = Some(((hi >> 17) & 7) as u8);
            i.ps = ps_of(hi);
        }
        0x208 => {
            set!(Opc::FSel, d = d, a = a, b = b_reg_only(), c = None);
            i.ps = ps_of(hi);
        }
        0x245 => set!(Opc::I2F { signed: (hi >> 10) & 1 == 1 }, d = d, a = None, b = b_reg_only(), c = None),
        0x305 => set!(Opc::F2I { signed: (hi >> 8) & 1 == 1, rnd: round_of(hi >> 14) }, d = d, a = None, b = b_reg_only(), c = None),
        0x307 => set!(Opc::Frnd(round_of(hi >> 14)), d = d, a = None, b = b_reg_only(), c = None),
        0x308 => set!(Opc::Mufu(mufu_of(hi >> 10)?), d = d, a = None, b = b_reg_only(), c = None),
        0x981 => set!(Opc::Ldg { width: width_of(hi >> 9)?, offset: off24(lo) }, d = d, a = a, b = Src::Zero, c = None),
        0x986 => set!(Opc::Stg { width: width_of(hi >> 9)?, offset: off24(lo) }, d = None, a = a, b = src_reg(rb), c = None),
        0x984 => set!(Opc::Lds { width: width_of(hi >> 9)?, offset: off24(lo) }, d = d, a = a, b = Src::Zero, c = None),
        0x388 => set!(Opc::Sts { width: width_of(hi >> 9)?, offset: off24(lo) }, d = None, a = a, b = src_reg(rb), c = None),
        0xfae => {
            let width = match (hi >> 10) & 3 {
                0 => MemWidth::B32, 1 => MemWidth::B64, 2 => MemWidth::B128,
                _ => return Err("unknown LDGSTS width".into()),
            };
            let mode = if hi & (1 << 18) != 0 {
                i.ps = ps_of(hi);
                LdgstsMode::ZFill
            } else if ps_of(hi) == Some((PT, true)) { LdgstsMode::ZeroAll } else { LdgstsMode::Full };
            let gm_off = ((lo << 20) as i64 >> 52) as i32;
            let sm_off = (lo as i64 >> 44) as i32;
            set!(Opc::Ldgsts { width, bypass: hi & (1 << 17) == 0, mode, sm_off, gm_off }, d=None, a=a, b=src_reg(lo >> 16), c=None);
        }
        0x9af if hi == 0 => i.opc = Opc::Ldgdepbar,
        0x91a if hi == 0 => i.opc = Opc::Depbar { bar: 0, count: ((lo >> 38) & 63) as u8 },
        0x38d | 0x3a9 | 0x38c | 0x9a3 | 0x9a8 => {
            let global = matches!(op, 0x3a9 | 0x9a3 | 0x9a8);
            let atom = match op {
                0x38d | 0x3a9 => {
                    let rb = rb as u8;
                    if rb >= 254 || rb % 2 != 0 || hi as u8 != rb + 1 { return Err("invalid CAS pair".into()); }
                    AtomOp::Cas
                }
                0x9a3 => AtomOp::FAdd,
                _ => match (hi >> 23) & 15 {
                    0 => AtomOp::Add, 1 => AtomOp::Min, 2 => AtomOp::Max, 8 => AtomOp::Exch,
                    _ => return Err("unknown atomic operation".into()),
                },
            };
            let signed = matches!(atom, AtomOp::Add | AtomOp::Min | AtomOp::Max) && hi & 0x200 != 0;
            let offset = ((lo >> 40) & 0x3f_ffff) as i32;
            let opc = if global { Opc::Atomg { op: atom, signed, offset } } else { Opc::Atoms { op: atom, signed, offset } };
            set!(opc, d=d, a=a, b=src_reg(rb), c=None);
        }
        0x348 | 0x948 if hi == 0x0380_0000 => {
            let all = op == 0x948;
            set!(Opc::Warpsync { all }, d=None, a=if all { None } else { a }, b=Src::Zero, c=None);
        }
        0xf89 | 0x589 => {
            let mode = match (lo >> 58) & 3 {
                0 => ShflMode::Idx,
                1 => ShflMode::Up,
                2 => ShflMode::Down,
                _ => ShflMode::Bfly,
            };
            let clamp = ((lo >> 40) & 0x1fff) as u16;
            if op == 0xf89 {
                set!(Opc::Shfl { mode, lane: Some(((lo >> 53) & 31) as u8), clamp }, d = d, a = a, b = Src::Zero, c = None)
            } else {
                set!(Opc::Shfl { mode, lane: None, clamp }, d = d, a = a, b = src_reg(rb), c = None)
            }
        }
        0x321 | 0x322 => {
            let (offset, comps) = (((lo >> 40) & 0x3ff) as u16, ((hi >> 10) & 3) as u8 + 1);
            if comps == 3 || hi & !0xcff != 0 || a.is_some() || lo >> 50 != 0 {
                return Err("unsupported attribute access modifiers".into());
            }
            if op == 0x321 {
                if hi != u64::from(comps - 1) << 10 || rb & 0xff != u64::from(RZ) {
                    return Err("unsupported ALD modifiers".into());
                }
                set!(Opc::Ald { offset, comps }, d = d, a = None, b = Src::Zero, c = None);
            } else {
                if c.is_some() || d != Some(0) {
                    return Err("unsupported AST modifiers".into());
                }
                set!(Opc::Ast { offset, comps }, d = None, a = None, b = src_reg(rb & 0xff), c = None);
            }
        }
        0x326 => {
            let mode = match (hi >> 14) & 3 {
                0 => IpaMode::Pass,
                1 => IpaMode::Constant,
                2 => IpaMode::State,
                m => return Err(format!("IPA mode {m}")),
            };
            if hi & !0xc0ff != 7 << 17 || lo >> 32 != u64::from(RZ) || a != Some(0) {
                return Err("unsupported IPA modifiers".into());
            }
            set!(Opc::Ipa { offset: ((hi & 0xff) << 2) as u16, mode }, d = d, a = None, b = Src::Zero, c = None);
        }
        0xd61 | 0xd6d => {
            let dim = match lo >> 61 {
                0 => TexDim::D1,
                1 => TexDim::D2,
                2 => TexDim::D3,
                3 => TexDim::Cube,
                4 => TexDim::Array1D,
                5 => TexDim::Array2D,
                7 => TexDim::ArrayCube,
                m => return Err(format!("texture dimension {m}")),
            };
            let fixed = 0xf << 8 | 7 << 17 | 1 << 20 | 1 << 27;
            let Some(dst) = d.filter(|&d| hi & 0xff == u64::from(d) + 2 && d % 4 == 0) else { return Err("a texture result not in one aligned quad".into()) };
            if (lo >> 40) & 0xffff != 0xffff || lo & (3 << 56 | 1 << 60) != 0 {
                return Err("unsupported texture operand modifiers".into());
            }
            if op == 0xd6d {
                if hi & !0xff != fixed || lo & (1 << 59) != 0 {
                    return Err("unsupported TXD modifiers".into());
                }
                set!(Opc::Txd { dim }, d = Some(dst), a = a, b = src_reg(rb & 0xff), c = None);
            } else {
                let lod = match (lo >> 59) & 1 | ((hi >> 23) & 7) << 1 {
                    0 => TexLod::Auto,
                    1 => TexLod::Zero,
                    2 => TexLod::Bias,
                    3 => TexLod::Lod,
                    m => return Err(format!("texture level mode {m}")),
                };
                let derivs = if lod == TexLod::Zero { 0 } else { 3 << 12 };
                if hi & !(0xff | 1 << 14 | 7 << 23) != fixed | derivs {
                    return Err("unsupported TEX modifiers".into());
                }
                set!(Opc::Tex { dim, lod, shadow: hi & (1 << 14) != 0 }, d = Some(dst), a = a, b = src_reg(rb & 0xff), c = None);
            }
        }
        0x95b if hi == 0x0380_0000 && lo >> 16 == 0 => i.opc = Opc::Kill,
        0x822 if hi & !0xff == 1 << 13 && lo >> 40 == 0 => {
            let op_at = |k: u64| match (rb >> (2 * (3 - k))) & 3 {
                0 => SwzOp::Add,
                1 => SwzOp::SubLeft,
                2 => SwzOp::SubRight,
                _ => SwzOp::MoveLeft,
            };
            set!(Opc::FSwzAdd { ops: [op_at(0), op_at(1), op_at(2), op_at(3)] }, d = d, a = a, b = Src::Zero, c = c);
        }
        0x806 => {
            set!(Opc::Vote, d = d, a = None, b = Src::Zero, c = None);
            i.ps = ps_of(hi);
        }
        0xb1d => i.opc = Opc::BarSync,
        0x945 => i.opc = Opc::Bssy { bar: ((lo >> 16) & 0xf) as u8, target: (pc as i64 + (lo >> 32) as u32 as i32 as i64) as u32 },
        0x941 => i.opc = Opc::Bsync { bar: ((lo >> 16) & 0xf) as u8 },
        0x947 => i.opc = Opc::Bra { target: (pc as i64 + 16 + decode_bra_disp(lo, hi)) as u32 },
        0x94d => i.opc = Opc::Exit,
        0x918 => i.opc = Opc::Nop,
        op => return Err(format!("unknown SM120 opcode {op:#05x} at {pc:#06x}")),
    }
    Ok(Decoded { inst: i, ctrl: w.ctrl() })
}

fn r(x: Option<u8>) -> String {
    match x {
        Some(r) => format!("R{r}"),
        None => "RZ".into(),
    }
}
fn s(b: Src<u8>) -> String {
    match b {
        Src::Reg(r) => format!("R{r}"),
        Src::Zero => "RZ".into(),
        Src::Imm(v) => format!("{v:#x}"),
    }
}
fn p(x: Option<(u8, bool)>) -> String {
    match x {
        Some((p, n)) => format!("{}P{p}", if n { "!" } else { "" }),
        None => "PT".into(),
    }
}

fn displacement(n: i32) -> String {
    match n.cmp(&0) {
        std::cmp::Ordering::Equal => String::new(),
        std::cmp::Ordering::Greater => format!("+{n:#x}"),
        std::cmp::Ordering::Less => format!("+-{:#x}", n.unsigned_abs()),
    }
}

/// One line of assembly text.
pub fn text(d: &Decoded) -> String {
    let i = &d.inst;
    let g = match i.guard {
        Some((pr, n)) => format!("@{}P{pr} ", if n { "!" } else { "" }),
        None => String::new(),
    };
    let pd = format!("P{}", i.pd.unwrap_or(PT));
    let body = match i.opc {
        Opc::IAdd3 => format!("IADD3 {}, PT, PT, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::Prmt => format!("PRMT {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::Idp4a { sign } => {
            let types = match sign { IdpSign::U8U8 => "U8.U8", IdpSign::U8S8 => "U8.S8", IdpSign::S8S8 => "S8.S8" };
            format!("IDP.4A.{types} {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c))
        }
        Opc::Popc => format!("POPC {}, {}", r(i.d), s(i.b)),
        Opc::F2F16 { half } => format!("HADD2.F32 {}, -RZ, {}.{half:?}_{half:?}", r(i.d), s(i.b)),
        Opc::F2Fp { kind } => format!("F2FP.{}.F32.PACK_AB {}, {}, {}", if kind == F16PackKind::Bf16x2 { "BF16" } else { "F16" }, r(i.d), r(i.a), s(i.b)),
        Opc::HMul2 => format!("HMUL2 {}, {}, {}", r(i.d), r(i.a), s(i.b)),
        Opc::Ldsm { count, trans, offset } => {
            let suffix = match count { LdsmCount::X1 => "", LdsmCount::X2 => ".2", LdsmCount::X4 => ".4" };
            format!("LDSM.16.{}{suffix} {}, [{}{offset:+#x}]", if trans { "MT88" } else { "M88" }, r(i.d), r(i.a))
        }
        Opc::Hmma { kind: HmmaKind::Qmma { a, b } } =>
            format!("QMMA.16832.F32.{a:?}.{b:?} {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::Hmma { kind: HmmaKind::Omma(fmt) } => {
            let fmt = match fmt { BlockScale::Ue4M3 => "UE4M3.4X", BlockScale::Ue8M0 => "E8" };
            let scales = i.scales.unwrap();
            let sel = match scales.selector { ScaleSelector::Zero => "URZ", ScaleSelector::Ur6 => "UR6" };
            format!("OMMA.SF.16864.F32.E2M1.E2M1.{fmt} {}, {}, {}, {}, {}, {}, {sel}",
                r(i.d), r(i.a), s(i.b), r(i.c), r(Some(scales.a)), r(Some(scales.b)))
        }
        Opc::Hmma { kind } => {
            let (mnemonic, a_layout, b_layout) = match kind {
                HmmaKind::F16 => ("HMMA.16816.F32", "", ""),
                HmmaKind::Bf16 => ("HMMA.16816.F32.BF16", "", ""),
                HmmaKind::F16Acc => ("HMMA.16816.F16", "", ""),
                HmmaKind::ImmaS8 => ("IMMA.16832.S8.S8", ".ROW", ".COL"),
                HmmaKind::ImmaS8K16 => ("IMMA.16816.S8.S8", ".ROW", ".COL"),
                HmmaKind::Qmma { .. } | HmmaKind::Omma(_) => unreachable!(),
            };
            format!("{mnemonic} {}, {}{a_layout}, {}{b_layout}, {}", r(i.d), r(i.a), s(i.b), r(i.c))
        }
        Opc::Mov => format!("MOV {}, {}", r(i.d), s(i.b)),
        Opc::S2R(sr) => format!("S2R {}, SR_{sr:?}", r(i.d)),
        Opc::Ldc { offset, wide } => format!("LDC{} {}, c[0x0][{offset:#x}]", if wide { ".64" } else { "" }, r(i.d)),
        Opc::LdcuDesc { offset } => format!("LDCU.64 UR4, c[0x0][{offset:#x}]"),
        Opc::IAdd { neg_a, neg_b, wide } => format!("IADD{} {}, {}{}, {}{}", if wide { ".64" } else { "" }, r(i.d), if neg_a { "-" } else { "" }, r(i.a), if neg_b { "-" } else { "" }, s(i.b)),
        Opc::IMad { signed } => format!("IMAD{} {}, {}, {}, {}", if signed { "" } else { ".U32" }, r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::IMadWide { signed } => format!("IMAD.WIDE{} {}, {}, {}, {}", if signed { "" } else { ".U32" }, r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::IMadHi { signed } => format!("IMAD.HI{} {}, {}, {}, {}", if signed { "" } else { ".U32" }, r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::Lop3 { lut } => format!("LOP3.LUT {}, {}, {}, {}, {lut:#x}, !PT", r(i.d), r(i.a), s(i.b), r(i.c)),
        Opc::Shf(k) => match k {
            ShfKind::LeftU32 => format!("SHF.L.U32 {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
            ShfKind::RightU32 => format!("SHF.R.U32.HI {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
            ShfKind::RightS32 => format!("SHF.R.S32.HI {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), r(i.c)),
        },
        Opc::IMnmx { signed, max } => format!("VIMNMX.{} {}, {}, {}, {}", if signed { "S32" } else { "U32" }, r(i.d), r(i.a), s(i.b), if max { "!PT" } else { "PT" }),
        Opc::Sel => format!("SEL {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), p(i.ps)),
        Opc::ISetp { cmp, signed, logic } => format!("ISETP.{cmp:?}{}.{logic:?} {pd}, PT, {}, {}, {}", if signed { "" } else { ".U32" }, r(i.a), s(i.b), p(i.ps)).to_uppercase(),
        Opc::FAdd { neg_a, neg_b, abs_a } => format!("FADD {}, {}{}, {}{}", r(i.d), if neg_a { "-" } else { "" }, if abs_a { format!("|{}|", r(i.a)) } else { r(i.a) }, if neg_b { "-" } else { "" }, s(i.b)),
        Opc::FMul { rz } => format!("FMUL{} {}, {}, {}", if rz { ".RZ" } else { "" }, r(i.d), r(i.a), s(i.b)),
        Opc::FFma { neg } => format!("FFMA {}, {}{}, {}, {}", r(i.d), if neg { "-" } else { "" }, r(i.a), s(i.b), r(i.c)),
        Opc::FMnmx { max } => format!("FMNMX {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), if max { "!PT" } else { "PT" }),
        Opc::FSetp { cmp, logic, abs_a } => format!("FSETP.{cmp:?}.{logic:?} {pd}, PT, {}, {}, {}", if abs_a { format!("|{}|", r(i.a)) } else { r(i.a) }, s(i.b), p(i.ps)).to_uppercase(),
        Opc::FSel => format!("FSEL {}, {}, {}, {}", r(i.d), r(i.a), s(i.b), p(i.ps)),
        Opc::I2F { signed } => format!("I2FP.F32.{} {}, {}", if signed { "S32" } else { "U32" }, r(i.d), s(i.b)),
        Opc::F2I { signed, rnd } => format!("F2I{}.{rnd:?}.NTZ {}, {}", if signed { "" } else { ".U32" }, r(i.d), s(i.b)).to_uppercase(),
        Opc::Frnd(rnd) => format!("FRND.{rnd:?} {}, {}", r(i.d), s(i.b)).to_uppercase(),
        Opc::Mufu(f) => format!("MUFU.{f:?} {}, {}", r(i.d), s(i.b)).to_uppercase(),
        Opc::Ldg { width, offset } => format!("LDG.E.{width:?} {}, desc[UR4][{}.64{offset:+#x}]", r(i.d), r(i.a)),
        Opc::Stg { width, offset } => format!("STG.E.{width:?} desc[UR4][{}.64{offset:+#x}], {}", r(i.a), s(i.b)),
        Opc::Lds { width, offset } => format!("LDS.{width:?} {}, [{}{offset:+#x}]", r(i.d), r(i.a)),
        Opc::Sts { width, offset } => format!("STS.{width:?} [{}{offset:+#x}], {}", r(i.a), s(i.b)),
        Opc::Shfl { mode, lane, clamp } => format!(
            "SHFL.{mode:?} PT, {}, {}, {}, {clamp:#x}",
            r(i.d),
            r(i.a),
            match lane {
                Some(l) => format!("{l:#x}"),
                None => s(i.b),
            }
        )
        .to_uppercase(),
        Opc::Ldgsts { width, bypass, mode, sm_off, gm_off } => {
            let width = match width { MemWidth::B128 => ".128", MemWidth::B64 => ".64", _ => "" };
            let suffix = if mode == LdgstsMode::ZFill { ".ZFILL" } else { "" };
            let pred = match mode {
                LdgstsMode::Full => String::new(),
                LdgstsMode::ZeroAll => ", !PT".into(),
                LdgstsMode::ZFill if i.ps.is_some() => format!(", {}", p(i.ps)),
                LdgstsMode::ZFill => String::new(),
            };
            format!("LDGSTS.E{}{width}{suffix} [{}{}], desc[UR4][{}.64{}]{pred}", if bypass { ".BYPASS" } else { "" }, s(i.b), displacement(sm_off), r(i.a), displacement(gm_off))
        }
        Opc::Ldgdepbar => "LDGDEPBAR".into(),
        Opc::Depbar { bar, count } => format!("DEPBAR.LE SB{bar}, {count:#x}"),
        Opc::Atomg { op, signed, offset } | Opc::Atoms { op, signed, offset } => {
            let global = matches!(i.opc, Opc::Atomg { .. });
            let prefix = if global { "ATOMG.E" } else { "ATOMS" };
            let name = match op { AtomOp::Add => "ADD", AtomOp::Min => "MIN", AtomOp::Max => "MAX", AtomOp::Exch => "EXCH", AtomOp::Cas => "CAS", AtomOp::FAdd => "ADD.F32.FTZ.RN" };
            let ty = if signed { ".S32" } else { "" };
            let scope = if global { ".STRONG.GPU PT," } else { "" };
            let off = displacement(offset);
            let addr = if global && op != AtomOp::Cas { format!("desc[UR4][{}.64{off}]", r(i.a)) } else { format!("[{}{off}]", r(i.a)) };
            let desired = if op == AtomOp::Cas { format!(", R{}", i.b.reg().unwrap() + 1) } else { String::new() };
            format!("{prefix}.{name}{ty}{scope} {}, {addr}, {}{desired}", r(i.d), s(i.b))
        }
        Opc::Warpsync { all: true } => "WARPSYNC.ALL".into(),
        Opc::Warpsync { all: false } => format!("WARPSYNC {}", r(i.a)),
        Opc::Ald { offset, comps } => format!("ALD.{comps} {}, a[{offset:#x}]", r(i.d)),
        Opc::Ast { offset, comps } => format!("AST.{comps} a[{offset:#x}], {}", s(i.b)),
        Opc::Ipa { offset, mode } => format!("IPA.{mode:?} {}, a[{offset:#x}]", r(i.d)).to_uppercase(),
        Opc::Tex { dim, .. } | Opc::Txd { dim } => {
            let op = if let Opc::Tex { lod, shadow, .. } = i.opc {
                let level = match lod {
                    TexLod::Auto => "",
                    TexLod::Zero => ".LZ",
                    TexLod::Bias => ".LB",
                    TexLod::Lod => ".LL",
                };
                let dc = if shadow { ".DC" } else { "" };
                let derivs = if lod == TexLod::Zero { "" } else { ".DXY" };
                format!("TEX.B{level}{dc}{derivs}")
            } else {
                "TXD.B".into()
            };
            let kind = match dim {
                TexDim::D1 => "1D",
                TexDim::D2 => "2D",
                TexDim::D3 => "3D",
                TexDim::Cube => "CUBE",
                TexDim::Array1D => "ARRAY_1D",
                TexDim::Array2D => "ARRAY_2D",
                TexDim::ArrayCube => "ARRAY_CUBE",
            };
            format!("{op} {}, {}, {}, {}, {kind}", r(i.d.map(|v| v + 2)), r(i.d), r(i.a), s(i.b))
        }
        Opc::Kill => "KILL".into(),
        Opc::FSwzAdd { ops } => format!("FSWZADD.NDV {}, {}, {}, {}", r(i.d), r(i.a), r(i.c), ops.map(|o| format!("{o:?}")).join("/")),
        Opc::Vote => format!("VOTE.ANY {}, PT, {}", r(i.d), p(i.ps)),
        Opc::BarSync => "BAR.SYNC.DEFER_BLOCKING 0x0".into(),
        Opc::Bssy { bar, target } => format!("BSSY.RECONVERGENT B{bar}, {target:#06x}"),
        Opc::Bsync { bar } => format!("BSYNC.RECONVERGENT B{bar}"),
        Opc::Bra { target } => format!("BRA {target:#06x}"),
        Opc::Exit => "EXIT".into(),
        Opc::Nop => "NOP".into(),
    };
    let c = d.ctrl;
    format!(
        "{g}{body:<52} // st={} y={} wr={} rd={} wt={:02x}",
        c.stall, c.yield_hint as u8, c.wr_bar, c.rd_bar, c.wait_mask
    )
}

/// A listing of a code block (one line per word, with its address and raw bits).
pub fn listing(words: &[SassWord]) -> String {
    let mut out = String::new();
    for (k, w) in words.iter().enumerate() {
        let pc = k as u32 * 16;
        let t = match decode(*w, pc) {
            Ok(d) => text(&d),
            Err(e) => format!("<{e}>"),
        };
        out.push_str(&format!("/*{pc:04x}*/ {t:<100} /* {:#018x}, {:#018x} */\n", w.lo, w.hi));
    }
    out
}
