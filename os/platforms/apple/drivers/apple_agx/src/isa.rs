//! AGX2/AGX3B binary shader ISA emitter matching Mesa `AGX2.xml` and `agx_pack.c`
//! (`SPDX-License-Identifier: MIT`).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

mod operand;
mod ops;
mod shaders;

pub use operand::*;
pub use ops::*;
pub use shaders::*;

/// 32-bit general-purpose register (`r0..r127`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reg(pub u8);

/// 16-bit half register (`r0l..r127h`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HalfReg {
    pub index: u8,
    pub high: bool,
}

/// Uniform register (`u0..u255`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UniformReg(pub u8);

/// Hardware special register selector (`AGX2.xml` `enum sr`, `bit="16:21 26:27"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialReg {
    ThreadgroupInGridX,
    ThreadgroupInGridY,
    ThreadgroupInGridZ,
    ThreadInThreadgroupX,
    ThreadInThreadgroupY,
    ThreadInThreadgroupZ,
    ThreadPositionInGridX,
    ThreadPositionInGridY,
    ThreadPositionInGridZ,
    Index(u8),
    RawSelector(u16),
}

impl SpecialReg {
    /// Encodes the 16-bit `mfsr` (`get_sr`) selector (`AGX2.xml` `bit="16:21 26:27"`).
    pub const fn selector(self) -> u16 {
        match self {
            Self::ThreadgroupInGridX => Self::encode_sr_index(0),
            Self::ThreadgroupInGridY => Self::encode_sr_index(1),
            Self::ThreadgroupInGridZ => Self::encode_sr_index(2),
            Self::ThreadInThreadgroupX => Self::encode_sr_index(48),
            Self::ThreadInThreadgroupY => Self::encode_sr_index(49),
            Self::ThreadInThreadgroupZ => Self::encode_sr_index(50),
            Self::ThreadPositionInGridX => Self::encode_sr_index(80),
            Self::ThreadPositionInGridY => Self::encode_sr_index(81),
            Self::ThreadPositionInGridZ => Self::encode_sr_index(82),
            Self::Index(n) => Self::encode_sr_index(n),
            Self::RawSelector(raw) => raw,
        }
    }

    pub const fn encode_sr_index(n: u8) -> u16 {
        ((n as u16) & 0x3f) | ((((n as u16) >> 6) & 0x3) << 10)
    }
}

/// Channel mask for `device_load` / `device_store` / tile / texture ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelMask {
    X = 0x1,
    Xy = 0x3,
    Xyz = 0x7,
    Xyzw = 0xf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsaError {
    RegisterOutOfRange { reg: u8, max: u8 },
    UniformOutOfRange { reg: u8, max: u8 },
    WaitSlotOutOfRange(u8),
    UnverifiedOperand,
    EmptyRawEncoding,
    OddByteLength(usize),
    OperandWidth { width: u8, max_size: u8 },
    InvalidOperandFlags(u8),
    InvalidSlotSize(u8),
    MisalignedPair(u8),
    FieldOverflow { field: &'static str, value: u64 },
    InvalidEncoding { op: &'static str, header: u16 },
    Truncated { needed: usize, got: usize },
}

/// Typed AGX2/AGX3B instruction operations (`AGX2.xml`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgxOp {
    /// `wait a|b` (`slot` `0..=1`).
    Wait(u8),
    /// `pixwait <mask>` (`wait_pix`, 4 bytes: fragment pixel dependency mask e.g. `0xC`).
    WaitPix(u16),
    /// `stop` (`88 00`).
    Stop,
    /// `trap` (`08 00`).
    Trap,
    /// `ldimm16` (`mov_imm rNl/h, u16`).
    MovImm16 { dst: HalfReg, imm: u16 },
    /// `ldimm32` (`mov_imm rN, u32`, 6 bytes for `r0..r31`, 8 bytes for `r32..r127`).
    MovImm32 { dst: Reg, imm: u32 },
    /// `mfsr` / `get_sr` (`r0..r31` or `r0l..r31h`, 4 bytes).
    GetSr { dst: AluReg, sr: SpecialReg },
    FloatBinary(FloatBinaryOp),
    Ffma(Ffma32),
    Iadd(IaddOp),
    Imad(ImadOp),
    Bitop(BitopOp),
    ShiftBitfield(ShiftBitfieldOp),
    Convert(ConvertOp),
    DeviceMem(DeviceMemOp),
    TileMem(TileMemOp),
    BlockImageStore(BlockImageStoreOp),
    Iter(IterOp),
    StVary(StVaryOp),
    NoVaryings,
    TextureSample(TextureSampleOp),
    PopExec(PopExec),
    IfIcmp(IfIcmp),
    JmpExec(JmpExec),
}

/// Builder for a USC AGX2/AGX3B shader binary (`Vec<u8>`, little-endian).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgxProgram {
    bytes: Vec<u8>,
    ends_with_stop: bool,
}

