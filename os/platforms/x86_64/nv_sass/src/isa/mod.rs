//! The instruction layer shared by every SASS generation: the 128-bit word, its 23-bit
//! scheduling control field, the machine instruction (one operand per hardware slot, generic
//! over the register type so the same struct carries virtual registers before allocation and
//! physical ones after), and the `SassIsa` trait each generation's encoder implements.

pub mod disasm;
pub mod sm120;

/// One 128-bit instruction, little-endian: `lo` holds bits 0..64, `hi` bits 64..128.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SassWord {
    pub lo: u64,
    pub hi: u64,
}

/// Scoreboard (dependency barrier) "none".
pub const SB_NONE: u8 = 7;

/// The scheduling control field, bits 105..128 of every instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CtrlWord {
    /// Cycles to wait before issuing the next instruction (0..=15).
    pub stall: u8,
    pub yield_hint: bool,
    /// Scoreboard this instruction's results release (0..=5, or 7 for none).
    pub wr_bar: u8,
    /// Scoreboard this instruction's source reads release (0..=5, or 7 for none).
    pub rd_bar: u8,
    /// Scoreboards (bit n = SBn) to wait for before issuing.
    pub wait_mask: u8,
    /// Operand reuse cache flags (always 0 here).
    pub reuse: u8,
}

impl Default for CtrlWord {
    fn default() -> Self {
        CtrlWord { stall: 1, yield_hint: true, wr_bar: SB_NONE, rd_bar: SB_NONE, wait_mask: 0, reuse: 0 }
    }
}

impl CtrlWord {
    pub const CTRL_SHIFT: u32 = 41; // in `hi`: bit 105 of the word

    pub fn pack(&self) -> u64 {
        (self.stall as u64 & 15)
            | (self.yield_hint as u64) << 4
            | (self.wr_bar as u64 & 7) << 5
            | (self.rd_bar as u64 & 7) << 8
            | (self.wait_mask as u64 & 63) << 11
            | (self.reuse as u64 & 15) << 17
    }

    pub fn unpack(bits: u64) -> CtrlWord {
        CtrlWord {
            stall: (bits & 15) as u8,
            yield_hint: (bits >> 4) & 1 == 1,
            wr_bar: ((bits >> 5) & 7) as u8,
            rd_bar: ((bits >> 8) & 7) as u8,
            wait_mask: ((bits >> 11) & 63) as u8,
            reuse: ((bits >> 17) & 15) as u8,
        }
    }
}

impl SassWord {
    /// Bits 0..105: everything but the control field.
    pub const HI_OP_MASK: u64 = (1 << CtrlWord::CTRL_SHIFT) - 1;

    pub fn ctrl(&self) -> CtrlWord {
        CtrlWord::unpack(self.hi >> CtrlWord::CTRL_SHIFT)
    }

    pub fn with_ctrl(self, c: CtrlWord) -> SassWord {
        SassWord { lo: self.lo, hi: (self.hi & Self::HI_OP_MASK) | c.pack() << CtrlWord::CTRL_SHIFT }
    }

    /// The word without its control field (what an encode/decode round trip compares).
    pub fn op_bits(&self) -> SassWord {
        SassWord { lo: self.lo, hi: self.hi & Self::HI_OP_MASK }
    }

    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&self.lo.to_le_bytes());
        b[8..].copy_from_slice(&self.hi.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> SassWord {
        SassWord { lo: u64::from_le_bytes(b[..8].try_into().unwrap()), hi: u64::from_le_bytes(b[8..16].try_into().unwrap()) }
    }
}

/// The register `RZ` (reads zero, writes vanish) and the true predicate `PT`.
pub const RZ: u8 = 255;
pub const PT: u8 = 7;

/// A special register `S2R` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpecialReg {
    LaneId,
    TidX,
    TidY,
    TidZ,
    CtaIdX,
    CtaIdY,
    CtaIdZ,
    LtMask,
    CgaCtaId,
}

