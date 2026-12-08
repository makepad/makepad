//! ARM Midgard (Mali-T860, architecture v5) 128-bit VLIW ISA encoding and decoding.
//!
//! Midgard executes variable-length instruction bundles (1..4 128-bit quadwords) across three
//! pipelines:
//! - **A-pipe (ALU):** `VMUL`, `SADD`, `VADD`, `SMUL`, `VLUT`, `BRANCH`/`WRITE_OUT`/`DISCARD`,
//!   plus optional trailing 128-bit inline constants (`ALU_4 = 0x8`, `ALU_8 = 0x9`, `ALU_12 = 0xA`,
//!   `ALU_16 = 0xB`, writeout tags `0xC..0xF`).
//! - **LS-pipe (Load/Store):** two 60-bit ops per 128-bit bundle (`LDST_4 = 0x5`):
//!   `LD_ATTR_32 (0x94)`, `LD_VARY_32 (0x98)`, `ST_VARY_32 (0xD4)`, `LD_UBO_INT4 (0xB0)`.
//! - **T-pipe (Texture & Derivatives):** 128-bit bundle (`TEX_4 = 0x3` fragment / `0x2` vertex)
//!   for 2D sampling and screen-space `dFdx`/`dFdy` derivatives.
//!
//! ## Lookahead Tagging Rule
//! Each bundle's low 4 bits (`byte 0 [3:0]`) carry `next_tag` — the 4-bit tag of the **next**
//! bundle to execute (`TAG_END_OF_SHADER = 0x1` on the final bundle). Bundle 0's own tag is
//! returned out-of-band as `first_tag` and OR'd into `RSD.shader_ptr[3:0]`.
//!
//! ## Silicon Verification Notes
//! Verified Midgard v5 constants include bundle tags (`0x0..0xF`), register file layout
//! (`r0..r15` work, `r16..r23` push uniforms, `r26` inline constant/ldst arg, `r27` ldst/vary,
//! `r28..r29` texture I/O, `r31` cond/discard), `FMOV = 0x30`, `LD_ATTR_32 = 0x94`,
//! `LD_VARY_32 = 0x98`, `ST_VARY_32 = 0xD4`, and `LD_UBO_INT4 = 0xB0`.
//! Secondary ALU/TEX sub-field bit positions marked `HARDWARE VERIFY (T860 r2p0)` are cleanly
//! centralized in this file for single-line tuning during first live shader execution on T860.

/// Midgard 4-bit instruction bundle tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BundleTag {
    Invalid = 0x0,
    EndOfShader = 0x1,
    Texture4Vtx = 0x2,
    Texture4 = 0x3,
    Texture4Barrier = 0x4,
    LoadStore4 = 0x5,
    Alu4 = 0x8,
    Alu8 = 0x9,
    Alu12 = 0xA,
    Alu16 = 0xB,
    Alu4Writeout = 0xC,
    Alu8Writeout = 0xD,
    Alu12Writeout = 0xE,
    Alu16Writeout = 0xF,
}

impl BundleTag {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 0xF {
            0x0 => Some(Self::Invalid),
            0x1 => Some(Self::EndOfShader),
            0x2 => Some(Self::Texture4Vtx),
            0x3 => Some(Self::Texture4),
            0x4 => Some(Self::Texture4Barrier),
            0x5 => Some(Self::LoadStore4),
            0x8 => Some(Self::Alu4),
            0x9 => Some(Self::Alu8),
            0xA => Some(Self::Alu12),
            0xB => Some(Self::Alu16),
            0xC => Some(Self::Alu4Writeout),
            0xD => Some(Self::Alu8Writeout),
            0xE => Some(Self::Alu12Writeout),
            0xF => Some(Self::Alu16Writeout),
            _ => None,
        }
    }

    /// Number of 128-bit quadwords (16-byte chunks) occupied by a bundle with this tag.
    pub const fn quadwords(self) -> usize {
        match self {
            Self::Invalid | Self::EndOfShader => 0,
            Self::Texture4Vtx | Self::Texture4 | Self::Texture4Barrier | Self::LoadStore4 => 1,
            Self::Alu4 | Self::Alu4Writeout => 1,
            Self::Alu8 | Self::Alu8Writeout => 2,
            Self::Alu12 | Self::Alu12Writeout => 3,
            Self::Alu16 | Self::Alu16Writeout => 4,
        }
    }

    pub const fn byte_len(self) -> usize {
        self.quadwords() * 16
    }

    pub const fn is_alu(self) -> bool {
        (self as u8) >= 0x8
    }

    pub const fn is_writeout(self) -> bool {
        (self as u8) >= 0xC
    }

    /// ALU bundle tag for `quadwords` (`1..=4`) and optional fragment tile writeout flag.
    pub const fn alu_for_quadwords(quadwords: usize, writeout: bool) -> Self {
        let base = if writeout { 0xC } else { 0x8 };
        let offset = match quadwords {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            _ => 3,
        };
        match base + offset {
            0x8 => Self::Alu4,
            0x9 => Self::Alu8,
            0xA => Self::Alu12,
            0xB => Self::Alu16,
            0xC => Self::Alu4Writeout,
            0xD => Self::Alu8Writeout,
            0xE => Self::Alu12Writeout,
            _ => Self::Alu16Writeout,
        }
    }
}

