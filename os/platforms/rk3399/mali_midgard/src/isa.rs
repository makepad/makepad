//! Mali-T860 (Midgard v5) instruction encoding and decoding, written from
//! `docs/hw-specs/rk3399-mali-t860-midgard.md` ("the spec" below) sections 6 and 7. The evidence for
//! each encoding is the tag the spec gives it.
//!
//! A program is a sequence of bundles of one to four 16-byte words, each run by one pipeline
//! (section 6):
//! - **Arithmetic** (tags `0x8..=0xF`): vector multiplier, vector adder, lookup unit and branch,
//!   with an optional trailing 16-byte constant (section 7.1).
//! - **Load/store** (tag `0x5`): two 60-bit operations (section 7.3).
//! - **Texture** (tags `0x2`, `0x3`): 2D samples and screen-space derivatives (section 7.5).
//!
//! Bits `[3:0]` of a bundle hold its own tag and `[7:4]` the tag of the bundle after it; the last
//! bundle names [`BundleTag::EndOfShader`]. The first bundle's tag travels beside the code and
//! goes into the renderer state (sections 5.5 and 6.1).

/// Bundle tags (spec section 6.1).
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

/// Register numbers and their fixed roles (spec section 6.2).
pub mod reg {
    /// General-purpose work registers `r0..r15`.
    pub const WORK_MAX: u8 = 16;
    /// Push-uniform registers `r16..r23`, highest first: vector `u` is `r(23 - u)`.
    pub const UNIFORM_BASE: u8 = 16;
    pub const UNIFORM_TOP: u8 = 23;
    pub const UNIFORM_MAX_REGS: u8 = 8;

    /// Results of the vector and the scalar multiplier, readable by the matching adder in the same
    /// bundle.
    pub const PIPE_VMUL: u8 = 24;
    pub const PIPE_SMUL: u8 = 25;

    /// `r26` is the bundle's constant as an arithmetic source and the first store register.
    pub const INLINE_CONST: u8 = 26;
    pub const LDST_ARG: u8 = 26;
    /// Second store register. It lasts one bundle, and an arithmetic unit reading it faults (`0x53`).
    pub const LDST_DATA: u8 = 27;
    /// Texture coordinate in, texel out.
    pub const TEX_IO_0: u8 = 28;
    pub const TEX_IO_1: u8 = 29;
    /// Branch condition.
    pub const SELECT: u8 = 31;
    /// `r24` named by a source that the operation does not read.
    pub const UNUSED: u8 = 24;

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
    pub const BGRA: Self = Self::lanes(2, 1, 0, 3);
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

/// Write mask of a vector operation (spec section 7.1): two bits per lane in 32-bit operations
/// (`0x03` = x ... `0xC0` = w), one bit per lane in 16-bit operations.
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

/// Lane width of a vector operation, bits `[9:8]` of its body (spec section 7.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RegMode {
    Bits8 = 0,
    Bits16 = 1,
    #[default]
    Bits32 = 2,
    Bits64 = 3,
}

impl RegMode {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v & 3 {
            0 => Self::Bits8,
            1 => Self::Bits16,
            2 => Self::Bits32,
            _ => Self::Bits64,
        }
    }
}

/// Narrowing of a 32-bit float result, bits `[37:36]` of the body (spec section 7.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DestOverride {
    /// Narrow 4×`f32` ALU result into the low 64-bit half `hr(2*dst)` (`[63:0]`).
    Lower = 0,
    /// Narrow 4×`f32` ALU result into the high 64-bit half `hr(2*dst+1)` (`[127:64]`).
    Upper = 1,
    /// Full-width write (`4×32b` in `Bits32`, `8×16b` in `Bits16`).
    #[default]
    None = 2,
}

impl DestOverride {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 3 {
            0 => Some(Self::Lower),
            1 => Some(Self::Upper),
            2 => Some(Self::None),
            _ => None,
        }
    }
}

/// Source modifiers, bits 0 to 4 of a 13-bit source (spec section 7.1): absolute, negate, low half
/// feeds both, high half feeds both, widen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SrcMod {
    pub abs: bool,
    pub neg: bool,
    pub half: bool,
    pub rep_low: bool,
    pub rep_high: bool,
}

impl SrcMod {
    pub const NONE: Self = Self { abs: false, neg: false, half: false, rep_low: false, rep_high: false };
    pub const ABS: Self = Self { abs: true, neg: false, half: false, rep_low: false, rep_high: false };
    pub const NEG: Self = Self { abs: false, neg: true, half: false, rep_low: false, rep_high: false };

    /// Widen four f16 lanes from the low or high half of a register on a Bits32 ALU input.
    /// While widening, bit 2 selects the upper half and bit 3 must be clear.
    #[inline]
    pub const fn widen(abs: bool, neg: bool, upper_half: bool) -> Self {
        Self { abs, neg, half: true, rep_low: upper_half, rep_high: false }
    }

    #[inline]
    pub const fn widen_upper(self) -> bool {
        self.half && self.rep_low
    }

    #[inline]
    pub const fn bits5(self) -> u8 {
        (self.abs as u8)
            | ((self.neg as u8) << 1)
            | ((self.rep_low as u8) << 2)
            | ((self.rep_high as u8) << 3)
            | ((self.half as u8) << 4)
    }

    #[inline]
    pub const fn from_bits5(v: u8) -> Self {
        Self {
            abs: v & 1 != 0,
            neg: v & 2 != 0,
            rep_low: v & 4 != 0,
            rep_high: v & 8 != 0,
            half: v & 16 != 0,
        }
    }

    #[inline]
    pub const fn float_bits(self) -> u8 {
        (self.abs as u8) | ((self.neg as u8) << 1)
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.float_bits()
    }

    #[inline]
    pub const fn from_bits(v: u8) -> Self {
        Self { abs: v & 1 != 0, neg: v & 2 != 0, half: false, rep_low: false, rep_high: false }
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        if self.half {
            !self.rep_high
        } else {
            !(self.rep_low && self.rep_high)
        }
    }
}

