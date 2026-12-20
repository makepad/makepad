//! Structured AGX2/AGX3B instruction encoders matching `AGX2.xml` and `agx_pack.c`
//! (`SPDX-License-Identifier: MIT`).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use super::{
    AluDst, AluReg, AluSrc, AluWidth, ChannelMask, FloatSrc, IsaError, Reg, UniformReg,
};
use crate::desc::TextureDimension;

pub const FADD_OPCODE: u8 = 0x2a;
pub const FMUL_OPCODE: u8 = 0x1a;
pub const HADD_OPCODE: u8 = 0x26;
pub const HMUL_OPCODE: u8 = 0x16;
pub const FFMA_OPCODE: u8 = 0x3a;
pub const HFMA_OPCODE: u8 = 0x36;
pub const IADD_OPCODE: u8 = 0x0e;
pub const IMAD_OPCODE: u8 = 0x1e;
pub const SHIFT_BITFIELD_OPCODE: u8 = 0x2e;
pub const BITOP_OPCODE: u8 = 0x7e;
pub const CONVERT_OPCODE: u8 = 0x3e;
pub const EXEC_MASK_OPCODE: u8 = 0x52;
pub const FCMP_EXEC_OPCODE: u8 = 0x42;

const LONG_BIT: u64 = 1 << 15;

/// `AGX2.xml` `enum format` (`4`-bit memory/tilebuffer data format).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AgxDataFormat {
    I8 = 0,
    I16 = 1,
    I32 = 2,
    F16 = 3,
    U8Norm = 4,
    S8Norm = 5,
    U16Norm = 6,
    S16Norm = 7,
    Rgb10A2 = 8,
    Srgba8 = 10,
    Rg11B10F = 12,
    Rgb9E5 = 13,
}

/// `AGX2.xml` `enum icond` (4-bit integer condition code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IntegerCond {
    Ieq = 0,
    Ult = 1,
    Ugt = 2,
    Seq = 4,
    Slt = 5,
    Sgt = 6,
    Ine = 8,
    Ugte = 9,
    Ulte = 10,
    Nseq = 12,
    Sgte = 13,
    Slte = 14,
}

/// `AGX2.xml` `enum fcond` (4-bit float condition code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FloatCond {
    Feq = 0,
    Flt = 1,
    Fgt = 2,
    Fltn = 3,
    Fgte = 5,
    Flte = 6,
    Fgtn = 7,
    Fneq = 8,
    Fnlt = 9,
    Fngt = 10,
    Fnltn = 11,
    Fngte = 13,
    Fnlte = 14,
    Fngtn = 15,
}

/// `AGX2.xml` `enum interpolation` (`2`-bit iterator mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IterInterpolation {
    Center = 0,
    Sample = 1,
    Centroid = 2,
    SampleRegister = 3,
}

/// `AGX2.xml` `enum round` (`2`-bit float conversion rounding mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RoundMode {
    Rtz = 0,
    Rte = 1,
}

/// `AGX2.xml` `enum lod_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LodMode {
    AutoLod = 0,
    AutoLodBias = 1,
    LodMin = 2,
    LodGrad = 4,
    AutoLodBiasMin = 9,
    LodGradMin = 12,
}

/// 2-source float binary op (`fadd`, `fmul`, `hadd`, `hmul`, length `4`/`6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FloatBinaryOp {
    pub is_mul: bool,
    pub is_f16: bool,
    pub dst: AluDst,
    pub saturate: bool,
    pub src1: FloatSrc,
    pub src2: FloatSrc,
}

impl FloatBinaryOp {
    pub const fn fadd(dst: AluDst, src1: FloatSrc, src2: FloatSrc) -> Self {
        Self { is_mul: false, is_f16: false, dst, saturate: false, src1, src2 }
    }

    pub const fn fmul(dst: AluDst, src1: FloatSrc, src2: FloatSrc) -> Self {
        Self { is_mul: true, is_f16: false, dst, saturate: false, src1, src2 }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        let opcode = match (self.is_mul, self.is_f16) {
            (false, false) => FADD_OPCODE,
            (true, false) => FMUL_OPCODE,
            (false, true) => HADD_OPCODE,
            (true, true) => HMUL_OPCODE,
        };
        let d = self.dst.pack_dalu(if self.is_f16 { 16 } else { 32 })?;
        let (s1, e1) = self.src1.pack(self.is_f16)?;
        let (s2, e2) = self.src2.pack(self.is_f16)?;
        let extend = ((d >> 8) << 12) | (e1 << 10) | (e2 << 8);
        let mut raw = u64::from(opcode)
            | (u64::from(self.saturate) << 6)
            | (u64::from(d & 0xff) << 7)
            | (u64::from(s1) << 16)
            | (u64::from(s2) << 28);
        let len = if extend != 0 || (raw >> 32) != 0 {
            raw |= LONG_BIT | (u64::from(extend) << 32);
            6
        } else {
            4
        };
        out.extend_from_slice(&raw.to_le_bytes()[..len]);
        Ok(())
    }
}