/// Midgard 5-bit physical 128-bit register identifiers (`0..=31`).
pub mod reg {
    /// General-purpose work registers `r0..r15`.
    pub const WORK_MAX: u8 = 16;
    /// Push-uniform registers `r16..r23` (Midgard maps uniform vec4 `u` to `23 - u`).
    pub const UNIFORM_BASE: u8 = 16;
    pub const UNIFORM_TOP: u8 = 23;
    pub const UNIFORM_MAX_REGS: u8 = 8;

    /// Intra-bundle pipeline forwarding registers (`VMUL->VADD`, `SMUL->SADD`).
    pub const PIPE_VMUL: u8 = 24;
    pub const PIPE_SMUL: u8 = 25;

    /// Inline constant / LD/ST argument register.
    pub const INLINE_CONST: u8 = 26;
    pub const LDST_ARG: u8 = 26;
    /// Primary LD/ST / varying destination & store source register.
    pub const LDST_DATA: u8 = 27;
    /// Texture coordinate input / texel output registers.
    pub const TEX_IO_0: u8 = 28;
    pub const TEX_IO_1: u8 = 29;
    /// Unused / condition-flag / discard destination register.
    pub const UNUSED: u8 = 31;

    /// Map push-uniform vec4 index `0..8` to its physical Midgard register (`r23` down to `r16`).
    #[inline]
    pub const fn push_uniform(vec4_idx: u8) -> u8 {
        UNIFORM_TOP - vec4_idx
    }
}

/// 8-bit 4-lane swizzle (`2` bits per output lane: `0=x, 1=y, 2=z, 3=w`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Swizzle(pub u8);

impl Swizzle {
    pub const XYZW: Self = Self::lanes(0, 1, 2, 3);
    pub const XXXX: Self = Self::splat(0);
    pub const YYYY: Self = Self::splat(1);
    pub const ZZZZ: Self = Self::splat(2);
    pub const WWWW: Self = Self::splat(3);

    #[inline]
    pub const fn lanes(x: u8, y: u8, z: u8, w: u8) -> Self {
        Self((x & 3) | ((y & 3) << 2) | ((z & 3) << 4) | ((w & 3) << 6))
    }

    #[inline]
    pub const fn splat(lane: u8) -> Self {
        Self::lanes(lane, lane, lane, lane)
    }

    #[inline]
    pub const fn lane(self, out_lane: u8) -> u8 {
        (self.0 >> ((out_lane & 3) * 2)) & 3
    }
}

/// 8-bit Midgard vector ALU write mask (2 bits per 32-bit channel: `0x03=x, 0x0C=y, 0x30=z, 0xC0=w`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteMask(pub u8);

impl WriteMask {
    pub const NONE: Self = Self(0x00);
    pub const X: Self = Self(0x03);
    pub const Y: Self = Self(0x0C);
    pub const Z: Self = Self(0x30);
    pub const W: Self = Self(0xC0);
    pub const XY: Self = Self(0x0F);
    pub const XYZ: Self = Self(0x3F);
    pub const XYZW: Self = Self(0xFF);

    #[inline]
    pub const fn single_lane(lane: u8) -> Self {
        Self(0x03 << ((lane & 3) * 2))
    }

    /// 4-bit lane mask (`bit 0 = x .. bit 3 = w`) used by LD/ST and Texture words.
    #[inline]
    pub const fn to_mask4(self) -> u8 {
        let mut m = 0u8;
        if self.0 & 0x03 != 0 {
            m |= 1;
        }
        if self.0 & 0x0C != 0 {
            m |= 2;
        }
        if self.0 & 0x30 != 0 {
            m |= 4;
        }
        if self.0 & 0xC0 != 0 {
            m |= 8;
        }
        m
    }
}

/// Source operand modifiers (`abs` and `neg`) on Midgard ALU float inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SrcMod {
    pub abs: bool,
    pub neg: bool,
}

impl SrcMod {
    pub const NONE: Self = Self { abs: false, neg: false };
    pub const ABS: Self = Self { abs: true, neg: false };
    pub const NEG: Self = Self { abs: false, neg: true };

    #[inline]
    pub const fn bits(self) -> u8 {
        (self.abs as u8) | ((self.neg as u8) << 1)
    }

    #[inline]
    pub const fn from_bits(v: u8) -> Self {
        Self { abs: v & 1 != 0, neg: v & 2 != 0 }
    }
}

/// Output clamping/saturation modifier on Midgard ALU float instructions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum OutMod {
    #[default]
    None = 0,
    ClampPos = 1, // max(x, 0.0)
    ClampM1_1 = 2,
    Clamp0_1 = 3, // saturate(x)
}

impl OutMod {
    pub const fn from_u8(v: u8) -> Self {
        match v & 3 {
            1 => Self::ClampPos,
            2 => Self::ClampM1_1,
            3 => Self::Clamp0_1,
            _ => Self::None,
        }
    }
}

/// Execution unit inside a Midgard ALU bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluUnit {
    Vmul,
    Sadd,
    Vadd,
    Smul,
    Vlut,
}

