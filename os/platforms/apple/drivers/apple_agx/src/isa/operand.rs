//! AGX2/AGX3B ALU operand fields: 8-bit minifloat immediate, `AluDst`, and `AluSrc`.
//!
//! Bitfields match Mesa `src/asahi/isa/AGX2.xml` and `src/asahi/compiler/agx_pack.c`
//! (`SPDX-License-Identifier: MIT`). Register indices for `rN` and `uN` are expressed in
//! 16-bit half-register units inside the hardware encoding (`r0` = `0`, `r0h` = `1`, `r1` = `2`).
#![forbid(unsafe_code)]

use super::{check_reg, HalfReg, IsaError, Reg};

/// Highest GPR index (`r0..r127`).
pub const MAX_GPR: u8 = 127;
/// Highest 16-bit uniform half index (`u0l..u255h`, 9-bit field `0..=511`).
pub const MAX_UNIFORM_HALF: u16 = 0x1ff;
/// Highest 32-bit uniform register pair index (`u0..u255`).
pub const MAX_UNIFORM_PAIR: u8 = 255;

/// Decodes the 8-bit minifloat immediate: sign `[7]`, exponent `[6:4]`, fraction `[3:0]`;
/// exponent `0` is `fraction / 64`, otherwise `(16 + fraction) * 2^(exponent - 7)`.
pub fn decode_float_immediate(value: u8) -> f32 {
    let exponent = (value >> 4) & 0x7;
    let fraction = f32::from(value & 0xf);
    let mag = if exponent == 0 {
        fraction / 64.0
    } else {
        (16.0 + fraction) / f32::from(1u8 << (7 - exponent))
    };
    if value & 0x80 != 0 {
        -mag
    } else {
        mag
    }
}

/// Encodes `val` as an exact 8-bit minifloat (`-0.0` and `0.0` are distinct), or `None`.
pub fn encode_float_immediate(val: f32) -> Option<u8> {
    (0..=u8::MAX).find(|&v| decode_float_immediate(v).to_bits() == val.to_bits())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluWidth {
    Bits16,
    Bits32,
    Bits64,
}

impl AluWidth {
    pub const fn bits(self) -> u8 {
        match self {
            Self::Bits16 => 16,
            Self::Bits32 => 32,
            Self::Bits64 => 64,
        }
    }
}

/// Source register-cache hint (`AGX2.xml` `enum hint`: `1` = none, `2` = `$cache`, `3` = `^discard`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RegCacheHint {
    None = 0b01,
    Cache = 0b10,
    Discard = 0b11,
}

/// Destination register of an ALU op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluReg {
    Gpr16(HalfReg),
    Gpr32(Reg),
    /// Aligned 64-bit pair `rN:rN+1`; `N` must be even.
    Gpr64(Reg),
}

impl AluReg {
    /// Half-register index (`0..=255`) and width.
    pub fn half_index_and_width(&self) -> Result<(u8, AluWidth), IsaError> {
        match *self {
            Self::Gpr16(half) => {
                check_reg(half.index, MAX_GPR)?;
                Ok(((half.index << 1) | u8::from(half.high), AluWidth::Bits16))
            }
            Self::Gpr32(Reg(reg)) => {
                check_reg(reg, MAX_GPR)?;
                Ok((reg << 1, AluWidth::Bits32))
            }
            Self::Gpr64(Reg(reg)) => {
                check_pair(reg)?;
                Ok((reg << 1, AluWidth::Bits64))
            }
        }
    }
}

/// `dalu` / `dalu64` ALU destination (`agx_pack_alu_dst`, 10-bit packed value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AluDst {
    pub reg: AluReg,
    pub cache: bool,
}

impl AluDst {
    pub const fn gpr32(reg: u8) -> Self {
        Self { reg: AluReg::Gpr32(Reg(reg)), cache: false }
    }

    pub const fn gpr16(index: u8, high: bool) -> Self {
        Self { reg: AluReg::Gpr16(HalfReg { index, high }), cache: false }
    }

    pub const fn gpr64(reg: u8) -> Self {
        Self { reg: AluReg::Gpr64(Reg(reg)), cache: false }
    }