/// 3-source float fused multiply-add (`ffma` `0x3a` or `hfma` `0x36`, length `6`/`8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ffma32 {
    pub is_f16: bool,
    pub dst: AluDst,
    pub saturate: bool,
    pub src1: FloatSrc,
    pub src2: FloatSrc,
    pub src3: FloatSrc,
}

impl Ffma32 {
    pub const fn new(dst: AluDst, src1: FloatSrc, src2: FloatSrc, src3: FloatSrc) -> Self {
        Self { is_f16: false, dst, saturate: false, src1, src2, src3 }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        let opcode = if self.is_f16 { HFMA_OPCODE } else { FFMA_OPCODE };
        let d = self.dst.pack_dalu(if self.is_f16 { 16 } else { 32 })?;
        let (s1, e1) = self.src1.pack(self.is_f16)?;
        let (s2, e2) = self.src2.pack(self.is_f16)?;
        let (s3, e3) = self.src3.pack(self.is_f16)?;
        let extend = ((d >> 8) << 12) | (e1 << 10) | (e2 << 8) | (e3 << 6);
        let mut raw = u64::from(opcode)
            | (u64::from(self.saturate) << 6)
            | (u64::from(d & 0xff) << 7)
            | (u64::from(s1) << 16)
            | (u64::from(s2) << 28)
            | (u64::from(s3) << 40);
        let len = if extend != 0 || (raw >> 48) != 0 {
            raw |= LONG_BIT | (u64::from(extend) << 48);
            8
        } else {
            6
        };
        out.extend_from_slice(&raw.to_le_bytes()[..len]);
        Ok(())
    }
}

/// Integer add/subtract (`iadd` / `isub`, opcode `0x0e`, 8 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IaddOp {
    pub dst: AluDst,
    pub src1: AluSrc,
    pub src2: AluSrc,
    pub src1_sx: bool,
    pub src2_sx: bool,
    pub negate_src2: bool,
    pub shift: u8,
    pub saturate: bool,
}