/// Midgard ALU opcodes.
///
/// `Fmov = 0x30` is confirmed from Midgard ISA; remaining opcodes follow Midgard v5 groupings
/// (`HARDWARE VERIFY (T860 r2p0)` on first live shader execution).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AluOp {
    // Float vector/scalar ops (`VMUL` / `VADD`)
    Fadd = 0x10,
    Fmul = 0x14,
    Fmin = 0x28,
    Fmax = 0x2C,
    Fmov = 0x30,
    Ffloor = 0x36,
    Fceil = 0x37,
    Fround = 0x38,
    Ftrunc = 0x39,
    Feq = 0x80,
    Fne = 0x81,
    Flt = 0x82,
    Fle = 0x83,
    Fcsel = 0xC5,

    // Integer / bitwise ops (`VADD` / `VMUL`)
    Iadd = 0x40,
    Isub = 0x46,
    Imul = 0x58,
    Imin = 0x60,
    Umin = 0x61,
    Imax = 0x62,
    Umax = 0x63,
    Iand = 0x70,
    Ior = 0x71,
    Inot = 0x72,
    Ixor = 0x76,
    Ishl = 0x78,
    Ishr = 0x7A,
    Ushr = 0x7B,
    Imov = 0x7C,
    Ieq = 0xA0,
    Ine = 0xA1,
    Ilt = 0xA2,
    Ile = 0xA3,
    Ult = 0xA4,
    Ule = 0xA5,
    Icsel = 0xC6,

    // Type conversions
    F2i = 0x99,
    F2u = 0x9D,
    I2f = 0xB8,
    U2f = 0xBC,

    // Special functions (`VLUT` unit)
    Frcp = 0xF0,
    Frsqrt = 0xF2,
    Fsqrt = 0xF3,
    Fexp2 = 0xF4,
    Flog2 = 0xF5,
    Fsin = 0xF6,
    Fcos = 0xF7,
}

impl AluOp {
    pub const fn preferred_unit(self) -> AluUnit {
        match self {
            Self::Fmul | Self::Fmov | Self::Imul | Self::Fcsel | Self::Icsel => AluUnit::Vmul,
            Self::Frcp
            | Self::Frsqrt
            | Self::Fsqrt
            | Self::Fexp2
            | Self::Flog2
            | Self::Fsin
            | Self::Fcos => AluUnit::Vlut,
            _ => AluUnit::Vadd,
        }
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x10 => Some(Self::Fadd),
            0x14 => Some(Self::Fmul),
            0x28 => Some(Self::Fmin),
            0x2C => Some(Self::Fmax),
            0x30 => Some(Self::Fmov),
            0x36 => Some(Self::Ffloor),
            0x37 => Some(Self::Fceil),
            0x38 => Some(Self::Fround),
            0x39 => Some(Self::Ftrunc),
            0x80 => Some(Self::Feq),
            0x81 => Some(Self::Fne),
            0x82 => Some(Self::Flt),
            0x83 => Some(Self::Fle),
            0xC5 => Some(Self::Fcsel),
            0x40 => Some(Self::Iadd),
            0x46 => Some(Self::Isub),
            0x58 => Some(Self::Imul),
            0x60 => Some(Self::Imin),
            0x61 => Some(Self::Umin),
            0x62 => Some(Self::Imax),
            0x63 => Some(Self::Umax),
            0x70 => Some(Self::Iand),
            0x71 => Some(Self::Ior),
            0x72 => Some(Self::Inot),
            0x76 => Some(Self::Ixor),
            0x78 => Some(Self::Ishl),
            0x7A => Some(Self::Ishr),
            0x7B => Some(Self::Ushr),
            0x7C => Some(Self::Imov),
            0xA0 => Some(Self::Ieq),
            0xA1 => Some(Self::Ine),
            0xA2 => Some(Self::Ilt),
            0xA3 => Some(Self::Ile),
            0xA4 => Some(Self::Ult),
            0xA5 => Some(Self::Ule),
            0xC6 => Some(Self::Icsel),
            0x99 => Some(Self::F2i),
            0x9D => Some(Self::F2u),
            0xB8 => Some(Self::I2f),
            0xBC => Some(Self::U2f),
            0xF0 => Some(Self::Frcp),
            0xF2 => Some(Self::Frsqrt),
            0xF3 => Some(Self::Fsqrt),
            0xF4 => Some(Self::Fexp2),
            0xF5 => Some(Self::Flog2),
            0xF6 => Some(Self::Fsin),
            0xF7 => Some(Self::Fcos),
            _ => None,
        }
    }
}

/// One Midgard 48-bit vector ALU op plus its 16-bit register routing header (`RegInfo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorAlu {
    pub unit: AluUnit,
    pub op: AluOp,
    pub dst: u8,
    pub src1: u8,
    pub src2: u8,
    pub has_inline_const: bool,
    pub mask: WriteMask,
    pub swizzle1: Swizzle,
    pub swizzle2: Swizzle,
    pub mod1: SrcMod,
    pub mod2: SrcMod,
    pub outmod: OutMod,
}

impl VectorAlu {
    /// Encode the 16-bit `midgard_reg_info` word:
    /// `[4:0] = src1`, `[9:5] = src2`, `[14:10] = dst`, `[15] = has_inline_const`.
    pub const fn encode_reg_info(&self) -> u16 {
        (self.src1 as u16 & 0x1F)
            | ((self.src2 as u16 & 0x1F) << 5)
            | ((self.dst as u16 & 0x1F) << 10)
            | ((self.has_inline_const as u16) << 15)
    }