    /// Packs into the 10-bit `agx_pack_alu_dst` layout (`low 8 bits` at `[14:7]`, `high 2 bits` in `extend[13:12]`).
    pub fn pack_dalu(&self, max_size: u8) -> Result<u16, IsaError> {
        check_slot_size(max_size)?;
        let (half_reg, width) = self.reg.half_index_and_width()?;
        check_width(width, max_size)?;
        let size32 = u16::from(width != AluWidth::Bits16);
        let size64 = u16::from(width == AluWidth::Bits64);
        Ok(u16::from(self.cache)
            | (size32 << 1)
            | (size64 << 2)
            | (u16::from(half_reg) << 2))
    }

    /// Returns `(value_6bit_or_half, flags_2bit)` for legacy `dalu` tests.
    pub fn encode(&self, max_size: u8) -> Result<(u8, u8), IsaError> {
        let packed = self.pack_dalu(max_size)?;
        Ok(((packed >> 2) as u8, (packed & 0b11) as u8))
    }

    pub fn decode_dalu(packed: u16, max_size: u8) -> Result<Self, IsaError> {
        check_slot_size(max_size)?;
        let cache = (packed & 1) != 0;
        let size32 = (packed & 2) != 0;
        let size64 = size32 && (packed & 4) != 0 && max_size >= 64;
        let half_reg = ((packed >> 2) & 0xff) as u8;
        let reg = if size64 {
            let r = (half_reg >> 1) & !1;
            check_pair(r)?;
            AluReg::Gpr64(Reg(r))
        } else if size32 && max_size >= 32 {
            AluReg::Gpr32(Reg(half_reg >> 1))
        } else {
            AluReg::Gpr16(HalfReg { index: half_reg >> 1, high: (half_reg & 1) != 0 })
        };
        Ok(Self { reg, cache })
    }
}

/// `alu` / `add` / `mul` / `float` source operand (`agx_pack_alu_src`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluSrc {
    /// 8-bit raw immediate (or minifloat byte in `float`/`half` slots).
    Imm(u8),
    /// 16-bit uniform half (`u0l..u255h`, index `0..=511`).
    Uniform16(u16),
    /// 32-bit uniform `u0..u255`.
    Uniform32(u8),
    /// General-purpose register (`r0..r127` / `r0l..r127h` / `dr0..dr126`).
    Gpr { reg: u8, width: AluWidth, high_half: bool, cache_hint: RegCacheHint },
}

impl AluSrc {
    pub const fn gpr32(reg: u8) -> Self {
        Self::Gpr { reg, width: AluWidth::Bits32, high_half: false, cache_hint: RegCacheHint::None }
    }

    pub const fn gpr32_discard(reg: u8) -> Self {
        Self::Gpr { reg, width: AluWidth::Bits32, high_half: false, cache_hint: RegCacheHint::Discard }
    }

    pub const fn gpr16(reg: u8, high_half: bool) -> Self {
        Self::Gpr { reg, width: AluWidth::Bits16, high_half, cache_hint: RegCacheHint::None }
    }

    pub const fn gpr64(reg: u8) -> Self {
        Self::Gpr { reg, width: AluWidth::Bits64, high_half: false, cache_hint: RegCacheHint::None }
    }