impl IaddOp {
    pub const fn add(dst: AluDst, src1: AluSrc, src2: AluSrc) -> Self {
        Self {
            dst,
            src1,
            src2,
            src1_sx: false,
            src2_sx: false,
            negate_src2: false,
            shift: 0,
            saturate: false,
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.shift > 4 {
            return Err(IsaError::FieldOverflow { field: "iadd.shift", value: u64::from(self.shift) });
        }
        let d = self.dst.pack_dalu(64)?;
        let s1 = self.src1.pack_alu_src(64)?;
        let s2 = self.src2.pack_alu_src(64)?;
        let s1_short = (s1 & 0x3ff) | (u16::from(self.src1_sx) << 10);
        let s2_short = (s2 & 0x3ff) | (u16::from(self.src2_sx) << 10);
        let extend = ((d >> 8) << 12) | ((s1 >> 10) << 10) | ((s2 >> 10) << 8);
        let raw = u64::from(IADD_OPCODE)
            | (u64::from(self.saturate) << 6)
            | (u64::from(d & 0xff) << 7)
            | (u64::from(s1_short) << 16)
            | (u64::from(self.negate_src2) << 27)
            | (u64::from(s2_short) << 28)
            | (u64::from(self.shift & 1) << 39)
            | (u64::from(extend) << 32)
            | (u64::from(self.shift >> 1) << 52);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// Integer multiply-add (`imad` / `imsub` / `imul`, opcode `0x1e`, 8 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImadOp {
    pub dst: AluDst,
    pub src1: AluSrc,
    pub src2: AluSrc,
    pub src3: AluSrc,
    pub src1_sx: bool,
    pub src2_sx: bool,
    pub src3_sx: bool,
    pub negate_src3: bool,
    pub shift: u8,
    pub saturate: bool,
}

impl ImadOp {
    pub const fn new(dst: AluDst, src1: AluSrc, src2: AluSrc, src3: AluSrc) -> Self {
        Self {
            dst,
            src1,
            src2,
            src3,
            src1_sx: false,
            src2_sx: false,
            src3_sx: false,
            negate_src3: false,
            shift: 0,
            saturate: false,
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.shift > 4 {
            return Err(IsaError::FieldOverflow { field: "imad.shift", value: u64::from(self.shift) });
        }
        let d = self.dst.pack_dalu(64)?;
        let s1 = self.src1.pack_alu_src(32)?;
        let s2 = self.src2.pack_alu_src(32)?;
        let s3 = self.src3.pack_alu_src(64)?;
        let s1_short = (s1 & 0x3ff) | (u16::from(self.src1_sx) << 10);
        let s2_short = (s2 & 0x3ff) | (u16::from(self.src2_sx) << 10);
        let s3_short = (s3 & 0x3ff) | (u16::from(self.src3_sx) << 10);
        let extend = ((d >> 8) << 12) | ((s1 >> 10) << 10) | ((s2 >> 10) << 8) | ((s3 >> 10) << 6);
        let raw = u64::from(IMAD_OPCODE)
            | (u64::from(self.saturate) << 6)
            | (u64::from(d & 0xff) << 7)
            | (u64::from(s1_short) << 16)
            | (u64::from(self.negate_src3) << 27)
            | (u64::from(s2_short) << 28)
            | (u64::from(self.shift & 1) << 39)
            | (u64::from(s3_short) << 40)
            | (u64::from(self.shift >> 1) << 52)
            | (u64::from(extend) << 48);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// Bitwise LUT / `mov` (`bitop`, opcode `0x7e`, 6 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitopOp {
    pub dst: AluDst,
    pub src1: AluSrc,
    pub src2: AluSrc,
    /// 4-bit boolean truth table (`mov` = `0b1010`, `and` = `0b1000`, `xor` = `0b0110`, `or` = `0b1110`).
    pub truth_table: u8,
}

impl BitopOp {
    pub const fn mov(dst: AluDst, src: AluSrc) -> Self {
        Self { dst, src1: src, src2: AluSrc::Imm(0), truth_table: 0b1010 }
    }

    pub const fn and(dst: AluDst, src1: AluSrc, src2: AluSrc) -> Self {
        Self { dst, src1, src2, truth_table: 0b1000 }
    }

    pub const fn or(dst: AluDst, src1: AluSrc, src2: AluSrc) -> Self {
        Self { dst, src1, src2, truth_table: 0b1110 }
    }

    pub const fn xor(dst: AluDst, src1: AluSrc, src2: AluSrc) -> Self {
        Self { dst, src1, src2, truth_table: 0b0110 }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.truth_table > 0xf {
            return Err(IsaError::FieldOverflow {
                field: "bitop.truth_table",
                value: u64::from(self.truth_table),
            });
        }
        let d = self.dst.pack_dalu(32)?;
        let s1 = self.src1.pack_alu_src(32)?;
        let s2 = self.src2.pack_alu_src(32)?;
        let extend = ((d >> 8) << 12) | ((s1 >> 10) << 10) | ((s2 >> 10) << 8);
        let raw = u64::from(BITOP_OPCODE)
            | (u64::from(d & 0xff) << 7)
            | (u64::from(s1 & 0x3ff) << 16)
            | (u64::from(self.truth_table & 0x3) << 26)
            | (u64::from(s2 & 0x3ff) << 28)
            | (u64::from(self.truth_table >> 2) << 38)
            | (u64::from(extend) << 32);
        out.extend_from_slice(&raw.to_le_bytes()[..6]);
        Ok(())
    }
}

/// Shift/bitfield operation (`shl`, `shr`, `bfi`, `bfeil`, `extr`, `asr`, opcode `0x2e`, 8 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShiftBitfieldKind {
    Shl,
    Shr,
    Bfi,
    Bfeil,
    Extr,
    Asr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShiftBitfieldOp {
    pub kind: ShiftBitfieldKind,
    pub dst: AluDst,
    pub src1: AluSrc,
    pub src2: AluSrc,
    pub src3: AluSrc,
    pub bitmask: u8,
}

impl ShiftBitfieldOp {
    pub const fn shl(dst: AluDst, value: AluSrc, shift: AluSrc) -> Self {
        Self { kind: ShiftBitfieldKind::Shl, dst, src1: AluSrc::Imm(0), src2: value, src3: shift, bitmask: 0 }
    }

    pub const fn shr(dst: AluDst, value: AluSrc, shift: AluSrc) -> Self {
        Self { kind: ShiftBitfieldKind::Shr, dst, src1: AluSrc::Imm(0), src2: value, src3: shift, bitmask: 0 }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.bitmask > 0x1f {
            return Err(IsaError::FieldOverflow {
                field: "shift.bitmask",
                value: u64::from(self.bitmask),
            });
        }
        let d = self.dst.pack_dalu(32)?;
        let s1 = self.src1.pack_alu_src(32)?;
        let s2 = self.src2.pack_alu_src(32)?;
        let s3 = self.src3.pack_alu_src(32)?;
        let extend = ((d >> 8) << 12) | ((s1 >> 10) << 10) | ((s2 >> 10) << 8) | ((s3 >> 10) << 6);
        let (l_bit, op_bits) = match self.kind {
            ShiftBitfieldKind::Shl | ShiftBitfieldKind::Bfi => (0u64, 0u64),
            ShiftBitfieldKind::Shr | ShiftBitfieldKind::Bfeil => (1u64, 0u64),
            ShiftBitfieldKind::Extr => (0u64, 1u64),
            ShiftBitfieldKind::Asr => (1u64, 1u64),
        };
        let raw = u64::from(SHIFT_BITFIELD_OPCODE)
            | (u64::from(d & 0xff) << 7)
            | (l_bit << 15)
            | (u64::from(s1 & 0x3ff) << 16)
            | (op_bits << 26)
            | (u64::from(s2 & 0x3ff) << 28)
            | (u64::from(self.bitmask & 0x3) << 38)
            | (u64::from(s3 & 0x3ff) << 40)
            | (u64::from((self.bitmask >> 2) & 0x3) << 50)
            | (u64::from((self.bitmask >> 4) & 0x1) << 63)
            | (u64::from(extend) << 48);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// Scalar integer <-> float conversion (`convert`, opcode `0x3e | L`, 6 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ConvertMode {
    U8ToF = 0b000000,
    S8ToF = 0b000001,
    FToU16 = 0b000100,
    FToS16 = 0b000101,
    U16ToF = 0b000110,
    S16ToF = 0b000111,
    FToU32 = 0b001000,
    FToS32 = 0b001001,
    U32ToF = 0b001010,
    S32ToF = 0b001011,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConvertOp {
    pub dst: AluDst,
    pub src: AluSrc,
    pub mode: ConvertMode,
    pub round: RoundMode,
}

impl ConvertOp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        let d = self.dst.pack_dalu(32)?;
        let s = self.src.pack_alu_src(32)?;
        let extend = ((d >> 8) << 12) | ((s >> 10) << 8);
        let raw = u64::from(CONVERT_OPCODE)
            | LONG_BIT
            | (u64::from(d & 0xff) << 7)
            | (u64::from(self.mode as u8) << 16)
            | (u64::from(self.round as u8) << 26)
            | (u64::from(s & 0x3ff) << 28)
            | (u64::from(extend) << 32);
        out.extend_from_slice(&raw.to_le_bytes()[..6]);
        Ok(())
    }
}

/// 64-bit base pointer for `device_load` / `device_store` (`membase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemBase {
    Gpr64(Reg),
    Uniform64(UniformReg),
}

/// Offset index for `device_load` / `device_store` (`memindex`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemIndex {
    Gpr32(Reg),
    Imm16(u16),
}

/// `device_load` (`0x05`) / `device_store` (`0x45`), 8 bytes (`AGX2.xml` & `agx_pack.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceMemOp {
    pub is_store: bool,
    pub reg: AluReg,
    pub base: MemBase,
    pub index: MemIndex,
    pub format: AgxDataFormat,
    pub mask: ChannelMask,
    pub shift: u8,
    pub coherent: bool,
    pub scoreboard: u8,
}

impl DeviceMemOp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.shift > 3 {
            return Err(IsaError::FieldOverflow { field: "device_mem.shift", value: u64::from(self.shift) });
        }
        if self.scoreboard > 1 {
            return Err(IsaError::WaitSlotOutOfRange(self.scoreboard));
        }
        let (r, width) = self.reg.half_index_and_width()?;
        let rt = u64::from(width != AluWidth::Bits16);
        let (a, at) = match self.base {
            MemBase::Gpr64(Reg(reg)) => {
                super::operand::check_pair(reg)?;
                (u64::from(reg << 1), 0u64)
            }
            MemBase::Uniform64(UniformReg(u)) => {
                if u > 127 || (u & 1) != 0 {
                    return Err(IsaError::UniformOutOfRange { reg: u, max: 127 });
                }
                (u64::from(u << 1), 1u64)
            }
        };
        let (o, ot, abs_zx) = match self.index {
            MemIndex::Gpr32(Reg(reg)) => {
                super::check_reg(reg, 127)?;
                (u64::from(reg << 1), 0u64, 1u64) // unsigned zero-extend by default
            }
            MemIndex::Imm16(imm) => (u64::from(imm), 1u64, 1u64),
        };
        let opc = if self.is_store { 0x45u64 } else { 0x05u64 };
        let fmt = self.format as u64;
        let u4 = if self.coherent { 7u64 } else { 4u64 };
        let raw = opc
            | ((fmt & 0x7) << 7)
            | (u64::from(r & 0x3f) << 10)
            | ((a & 0xf) << 16)
            | ((o & 0xf) << 20)
            | (ot << 24)
            | (abs_zx << 25)
            | (1 << 26)
            | (at << 27)
            | (u64::from(self.scoreboard) << 30)
            | (((o >> 4) & 0xf) << 32)
            | (((a >> 4) & 0xf) << 36)
            | (u64::from(r >> 6) << 40)
            | (u64::from(self.shift) << 42)
            | (u4 << 44)
            | (1 << 47) // L = 1 (8 bytes)
            | ((fmt >> 3) << 48)
            | (rt << 49)
            | ((self.mask as u64) << 52)
            | ((o >> 8) << 56);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// `ld_tile` (`0x49`) / `st_tile` (`0x09`), 8 bytes (`AGX2.xml` & `agx_pack.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileMemOp {
    pub is_load: bool,
    pub reg: AluReg,
    pub sample_mask: u8,
    pub format: AgxDataFormat,
    pub mask: ChannelMask,
    pub pixel_offset: u16,
    pub explicit_coords: Option<Reg>,
}