    /// Encode the 48-bit `midgard_vector_alu` payload (6 bytes little-endian).
    ///
    /// Bit layout (`HARDWARE VERIFY (T860 r2p0)`):
    /// - `[7:0]`   `op`
    /// - `[9:8]`   `reg_mode` (`1` = 32-bit lanes)
    /// - `[11:10]` `mod1` (`abs`/`neg`)
    /// - `[19:12]` `swizzle1`
    /// - `[21:20]` `mod2` (`abs`/`neg`)
    /// - `[29:22]` `swizzle2`
    /// - `[31:30]` `outmod`
    /// - `[39:32]` `mask` (8-bit 2-bits/channel write mask)
    /// - `[47:40]` `0`
    pub fn encode_alu_word(&self) -> [u8; 6] {
        let mut word = 0u64;
        word |= self.op as u64;
        word |= 1u64 << 8; // 32-bit mode
        word |= (self.mod1.bits() as u64) << 10;
        word |= (self.swizzle1.0 as u64) << 12;
        word |= (self.mod2.bits() as u64) << 20;
        word |= (self.swizzle2.0 as u64) << 22;
        word |= (self.outmod as u64) << 30;
        word |= (self.mask.0 as u64) << 32;
        let bytes = word.to_le_bytes();
        [bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]]
    }

    pub fn decode(unit: AluUnit, reg_info: u16, word: [u8; 6]) -> Option<Self> {
        let mut padded = [0u8; 8];
        padded[..6].copy_from_slice(&word);
        let w = u64::from_le_bytes(padded);
        let op = AluOp::from_u8((w & 0xFF) as u8)?;
        Some(Self {
            unit,
            op,
            src1: (reg_info & 0x1F) as u8,
            src2: ((reg_info >> 5) & 0x1F) as u8,
            dst: ((reg_info >> 10) & 0x1F) as u8,
            has_inline_const: (reg_info >> 15) & 1 != 0,
            mod1: SrcMod::from_bits(((w >> 10) & 3) as u8),
            swizzle1: Swizzle(((w >> 12) & 0xFF) as u8),
            mod2: SrcMod::from_bits(((w >> 20) & 3) as u8),
            swizzle2: Swizzle(((w >> 22) & 0xFF) as u8),
            outmod: OutMod::from_u8(((w >> 30) & 3) as u8),
            mask: WriteMask(((w >> 32) & 0xFF) as u8),
        })
    }
}

/// Control-flow / fragment-termination operation in an ALU bundle's branch slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BranchOp {
    /// Unconditional or conditional jump to `offset` (signed quadword displacement).
    Jump = 0x0,
    /// Fragment tile-buffer color writeout (`r0` -> tile buffer) and shader exit!
    WriteOut = 0x1,
    /// Fragment kill (`discard()`).
    Discard = 0x2,
}

impl BranchOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 0x3 {
            0 => Some(Self::Jump),
            1 => Some(Self::WriteOut),
            2 => Some(Self::Discard),
            _ => None,
        }
    }
}

/// Branch condition evaluated against `r31` condition register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BranchCond {
    Always = 0x0,
    IfTrue = 0x1,
    IfFalse = 0x2,
}

impl BranchCond {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 0x3 {
            0 => Some(Self::Always),
            1 => Some(Self::IfTrue),
            2 => Some(Self::IfFalse),
            _ => None,
        }
    }
}

/// 48-bit Midgard extended branch / writeout / discard word (`midgard_branch_extended`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchExtended {
    pub op: BranchOp,
    pub cond: BranchCond,
    pub dest_tag: BundleTag,
    /// Signed 16-byte quadword displacement relative to the start of this bundle.
    pub offset: i32,
}

impl BranchExtended {
    /// Standard fragment tile writeout (writes `r0` to color target 0 and terminates).
    pub const fn frag_writeout() -> Self {
        Self {
            op: BranchOp::WriteOut,
            cond: BranchCond::Always,
            dest_tag: BundleTag::EndOfShader,
            offset: 0,
        }
    }

    pub const fn discard(cond: BranchCond) -> Self {
        Self {
            op: BranchOp::Discard,
            cond,
            dest_tag: BundleTag::Invalid,
            offset: 0,
        }
    }

    /// Encode 48-bit `midgard_branch_extended` (`HARDWARE VERIFY (T860 r2p0)`):
    /// - `[1:0]`   `op` (`Jump=0, WriteOut=1, Discard=2`)
    /// - `[5:2]`   `dest_tag`
    /// - `[7:6]`   `cond`
    /// - `[31:8]`  signed 24-bit quadword offset
    /// - `[47:32]` `0`
    pub fn encode(&self) -> [u8; 6] {
        let mut w = 0u64;
        w |= (self.op as u64) & 0x3;
        w |= ((self.dest_tag as u64) & 0xF) << 2;
        w |= ((self.cond as u64) & 0x3) << 6;
        w |= ((self.offset as u32 & 0x00FF_FFFF) as u64) << 8;
        let b = w.to_le_bytes();
        [b[0], b[1], b[2], b[3], b[4], b[5]]
    }

    pub fn decode(word: [u8; 6]) -> Option<Self> {
        let mut padded = [0u8; 8];
        padded[..6].copy_from_slice(&word);
        let w = u64::from_le_bytes(padded);
        let op = BranchOp::from_u8((w & 0x3) as u8)?;
        let dest_tag = BundleTag::from_u8(((w >> 2) & 0xF) as u8)?;
        let cond = BranchCond::from_u8(((w >> 6) & 0x3) as u8)?;
        let raw_off = ((w >> 8) & 0x00FF_FFFF) as i32;
        // Sign-extend 24-bit displacement.
        let offset = (raw_off << 8) >> 8;
        Some(Self { op, cond, dest_tag, offset })
    }
}