    /// Packs into the 12-bit `agx_pack_alu_src` layout: `bits[9:0]` in instruction body,
    /// `bits[11:10]` in the 2-bit extension slot.
    pub fn pack_alu_src(&self, max_size: u8) -> Result<u16, IsaError> {
        check_slot_size(max_size)?;
        match *self {
            Self::Imm(v) => Ok((u16::from(v) & 0x3f) | ((u16::from(v) >> 6) << 10)),
            Self::Uniform16(half) => {
                if half > MAX_UNIFORM_HALF {
                    return Err(IsaError::FieldOverflow { field: "ALUSrc.uniform", value: u64::from(half) });
                }
                Ok((half & 0x3f)
                    | (((half >> 8) & 1) << 6)
                    | (1 << 8)
                    | (((half >> 6) & 0x3) << 10))
            }
            Self::Uniform32(reg) => {
                check_width(AluWidth::Bits32, max_size)?;
                let half = u16::from(reg) << 1;
                Ok((half & 0x3f)
                    | (((half >> 8) & 1) << 6)
                    | (1 << 7)
                    | (1 << 8)
                    | (((half >> 6) & 0x3) << 10))
            }
            Self::Gpr { reg, width, high_half, cache_hint } => {
                check_reg(reg, MAX_GPR)?;
                if high_half && width != AluWidth::Bits16 {
                    return Err(IsaError::FieldOverflow { field: "ALUSrc.high_half", value: 1 });
                }
                let half = match width {
                    AluWidth::Bits64 => {
                        check_width(AluWidth::Bits64, max_size)?;
                        check_pair(reg)?;
                        reg << 1
                    }
                    AluWidth::Bits32 => {
                        check_width(AluWidth::Bits32, max_size)?;
                        reg << 1
                    }
                    AluWidth::Bits16 => (reg << 1) | u8::from(high_half),
                };
                let size_flag = match width {
                    AluWidth::Bits16 => 0u16,
                    AluWidth::Bits32 => 2u16,
                    AluWidth::Bits64 => 3u16,
                };
                Ok(u16::from(half & 0x3f)
                    | (u16::from(cache_hint as u8) << 6)
                    | (size_flag << 8)
                    | (u16::from(half >> 6) << 10))
            }
        }
    }

    pub fn decode_alu_src(packed: u16, max_size: u8) -> Result<Self, IsaError> {
        check_slot_size(max_size)?;
        let low = packed & 0x3f;
        let hi = (packed >> 10) & 0x3;
        let val = (low | (hi << 6)) as u8;
        let flags = ((packed >> 6) & 0xf) as u8;
        match (flags >> 2, flags & 0b11) {
            (0b00, 0b00) => Ok(Self::Imm(val)),
            (0b01, f) => {
                let ureg = u16::from(val) | (u16::from(f & 1) << 8);
                if (f & 0b10) != 0 && max_size >= 32 {
                    Ok(Self::Uniform32((ureg >> 1) as u8))
                } else {
                    Ok(Self::Uniform16(ureg))
                }
            }
            (0b00 | 0b10 | 0b11, hint_bits) => {
                let cache_hint = match hint_bits {
                    0b01 => RegCacheHint::None,
                    0b10 => RegCacheHint::Cache,
                    0b11 => RegCacheHint::Discard,
                    _ => return Err(IsaError::InvalidOperandFlags(flags)),
                };
                let size_flag = (flags >> 2) & 0b11;
                let (width, high_half) = match size_flag {
                    0b11 if max_size >= 64 => {
                        check_pair(val >> 1)?;
                        (AluWidth::Bits64, false)
                    }
                    0b10 if max_size >= 32 => (AluWidth::Bits32, false),
                    0b00 | 0b10 => (AluWidth::Bits16, (val & 1) != 0),
                    _ => return Err(IsaError::InvalidOperandFlags(flags)),
                };
                Ok(Self::Gpr { reg: val >> 1, width, high_half, cache_hint })
            }
            _ => Err(IsaError::InvalidOperandFlags(flags)),
        }
    }
}

/// Floating-point source operand (`AluSrc` + `.abs` / `.neg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatSrc {
    pub src: AluSrc,
    pub abs: bool,
    pub neg: bool,
}

impl FloatSrc {
    pub const fn new(src: AluSrc) -> Self {
        Self { src, abs: false, neg: false }
    }

    pub const fn gpr32(reg: u8) -> Self {
        Self::new(AluSrc::gpr32(reg))
    }

    pub const fn imm(minifloat: u8) -> Self {
        Self::new(AluSrc::Imm(minifloat))
    }

    pub fn pack(&self, is_f16: bool) -> Result<(u16, u16), IsaError> {
        let s = self.src.pack_alu_src(if is_f16 { 16 } else { 32 })?;
        let fmod = u16::from(self.abs) | (u16::from(self.neg) << 1);
        let fmod_off = if is_f16 { 9 } else { 10 };
        let short = (s & 0x3ff) | (fmod << fmod_off);
        let extend = s >> 10;
        Ok((short, extend))
    }
}

pub(crate) const fn check_slot_size(max_size: u8) -> Result<(), IsaError> {
    match max_size {
        16 | 32 | 64 => Ok(()),
        _ => Err(IsaError::InvalidSlotSize(max_size)),
    }
}