/// Pure-Rust IEEE-754 binary32 -> binary16 conversion (round-to-nearest-even, handles `±0`,
/// subnormals, overflow to `±Inf`, and quiets NaNs).
pub fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    if exp == 0xFF {
        if mant == 0 {
            return sign | 0x7C00;
        }
        let payload = (mant >> 13) as u16;
        return sign | 0x7E00 | payload;
    }

    if exp == 0 {
        return sign;
    }

    let e = exp - 127;
    if e > 15 {
        return sign | 0x7C00;
    }

    if e >= -14 {
        let h_exp = (e + 15) as u32;
        let q = mant >> 13;
        let rem = mant & 0x1FFF;
        let round_up = rem > 0x1000 || (rem == 0x1000 && (q & 1) != 0);
        let rounded = (h_exp << 10) + q + u32::from(round_up);
        return sign | (rounded as u16);
    }

    if e < -25 {
        return sign;
    }

    // Subnormal range (`e in -25..=-15`): shift in `14..=24`.
    let sig = 0x0080_0000u32 | mant;
    let shift = (-1 - e) as u32;
    let q = sig >> shift;
    let rem = sig & ((1u32 << shift) - 1);
    let half = 1u32 << (shift - 1);
    let round_up = rem > half || (rem == half && (q & 1) != 0);
    sign | ((q + u32::from(round_up)) as u16)
}

/// Pure-Rust exact IEEE-754 binary16 -> binary32 decode (handles `±0`, subnormals, `±Inf`, NaN).
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let exp = ((h >> 10) & 0x1F) as u32;
    let mant = (h & 0x03FF) as u32;

    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        let lz = mant.leading_zeros(); // in 22..=31
        let f32_exp = 134 - lz;
        let f32_mant = (mant << (lz - 8)) & 0x007F_FFFF;
        return f32::from_bits(sign | (f32_exp << 23) | f32_mant);
    }

    if exp == 31 {
        if mant == 0 {
            return f32::from_bits(sign | 0x7F80_0000);
        }
        return f32::from_bits(sign | 0x7FC0_0000 | (mant << 13));
    }

    let f32_exp = exp + 112;
    let f32_mant = mant << 13;
    f32::from_bits(sign | (f32_exp << 23) | f32_mant)
}

/// Output modifier of float results (spec section 7.1).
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

/// Units of an arithmetic bundle. The encoder never emits the scalar ones: their bodies are
/// `[UNKNOWN]` (spec section 7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluUnit {
    Vmul,
    Sadd,
    Vadd,
    Smul,
    Vlut,
}

/// Arithmetic operation codes, with the status of each in spec section 7.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AluOp {
    // Float (multiplier and adder)
    Fadd = 0x10,
    Fmul = 0x14,
    Fmin = 0x28,
    Fmax = 0x2C,
    Fmov = 0x30,
    Ffloor = 0x36,
    Fceil = 0x37,
    Fround = 0x34,
    Ftrunc = 0x35,
    Feq = 0x80,
    Fne = 0x81,
    Flt = 0x82,
    Fle = 0x83,
    Fcsel = 0xC5,

    // Integer and bitwise (adder; `Imul` on the multiplier)
    Iadd = 0x40,
    Isub = 0x46,
    Imul = 0x58,
    Imin = 0x60,
    Umin = 0x61,
    Imax = 0x62,
    Umax = 0x63,
    Iand = 0x70,
    Ior = 0x71,
    Inot = 0x72, // `~(a & b)`: a plain not when both sources are equal
    Ixor = 0x76,
    Ishl = 0x6E,
    Ishr = 0x68,
    Ushr = 0x69,
    Imov = 0x7B,
    Ieq = 0xA0,
    Ine = 0xA1,
    Ult = 0xA2,
    Ule = 0xA3,
    Ilt = 0xA4,
    Ile = 0xA5,
    Icsel = 0xC1,

    // Type conversions
    F2i = 0x99,
    F2u = 0x9D,
    I2f = 0xB8,
    U2f = 0xBC,

    // Lookup unit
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
            Self::Fmul | Self::Fmov | Self::Imul => AluUnit::Vmul,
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

    pub const fn is_comparison(self) -> bool {
        matches!(self, Self::Feq | Self::Fne | Self::Flt | Self::Fle
            | Self::Ieq | Self::Ine | Self::Ult | Self::Ule | Self::Ilt | Self::Ile)
    }

    /// Whether the result is an integer, comparisons included. Output modifier 2 then keeps the
    /// low bits (spec section 7.1).
    pub const fn is_integer_out(self) -> bool {
        matches!(
            self,
            Self::Feq
                | Self::Fne
                | Self::Flt
                | Self::Fle
                | Self::F2i
                | Self::F2u
                | Self::Iadd
                | Self::Isub
                | Self::Imul
                | Self::Imin
                | Self::Umin
                | Self::Imax
                | Self::Umax
                | Self::Iand
                | Self::Ior
                | Self::Inot
                | Self::Ixor
                | Self::Ishl
                | Self::Ishr
                | Self::Ushr
                | Self::Imov
                | Self::Ieq
                | Self::Ine
                | Self::Ult
                | Self::Ule
                | Self::Ilt
                | Self::Ile
                | Self::Icsel
        )
    }

    /// Whether this one-source op reads source 2: the two moves do, all others read source 1
    /// (spec section 7.2).
    pub const fn is_flipped_unary(self) -> bool {
        matches!(self, Self::Fmov | Self::Imov)
    }

    /// Whether the compiler emits this op on 16-bit lanes ([`RegMode::Bits16`]).
    pub const fn supports_f16(self) -> bool {
        matches!(
            self,
            Self::Fadd
                | Self::Fmul
                | Self::Fmin
                | Self::Fmax
                | Self::Fmov
                | Self::Iand
                | Self::Ior
                | Self::Inot
                | Self::Ixor
                | Self::Imov
        )
    }

    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x10 => Some(Self::Fadd),
            0x14 => Some(Self::Fmul),
            0x28 => Some(Self::Fmin),
            0x2C => Some(Self::Fmax),
            0x30 => Some(Self::Fmov),
            0x34 => Some(Self::Fround),
            0x35 => Some(Self::Ftrunc),
            0x36 => Some(Self::Ffloor),
            0x37 => Some(Self::Fceil),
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
            0x68 => Some(Self::Ishr),
            0x69 => Some(Self::Ushr),
            0x6E => Some(Self::Ishl),
            0x70 => Some(Self::Iand),
            0x71 => Some(Self::Ior),
            0x72 => Some(Self::Inot),
            0x76 => Some(Self::Ixor),
            0x7B => Some(Self::Imov),
            0xA0 => Some(Self::Ieq),
            0xA1 => Some(Self::Ine),
            0xA2 => Some(Self::Ult),
            0xA3 => Some(Self::Ule),
            0xA4 => Some(Self::Ilt),
            0xA5 => Some(Self::Ile),
            0xC1 => Some(Self::Icsel),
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