impl TileMemOp {
    pub const fn store_rgba(reg: Reg, format: AgxDataFormat) -> Self {
        Self {
            is_load: false,
            reg: AluReg::Gpr32(reg),
            sample_mask: 0xff,
            format,
            mask: ChannelMask::Xyzw,
            pixel_offset: 0,
            explicit_coords: None,
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.pixel_offset >= 0x200 {
            return Err(IsaError::FieldOverflow {
                field: "tile_mem.pixel_offset",
                value: u64::from(self.pixel_offset),
            });
        }
        let (r, width) = self.reg.half_index_and_width()?;
        let size32 = u64::from(width != AluWidth::Bits16);
        let (c, has_coords) = match self.explicit_coords {
            Some(Reg(coord)) => {
                super::check_reg(coord, 127)?;
                (u64::from(coord << 1), 1u64)
            }
            None => (0u64, 0u64),
        };
        let opc = if self.is_load { 0x49u64 } else { 0x09u64 };
        let s = u64::from(self.sample_mask);
        let po = u64::from(self.pixel_offset);
        let raw = opc
            | (size32 << 8)
            | (u64::from(r & 0x3f) << 9)
            | ((c & 0x3f) << 16)
            | (u64::from(self.format as u8) << 24)
            | ((po & 0x7f) << 28)
            | ((u64::from(self.is_load) | has_coords) << 35)
            | ((self.mask as u64) << 36)
            | ((po >> 7) << 40)
            | ((s & 0x3f) << 42)
            | (has_coords << 55)
            | ((s >> 6) << 56)
            | ((c >> 6) << 58)
            | (u64::from(r >> 6) << 60);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// `imgwblk` (`block_image_store`, opcode `0xb1`, 10 bytes): writes a tilebuffer block to a `PBE`
/// descriptor in end-of-tile (`eot`) shaders (`AGX2.xml` & `agx_pack.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockImageStoreOp {
    /// 32-bit GPR holding the byte offset within the tilebuffer (`R`, `bits[14:9, 57:56]`).
    pub offset_reg: Reg,
    /// Texture state slot (`tsN`) holding the `PBE` descriptor.
    pub tex_slot: u8,
    pub format: AgxDataFormat,
    pub dim: TextureDimension,
    /// 16-bit or 32-bit register holding coordinates / layer (`C`, `bits[21:16, 59:58]`).
    pub coord_reg: AluReg,
    pub explicit_coords: bool,
}

impl BlockImageStoreOp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        super::check_reg(self.offset_reg.0, 127)?;
        let (c_half, c_width) = self.coord_reg.half_index_and_width()?;
        if c_width == AluWidth::Bits64 {
            return Err(IsaError::OperandWidth { width: 64, max_size: 32 });
        }
        let r = u32::from(self.offset_reg.0 << 1);
        let c = u32::from(c_half);
        let t = u32::from(self.tex_slot);
        let f = self.format as u32;
        let dim = self.dim as u32;
        let word0: u32 = 0xb1
            | (1 << 15)
            | ((f & 1) << 8)
            | ((r & 0x3f) << 9)
            | ((c & 0x3f) << 16)
            | (u32::from(self.explicit_coords) << 23)
            | (1u32 << 31);
        let word1: u32 = (t & 0x3f)
            | ((dim & 0x7) << 8)
            | (9 << 11)
            | (((dim >> 3) & 1) << 23)
            | ((r >> 6) << 24)
            | ((c >> 6) << 26);
        let word2: u16 = ((f >> 1) as u16) | (1 << 3) | (((t >> 6) as u16) << 14);
        out.extend_from_slice(&word0.to_le_bytes());
        out.extend_from_slice(&word1.to_le_bytes());
        out.extend_from_slice(&word2.to_le_bytes());
        Ok(())
    }
}