pub(crate) const fn check_width(width: AluWidth, max_size: u8) -> Result<(), IsaError> {
    if width.bits() > max_size {
        Err(IsaError::OperandWidth { width: width.bits(), max_size })
    } else {
        Ok(())
    }
}

pub(crate) const fn check_pair(reg: u8) -> Result<(), IsaError> {
    if reg > MAX_GPR {
        Err(IsaError::RegisterOutOfRange { reg, max: MAX_GPR })
    } else if reg & 1 != 0 {
        Err(IsaError::MisalignedPair(reg))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minifloat_immediate_decodes_and_roundtrips() {
        let cases = [
            (0x00, 0.0),
            (0x01, 1.0 / 64.0),
            (0x0f, 15.0 / 64.0),
            (0x10, 0.25),
            (0x20, 0.5),
            (0x24, 0.625),
            (0x30, 1.0),
            (0x3f, 1.9375),
            (0x70, 16.0),
            (0x7f, 31.0),
            (0xb0, -1.0),
            (0xff, -31.0),
        ];
        for (byte, expected) in cases {
            assert_eq!(decode_float_immediate(byte), expected, "byte {byte:#04x}");
        }
        assert_eq!(decode_float_immediate(0x80).to_bits(), (-0.0f32).to_bits());
        for byte in 0..=u8::MAX {
            assert_eq!(encode_float_immediate(decode_float_immediate(byte)), Some(byte));
        }
        assert_eq!(encode_float_immediate(0.1), None);
        assert_eq!(encode_float_immediate(32.0), None);
        assert_eq!(encode_float_immediate(f32::NAN), None);
    }

    #[test]
    fn dalu_and_alu_src_match_agx_pack() {
        // `r3l` -> D = 6 << 2 = 24 (`encode` => (6, 0))
        assert_eq!(AluDst::gpr16(3, false).encode(32), Ok((6, 0)));
        // `$r1` -> D = 1 | 2 | (2 << 2) = 11 (`encode` => (2, 0b11))
        let cached_r1 = AluDst { reg: AluReg::Gpr32(Reg(1)), cache: true };
        assert_eq!(cached_r1.encode(32), Ok((2, 0b11)));
        // `dr2` (`r2_r3`) -> half = 4, D = 2 | 4 | (4 << 2) = 22
        let pair = AluDst::gpr64(2);
        assert_eq!(pair.pack_dalu(64), Ok(22));
        for (dst, max_size) in [
            (AluDst::gpr16(0, true), 64),
            (AluDst::gpr16(127, true), 16),
            (AluDst::gpr16(3, false), 32),
            (cached_r1, 32),
            (pair, 64),
        ] {
            let packed = dst.pack_dalu(max_size).unwrap();
            assert_eq!(AluDst::decode_dalu(packed, max_size), Ok(dst));
        }

        // `r5.discard` -> half=10, hint=3, size=2 => 10 | (3<<6) | (2<<8) = 0x2ca
        assert_eq!(AluSrc::gpr32_discard(5).pack_alu_src(32), Ok(0x2ca));
        // `r10` (`None`) -> half=20, hint=1, size=2 => 20 | (1<<6) | (2<<8) = 0x254
        assert_eq!(AluSrc::gpr32(10).pack_alu_src(32), Ok(0x254));
        // `u64` -> half=128 (0x80) => (0x80 & 0x3f)=0 | (1<<7) | (1<<8) | ((2)<<10) = 0x980
        assert_eq!(AluSrc::Uniform32(64).pack_alu_src(32), Ok(0x980));
        for (src, max_size) in [
            (AluSrc::Imm(0xf2), 32),
            (AluSrc::Uniform16(0x1ff), 32),
            (AluSrc::Uniform32(100), 32),
            (AluSrc::gpr32_discard(5), 32),
            (AluSrc::gpr64(4), 64),
            (AluSrc::gpr16(7, true), 16),
        ] {
            let packed = src.pack_alu_src(max_size).unwrap();
            assert_eq!(AluSrc::decode_alu_src(packed, max_size), Ok(src));
        }
    }
}