/// Control word unit-presence bits in an ALU bundle's 32-bit header (`[31:4]`).
pub mod alu_ctrl {
    pub const VMUL: u32 = 1 << 4;
    pub const SADD: u32 = 1 << 5;
    pub const VADD: u32 = 1 << 6;
    pub const SMUL: u32 = 1 << 7;
    pub const VLUT: u32 = 1 << 8;
    pub const BRANCH_EXT: u32 = 1 << 9;
    pub const INLINE_CONST: u32 = 1 << 10;
    pub const WRITEOUT: u32 = 1 << 11;
}

/// A complete Midgard ALU VLIW bundle (1..4 128-bit quadwords).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AluBundle {
    pub vmul: Option<VectorAlu>,
    pub vadd: Option<VectorAlu>,
    pub vlut: Option<VectorAlu>,
    pub branch: Option<BranchExtended>,
    /// Optional trailing 128-bit inline constant (`r26`).
    pub inline_const: Option<[u32; 4]>,
}

impl AluBundle {
    pub fn empty() -> Self {
        Self { vmul: None, vadd: None, vlut: None, branch: None, inline_const: None }
    }

    pub fn single(alu: VectorAlu, inline_const: Option<[u32; 4]>) -> Self {
        let mut b = Self::empty();
        match alu.unit {
            AluUnit::Vmul | AluUnit::Smul => b.vmul = Some(alu),
            AluUnit::Vadd | AluUnit::Sadd => b.vadd = Some(alu),
            AluUnit::Vlut => b.vlut = Some(alu),
        }
        b.inline_const = inline_const;
        b
    }

    pub fn writeout_r0() -> Self {
        // Explicit `fmov r0, r0` + `BranchExtended::frag_writeout()` so the writeout bundle
        // always has an active ALU op alongside the writeout control word.
        let mov = VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmov,
            dst: 0,
            src1: 0,
            src2: 0,
            has_inline_const: false,
            mask: WriteMask::XYZW,
            swizzle1: Swizzle::XYZW,
            swizzle2: Swizzle::XYZW,
            mod1: SrcMod::NONE,
            mod2: SrcMod::NONE,
            outmod: OutMod::None,
        };
        Self {
            vmul: Some(mov),
            vadd: None,
            vlut: None,
            branch: Some(BranchExtended::frag_writeout()),
            inline_const: None,
        }
    }

    pub fn is_writeout(&self) -> bool {
        self.branch.is_some_and(|br| br.op == BranchOp::WriteOut)
    }

    /// Number of 128-bit quadwords required to encode this bundle.
    pub fn quadwords(&self) -> usize {
        let mut payload_bytes = 4usize; // 32-bit control word
        for slot in [self.vmul, self.vadd, self.vlut] {
            if slot.is_some() {
                payload_bytes += 2 + 6; // 16-bit RegInfo + 48-bit VectorAlu
            }
        }
        if self.branch.is_some() {
            payload_bytes += 6;
        }
        let body_qw = payload_bytes.div_ceil(16).max(1);
        let const_qw = usize::from(self.inline_const.is_some());
        (body_qw + const_qw).min(4)
    }

    pub fn tag(&self) -> BundleTag {
        BundleTag::alu_for_quadwords(self.quadwords(), self.is_writeout())
    }

    /// Serialize this ALU bundle with lookahead `next_tag` into `16 * quadwords()` bytes.
    pub fn encode(&self, next_tag: BundleTag) -> Vec<u8> {
        let qw = self.quadwords();
        let total = qw * 16;
        let mut out = vec![0u8; total];

        let mut ctrl = (next_tag as u32) & 0xF;
        if self.vmul.is_some() {
            ctrl |= alu_ctrl::VMUL;
        }
        if self.vadd.is_some() {
            ctrl |= alu_ctrl::VADD;
        }
        if self.vlut.is_some() {
            ctrl |= alu_ctrl::VLUT;
        }
        if self.branch.is_some() {
            ctrl |= alu_ctrl::BRANCH_EXT;
        }
        if self.inline_const.is_some() {
            ctrl |= alu_ctrl::INLINE_CONST;
        }
        if self.is_writeout() {
            ctrl |= alu_ctrl::WRITEOUT;
        }

        out[0..4].copy_from_slice(&ctrl.to_le_bytes());
        let mut pos = 4usize;

        for slot in [self.vmul, self.vadd, self.vlut] {
            if let Some(alu) = slot {
                out[pos..pos + 2].copy_from_slice(&alu.encode_reg_info().to_le_bytes());
                pos += 2;
                out[pos..pos + 6].copy_from_slice(&alu.encode_alu_word());
                pos += 6;
            }
        }
        if let Some(br) = self.branch {
            out[pos..pos + 6].copy_from_slice(&br.encode());
        }
        if let Some(c) = self.inline_const {
            let c_start = total - 16;
            for (i, w) in c.iter().enumerate() {
                out[c_start + i * 4..c_start + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        out
    }

    pub fn decode(tag: BundleTag, bytes: &[u8]) -> Option<(Self, BundleTag)> {
        let total = tag.byte_len();
        if !tag.is_alu() || bytes.len() < total || total == 0 {
            return None;
        }
        let ctrl = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let next_tag = BundleTag::from_u8((ctrl & 0xF) as u8)?;
        let mut pos = 4usize;

        let mut read_alu = |flag: u32, unit: AluUnit| -> Option<Option<VectorAlu>> {
            if ctrl & flag == 0 {
                return Some(None);
            }
            if pos + 8 > total {
                return None;
            }
            let ri = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let mut w = [0u8; 6];
            w.copy_from_slice(&bytes[pos + 2..pos + 8]);
            pos += 8;
            Some(Some(VectorAlu::decode(unit, ri, w)?))
        };

        let vmul = read_alu(alu_ctrl::VMUL, AluUnit::Vmul)?;
        let vadd = read_alu(alu_ctrl::VADD, AluUnit::Vadd)?;
        let vlut = read_alu(alu_ctrl::VLUT, AluUnit::Vlut)?;
        let branch = if ctrl & alu_ctrl::BRANCH_EXT != 0 {
            if pos + 6 > total {
                return None;
            }
            let mut w = [0u8; 6];
            w.copy_from_slice(&bytes[pos..pos + 6]);
            Some(BranchExtended::decode(w)?)
        } else {
            None
        };
        let inline_const = if ctrl & alu_ctrl::INLINE_CONST != 0 {
            let c_start = total - 16;
            let mut c = [0u32; 4];
            for (i, slot) in c.iter_mut().enumerate() {
                *slot = u32::from_le_bytes(bytes[c_start + i * 4..c_start + (i + 1) * 4].try_into().ok()?);
            }
            Some(c)
        } else {
            None
        };
        Some((Self { vmul, vadd, vlut, branch, inline_const }, next_tag))
    }
}

/// Hardware Midgard Load/Store opcodes (verified against Midgard ISA).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LdstOp {
    Nop = 0x00,
    /// Load 32-bit vertex/instance attribute (`0x94`, verified).
    LdAttr32 = 0x94,
    /// Load & interpolate 32-bit varying in fragment shader (`0x98`, verified).
    LdVary32 = 0x98,
    /// Load `gl_FragCoord` / window position (`0x9C`).
    LdFragCoord = 0x9C,
    /// Load 128-bit vec4 from Uniform Buffer Object (`0xB0`).
    LdUboInt4 = 0xB0,
    /// Store 32-bit varying (slot 0 = `gl_Position`, `1..` = generic varyings) (`0xD4`, verified).
    StVary32 = 0xD4,
}

impl LdstOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x00 => Some(Self::Nop),
            0x94 => Some(Self::LdAttr32),
            0x98 => Some(Self::LdVary32),
            0x9C => Some(Self::LdFragCoord),
            0xB0 => Some(Self::LdUboInt4),
            0xD4 => Some(Self::StVary32),
            _ => None,
        }
    }
}