/// `iter` (`0x21`) / `iterproj` (`0x61`) / `ldcf` (`0xa1`), 8 bytes (`AGX2.xml` & `agx_pack.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IterOp {
    pub dst: AluReg,
    /// Number of 32-bit/16-bit components (`1..=4`).
    pub components: u8,
    pub cf_slot: u8,
    /// When `Some(cf_w)`, emits `iterproj` dividing by `cf_w` (typically `0` for `1/W`).
    pub perspective_w_cf: Option<u8>,
    pub interpolation: IterInterpolation,
    pub sample_reg: Option<u8>,
}

impl IterOp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if !(1..=4).contains(&self.components) {
            return Err(IsaError::FieldOverflow {
                field: "iter.components",
                value: u64::from(self.components),
            });
        }
        let (r, width) = self.dst.half_index_and_width()?;
        if width == AluWidth::Bits64 {
            return Err(IsaError::OperandWidth { width: 64, max_size: 32 });
        }
        let size32 = u64::from(width == AluWidth::Bits32);
        let d = size32 | (u64::from(r) << 1);
        let perspective = self.perspective_w_cf.is_some();
        let cf_j = u64::from(self.perspective_w_cf.unwrap_or(0));
        let cf_i = u64::from(self.cf_slot);
        let channels = u64::from(self.components & 0x3);
        let (interp, sample_val) = match (self.interpolation, self.sample_reg) {
            (IterInterpolation::Sample, Some(s)) => (IterInterpolation::SampleRegister as u64, u64::from(s)),
            (other, _) => (other as u64, 0),
        };
        let raw = 0x21u64
            | (u64::from(perspective) << 6)
            | ((d & 0x7f) << 8)
            | (1 << 15)
            | ((cf_i & 0x3f) << 16)
            | ((cf_j & 0x3f) << 24)
            | (channels << 30)
            | (sample_val << 32)
            | (interp << 48)
            | ((d >> 7) << 56)
            | ((cf_i >> 6) << 58)
            | ((cf_j >> 6) << 60);
        out.extend_from_slice(&raw.to_le_bytes());
        Ok(())
    }
}