/// One vector operation: its 48-bit body and 16-bit register word (spec section 7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorAlu {
    pub unit: AluUnit,
    pub op: AluOp,
    pub reg_mode: RegMode,
    pub dest_override: DestOverride,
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

/// Output modifier of every integer result, 16-bit and 32-bit (spec section 7.1).
const KEEP_LOW_BITS: u64 = 2;

impl VectorAlu {
    /// Register word (spec section 7.1): `[4:0]` source 1, `[9:5]` source 2, `[14:10]` destination,
    /// bit 15 = 0.
    pub const fn encode_reg_info(&self) -> u16 {
        (self.src1 as u16 & 0x1F)
            | ((self.src2 as u16 & 0x1F) << 5)
            | ((self.dst as u16 & 0x1F) << 10)
    }

    /// The body, or `None` for a combination that spec section 7.1 rules out: source bits 2 and 3
    /// together, bit 3 while widening, widening or the lookup unit in a 16-bit operation, and
    /// narrowing of anything but a 32-bit float result of a vector unit.
    pub fn try_encode_alu_word(&self) -> Option<[u8; 6]> {
        if !self.mod1.is_valid() || !self.mod2.is_valid() {
            return None;
        }
        if self.reg_mode == RegMode::Bits16 && (self.mod1.half || self.mod2.half || self.unit == AluUnit::Vlut) {
            return None;
        }
        if self.dest_override != DestOverride::None
            && (self.reg_mode != RegMode::Bits32 || self.op.is_integer_out() || self.unit == AluUnit::Vlut)
        {
            return None;
        }
        let mut word = 0u64;
        let s1 = (self.mod1.bits5() as u64) | ((self.swizzle1.0 as u64) << 5);
        let s2 = (self.mod2.bits5() as u64) | ((self.swizzle2.0 as u64) << 5);
        word |= self.op as u64;
        word |= (self.reg_mode as u64 & 3) << 8;
        word |= s1 << 10;
        word |= s2 << 23;
        word |= (self.dest_override as u64 & 3) << 36;
        let output_modifier = if self.op.is_integer_out() { KEEP_LOW_BITS } else { self.outmod as u64 };
        word |= output_modifier << 38;
        word |= (self.mask.0 as u64) << 40;
        let bytes = word.to_le_bytes();
        Some([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]])
    }

    /// Vector body (spec section 7.1), little-endian:
    /// - `[7:0]` operation, `[9:8]` lane width
    /// - `[22:10]` source 1, `[35:23]` source 2: five modifier bits, then the swizzle
    /// - `[37:36]` narrowing, `[39:38]` output modifier, `[47:40]` write mask
    pub fn encode_alu_word(&self) -> [u8; 6] {
        debug_assert!(self.mod1.is_valid() && self.mod2.is_valid());
        debug_assert!(self.reg_mode != RegMode::Bits16 || (!self.mod1.half && !self.mod2.half));
        self.try_encode_alu_word()
            .expect("invalid Midgard VectorAlu source modifiers, register mode or destination override")
    }

    pub fn decode(unit: AluUnit, reg_info: u16, word: [u8; 6]) -> Option<Self> {
        let mut padded = [0u8; 8];
        padded[..6].copy_from_slice(&word);
        let w = u64::from_le_bytes(padded);
        let op = AluOp::from_u8((w & 0xFF) as u8)?;
        let reg_mode = RegMode::from_u8(((w >> 8) & 3) as u8);
        let dest_override = DestOverride::from_u8(((w >> 36) & 3) as u8)?;
        let src1 = (reg_info & 0x1F) as u8;
        let src2 = ((reg_info >> 5) & 0x1F) as u8;
        let dst = ((reg_info >> 10) & 0x1F) as u8;
        let s1 = (w >> 10) & 0x1FFF;
        let s2 = (w >> 23) & 0x1FFF;
        let mod1 = SrcMod::from_bits5((s1 & 0x1F) as u8);
        let mod2 = SrcMod::from_bits5((s2 & 0x1F) as u8);
        if !mod1.is_valid() || !mod2.is_valid() {
            return None;
        }
        if reg_mode == RegMode::Bits16 && (mod1.half || mod2.half || unit == AluUnit::Vlut) {
            return None;
        }
        if dest_override != DestOverride::None
            && (reg_mode != RegMode::Bits32 || op.is_integer_out() || unit == AluUnit::Vlut)
        {
            return None;
        }
        let raw_outmod = ((w >> 38) & 3) as u8;
        let outmod = if op.is_integer_out() && raw_outmod == 2 {
            OutMod::None
        } else {
            OutMod::from_u8(raw_outmod)
        };
        Some(Self {
            unit,
            op,
            reg_mode,
            dest_override,
            src1,
            src2,
            dst,
            has_inline_const: src1 == reg::INLINE_CONST || src2 == reg::INLINE_CONST,
            mod1,
            swizzle1: Swizzle(((s1 >> 5) & 0xFF) as u8),
            mod2,
            swizzle2: Swizzle(((s2 >> 5) & 0xFF) as u8),
            outmod,
            mask: WriteMask(((w >> 40) & 0xFF) as u8),
        })
    }
}