impl AgxProgram {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn emit(&mut self, op: AgxOp) -> Result<(), IsaError> {
        match op {
            AgxOp::Wait(slot) => {
                if slot > 1 {
                    return Err(IsaError::WaitSlotOutOfRange(slot));
                }
                self.bytes.extend_from_slice(&[0x38, slot]);
            }
            AgxOp::WaitPix(mask) => {
                if mask > 0x3ff {
                    return Err(IsaError::FieldOverflow { field: "wait_pix.mask", value: u64::from(mask) });
                }
                let word = 0x48u32 | (u32::from(mask) << 8);
                self.bytes.extend_from_slice(&word.to_le_bytes());
            }
            AgxOp::Stop => {
                self.bytes.extend_from_slice(&[0x88, 0x00]);
            }
            AgxOp::Trap => {
                self.bytes.extend_from_slice(&[0x08, 0x00]);
            }
            AgxOp::MovImm16 { dst, imm } => {
                let d = AluDst { reg: AluReg::Gpr16(dst), cache: false }.pack_dalu(16)?;
                let mut raw = 0x62u64 | (u64::from(d & 0xff) << 7) | (u64::from(imm) << 16);
                let len = if (d >> 8) != 0 {
                    raw |= (1 << 15) | (u64::from(d >> 8) << 44);
                    6
                } else {
                    4
                };
                self.bytes.extend_from_slice(&raw.to_le_bytes()[..len]);
            }
            AgxOp::MovImm32 { dst, imm } => {
                let d = AluDst::gpr32(dst.0).pack_dalu(32)?;
                let mut raw = 0x62u64 | (u64::from(d & 0xff) << 7) | (u64::from(imm) << 16);
                let len = if (d >> 8) != 0 {
                    raw |= (1 << 15) | (u64::from(d >> 8) << 60);
                    8
                } else {
                    6
                };
                self.bytes.extend_from_slice(&raw.to_le_bytes()[..len]);
            }
            AgxOp::GetSr { dst, sr } => {
                let (half, width) = dst.half_index_and_width()?;
                if width == AluWidth::Bits64 {
                    return Err(IsaError::OperandWidth { width: 64, max_size: 32 });
                }
                if half >= 64 {
                    return Err(IsaError::RegisterOutOfRange { reg: half >> 1, max: 31 });
                }
                let d = u16::from(width == AluWidth::Bits32) << 1 | (u16::from(half) << 2);
                let sel = sr.selector();
                let word = 0x72u32 | (u32::from(d) << 7) | (u32::from(sel) << 16);
                self.bytes.extend_from_slice(&word.to_le_bytes());
            }
            AgxOp::FloatBinary(op) => op.encode_into(&mut self.bytes)?,
            AgxOp::Ffma(ffma) => ffma.encode_into(&mut self.bytes)?,
            AgxOp::Iadd(iadd) => iadd.encode_into(&mut self.bytes)?,
            AgxOp::Imad(imad) => imad.encode_into(&mut self.bytes)?,
            AgxOp::Bitop(bitop) => bitop.encode_into(&mut self.bytes)?,
            AgxOp::ShiftBitfield(sb) => sb.encode_into(&mut self.bytes)?,
            AgxOp::Convert(conv) => conv.encode_into(&mut self.bytes)?,
            AgxOp::DeviceMem(mem) => mem.encode_into(&mut self.bytes)?,
            AgxOp::TileMem(tile) => tile.encode_into(&mut self.bytes)?,
            AgxOp::BlockImageStore(blk) => blk.encode_into(&mut self.bytes)?,
            AgxOp::Iter(iter) => iter.encode_into(&mut self.bytes)?,
            AgxOp::StVary(sv) => sv.encode_into(&mut self.bytes)?,
            AgxOp::NoVaryings => self.bytes.extend_from_slice(&0x8000_0051u32.to_le_bytes()),
            AgxOp::TextureSample(ts) => ts.encode_into(&mut self.bytes)?,
            AgxOp::PopExec(pop) => pop.encode_into(&mut self.bytes)?,
            AgxOp::IfIcmp(if_icmp) => if_icmp.encode_into(&mut self.bytes)?,
            AgxOp::JmpExec(jmp) => jmp.encode_into(&mut self.bytes)?,
        }
        self.ends_with_stop = matches!(op, AgxOp::Stop);
        Ok(())
    }