/// `st_vary` (`0x11`, 4 bytes): writes one 32-bit register to UVS varying slot `uvs_index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StVaryOp {
    pub value: Reg,
    pub uvs_index: u8,
    pub last: bool,
}

impl StVaryOp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        super::check_reg(self.value.0, 127)?;
        let val = u32::from(self.value.0 << 1);
        let idx = u32::from(self.uvs_index);
        let word: u32 = 0x11
            | (u32::from(self.last) << 7)
            | ((val & 0x3f) << 9)
            | ((idx & 0x3f) << 16)
            | (1 << 23) // immediate UVS slot index
            | ((val >> 6) << 24)
            | ((idx >> 6) << 26)
            | (0x8 << 28);
        out.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }
}

/// `smpf` (`0x31`) / `smpi` (`0x71`), 8 or 12 bytes (`AGX2.xml` & `agx_pack.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureSampleOp {
    pub int_coords: bool,
    pub dst: AluReg,
    pub coord_reg: AluReg,
    pub coord_discard: bool,
    pub tex_slot: u8,
    pub samp_slot: u8,
    pub dim: TextureDimension,
    pub mask: ChannelMask,
    pub lod_mode: LodMode,
    pub scoreboard: u8,
}

impl TextureSampleOp {
    pub fn sample_2d(dst: Reg, coord_reg: Reg, tex_slot: u8, samp_slot: u8) -> Self {
        Self {
            int_coords: false,
            dst: AluReg::Gpr32(dst),
            coord_reg: AluReg::Gpr32(coord_reg),
            coord_discard: false,
            tex_slot,
            samp_slot,
            dim: TextureDimension::Dim2d,
            mask: ChannelMask::Xyzw,
            lod_mode: LodMode::AutoLod,
            scoreboard: 0,
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.scoreboard > 1 {
            return Err(IsaError::WaitSlotOutOfRange(self.scoreboard));
        }
        let (r, r_width) = self.dst.half_index_and_width()?;
        if r_width == AluWidth::Bits64 {
            return Err(IsaError::OperandWidth { width: 64, max_size: 32 });
        }
        let (c, c_width) = self.coord_reg.half_index_and_width()?;
        if c_width == AluWidth::Bits64 {
            return Err(IsaError::OperandWidth { width: 64, max_size: 32 });
        }
        let rt = u64::from(r_width == AluWidth::Bits32);
        let cs = u64::from(c_width == AluWidth::Bits16);
        let t = u64::from(self.tex_slot);
        let s = u64::from(self.samp_slot);
        let dim = self.dim as u64;
        let extend: u32 = (((dim as u32) >> 3) << 7)
            | ((u32::from(r) >> 6) << 8)
            | ((u32::from(c) >> 6) << 10)
            | (((t >> 6) as u32) << 14)
            | (((s >> 6) as u32) << 28);
        let long = extend != 0;
        let raw = 0x31u64
            | (u64::from(self.int_coords) << 6)
            | (rt << 8)
            | (u64::from(r & 0x3f) << 9)
            | (u64::from(long) << 15)
            | (u64::from(c & 0x3f) << 16)
            | (u64::from(self.coord_discard) << 22)
            | ((t & 0x3f) << 32)
            | ((dim & 0x7) << 40)
            | (0xc << 43)
            | (cs << 47)
            | ((self.mask as u64) << 48)
            | ((self.lod_mode as u64) << 52)
            | ((s & 0x3f) << 56)
            | (u64::from(self.scoreboard) << 63);
        out.extend_from_slice(&raw.to_le_bytes());
        if long {
            out.extend_from_slice(&extend.to_le_bytes());
        }
        Ok(())
    }
}

/// `pop_exec` (`0x52 | (0b11 << 9)`, 6 bytes, `AGX2.xml` line 1135).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PopExec {
    pub nest: u8,
    pub cache: bool,
}

const POP_EXEC_FIXED: u16 = (EXEC_MASK_OPCODE as u16) | (0b11 << 9);
const POP_EXEC_FIELDS: u16 = (1 << 7) | (0b11 << 11);

impl PopExec {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.nest > 3 {
            return Err(IsaError::FieldOverflow { field: "pop_exec.nest", value: u64::from(self.nest) });
        }
        let header = POP_EXEC_FIXED | (u16::from(self.cache) << 7) | (u16::from(self.nest) << 11);
        out.extend_from_slice(&header.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, IsaError> {
        let word = read_le(bytes, 6)?;
        let header = word as u16;
        if (header & !POP_EXEC_FIELDS) != POP_EXEC_FIXED || (word >> 16) != 0 {
            return Err(IsaError::InvalidEncoding { op: "pop_exec", header });
        }
        Ok(Self { nest: ((header >> 11) & 0x3) as u8, cache: (header & (1 << 7)) != 0 })
    }
}

/// `if_icmp` / `else_icmp` / `while_icmp` (`0x52`, 6 bytes, `AGX2.xml` line 1143).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IfIcmp {
    pub cond: IntegerCond,
    pub nest: u8,
    pub cache: bool,
    pub src1: AluSrc,
    pub src2: AluSrc,
}