/// Interpolation mode encoded in `LD_VARY_32` varying parameter bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum VaryInterp {
    #[default]
    Perspective = 0,
    ScreenLinear = 1,
    Flat = 2,
}

impl VaryInterp {
    pub const fn from_u8(v: u8) -> Self {
        match v & 3 {
            1 => Self::ScreenLinear,
            2 => Self::Flat,
            _ => Self::Perspective,
        }
    }
}

/// One 60-bit Midgard Load/Store instruction word (`midgard_load_store_word`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LdstWord {
    pub op: LdstOp,
    /// Target (load) or source (store) 128-bit register (`0..=31`, usually `r27` or `r0..r15`).
    pub reg: u8,
    /// 4-bit channel mask (`bit 0 = x .. bit 3 = w`).
    pub mask4: u8,
    pub swizzle: Swizzle,
    pub interp: VaryInterp,
    /// Attribute / varying slot index, or UBO index for `LdUboInt4`.
    pub index: u16,
    /// Byte offset (or UBO 16-byte vec4 offset for `LdUboInt4`).
    pub offset: u16,
}

impl LdstWord {
    pub const fn nop() -> Self {
        Self {
            op: LdstOp::Nop,
            reg: reg::UNUSED,
            mask4: 0,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::Perspective,
            index: 0,
            offset: 0,
        }
    }

    pub const fn ld_attr(dst_reg: u8, attr_index: u16, mask4: u8) -> Self {
        Self {
            op: LdstOp::LdAttr32,
            reg: dst_reg,
            mask4,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::Flat,
            index: attr_index,
            offset: 0,
        }
    }

    pub const fn st_vary(src_reg: u8, vary_index: u16, mask4: u8) -> Self {
        Self {
            op: LdstOp::StVary32,
            reg: src_reg,
            mask4,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::Perspective,
            index: vary_index,
            offset: 0,
        }
    }

    pub const fn ld_vary(dst_reg: u8, vary_index: u16, mask4: u8, interp: VaryInterp) -> Self {
        Self {
            op: LdstOp::LdVary32,
            reg: dst_reg,
            mask4,
            swizzle: Swizzle::XYZW,
            interp,
            index: vary_index,
            offset: 0,
        }
    }

    pub const fn ld_frag_coord(dst_reg: u8, mask4: u8) -> Self {
        Self {
            op: LdstOp::LdFragCoord,
            reg: dst_reg,
            mask4,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::ScreenLinear,
            index: 0,
            offset: 0,
        }
    }