/// Operation of the extended branch, bits `[2:0]` (spec section 7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BranchOp {
    /// Conditional or unconditional jump.
    Jump = 0x2,
    /// Discards the fragment.
    Discard = 0x4,
    /// Writes the color in `r0` to the tile buffer and ends the program.
    WriteOut = 0x7,
}

impl BranchOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v & 0x7 {
            2 | 1 => Some(Self::Jump),
            4 => Some(Self::Discard),
            7 => Some(Self::WriteOut),
            _ => None,
        }
    }
}

/// Branch condition, evaluated against `r31`.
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

    /// Condition field (spec section 7.4). `IfTrue` is `[PROVISIONAL]`: no recorded probe uses it.
    pub const fn to_cond16(self) -> u16 {
        match self {
            Self::Always => 0xFFFF,
            Self::IfTrue => 0xFFFE,
            Self::IfFalse => 0x0001,
        }
    }

    pub const fn from_cond16(v: u16) -> Option<Self> {
        match v {
            0xFFFF => Some(Self::Always),
            0xFFFE | 0xAAAA | 0x0002 => Some(Self::IfTrue),
            0x0001 | 0x5555 => Some(Self::IfFalse),
            _ => None,
        }
    }
}

/// 48-bit extended branch: jump, discard or color writeout (spec section 7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BranchExtended {
    pub op: BranchOp,
    pub cond: BranchCond,
    pub dest_tag: BundleTag,
    /// `Jump`: signed distance in 16-byte words from the end of this bundle.
    /// `Discard`: the constant [`Self::DISCARD_OFFSET`], not a displacement. `WriteOut`: back to
    /// the start of its own bundle ([`AluBundle::with_writeout`]).
    pub offset: i32,
}

impl BranchExtended {
    /// Constant in the offset field of every discard (spec section 7.4).
    pub const DISCARD_OFFSET: i32 = 2;

    /// Fragment kill when `cond` holds. It has no branch target: the destination tag is 0 and
    /// the offset field holds a constant that is part of the encoding.
    pub const fn discard(cond: BranchCond) -> Self {
        Self {
            op: BranchOp::Discard,
            cond,
            dest_tag: BundleTag::Invalid,
            offset: Self::DISCARD_OFFSET,
        }
    }

    /// Extended branch word (spec section 7.4):
    /// - `[2:0]` operation, `[6:3]` tag of the target bundle, `[8:7]` 0
    /// - `[31:9]` signed distance in 16-byte words
    /// - `[47:32]` condition
    pub fn encode(&self) -> [u8; 6] {
        let mut w = 0u64;
        w |= (self.op as u64) & 0x7;
        w |= ((self.dest_tag as u64) & 0xF) << 3;
        w |= ((self.offset as u32 & 0x007F_FFFF) as u64) << 9;
        w |= (self.cond.to_cond16() as u64) << 32;
        let b = w.to_le_bytes();
        [b[0], b[1], b[2], b[3], b[4], b[5]]
    }

    pub fn decode(word: [u8; 6]) -> Option<Self> {
        let mut padded = [0u8; 8];
        padded[..6].copy_from_slice(&word);
        let w = u64::from_le_bytes(padded);
        let op = BranchOp::from_u8((w & 0x7) as u8)?;
        let dest_tag = BundleTag::from_u8(((w >> 3) & 0xF) as u8)?;
        let raw_off = ((w >> 9) & 0x007F_FFFF) as i32;
        let offset = (raw_off << 9) >> 9;
        let cond = BranchCond::from_cond16(((w >> 32) & 0xFFFF) as u16)?;
        Some(Self { op, cond, dest_tag, offset })
    }
}

/// Control word bits that announce the units of an arithmetic bundle (spec section 7.1). The
/// scalar units and the short branch are listed for completeness and never emitted.
pub mod alu_ctrl {
    pub const VMUL: u32 = 1 << 17;
    pub const SADD: u32 = 1 << 19;
    pub const VADD: u32 = 1 << 21;
    pub const SMUL: u32 = 1 << 23;
    pub const VLUT: u32 = 1 << 25;
    pub const BRANCH_COMPACT: u32 = 1 << 26;
    pub const BRANCH_EXT: u32 = 1 << 27;
}