impl IfIcmp {
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        if self.nest > 3 {
            return Err(IsaError::FieldOverflow { field: "if_icmp.nest", value: u64::from(self.nest) });
        }
        let s1 = self.src1.pack_alu_src(32)?;
        let s2 = self.src2.pack_alu_src(32)?;
        let cc = self.cond as u8;
        let extend = ((s1 >> 10) << 10) | ((s2 >> 10) << 8);
        let raw = u64::from(EXEC_MASK_OPCODE)
            | (u64::from(self.cache) << 7)
            | (u64::from((cc >> 3) & 1) << 8)
            | (u64::from(self.nest) << 11)
            | (u64::from(cc & 0x7) << 13)
            | (u64::from(s1 & 0x3ff) << 16)
            | (u64::from(s2 & 0x3ff) << 28)
            | (u64::from(extend) << 32);
        out.extend_from_slice(&raw.to_le_bytes()[..6]);
        Ok(())
    }
}

/// Execution-mask branch (`jmp_any` `0xc000`, `jmp_none` `0xc020`, `call` `0xc010`, 6 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JmpExecCondition {
    Any,
    Call,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JmpExec {
    pub condition: JmpExecCondition,
    /// Signed 32-bit byte offset relative to the start of this jump instruction.
    pub byte_offset: i32,
}

impl JmpExec {
    pub const fn opcode_word(&self) -> u16 {
        match self.condition {
            JmpExecCondition::Any => 0xc000,
            JmpExecCondition::Call => 0xc010,
            JmpExecCondition::None => 0xc020,
        }
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), IsaError> {
        out.extend_from_slice(&self.opcode_word().to_le_bytes());
        out.extend_from_slice(&self.byte_offset.to_le_bytes());
        Ok(())
    }
}