    pub const fn ld_ubo(dst_reg: u8, ubo_index: u16, byte_offset: u16) -> Self {
        Self {
            op: LdstOp::LdUboInt4,
            reg: dst_reg,
            mask4: 0xF,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::Flat,
            index: ubo_index,
            offset: byte_offset,
        }
    }

    /// Pack into 60 bits (`HARDWARE VERIFY (T860 r2p0)` for sub-field offsets beyond `op[7:0]`):
    /// - `[7:0]`   `op`
    /// - `[12:8]`  `reg`
    /// - `[16:13]` `mask4`
    /// - `[24:17]` `swizzle`
    /// - `[26:25]` `interp`
    /// - `[42:27]` `index` (16 bits)
    /// - `[58:43]` `offset` (16 bits)
    /// - `[59]`    `0`
    pub const fn encode_u60(&self) -> u64 {
        (self.op as u64)
            | ((self.reg as u64 & 0x1F) << 8)
            | ((self.mask4 as u64 & 0x0F) << 13)
            | ((self.swizzle.0 as u64) << 17)
            | ((self.interp as u64 & 0x03) << 25)
            | ((self.index as u64) << 27)
            | (((self.offset as u64) & 0xFFFF) << 43)
    }

    pub fn decode_u60(w: u64) -> Option<Self> {
        let op = LdstOp::from_u8((w & 0xFF) as u8)?;
        Some(Self {
            op,
            reg: ((w >> 8) & 0x1F) as u8,
            mask4: ((w >> 13) & 0x0F) as u8,
            swizzle: Swizzle(((w >> 17) & 0xFF) as u8),
            interp: VaryInterp::from_u8(((w >> 25) & 0x03) as u8),
            index: ((w >> 27) & 0xFFFF) as u16,
            offset: ((w >> 43) & 0xFFFF) as u16,
        })
    }
}

/// 128-bit Midgard Load/Store bundle (`TAG_LOAD_STORE_4 = 0x5`, two 60-bit ops).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LdstBundle {
    pub op0: LdstWord,
    pub op1: LdstWord,
}

impl LdstBundle {
    pub const fn single(op0: LdstWord) -> Self {
        Self { op0, op1: LdstWord::nop() }
    }

    pub const fn pair(op0: LdstWord, op1: LdstWord) -> Self {
        Self { op0, op1 }
    }

    pub const fn tag(&self) -> BundleTag {
        BundleTag::LoadStore4
    }

    pub fn encode(&self, next_tag: BundleTag) -> [u8; 16] {
        let w0 = self.op0.encode_u60();
        let w1 = self.op1.encode_u60();
        let raw: u128 = ((next_tag as u128) & 0xF) | ((w0 as u128) << 8) | ((w1 as u128) << 68);
        raw.to_le_bytes()
    }

    pub fn decode(bytes: &[u8; 16]) -> Option<(Self, BundleTag)> {
        let raw = u128::from_le_bytes(*bytes);
        let next_tag = BundleTag::from_u8((raw & 0xF) as u8)?;
        let mask60 = (1u64 << 60) - 1;
        let w0 = ((raw >> 8) as u64) & mask60;
        let w1 = ((raw >> 68) as u64) & mask60;
        Some((Self { op0: LdstWord::decode_u60(w0)?, op1: LdstWord::decode_u60(w1)? }, next_tag))
    }
}

/// Texture / derivative operation on Midgard's T-pipe (`TEX_4 = 0x3` / `0x2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TexOp {
    /// 2D texture sample with implicit LOD (fragment stage).
    Sample2dImplicit = 0x10,
    /// 2D texture sample with explicit LOD in `.z` of `in_reg`.
    Sample2dLod = 0x11,
    /// 2D texture sample with explicit gradients.
    Sample2dGrad = 0x12,
    /// 2D depth shadow comparison sample at LOD 0.
    Sample2dShadow = 0x13,
    /// Screen-space horizontal derivative `dFdx` (Midgard executes derivatives on T-pipe).
    Dfdx = 0x18,
    /// Screen-space vertical derivative `dFdy`.
    Dfdy = 0x19,
}

impl TexOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x10 => Some(Self::Sample2dImplicit),
            0x11 => Some(Self::Sample2dLod),
            0x12 => Some(Self::Sample2dGrad),
            0x13 => Some(Self::Sample2dShadow),
            0x18 => Some(Self::Dfdx),
            0x19 => Some(Self::Dfdy),
            _ => None,
        }
    }
}

/// 128-bit Midgard Texture / Derivative bundle (`midgard_texture_word`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexBundle {
    pub op: TexOp,
    pub vertex_stage: bool,
    pub texture_idx: u16,
    pub sampler_idx: u16,
    /// Input coordinate register (typically `r28` or `r29`).
    pub in_reg: u8,
    /// Output texel register (typically `r28` or `r29`).
    pub out_reg: u8,
    pub in_swizzle: Swizzle,
    pub out_swizzle: Swizzle,
    pub out_mask4: u8,
}

impl TexBundle {
    pub const fn tag(&self) -> BundleTag {
        if self.vertex_stage {
            BundleTag::Texture4Vtx
        } else {
            BundleTag::Texture4
        }
    }