/// Memory access width (and the sign extension of the narrow loads).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemWidth {
    U8,
    S8,
    U16,
    S16,
    B32,
    B64,
    B128,
}

impl MemWidth {
    /// Registers the access moves.
    pub fn regs(self) -> u8 {
        match self {
            MemWidth::B64 => 2,
            MemWidth::B128 => 4,
            _ => 1,
        }
    }
    pub fn bytes(self) -> u32 {
        match self {
            MemWidth::U8 | MemWidth::S8 => 1,
            MemWidth::U16 | MemWidth::S16 => 2,
            MemWidth::B32 => 4,
            MemWidth::B64 => 8,
            MemWidth::B128 => 16,
        }
    }
}

/// Integer compare (the 3-bit hardware code).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ICmp {
    Lt = 1,
    Eq = 2,
    Le = 3,
    Gt = 4,
    Ne = 5,
    Ge = 6,
}

/// Float compare (the 4-bit hardware code; `U` = also true on NaN).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FCmp {
    Lt = 1,
    Eq = 2,
    Le = 3,
    Gt = 4,
    Ne = 5,
    Ge = 6,
    Num = 7,
    Nan = 8,
    Ltu = 9,
    Equ = 10,
    Leu = 11,
    Gtu = 12,
    Neu = 13,
    Geu = 14,
}

/// How a compare combines with its source predicate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PredLogic {
    And = 0,
    Or = 1,
    Xor = 2,
}

/// Float-to-integer and float-round rounding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Round {
    Rn = 0,
    Floor = 1,
    Ceil = 2,
    Trunc = 3,
}

/// MUFU functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MufuFn {
    Cos = 0,
    Sin = 1,
    Ex2 = 2,
    Lg2 = 3,
    Rcp = 4,
    Rsq = 5,
    Sqrt = 8,
    Tanh = 9,
}

/// Funnel shifts (`SHF`) as the backend uses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShfKind {
    /// `SHF.L.U32 d, a, b, RZ`: `a << b` (0 for b >= 32).
    LeftU32,
    /// `SHF.R.U32.HI d, RZ, b, c`: `c >> b` logical.
    RightU32,
    /// `SHF.R.S32.HI d, RZ, b, c`: `c >> b` arithmetic.
    RightS32,
}

/// `SHFL` modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShflMode {
    Idx = 0,
    Up = 1,
    Down = 2,
    Bfly = 3,
}

/// Texture dimensionality (the 3-bit hardware code).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexDim {
    D1 = 0,
    D2 = 1,
    D3 = 2,
    Cube = 3,
    Array1D = 4,
    Array2D = 5,
    ArrayCube = 7,
}

impl TexDim {
    /// Coordinate registers a sample of this dimensionality reads (three round up to a quad).
    pub fn coord_regs(self) -> u8 {
        match self {
            TexDim::D1 => 1,
            TexDim::D2 | TexDim::Array1D => 2,
            _ => 4,
        }
    }
}

/// Where a `TEX` takes its level of detail from (the hardware code).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexLod {
    /// From the quad's own coordinate derivatives.
    Auto = 0,
    /// Level 0.
    Zero = 1,
    /// The derivatives' level plus a bias operand.
    Bias = 2,
    /// An explicit level operand.
    Lod = 3,
}

/// How `IPA` evaluates a fragment input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpaMode {
    /// The input's plane equation at the pixel (`a/w` for a perspective input).
    Pass = 0,
    /// The provoking vertex's value (flat inputs).
    Constant = 1,
    State = 2,
}

/// One lane's operation in `FSWZADD` (lane `k` of a quad takes `ops[k]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SwzOp {
    Add = 0,
    /// `a - c`.
    SubLeft = 1,
    /// `c - a`.
    SubRight = 2,
    MoveLeft = 3,
}