fn read_le(bytes: &[u8], len: usize) -> Result<u64, IsaError> {
    let Some(src) = bytes.get(..len) else {
        return Err(IsaError::Truncated { needed: len, got: bytes.len() });
    };
    Ok(src.iter().rev().fold(0, |acc, &byte| (acc << 8) | u64::from(byte)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(f: impl FnOnce(&mut Vec<u8>) -> Result<(), IsaError>) -> Vec<u8> {
        let mut v = Vec::new();
        f(&mut v).unwrap();
        v
    }

    #[test]
    fn cases_txt_vectors_match_byte_for_byte() {
        // `fadd r0, r10.neg, r11` -> 2a 81 54 6a 25 00
        let fadd = FloatBinaryOp::fadd(
            AluDst::gpr32(0),
            FloatSrc { src: AluSrc::gpr32(10), abs: false, neg: true },
            FloatSrc::gpr32(11),
        );
        assert_eq!(enc(|o| fadd.encode_into(o)), [0x2a, 0x81, 0x54, 0x6a, 0x25, 0x00]);

        // `fmul $r0, ^r0, 0.5` -> 9a 81 c0 02 02 00
        let fmul = FloatBinaryOp::fmul(
            AluDst { reg: AluReg::Gpr32(Reg(0)), cache: true },
            FloatSrc::new(AluSrc::gpr32_discard(0)),
            FloatSrc::imm(0x20),
        );
        assert_eq!(enc(|o| fmul.encode_into(o)), [0x9a, 0x81, 0xc0, 0x02, 0x02, 0x00]);

        // `ffma r0, u9h, r0, r10` -> 3a 81 13 01 24 54 02 00
        let ffma = Ffma32::new(
            AluDst::gpr32(0),
            FloatSrc::new(AluSrc::Uniform16(19)),
            FloatSrc::gpr32(0),
            FloatSrc::gpr32(10),
        );
        assert_eq!(enc(|o| ffma.encode_into(o)), [0x3a, 0x81, 0x13, 0x01, 0x24, 0x54, 0x02, 0x00]);

        // `iadd r0, r5.sx, r5.sx, lsl 1` -> 0e 01 4a a6 e4 00 00 00
        let iadd = IaddOp {
            dst: AluDst::gpr32(0),
            src1: AluSrc::gpr32(5),
            src2: AluSrc::gpr32(5),
            src1_sx: true,
            src2_sx: true,
            negate_src2: false,
            shift: 1,
            saturate: false,
        };
        assert_eq!(enc(|o| iadd.encode_into(o)), [0x0e, 0x01, 0x4a, 0xa6, 0xe4, 0x00, 0x00, 0x00]);

        // `imadd r3, r1.sx, r1.sx, r3.sx` -> 1e 0d 42 26 64 46 06 00
        let imadd = ImadOp {
            dst: AluDst::gpr32(3),
            src1: AluSrc::gpr32(1),
            src2: AluSrc::gpr32(1),
            src3: AluSrc::gpr32(3),
            src1_sx: true,
            src2_sx: true,
            src3_sx: true,
            negate_src3: false,
            shift: 0,
            saturate: false,
        };
        assert_eq!(enc(|o| imadd.encode_into(o)), [0x1e, 0x0d, 0x42, 0x26, 0x64, 0x46, 0x06, 0x00]);

        // `mov r0, u8` (`bitop`) -> 7e 01 90 09 80 00
        let mov = BitopOp::mov(AluDst::gpr32(0), AluSrc::Uniform32(8));
        assert_eq!(enc(|o| mov.encode_into(o)), [0x7e, 0x01, 0x90, 0x09, 0x80, 0x00]);

        // `store r8_r9_r10_r11, du0, r4, lsl 2, i32, xyzw, a` -> 45 41 80 0e 00 c8 f2 00
        let store = DeviceMemOp {
            is_store: true,
            reg: AluReg::Gpr32(Reg(8)),
            base: MemBase::Uniform64(UniformReg(0)),
            index: MemIndex::Gpr32(Reg(4)),
            format: AgxDataFormat::I32,
            mask: ChannelMask::Xyzw,
            shift: 2,
            coherent: false,
            scoreboard: 0,
        };
        assert_eq!(enc(|o| store.encode_into(o)), [0x45, 0x41, 0x80, 0x0e, 0x00, 0xc8, 0xf2, 0x00]);

        // `st_tile r0_r1_r2_r3, 0, 255, 0, u8norm, xyzw` -> 09 01 00 04 f0 fc 00 03
        let st_tile = TileMemOp::store_rgba(Reg(0), AgxDataFormat::U8Norm);
        assert_eq!(enc(|o| st_tile.encode_into(o)), [0x09, 0x01, 0x00, 0x04, 0xf0, 0xfc, 0x00, 0x03]);

        // `imgwblk r0l, ts0, r0, 0, 2d, u8norm` -> b1 80 00 80 00 4a 00 00 0a 00
        let imgwblk = BlockImageStoreOp {
            offset_reg: Reg(0),
            tex_slot: 0,
            format: AgxDataFormat::U8Norm,
            dim: TextureDimension::Dim2d,
            coord_reg: AluReg::Gpr32(Reg(0)),
            explicit_coords: false,
        };
        assert_eq!(enc(|o| imgwblk.encode_into(o)), [0xb1, 0x80, 0x00, 0x80, 0x00, 0x4a, 0x00, 0x00, 0x0a, 0x00]);
        // `imgwblk r1l, ts2, r2, 0, explicit_coords, 2d, u8norm` -> b1 84 84 80 02 4a 00 00 0a 00
        let imgwblk_explicit = BlockImageStoreOp {
            offset_reg: Reg(1),
            tex_slot: 2,
            format: AgxDataFormat::U8Norm,
            dim: TextureDimension::Dim2d,
            coord_reg: AluReg::Gpr32(Reg(2)),
            explicit_coords: true,
        };
        assert_eq!(enc(|o| imgwblk_explicit.encode_into(o)), [0xb1, 0x84, 0x84, 0x80, 0x02, 0x4a, 0x00, 0x00, 0x0a, 0x00]);

        // `iter r6, cf1` -> 21 99 01 40 00 00 00 00
        let iter = IterOp {
            dst: AluReg::Gpr32(Reg(6)),
            components: 1,
            cf_slot: 1,
            perspective_w_cf: None,
            interpolation: IterInterpolation::Center,
            sample_reg: None,
        };
        assert_eq!(enc(|o| iter.encode_into(o)), [0x21, 0x99, 0x01, 0x40, 0x00, 0x00, 0x00, 0x00]);

        // `st_var r0, 8, last` -> 91 00 88 80
        let st_var = StVaryOp { value: Reg(0), uvs_index: 8, last: true };
        assert_eq!(enc(|o| st_var.encode_into(o)), [0x91, 0x00, 0x88, 0x80]);

        // `pop_exec 1` -> 52 0e 00 00 00 00
        let pop = PopExec { nest: 1, cache: false };
        assert_eq!(enc(|o| pop.encode_into(o)), [0x52, 0x0e, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(PopExec::decode(&[0x52, 0x0e, 0x00, 0x00, 0x00, 0x00]), Ok(pop));

        // `if r6, r4, 1, ult` -> 52 28 4c 82 24 00
        let if_op = IfIcmp {
            cond: IntegerCond::Ult,
            nest: 1,
            cache: false,
            src1: AluSrc::gpr32(6),
            src2: AluSrc::gpr32(4),
        };
        assert_eq!(enc(|o| if_op.encode_into(o)), [0x52, 0x28, 0x4c, 0x82, 0x24, 0x00]);

        // `jmp_none 284` -> 20 c0 1c 01 00 00
        let jmp = JmpExec { condition: JmpExecCondition::None, byte_offset: 284 };
        assert_eq!(enc(|o| jmp.encode_into(o)), [0x20, 0xc0, 0x1c, 0x01, 0x00, 0x00]);
    }
}