    /// Encode 128-bit `midgard_texture_word` (`HARDWARE VERIFY (T860 r2p0)`):
    /// - `[3:0]`   `next_tag`
    /// - `[11:4]`  `op`
    /// - `[15:12]` `out_mask4`
    /// - `[20:16]` `in_reg`
    /// - `[25:21]` `out_reg`
    /// - `[33:26]` `in_swizzle`
    /// - `[41:34]` `out_swizzle`
    /// - `[57:42]` `texture_idx`
    /// - `[73:58]` `sampler_idx`
    /// - `[74]`    `cont = 1` (single-cycle texture issue)
    /// - `[75]`    `last = 1`
    pub fn encode(&self, next_tag: BundleTag) -> [u8; 16] {
        let mut raw: u128 = (next_tag as u128) & 0xF;
        raw |= (self.op as u128) << 4;
        raw |= ((self.out_mask4 as u128) & 0xF) << 12;
        raw |= ((self.in_reg as u128) & 0x1F) << 16;
        raw |= ((self.out_reg as u128) & 0x1F) << 21;
        raw |= (self.in_swizzle.0 as u128) << 26;
        raw |= (self.out_swizzle.0 as u128) << 34;
        raw |= (self.texture_idx as u128) << 42;
        raw |= (self.sampler_idx as u128) << 58;
        raw |= 0b11u128 << 74; // cont | last
        raw.to_le_bytes()
    }

    pub fn decode(tag: BundleTag, bytes: &[u8; 16]) -> Option<(Self, BundleTag)> {
        let vertex_stage = match tag {
            BundleTag::Texture4 | BundleTag::Texture4Barrier => false,
            BundleTag::Texture4Vtx => true,
            _ => return None,
        };
        let raw = u128::from_le_bytes(*bytes);
        let next_tag = BundleTag::from_u8((raw & 0xF) as u8)?;
        let op = TexOp::from_u8(((raw >> 4) & 0xFF) as u8)?;
        Some((
            Self {
                op,
                vertex_stage,
                out_mask4: ((raw >> 12) & 0xF) as u8,
                in_reg: ((raw >> 16) & 0x1F) as u8,
                out_reg: ((raw >> 21) & 0x1F) as u8,
                in_swizzle: Swizzle(((raw >> 26) & 0xFF) as u8),
                out_swizzle: Swizzle(((raw >> 34) & 0xFF) as u8),
                texture_idx: ((raw >> 42) & 0xFFFF) as u16,
                sampler_idx: ((raw >> 58) & 0xFFFF) as u16,
            },
            next_tag,
        ))
    }
}

/// Any encoded Midgard VLIW bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bundle {
    Alu(AluBundle),
    Ldst(LdstBundle),
    Tex(TexBundle),
}

impl Bundle {
    pub fn tag(&self) -> BundleTag {
        match self {
            Self::Alu(a) => a.tag(),
            Self::Ldst(l) => l.tag(),
            Self::Tex(t) => t.tag(),
        }
    }

    pub fn quadwords(&self) -> usize {
        self.tag().quadwords()
    }

    pub fn encode(&self, next_tag: BundleTag) -> Vec<u8> {
        match self {
            Self::Alu(a) => a.encode(next_tag),
            Self::Ldst(l) => l.encode(next_tag).to_vec(),
            Self::Tex(t) => t.encode(next_tag).to_vec(),
        }
    }
}

/// Decode an entire Midgard instruction byte stream starting with `first_tag`, verifying that
/// every bundle decodes cleanly, lengths align on 16-byte quadwords, and the stream terminates
/// cleanly at `BundleTag::EndOfShader`.
pub fn decode_stream(first_tag: BundleTag, code: &[u8]) -> Result<Vec<(usize, BundleTag, Bundle)>, String> {
    if code.is_empty() || code.len() % 16 != 0 {
        return Err("Midgard code must be non-empty and 16-byte aligned".into());
    }
    let mut out = Vec::new();
    let mut off = 0usize;
    let mut cur_tag = first_tag;
    while off < code.len() {
        let len = cur_tag.byte_len();
        if len == 0 || off + len > code.len() {
            return Err(format!("invalid Midgard bundle tag {cur_tag:?} at byte {off:#x}"));
        }
        let slice = &code[off..off + len];
        let (bundle, next_tag) = if cur_tag.is_alu() {
            let (a, nt) = AluBundle::decode(cur_tag, slice)
                .ok_or_else(|| format!("failed to decode ALU bundle at {off:#x}"))?;
            (Bundle::Alu(a), nt)
        } else if cur_tag == BundleTag::LoadStore4 {
            let arr: [u8; 16] = slice.try_into().unwrap();
            let (l, nt) = LdstBundle::decode(&arr)
                .ok_or_else(|| format!("failed to decode LDST bundle at {off:#x}"))?;
            (Bundle::Ldst(l), nt)
        } else {
            let arr: [u8; 16] = slice.try_into().unwrap();
            let (t, nt) = TexBundle::decode(cur_tag, &arr)
                .ok_or_else(|| format!("failed to decode TEX bundle at {off:#x}"))?;
            (Bundle::Tex(t), nt)
        };
        out.push((off, cur_tag, bundle));
        off += len;
        if next_tag == BundleTag::EndOfShader {
            if off != code.len() {
                return Err(format!("trailing bytes after END_OF_SHADER at {off:#x}"));
            }
            return Ok(out);
        }
        cur_tag = next_tag;
    }
    Err("Midgard instruction stream ended without END_OF_SHADER terminator".into())
}