    pub fn emit_raw_bytes(&mut self, raw: &[u8]) -> Result<(), IsaError> {
        if raw.is_empty() {
            return Err(IsaError::EmptyRawEncoding);
        }
        if raw.len() % 2 != 0 {
            return Err(IsaError::OddByteLength(raw.len()));
        }
        self.bytes.extend_from_slice(raw);
        self.ends_with_stop = false;
        Ok(())
    }

    pub fn mov_imm_f32(&mut self, dst: Reg, val: f32) -> Result<(), IsaError> {
        self.emit(AgxOp::MovImm32 { dst, imm: val.to_bits() })
    }

    pub fn mov_imm_u32(&mut self, dst: Reg, imm: u32) -> Result<(), IsaError> {
        self.emit(AgxOp::MovImm32 { dst, imm })
    }

    /// Terminates with `stop` unless the last op already is a `stop`.
    pub fn finish(mut self) -> Vec<u8> {
        if !self.ends_with_stop {
            let _ = self.emit(AgxOp::Stop);
        }
        self.bytes
    }

    /// Terminates and pads with `trap` (`0x08, 0x00`) to a 128-byte multiple (`agx_linker.c`).
    pub fn finish_aligned_128(self) -> Vec<u8> {
        let mut bytes = self.finish();
        let aligned = bytes.len().next_multiple_of(128);
        while bytes.len() < aligned {
            bytes.extend_from_slice(&[0x08, 0x00]);
        }
        bytes
    }
}

pub(crate) const fn check_reg(reg: u8, max: u8) -> Result<(), IsaError> {
    if reg > max {
        Err(IsaError::RegisterOutOfRange { reg, max })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_one(op: AgxOp) -> Vec<u8> {
        let mut p = AgxProgram::new();
        p.emit(op).unwrap();
        p.bytes
    }

    #[test]
    fn core_instructions_match_agx2_vectors() {
        assert_eq!(encode_one(AgxOp::MovImm32 { dst: Reg(0), imm: 0x3f80_0000 }), [0x62, 0x01, 0x00, 0x00, 0x80, 0x3f]);
        assert_eq!(encode_one(AgxOp::MovImm16 { dst: HalfReg { index: 0, high: false }, imm: 0 }), [0x62, 0x00, 0x00, 0x00]);
        // High register `r32` uses 8-byte extended form (`L=1` at bit 15).
        assert_eq!(
            encode_one(AgxOp::MovImm32 { dst: Reg(32), imm: 0x1234_5678 }),
            [0x62, 0x81, 0x78, 0x56, 0x34, 0x12, 0x00, 0x10]
        );
        assert_eq!(
            encode_one(AgxOp::GetSr { dst: AluReg::Gpr32(Reg(4)), sr: SpecialReg::ThreadPositionInGridX }),
            [0x72, 0x11, 0x10, 0x04]
        );
        // `sr48` (`thread_in_threadgroup_x`) -> `0x0030` (bit 5 stays in low 6 bits!)
        assert_eq!(
            encode_one(AgxOp::GetSr { dst: AluReg::Gpr32(Reg(3)), sr: SpecialReg::ThreadInThreadgroupX }),
            [0x72, 0x0d, 0x30, 0x00]
        );
        assert_eq!(encode_one(AgxOp::Wait(0)), [0x38, 0x00]);
        assert_eq!(encode_one(AgxOp::Wait(1)), [0x38, 0x01]);
        assert_eq!(encode_one(AgxOp::Stop), [0x88, 0x00]);
    }

    #[test]
    fn get_sr_rejects_high_regs_and_wait_rejects_slot2() {
        let mut p = AgxProgram::new();
        assert_eq!(p.emit(AgxOp::Wait(2)), Err(IsaError::WaitSlotOutOfRange(2)));
        assert_eq!(
            p.emit(AgxOp::GetSr { dst: AluReg::Gpr32(Reg(32)), sr: SpecialReg::ThreadPositionInGridX }),
            Err(IsaError::RegisterOutOfRange { reg: 32, max: 31 })
        );
    }
}