/// Arithmetic bundle of one to four 16-byte words (spec section 7.1).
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

    /// Ends a fragment program with the color in `src_reg`, moved to `r0` in the target's channel
    /// order (`Swizzle::BGRA` for a BGRA8888 target; spec section 7.4). `src_reg` must not be `r0`.
    pub fn writeout_from(src_reg: u8, swiz: Swizzle) -> Self {
        Self::writeout(src_reg, swiz, SrcMod::NONE)
    }

    /// Fragment writeout bundle widening `4×f16` from `src_reg`'s low (`upper_half = false`)
    /// or high (`upper_half = true`) 64-bit half into 32-bit `r0` (`mask = 0xBF`, `swiz`, e.g. `BGRA`).
    /// `src_reg` must not be `r0`.
    pub fn writeout_from_f16(src_reg: u8, upper_half: bool, swiz: Swizzle) -> Self {
        Self::writeout(src_reg, swiz, SrcMod::widen(false, false, upper_half))
    }

    /// The hardware executes the whole bundle again when the tile buffer stalls it, so its move
    /// must never read the `r0` it writes. An identity move from `r0` is refused as well: the HAL
    /// changes the swizzle of a finished shader to suit an RGBA target.
    fn writeout(src_reg: u8, swiz: Swizzle, widen: SrcMod) -> Self {
        assert_ne!(src_reg, 0, "a repeated writeout would read its own result");
        let mov = VectorAlu {
            unit: AluUnit::Vmul,
            op: AluOp::Fmov,
            reg_mode: RegMode::Bits32,
            dest_override: DestOverride::None,
            dst: 0,
            src1: reg::UNUSED,
            src2: src_reg,
            has_inline_const: false,
            mask: WriteMask(0xBF), // spec section 7.4: bit 6 is clear, reason unknown
            swizzle1: Swizzle::XYZW,
            swizzle2: swiz,
            mod1: SrcMod::NONE,
            mod2: widen,
            outmod: OutMod::None,
        };
        Self::single(mov, None).with_writeout()
    }

    /// Ends the shader by writing `r0` to color target 0. The branch leads back to this bundle:
    /// the hardware takes it to retry while the tile buffer is not ready
    /// (spec section 7.4).
    pub fn with_writeout(mut self) -> Self {
        let write = |dest_tag, offset| Some(BranchExtended { op: BranchOp::WriteOut, cond: BranchCond::Always, dest_tag, offset });
        self.branch = write(BundleTag::Invalid, 0);
        self.branch = write(self.tag(), -(self.quadwords() as i32));
        self
    }

    pub fn is_writeout(&self) -> bool {
        self.branch.is_some_and(|br| br.op == BranchOp::WriteOut)
    }

    /// Number of 128-bit quadwords required to encode this bundle.
    pub fn quadwords(&self) -> usize {
        let mut payload_bytes = 4usize; // 32-bit control word
        for slot in [self.vmul, self.vadd, self.vlut] {
            if slot.is_some() {
                payload_bytes += 2 + 6; // register word + body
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

    /// Packs the bundle in the order of spec section 7.1: control word, every register word, every
    /// body, the branch, zero padding, and the constant as the last word.
    pub fn encode(&self, next_tag: BundleTag) -> Vec<u8> {
        let qw = self.quadwords();
        let total = qw * 16;
        let mut out = vec![0u8; total];

        let this_tag = self.tag() as u32;
        let mut ctrl = (this_tag & 0xF) | (((next_tag as u32) & 0xF) << 4);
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

        out[0..4].copy_from_slice(&ctrl.to_le_bytes());
        let mut pos = 4usize;

        for slot in [self.vmul, self.vadd, self.vlut] {
            if let Some(alu) = slot {
                out[pos..pos + 2].copy_from_slice(&alu.encode_reg_info().to_le_bytes());
                pos += 2;
            }
        }
        for slot in [self.vmul, self.vadd, self.vlut] {
            if let Some(alu) = slot {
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
        let next_tag = BundleTag::from_u8(((ctrl >> 4) & 0xF) as u8)?;
        let mut pos = 4usize;

        let has_vmul = ctrl & alu_ctrl::VMUL != 0;
        let has_vadd = ctrl & alu_ctrl::VADD != 0;
        let has_vlut = ctrl & alu_ctrl::VLUT != 0;
        let mut ri_vmul = 0u16;
        let mut ri_vadd = 0u16;
        let mut ri_vlut = 0u16;
        if has_vmul {
            if pos + 2 > total { return None; }
            ri_vmul = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            pos += 2;
        }
        if has_vadd {
            if pos + 2 > total { return None; }
            ri_vadd = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            pos += 2;
        }
        if has_vlut {
            if pos + 2 > total { return None; }
            ri_vlut = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            pos += 2;
        }

        let mut read_body = |present: bool, unit: AluUnit, ri: u16| -> Option<Option<VectorAlu>> {
            if !present {
                return Some(None);
            }
            if pos + 6 > total {
                return None;
            }
            let mut w = [0u8; 6];
            w.copy_from_slice(&bytes[pos..pos + 6]);
            pos += 6;
            Some(Some(VectorAlu::decode(unit, ri, w)?))
        };

        let vmul = read_body(has_vmul, AluUnit::Vmul, ri_vmul)?;
        let vadd = read_body(has_vadd, AluUnit::Vadd, ri_vadd)?;
        let vlut = read_body(has_vlut, AluUnit::Vlut, ri_vlut)?;
        let branch = if ctrl & alu_ctrl::BRANCH_EXT != 0 {
            if pos + 6 > total {
                return None;
            }
            let mut w = [0u8; 6];
            w.copy_from_slice(&bytes[pos..pos + 6]);
            pos += 6;
            Some(BranchExtended::decode(w)?)
        } else {
            None
        };
        let uses_const = [vmul, vadd, vlut]
            .into_iter()
            .flatten()
            .any(|a| a.has_inline_const);
        let body_qw = pos.div_ceil(16).max(1);
        let inline_const = if uses_const || body_qw < tag.quadwords() {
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

/// Load/store operation codes (spec section 7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LdstOp {
    /// No-op that fills an unused half; an all-zero operation faults (`0x51`).
    Nop = 0x03,
    /// Load attribute, 32-bit lanes.
    LdAttr32 = 0x94,
    /// Load varying, 32-bit lanes.
    LdVary32 = 0x98,
    /// Load varying, 16-bit lanes.
    LdVary16 = 0x99,
    /// Load window position. `[PROVISIONAL]` and unused: see [`LdstWord::ld_frag_coord`].
    LdFragCoord = 0x9C,
    /// Load 16 bytes from a uniform buffer.
    LdUboInt4 = 0xB0,
    /// Store varying, 32-bit lanes. Slot 0 is the position, `1..` the generic varyings.
    StVary32 = 0xD4,
    /// Store varying, 16-bit lanes.
    StVary16 = 0xD5,
}

impl LdstOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x03 => Some(Self::Nop),
            0x94 => Some(Self::LdAttr32),
            0x98 => Some(Self::LdVary32),
            0x99 => Some(Self::LdVary16),
            0x9C => Some(Self::LdFragCoord),
            0xB0 => Some(Self::LdUboInt4),
            0xD4 => Some(Self::StVary32),
            0xD5 => Some(Self::StVary16),
            _ => None,
        }
    }
}

/// Interpolation of a varying load (spec section 7.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum VaryInterp {
    #[default]
    Perspective = 0,
    ScreenLinear = 1,
    Flat = 2,
}

impl VaryInterp {
    /// Bits `[50:42]` of a varying load.
    const fn load_bits(self) -> u64 {
        match self {
            Self::Perspective => 0x50,
            Self::Flat => 0x58,
            Self::ScreenLinear => 0x40,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v & 3 {
            1 => Self::ScreenLinear,
            2 => Self::Flat,
            _ => Self::Perspective,
        }
    }
}

/// One 60-bit load/store operation (spec section 7.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LdstWord {
    pub op: LdstOp,
    /// Target (load) or source (store) 128-bit register (`0..=31`, usually `r27` or `r0..r15`).
    pub reg: u8,
    /// One bit per 32-bit lane (bit 0 = x), in the 16-bit operations too.
    pub mask4: u8,
    pub swizzle: Swizzle,
    pub interp: VaryInterp,
    /// Attribute / varying slot index, or UBO index for `LdUboInt4`.
    pub index: u16,
    /// Byte offset into the uniform buffer (`LdUboInt4` only).
    pub offset: u16,
}

impl LdstWord {
    pub const fn nop() -> Self {
        Self {
            op: LdstOp::Nop,
            reg: 0,
            mask4: 0,
            swizzle: Swizzle(0),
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
        // A store names its source as 0 or 1, for `r26` or `r27`; keep the full register number.
        let norm_reg = if src_reg <= 1 { 26 + src_reg } else { src_reg };
        Self {
            op: LdstOp::StVary32,
            reg: norm_reg,
            mask4,
            swizzle: Swizzle::XYZW,
            interp: VaryInterp::Perspective,
            index: vary_index,
            offset: 0,
        }
    }

    pub const fn st_vary_16(src_reg: u8, vary_index: u16, mask4: u8) -> Self {
        let norm_reg = if src_reg <= 1 { 26 + src_reg } else { src_reg };
        Self {
            op: LdstOp::StVary16,
            reg: norm_reg,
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

    /// Load & interpolate 4×`f16` (64-bit) varying into `dst_reg.lo` (`mask4 = 0x3`) or `dst_reg.hi`
    /// (`mask4 = 0xC`) using 32-bit word swizzle `0x44 = lanes(0, 1, 0, 1)`.
    pub const fn ld_vary_16(dst_reg: u8, vary_index: u16, mask4: u8, interp: VaryInterp) -> Self {
        Self {
            op: LdstOp::LdVary16,
            reg: dst_reg,
            mask4,
            swizzle: Swizzle::lanes(0, 1, 0, 1),
            interp,
            index: vary_index,
            offset: 0,
        }
    }

    pub const fn ld_frag_coord(dst_reg: u8, mask4: u8) -> Self {
        // Window position is varying slot 0, linear in screen space (spec section 7.3).
        Self {
            op: LdstOp::LdVary32,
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

    /// Operation word (spec section 7.3): `[7:0]` operation, `[12:8]` register, `[16:13]` mask,
    /// `[24:17]` swizzle, then per kind of access:
    /// - attributes and varyings: `[29:27]` and `[37:35]` = 7 (no register), `[32:31]` table,
    ///   `[50:42]` interpolation of a varying load, `[58:51]` slot;
    /// - uniform buffers: `[32:25]` buffer index, `[37:35]` = 7, `[59:44]` byte offset.
    pub const fn encode_u60(&self) -> u64 {
        /// Table field of the varying operations; attributes use table 0.
        const VARYING_TABLE: u64 = 2 << 31;
        const NO_REG_LOW: u64 = 7 << 27;
        const NO_REG_HIGH: u64 = 7 << 35;

        let reg = match self.op {
            // An otherwise zero word: a zero operation code would fault.
            LdstOp::Nop => return LdstOp::Nop as u64,
            LdstOp::StVary32 | LdstOp::StVary16 => self.reg & 1,
            _ => self.reg & 0x1F,
        };
        let common = self.op as u64
            | (reg as u64) << 8
            | ((self.mask4 & 0xF) as u64) << 13
            | (self.swizzle.0 as u64) << 17
            | NO_REG_HIGH;
        let index = (self.index & 0xFF) as u64;
        let slot = NO_REG_LOW | index << 51;
        match self.op {
            LdstOp::LdUboInt4 => common | index << 25 | (self.offset as u64) << 44,
            LdstOp::LdVary32 | LdstOp::LdVary16 => common | slot | VARYING_TABLE | self.interp.load_bits() << 42,
            LdstOp::StVary32 | LdstOp::StVary16 => common | slot | VARYING_TABLE,
            LdstOp::Nop | LdstOp::LdAttr32 | LdstOp::LdFragCoord => common | slot,
        }
    }

    pub fn decode_u60(w: u64) -> Option<Self> {
        let op = LdstOp::from_u8((w & 0xFF) as u8)?;
        if op == LdstOp::Nop {
            return Some(Self::nop());
        }
        let interp = match op {
            LdstOp::LdVary32 | LdstOp::LdVary16 => {
                let bits = (w >> 42) & 0x1FF;
                if bits & 0x08 != 0 {
                    VaryInterp::Flat
                } else if bits & 0x10 != 0 {
                    VaryInterp::Perspective
                } else {
                    VaryInterp::ScreenLinear
                }
            }
            LdstOp::LdAttr32 | LdstOp::LdUboInt4 => VaryInterp::Flat,
            LdstOp::LdFragCoord => VaryInterp::ScreenLinear,
            _ => VaryInterp::Perspective,
        };
        let (index, offset) = if op == LdstOp::LdUboInt4 {
            (((w >> 25) & 0xFF) as u16, ((w >> 44) & 0xFFFF) as u16)
        } else {
            (((w >> 51) & 0xFF) as u16, 0)
        };
        let reg = match op {
            LdstOp::StVary32 | LdstOp::StVary16 => 26 + (((w >> 8) & 1) as u8),
            _ => ((w >> 8) & 0x1F) as u8,
        };
        Some(Self {
            op,
            reg,
            mask4: ((w >> 13) & 0x0F) as u8,
            swizzle: Swizzle(((w >> 17) & 0xFF) as u8),
            interp,
            index,
            offset,
        })
    }
}

/// Load/store bundle: one word holding two operations (spec section 7.3).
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

    /// `[3:0]` tag, `[7:4]` next tag, `[67:8]` first operation, `[127:68]` second operation.
    pub fn encode(&self, next_tag: BundleTag) -> [u8; 16] {
        let w0 = self.op0.encode_u60();
        let w1 = self.op1.encode_u60();
        let raw: u128 = (BundleTag::LoadStore4 as u128)
            | (((next_tag as u128) & 0xF) << 4)
            | ((w0 as u128) << 8)
            | ((w1 as u128) << 68);
        raw.to_le_bytes()
    }

    pub fn decode(bytes: &[u8; 16]) -> Option<(Self, BundleTag)> {
        let raw = u128::from_le_bytes(*bytes);
        let next_tag = BundleTag::from_u8(((raw >> 4) & 0xF) as u8)?;
        let mask60 = (1u64 << 60) - 1;
        let w0 = ((raw >> 8) as u64) & mask60;
        let w1 = ((raw >> 68) as u64) & mask60;
        Some((Self { op0: LdstWord::decode_u60(w0)?, op1: LdstWord::decode_u60(w1)? }, next_tag))
    }
}

/// Bits `[15:8]` of a texture bundle: operation in the low four, mode in the high four (spec
/// section 7.5). The spec marks `0x12`, `0x14` and `0x51` `[PROVISIONAL]` with unknown operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TexOp {
    /// Sample, color mode. Reads the only level of a single-level texture in either stage.
    Sample2dImplicit = 0x11,
    /// Operation 2, sample with gradient. `[PROVISIONAL]`, never emitted.
    Sample2dLod = 0x12,
    /// Operation 4, fetch texel. `[PROVISIONAL]`: despite the name this is not a gradient sample.
    Sample2dGrad = 0x14,
    /// Sample, depth compare mode. `[PROVISIONAL]`.
    Sample2dShadow = 0x51,
    /// Derivative along x.
    Dfdx = 0x0D,
    /// Derivative along y.
    Dfdy = 0x1D,
}

impl TexOp {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x11 => Some(Self::Sample2dImplicit),
            0x12 => Some(Self::Sample2dLod),
            0x14 => Some(Self::Sample2dGrad),
            0x51 => Some(Self::Sample2dShadow),
            0x0D => Some(Self::Dfdx),
            0x1D => Some(Self::Dfdy),
            _ => None,
        }
    }
}

/// Texture bundle: one word holding a sample or a derivative (spec section 7.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TexBundle {
    pub op: TexOp,
    pub vertex_stage: bool,
    pub texture_idx: u16,
    pub sampler_idx: u16,
    /// Input coordinate register (`r28` or `r29`).
    pub in_reg: u8,
    /// Output texel register (`r28` or `r29`).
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

    /// Texture bundle (spec section 7.5), 32-bit coordinates and 32-bit float results:
    /// - `[3:0]` tag, `[7:4]` next tag, `[15:8]` [`TexOp`]
    /// - `[17:16]` = 3 no partial execution, `[19:18]` = 2 for 2D
    /// - `[24]` = 1 32-bit coordinate, `[25]` its register, `[34:27]` its swizzle
    /// - `[37]` = 1 32-bit result, `[39:38]` = 1 float result, `[40]` its register
    /// - `[45:42]` result mask, `[55:48]` result swizzle
    /// - `[111:96]` sampler index, `[127:112]` texture index
    pub fn encode(&self, next_tag: BundleTag) -> [u8; 16] {
        const FIXED: u128 = 3 << 16 | 2 << 18 | 1 << 24 | 1 << 37 | 1 << 38;
        // Both register fields choose between `r28` (0) and `r29` (1).
        let io_reg = |r: u8| u128::from(r.saturating_sub(reg::TEX_IO_0) & 1);
        let word = FIXED
            | self.tag() as u128
            | (next_tag as u128) << 4
            | (self.op as u128) << 8
            | io_reg(self.in_reg) << 25
            | u128::from(self.in_swizzle.0) << 27
            | io_reg(self.out_reg) << 40
            | u128::from(self.out_mask4 & 0xF) << 42
            | u128::from(self.out_swizzle.0) << 48
            | u128::from(self.sampler_idx) << 96
            | u128::from(self.texture_idx) << 112;
        word.to_le_bytes()
    }

    pub fn decode(tag: BundleTag, bytes: &[u8; 16]) -> Option<(Self, BundleTag)> {
        let vertex_stage = match tag {
            BundleTag::Texture4 | BundleTag::Texture4Barrier => false,
            BundleTag::Texture4Vtx => true,
            _ => return None,
        };
        let raw = u128::from_le_bytes(*bytes);
        let next_tag = BundleTag::from_u8(((raw >> 4) & 0xF) as u8)?;
        let op = TexOp::from_u8(((raw >> 8) & 0xFF) as u8)?;
        Some((
            Self {
                op,
                vertex_stage,
                in_reg: reg::TEX_IO_0 + (((raw >> 25) & 1) as u8),
                in_swizzle: Swizzle(((raw >> 27) & 0xFF) as u8),
                out_reg: reg::TEX_IO_0 + (((raw >> 40) & 1) as u8),
                out_mask4: ((raw >> 42) & 0xF) as u8,
                out_swizzle: Swizzle(((raw >> 48) & 0xFF) as u8),
                sampler_idx: ((raw >> 96) & 0xFFFF) as u16,
                texture_idx: ((raw >> 112) & 0xFFFF) as u16,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn src_mod_bits5_matches_t860_silicon_wire_layout() {
        for (modifier, bits) in [
            (SrcMod::ABS, 0x01),
            (SrcMod::NEG, 0x02),
            (SrcMod { rep_low: true, ..SrcMod::NONE }, 0x04),
            (SrcMod { rep_high: true, ..SrcMod::NONE }, 0x08),
            (SrcMod::widen(false, false, false), 0x10),
            (SrcMod::widen(false, false, true), 0x14),
            (SrcMod::widen(true, true, true), 0x17),
        ] {
            assert_eq!(modifier.bits5(), bits);
            assert_eq!(SrcMod::from_bits5(bits), modifier);
            assert!(modifier.is_valid());
        }
        assert!(!SrcMod::from_bits5(0x0C).is_valid(), "both replication bits set");
        assert!(!SrcMod::from_bits5(0x18).is_valid(), "rep_high set while widening");
    }

    #[test]
    fn writeout_from_f16_emits_t860_half_and_upper_bits() {
        for (upper, bits) in [(false, 0b10000), (true, 0b10100)] {
            let mov = AluBundle::writeout_from_f16(3, upper, Swizzle::BGRA).vmul.unwrap();
            assert_eq!(mov.mod2.bits5(), bits);
            let mut word = [0; 8];
            word[..6].copy_from_slice(&mov.encode_alu_word());
            assert_eq!((u64::from_le_bytes(word) >> 23) & 0x1F, u64::from(bits));
        }
    }

    #[test]
    fn writeout_branches_back_to_its_own_bundle() {
        for write in [
            AluBundle::empty().with_writeout(),
            AluBundle::writeout_from(3, Swizzle::BGRA),
            AluBundle::writeout_from_f16(3, true, Swizzle::BGRA),
        ] {
            let branch = write.branch.unwrap();
            assert_eq!((branch.op, branch.cond), (BranchOp::WriteOut, BranchCond::Always));
            assert_eq!((branch.dest_tag, branch.offset), (write.tag(), -(write.quadwords() as i32)));
            assert_eq!(BranchExtended::decode(branch.encode()), Some(branch));
        }
        // op 7, tag 0xD, offset -2, always.
        let word = AluBundle::writeout_from(3, Swizzle::BGRA).branch.unwrap().encode();
        assert_eq!(word, [0x6F, 0xFC, 0xFF, 0xFF, 0xFF, 0xFF]);
    }

    /// Check values of spec section 7.6, and words built by hand from the tables of 7.3 and 7.5.
    #[test]
    fn encoders_match_the_spec_reference_words() {
        let le = |b: [u8; 6]| b.iter().rev().fold(0u64, |w, &b| w << 8 | u64::from(b));
        assert_eq!(le(BranchExtended::discard(BranchCond::Always).encode()), 0xFFFF_0000_0404);
        let jump = BranchExtended { op: BranchOp::Jump, cond: BranchCond::IfFalse, dest_tag: BundleTag::Alu4, offset: 1 };
        assert_eq!(le(jump.encode()), 0x0001_0000_0242);
        let mov = AluBundle::writeout_from(3, Swizzle::BGRA).vmul.unwrap();
        assert_eq!(mov.encode_reg_info(), 0x0078);
        assert_eq!(le(mov.encode_alu_word()), 0xBF2C_6072_0230);

        let no_regs = 7u64 << 27 | 7 << 35;
        let slot2 = |op: u64, reg: u64, mask: u64| op | reg << 8 | mask << 13 | 0xE4 << 17 | no_regs | 2 << 51;
        let varying = 2u64 << 31;
        assert_eq!(LdstWord::nop().encode_u60(), 0x03);
        assert_eq!(LdstWord::ld_attr(4, 2, 0xF).encode_u60(), slot2(0x94, 4, 0xF));
        assert_eq!(LdstWord::st_vary(reg::LDST_DATA, 2, 0xF).encode_u60(), slot2(0xD4, 1, 0xF) | varying);
        for (interp, bits) in [(VaryInterp::Perspective, 0x50), (VaryInterp::Flat, 0x58), (VaryInterp::ScreenLinear, 0x40)] {
            assert_eq!(LdstWord::ld_vary(4, 2, 0x7, interp).encode_u60(), slot2(0x98, 4, 0x7) | varying | bits << 42);
        }
        let ubo = 0xB0u64 | 5 << 8 | 0xF << 13 | 0xE4 << 17 | 1 << 25 | 7 << 35 | 0x120 << 44;
        assert_eq!(LdstWord::ld_ubo(5, 1, 0x120).encode_u60(), ubo);

        let sample = TexBundle {
            op: TexOp::Sample2dImplicit,
            vertex_stage: false,
            texture_idx: 2,
            sampler_idx: 1,
            in_reg: reg::TEX_IO_0,
            out_reg: reg::TEX_IO_1,
            in_swizzle: Swizzle::XYZW,
            out_swizzle: Swizzle::XYZW,
            out_mask4: 0xF,
        };
        let word = 0x3u128 | 0xD << 4 | 0x11 << 8 | 3 << 16 | 2 << 18 | 1 << 24 | 0xE4 << 27
            | 1 << 37 | 1 << 38 | 1 << 40 | 0xF << 42 | 0xE4 << 48 | 1 << 96 | 2 << 112;
        assert_eq!(sample.encode(BundleTag::Alu8Writeout), word.to_le_bytes());
    }

    #[test]
    fn writeout_refuses_to_read_r0() {
        assert!(std::panic::catch_unwind(|| AluBundle::writeout_from(0, Swizzle::BGRA)).is_err());
        assert!(std::panic::catch_unwind(|| AluBundle::writeout_from_f16(0, false, Swizzle::XYZW)).is_err());
    }
}