/// `FSWZADD` lane operations of a quad's horizontal and vertical difference, where `a` holds
/// the neighbour's value (`SHFL.BFLY` by 1 or 2 lanes) and `c` the lane's own.
pub const SWZ_DDX: [SwzOp; 4] = [SwzOp::SubLeft, SwzOp::SubRight, SwzOp::SubLeft, SwzOp::SubRight];
pub const SWZ_DDY: [SwzOp; 4] = [SwzOp::SubLeft, SwzOp::SubLeft, SwzOp::SubRight, SwzOp::SubRight];
/// The `SHFL` clamp operand that keeps a butterfly inside its 4-lane quad.
pub const SHFL_QUAD_CLAMP: u16 = 0x1c03;

/// Attribute addresses a stage program names (`ALD`/`AST`/`IPA`), in bytes.
pub const ATTR_POSITION: u16 = 0x70;
pub const ATTR_GENERIC: u16 = 0x80;
pub const ATTR_GENERIC_END: u16 = 0x280;
pub const ATTR_INSTANCE_ID: u16 = 0x2f8;
pub const ATTR_VERTEX_ID: u16 = 0x2fc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HalfSel { H0, H1 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum F16PackKind { F16x2, Bf16x2 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IdpSign { U8U8, U8S8, S8S8 }

impl IdpSign {
    /// Scalar semantics for the driver's single-thread instruction model.
    pub fn dot(self, a: u32, b: u32) -> i32 {
        a.to_le_bytes().into_iter().zip(b.to_le_bytes()).map(|(x, y)| {
            let lhs = if self == Self::S8S8 { i32::from(x as i8) } else { i32::from(x) };
            let rhs = if self == Self::U8U8 { i32::from(y) } else { i32::from(y as i8) };
            lhs * rhs
        }).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LdsmCount { X1 = 1, X2 = 2, X4 = 4 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fp8 { E4M3, E5M2 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockScale { Ue4M3, Ue8M0 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HmmaKind {
    F16, Bf16, F16Acc, ImmaS8, ImmaS8K16,
    Qmma { a: Fp8, b: Fp8 },
    Omma(BlockScale),
}

/// Uniform byte/thread selector operand. Only the two forms observed by
/// sm120_probe narrow are calibrated. Splash uses URZ and selects lanes in MIR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScaleSelector { Zero, Ur6 }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MmaScales<R> {
    pub a: R,
    pub b: R,
    pub selector: ScaleSelector,
}

impl<R> MmaScales<R> {
    pub fn map<T>(self, mut f: impl FnMut(R) -> T) -> MmaScales<T> {
        MmaScales { a: f(self.a), b: f(self.b), selector: self.selector }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomOp { Add, Min, Max, Exch, Cas, FAdd }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LdgstsMode { Full, ZeroAll, ZFill }

/// The opcode with its modifiers and immediates (registers live in `Inst`'s slots).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Opc {
    Ldgsts { width: MemWidth, bypass: bool, mode: LdgstsMode, sm_off: i32, gm_off: i32 },
    Ldgdepbar,
    Depbar { bar: u8, count: u8 },
    Atomg { op: AtomOp, signed: bool, offset: i32 },
    Atoms { op: AtomOp, signed: bool, offset: i32 },
    Warpsync { all: bool },
    IAdd3,
    Idp4a { sign: IdpSign },
    Prmt,
    Popc,
    F2F16 { half: HalfSel },
    F2Fp { kind: F16PackKind },
    HMul2,
    Ldsm { count: LdsmCount, trans: bool, offset: i32 },
    Hmma { kind: HmmaKind },
    /// `MOV d, b` (b a register or an immediate).
    Mov,
    S2R(SpecialReg),
    /// `LDC[.64] d, c[0x0][offset]`.
    Ldc { offset: u16, wide: bool },
    /// `LDCU.64 UR4, c[0x0][offset]`: the global memory descriptor every LDG/STG names.
    LdcuDesc { offset: u16 },
    /// `IADD[.64] d, [-]a, [-]b`.
    IAdd { neg_a: bool, neg_b: bool, wide: bool },
    /// `IMAD[.U32] d, a, b, c` (low 32 bits of a*b+c).
    IMad { signed: bool },
    /// `IMAD.WIDE[.U32] d.64, a, b, c.64`.
    IMadWide { signed: bool },
    /// `IMAD.HI[.U32] d, a, b, c` (high 32 bits of a*b, plus c).
    IMadHi { signed: bool },
    /// `LOP3.LUT d, a, b, c, lut, !PT`.
    Lop3 { lut: u8 },
    Shf(ShfKind),
    /// `VIMNMX[.U32|.S32] d, a, b, PT|!PT` (min with PT).
    IMnmx { signed: bool, max: bool },
    /// `SEL d, a, b, [!]ps`: ps ? a : b.
    Sel,
    /// `ISETP.cmp[.U32].logic pd, PT, a, b, [!]ps`.
    ISetp { cmp: ICmp, signed: bool, logic: PredLogic },
    /// `FADD d, [-][|]a[|], [-]b`.
    FAdd { neg_a: bool, neg_b: bool, abs_a: bool },
    /// `FMUL[.RZ] d, a, b`.
    FMul { rz: bool },
    /// `FFMA d, [-]a, b, c` (`neg` negates the product).
    FFma { neg: bool },
    /// `FMNMX d, a, b, PT|!PT` (min with PT).
    FMnmx { max: bool },
    FSetp { cmp: FCmp, logic: PredLogic, abs_a: bool },
    /// `FSEL d, a, b, [!]ps`: ps ? a : b.
    FSel,
    /// `I2FP.F32.U32|S32 d, b` (round to nearest).
    I2F { signed: bool },
    /// `F2I[.U32].rnd.NTZ d, b`.
    F2I { signed: bool, rnd: Round },
    /// `FRND[.rnd] d, b`.
    Frnd(Round),
    Mufu(MufuFn),
    /// `LDG.E.w d, desc[UR4][a.64+offset]`.
    Ldg { width: MemWidth, offset: i32 },
    /// `STG.E.w desc[UR4][a.64+offset], b`.
    Stg { width: MemWidth, offset: i32 },
    /// `LDS.w d, [a+offset]`.
    Lds { width: MemWidth, offset: i32 },
    /// `STS.w [a+offset], b`.
    Sts { width: MemWidth, offset: i32 },
    /// `SHFL.mode PT, d, a, b|lane, clamp`.
    Shfl { mode: ShflMode, lane: Option<u8>, clamp: u16 },
    /// `ALD d, a[offset]`: loads `comps` (1, 2 or 4) words of the stage's input attributes.
    Ald { offset: u16, comps: u8 },
    /// `AST a[offset], b`: stores `comps` (1, 2 or 4) words to the stage's output attributes.
    Ast { offset: u16, comps: u8 },
    /// `IPA d, a[offset]`: one interpolated word of a fragment input.
    Ipa { offset: u16, mode: IpaMode },
    /// `TEX d.128, a, b`: a bindless sample. `a` holds the coordinates (`dim.coord_regs()`
    /// registers), `b` the handle (header index in bits 19:0, sampler index in 31:20) followed
    /// by the level or bias when `lod` takes one and by the depth reference when `shadow`.
    Tex { dim: TexDim, lod: TexLod, shadow: bool },
    /// `TXD d.128, a.128, b`: a bindless sample with explicit gradients. `a` holds the handle
    /// and then the coordinates, `b` the pairs `(ddx, ddy)` of each coordinate.
    Txd { dim: TexDim },
    /// `KILL`: discards the fragment (the program runs on, for its neighbours' derivatives).
    Kill,
    /// `FSWZADD d, a, c`: a fixed-latency FMA-pipe add or subtract inside a quad (see `SWZ_DDX`).
    FSwzAdd { ops: [SwzOp; 4] },
    /// `VOTE.ANY d, PT, [!]ps`: the ballot of ps over the active lanes.
    Vote,
    /// `BAR.SYNC.DEFER_BLOCKING 0x0`.
    BarSync,
    /// `BSSY.RECONVERGENT Bn, target` (target: the block whose first instruction follows the
    /// region's BSYNC).
    Bssy { bar: u8, target: u32 },
    /// `BSYNC.RECONVERGENT Bn`.
    Bsync { bar: u8 },
    /// `BRA target` (a block id).
    Bra { target: u32 },
    Exit,
    Nop,
}

/// The `b` slot: a register, RZ or a 32-bit immediate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Src<R> {
    Reg(R),
    Zero,
    Imm(u32),
}

impl<R> Src<R> {
    pub fn reg(&self) -> Option<&R> {
        match self {
            Src::Reg(r) => Some(r),
            _ => None,
        }
    }
}

/// One machine instruction in hardware slot order. `None` registers are RZ, `None`
/// predicates are PT. `R`/`P` are virtual operands before register allocation and `u8`
/// physical numbers after.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Inst<R, P> {
    pub opc: Opc,
    pub guard: Option<(P, bool)>,
    pub d: Option<R>,
    pub a: Option<R>,
    pub b: Src<R>,
    pub c: Option<R>,
    pub scales: Option<MmaScales<R>>,
    pub pd: Option<P>,
    /// A predicate source with its negation (SEL/FSEL condition, compare combine, VOTE).
    pub ps: Option<(P, bool)>,
}

/// Physical instruction: registers 0..=254 (255 = RZ), predicates 0..=6 (7 = PT).
pub type PhysInst = Inst<u8, u8>;

/// Register counts per slot (`d`, `a`, `b`, `c`): how many consecutive registers each names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotWidths {
    pub d: u8,
    pub a: u8,
    pub b: u8,
    pub c: u8,
}

impl Opc {
    pub fn widths(&self) -> SlotWidths {
        let w = |d, a, b, c| SlotWidths { d, a, b, c };
        match *self {
            Opc::Ldgsts { .. } => w(1, 2, 1, 1),
            Opc::Atomg { op, .. } => w(1, 2, if op == AtomOp::Cas { 2 } else { 1 }, 1),
            Opc::Atoms { op, .. } => w(1, 1, if op == AtomOp::Cas { 2 } else { 1 }, 1),
            Opc::Ldsm { count, .. } => w(count as u8, 1, 1, 1),
            Opc::Hmma { kind: HmmaKind::F16Acc } => w(2, 4, 2, 2),
            Opc::Hmma { kind: HmmaKind::ImmaS8K16 } => w(4, 2, 1, 4),
            Opc::Hmma { .. } => w(4, 4, 2, 4),
            Opc::Ldc { wide: true, .. } => w(2, 1, 1, 1),
            Opc::IAdd { wide: true, .. } => w(2, 2, 2, 1),
            Opc::IMadWide { .. } => w(2, 1, 1, 2),
            Opc::Ldg { width, .. } => w(width.regs(), 2, 1, 1),
            Opc::Stg { width, .. } => w(1, 2, width.regs(), 1),
            Opc::Lds { width, .. } => w(width.regs(), 1, 1, 1),
            Opc::Sts { width, .. } => w(1, 1, width.regs(), 1),
            Opc::Ald { comps, .. } => w(comps, 1, 1, 1),
            Opc::Ast { comps, .. } => w(1, 1, comps, 1),
            Opc::Tex { dim, lod, shadow } => {
                let extra = u8::from(matches!(lod, TexLod::Bias | TexLod::Lod)) + u8::from(shadow);
                w(4, dim.coord_regs(), [1, 2, 4][usize::from(extra)], 1)
            }
            Opc::Txd { dim } => w(4, 4, if dim == TexDim::D1 { 2 } else { 4 }, 1),
            _ => w(1, 1, 1, 1),
        }
    }

    /// Results arrive after a variable delay and are tracked by a scoreboard.
    pub fn is_var_latency(&self) -> bool {
        matches!(
            self,
            Opc::Popc | Opc::Ldsm { .. } | Opc::S2R(_) | Opc::Ldc { .. } | Opc::LdcuDesc { .. } | Opc::F2I { .. } | Opc::Frnd(_) | Opc::Mufu(_)
                | Opc::Atomg { .. } | Opc::Atoms { .. } | Opc::Ldg { .. } | Opc::Lds { .. } | Opc::Shfl { .. }
                | Opc::Ald { .. } | Opc::Ipa { .. } | Opc::Tex { .. } | Opc::Txd { .. }
        )
    }

    /// A store: its sources are read after issue (a read scoreboard guards them).
    pub fn is_store(&self) -> bool {
        matches!(self, Opc::Stg { .. } | Opc::Sts { .. } | Opc::Ldgsts { .. } | Opc::Atomg { .. } | Opc::Atoms { .. } | Opc::Ast { .. })
    }

    /// A graphics-stage instruction: no compute kernel may hold one.
    pub fn is_stage_only(&self) -> bool {
        matches!(self, Opc::Ald { .. } | Opc::Ast { .. } | Opc::Ipa { .. } | Opc::Tex { .. } | Opc::Txd { .. } | Opc::Kill | Opc::FSwzAdd { .. })
    }

    /// A compute kernel's instruction: global, shared and matrix memory, the special registers,
    /// barriers and warp-wide operations. No vertex program may hold one, and a fragment
    /// program only `SHFL` (its derivatives). The stage compiler and the loader of a draw
    /// container both refuse by this one list.
    pub fn is_compute_only(&self) -> bool {
        matches!(
            self,
            Opc::S2R(_)
                | Opc::LdcuDesc { .. }
                | Opc::Ldg { .. }
                | Opc::Stg { .. }
                | Opc::Lds { .. }
                | Opc::Sts { .. }
                | Opc::Ldgsts { .. }
                | Opc::Ldgdepbar
                | Opc::Depbar { .. }
                | Opc::Atomg { .. }
                | Opc::Atoms { .. }
                | Opc::Ldsm { .. }
                | Opc::Hmma { .. }
                | Opc::Shfl { .. }
                | Opc::Vote
                | Opc::Warpsync { .. }
                | Opc::BarSync
        )
    }

    /// Ends a basic block's straight-line code.
    pub fn is_branch(&self) -> bool {
        matches!(self, Opc::Bra { .. } | Opc::Exit)
    }

    /// Reads the global memory descriptor in UR4.
    pub fn uses_desc(&self) -> bool {
        match self {
            Opc::Atomg { op, .. } => *op != AtomOp::Cas,
            op => matches!(op, Opc::Ldg { .. } | Opc::Stg { .. } | Opc::Ldgsts { .. }),
        }
    }
}

impl PhysInst {
    /// One past the highest register it reads or writes, each operand with its width (0: it
    /// names none). What a program's register count must cover.
    pub fn reg_end(&self) -> u16 {
        self.reg_def().into_iter().chain(self.reg_uses()).map(|(r, w)| u16::from(r) + u16::from(w)).max().unwrap_or(0)
    }
}

impl<R: Copy, P: Copy> Inst<R, P> {
    pub fn new(opc: Opc) -> Self {
        Inst { opc, guard: None, d: None, a: None, b: Src::Zero, c: None, scales: None, pd: None, ps: None }
    }

    /// The registers it reads, each with its width (consecutive registers).
    pub fn reg_uses(&self) -> Vec<(R, u8)> {
        let w = self.opc.widths();
        let mut out = Vec::new();
        if let Some(a) = self.a {
            out.push((a, w.a));
        }
        if let Src::Reg(b) = self.b {
            out.push((b, w.b));
        }
        if let Some(c) = self.c {
            out.push((c, w.c));
        }
        if let Some(s) = self.scales {
            out.extend([(s.a, 1), (s.b, 1)]);
        }
        out
    }

    pub fn reg_def(&self) -> Option<(R, u8)> {
        self.d.map(|d| (d, self.opc.widths().d))
    }

    pub fn pred_uses(&self) -> Vec<P> {
        let mut out = Vec::new();
        if let Some((p, _)) = self.guard {
            out.push(p);
        }
        if let Some((p, _)) = self.ps {
            out.push(p);
        }
        out
    }

    /// Maps the operands (register allocation).
    pub fn map<R2: Copy, P2: Copy>(&self, mut fr: impl FnMut(R) -> R2, mut fp: impl FnMut(P) -> P2) -> Inst<R2, P2> {
        Inst {
            opc: self.opc,
            guard: self.guard.map(|(p, n)| (fp(p), n)),
            d: self.d.map(&mut fr),
            a: self.a.map(&mut fr),
            b: match self.b {
                Src::Reg(r) => Src::Reg(fr(r)),
                Src::Zero => Src::Zero,
                Src::Imm(v) => Src::Imm(v),
            },
            c: self.c.map(&mut fr),
            scales: self.scales.map(|s| s.map(fr)),
            pd: self.pd.map(&mut fp),
            ps: self.ps.map(|(p, n)| (fp(p), n)),
        }
    }
}

/// The supported SASS generations.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SassArch {
    Sm89 = 89,
    Sm90 = 90,
    Sm100 = 100,
    Sm120 = 120,
}

/// What a generation's encoder knows: its bit layout, its constant-bank ABI, its latencies and
/// its CUBIN flags. Everything above (MIR, reconvergence, register allocation, scheduling)
/// is generation-neutral.
pub trait SassIsa {
    fn arch(&self) -> SassArch;
    /// `c[0x0]` byte offset of the kernel parameter block.
    fn param_cbank_offset(&self) -> u16;
    /// `c[0x0]` byte offsets of `nctaid.{x,y,z}` and `ntid.{x,y,z}`.
    fn nctaid_cbank_offset(&self, axis: usize) -> u16;
    fn ntid_cbank_offset(&self, axis: usize) -> u16;
    /// `c[0x0]` byte offset of the global memory descriptor.
    fn mem_desc_cbank_offset(&self) -> u16;
    /// Start of the CTA's shared memory a kernel may use (past the reserved window).
    fn shared_base(&self) -> u32;
    /// Registers are allocated in units of this many.
    fn reg_alloc_granularity(&self) -> u8;
    /// Top registers of the declared register count reserved by SM hardware (2 on SM70+,
    /// so a kernel using R0..R(k) must declare at least `k + 1 + reserved_top_regs()`).
    fn reserved_top_regs(&self) -> u8;
    /// Cycles from issue until a fixed-latency result can be read as an ALU operand.
    fn fixed_latency(&self, op: &Opc) -> u8;
    /// Cycles from a predicate write until an instruction may be guarded by it.
    fn pred_guard_latency(&self) -> u8;
    fn pred_sel_latency(&self) -> u8 { self.pred_guard_latency() }
    fn is_var_latency_producer(&self, op: &Opc) -> bool {
        op.is_var_latency()
    }
    fn is_var_latency_mem_store(&self, op: &Opc) -> bool {
        op.is_store()
    }
    /// Encodes one instruction at byte address `pc_bytes`; a branch or BSSY target names a
    /// block, whose byte address is `block_offsets[target]`.
    fn encode_inst(&self, inst: &PhysInst, pc_bytes: u32, block_offsets: &[u32]) -> Result<SassWord, String>;
    fn encode_self_bra(&self, pc_bytes: u32) -> SassWord;
    fn encode_nop(&self, ctrl: CtrlWord) -> SassWord;
    fn elf_abi_version(&self) -> u8;
    fn elf_flags(&self) -> u32;
}

/// The encoder of `arch`.
pub fn isa_for(arch: SassArch) -> Result<&'static dyn SassIsa, String> {
    match arch {
        SassArch::Sm120 => Ok(&sm120::Sm120Isa),
        other => Err(format!("{other:?}: no SASS encoder yet (only Sm120 is calibrated)")),
    }
}
