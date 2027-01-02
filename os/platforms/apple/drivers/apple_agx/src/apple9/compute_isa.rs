// SPDX-License-Identifier: MIT OR Apache-2.0
//! Checked Apple9 compute bodies for the direct launch ABI in
//! `docs/hw-specs/apple-m4-agx-g16g.md` §§4.4, 6.1. The short STOP and device
//! instructions in §5 do not match this target. Only use the Apple9 encoders.
//!
//! `Verified` means the binary form is known and checked here. The G1a live
//! proof covers the fill shaders. Other operands and compute uses of shared
//! graphics instructions still need independent hardware tests. A CDM barrier,
//! scoreboard wait, device drain and threadgroup rendezvous have distinct contracts.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use super::desc::{APPLE9_COMPUTE_DIRECT_MAX_RESOURCES, APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE};
use super::isa::{self, sr, Apple9Bitop, Apple9Float2Op, Apple9PredCond, APPLE9_GPR_COUNT};
use super::isa_ext::walk_apple9_stage;
use crate::isa::IsaError;

pub use super::isa::DeviceFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeId {
    GlobalX, GlobalY, GlobalZ,
    LocalX, LocalY, LocalZ,
    ThreadgroupX, ThreadgroupY, ThreadgroupZ,
    Grid, SimdLane, SimdGroup,
}

impl ComputeId {
    // Match exact selectors in both directions. Adjacency does not establish a new SR.
    const SELECTORS: [(Self, u16); 5] = [
        (Self::GlobalX, sr::GLOBAL_ID_X),
        (Self::GlobalY, sr::GLOBAL_ID_Y),
        (Self::GlobalZ, sr::GLOBAL_ID_Z),
        (Self::ThreadgroupX, sr::WORKGROUP_ID_X),
        (Self::ThreadgroupY, sr::WORKGROUP_ID_Y),
    ];

    fn selector(self) -> Option<u16> {
        Self::SELECTORS.iter().find(|&&(id, _)| id == self).map(|&(_, sr)| sr)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access { Load, Store }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exchange { Shuffle, ShuffleXor, ShuffleDown, ShuffleUp, QuadBroadcast, Ballot }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemorySpace { Device, Threadgroup }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryScope { SimdGroup, Threadgroup, Device }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryOrder { Relaxed, Acquire, Release, AcquireRelease, SequentiallyConsistent }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOp { Add, Min, Max, Exchange, CompareExchange { failure: MemoryOrder } }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatType { F16, Bf16, F32 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatOp { Add, Sub, Mul, Fma }

/// Per-operation legality for lowering. Wide device transfers describe the
/// component layout, e.g. 4 × 32 bits, independently of the 64-bit address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeCapability {
    ReadId(ComputeId),
    UniformDevice(Access, DeviceFormat),
    RegisterDevice(Access, DeviceFormat),
    Iadd64,
    Imad64,
    Local(Access, DeviceFormat),
    DeviceFence,
    ThreadgroupBarrier,
    MemoryBarrier { space: MemorySpace, scope: MemoryScope },
    Exchange(Exchange),
    Atomic { op: AtomicOp, space: MemorySpace, scope: MemoryScope, order: MemoryOrder },
    ScalarF32(FloatOp),
    Packed(FloatType, FloatOp),
    Convert { from: FloatType, to: FloatType },
    Matrix8x8 { input: FloatType, accumulator: FloatType },
    MatrixLaneLayout(FloatType),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodingStatus { Verified, PendingCalibration }

#[derive(Debug, PartialEq, Eq)]
pub enum ComputeError {
    UnverifiedEncoding(ComputeCapability),
    Operand(IsaError),
    Invalid(&'static str),
}

impl From<IsaError> for ComputeError {
    fn from(error: IsaError) -> Self { Self::Operand(error) }
}

impl ComputeCapability {
    pub fn status(self) -> EncodingStatus {
        use EncodingStatus::*;
        use FloatType::*;
        match self {
            Self::ReadId(id) if id.selector().is_some() => Verified,
            Self::UniformDevice(..) | Self::DeviceFence | Self::ScalarF32(_)
            | Self::Convert { from: F16, to: F32 } | Self::Convert { from: F32, to: F16 } => Verified,
            _ => PendingCalibration,
        }
    }

    /// Check all required forms before committing any part of a kernel to the output.
    pub fn require(self) -> Result<(), ComputeError> {
        match self.status() {
            EncodingStatus::Verified => Ok(()),
            EncodingStatus::PendingCalibration => Err(ComputeError::UnverifiedEncoding(self)),
        }
    }
}

/// A uniform binding names a pair of launch words. RegisterPair names the low
/// GPR of a pointer, never the number of a uniform binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceBase { Uniform(u8), RegisterPair(u8) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAddress {
    pub base: DeviceBase,
    pub index: u8,
    pub index_shift: u8,
    pub byte_offset: u16,
}

impl DeviceAddress {
    fn binding(self, access: Access, format: DeviceFormat) -> Result<u8, ComputeError> {
        match self.base {
            DeviceBase::Uniform(binding) => {
                if usize::from(binding) >= APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE + APPLE9_COMPUTE_DIRECT_MAX_RESOURCES
                    || (access == Access::Store && usize::from(binding) < APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE)
                {
                    return Err(ComputeError::Invalid("invalid Apple9 compute resource binding"));
                }
                // Require a component-aligned constant offset. The caller owns the
                // actual base alignment and the range of the dynamic index.
                if self.byte_offset % u16::from(format.bits() / 8) != 0 {
                    return Err(ComputeError::Invalid("unaligned Apple9 device offset"));
                }
                Ok(binding)
            }
            DeviceBase::RegisterPair(low) => {
                // Reserve whole even pairs in the compiler. The graphics launch
                // table pointer load does not define an indexed compute mode.
                if low & 1 != 0 || low > APPLE9_GPR_COUNT - 2 {
                    return Err(ComputeError::Invalid("invalid Apple9 pointer register pair"));
                }
                Err(ComputeError::UnverifiedEncoding(ComputeCapability::RegisterDevice(access, format)))
            }
        }
    }
}

/// One GPR input and its encoded liveness hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub reg: u8,
    pub live: bool,
}

/// The checked subset includes the structured guards used by the G1a fills.
/// A wait slot of zero means no dependency. Producer slots are one-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeInstruction {
    ReadId { dst: u8, id: ComputeId, slot: u8 },
    Literal { dst: u8, value: u32 },
    Load { dst: u8, address: DeviceAddress, format: DeviceFormat, index_live: bool,
        slot: u8, has_next: bool, wait_mask: u8 },
    Store { data: u8, address: DeviceAddress, format: DeviceFormat, release_index: bool, wait_mask: u8 },
    Wait(u8),
    DeviceFence { wait_mask: u8 },
    Float { op: Apple9Float2Op, dst: u8, a: Source, b: Source, wait_slot: u8 },
    Fma { dst: u8, a: Source, b: Source, c: Source, wait_slot: u8 },
    /// `high` selects the FP16 half of the source when widening, destination when narrowing.
    HalfConvert { dst: u8, src: Source, widen: bool, high: bool, wait_slot: u8 },
    Bitop { op: Apple9Bitop, dst: u8, a: Source, b: Source },
    Shift { right: bool, dst: u8, src: Source, shift: u8, width: u8, wait_mask: u8 },
    Iadd { subtract: bool, dst: u8, a: Source, b: Source, shift: u8, wait_mask: u8 },
    Imad { dst: u8, a: Source, b: Source, c: Source, wait_mask: u8 },
    Compare { cond: Apple9PredCond, bank: u8, invert: bool, a: Source, b: Source, wait_slot: u8 },
    Push { bank: u8, invert: bool, wait_mask: u8 },
    JumpNone { displacement: i64, wait_mask: u8 },
    Pop { wait_mask: u8 },
    Stop,
}

/// GPR sets are masks over `r0..r95`. `slot` is the one-based scoreboard slot that completes
/// `writes`, or zero for a synchronous instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footprint {
    pub wait_mask: u8,
    pub reads: u128,
    pub writes: u128,
    pub slot: u8,
}

impl ComputeInstruction {
    /// Append exactly one instruction. Errors leave the output unchanged.
    pub fn push(self, out: &mut Vec<u8>) -> Result<(), ComputeError> {
        self.with_encoding(|bytes| out.extend_from_slice(bytes))
    }

    // Both emission and canonical decoding operate on the encoder's stack array.
    fn with_encoding<T>(self, emit: impl FnOnce(&[u8]) -> T) -> Result<T, ComputeError> {
        use ComputeInstruction::*;
        Ok(match self {
            ReadId { dst, id, slot } => {
                let selector = id.selector().ok_or(ComputeError::UnverifiedEncoding(ComputeCapability::ReadId(id)))?;
                if dst < 64 {
                    emit(&isa::encode_get_sr32_lo(dst, selector, slot)?)
                } else {
                    emit(&isa::encode_get_sr32_hi(dst, selector, slot)?)
                }
            }
            Literal { dst, value } => emit(&isa::encode_literal32(dst, value)?),
            Load { dst, address, format, index_live, slot, has_next, wait_mask } => {
                let binding = address.binding(Access::Load, format)?;
                emit(&isa::encode_device_load_uniform(dst, binding, address.index, index_live,
                    format.bits(), format.components(), address.index_shift, address.byte_offset,
                    slot, has_next, wait_mask)?)
            }
            Store { data, address, format, release_index, wait_mask } => {
                let binding = address.binding(Access::Store, format)?;
                emit(&isa::encode_device_store_uniform(data, binding, address.index, release_index,
                    format.bits(), format.components(), address.index_shift, address.byte_offset, wait_mask)?)
            }
            Wait(mask) => emit(&isa::encode_wait(mask)?),
            DeviceFence { wait_mask } => emit(&isa::encode_device_fence(wait_mask)?),
            Float { op, dst, a, b, wait_slot } =>
                emit(&isa::encode_float2(op, dst, a.reg, b.reg, a.live, b.live, wait_slot)?),
            Fma { dst, a, b, c, wait_slot } =>
                emit(&isa::encode_ffma(dst, a.reg, b.reg, c.reg, a.live, b.live, c.live, wait_slot)?),
            HalfConvert { dst, src, widen, high, wait_slot } =>
                emit(&isa::encode_half_conv(dst, src.reg, widen, !widen && high, widen && high, src.live, wait_slot)?),
            Bitop { op, dst, a, b } => {
                // The compact encoding coalesces the two hints for the same GPR.
                if a.reg == b.reg && a.live != b.live {
                    return Err(ComputeError::Invalid("conflicting Apple9 bitop liveness"));
                }
                emit(&isa::encode_bitop4(op, dst, a.reg, b.reg, a.live, b.live)?)
            }
            Shift { right, dst, src, shift, width, wait_mask } =>
                emit(&isa::encode_shift_imm(right, dst, src.reg, shift, width, src.live, wait_mask)?),
            Iadd { subtract, dst, a, b, shift, wait_mask } => {
                let encode = if subtract { isa::encode_isub } else { isa::encode_iadd };
                emit(&encode(dst, a.reg, b.reg, shift, a.live, b.live, wait_mask)?)
            }
            Imad { dst, a, b, c, wait_mask } =>
                emit(&isa::encode_imad(dst, a.reg, b.reg, c.reg, a.live, b.live, c.live, wait_mask)?),
            Compare { cond, bank, invert, a, b, wait_slot } =>
                emit(&isa::encode_pred_cmp_short(cond, bank, invert, a.reg, b.reg, a.live, b.live, wait_slot)?),
            Push { bank, invert, wait_mask } => emit(&isa::encode_exec_mask_push(bank, invert, wait_mask)?),
            JumpNone { displacement, wait_mask } => emit(&isa::encode_branch(false, displacement, wait_mask)?),
            Pop { wait_mask } => emit(&isa::encode_exec_mask_pop(wait_mask)?),
            Stop => emit(&isa::encode_halt()),
        })
    }

    /// Registers and scoreboard slots the instruction touches.
    pub fn footprint(self) -> Footprint {
        use ComputeInstruction::*;
        let reg = |r: u8| 1u128 << r;
        let span = |r: u8, format: DeviceFormat| ((1u128 << format.registers()) - 1) << r;
        let wait = |slot: u8| if slot == 0 { 0 } else { 1u8 << (slot - 1) };
        let (wait_mask, reads, writes, slot) = match self {
            ReadId { dst, slot, .. } => (0, 0, reg(dst), slot),
            Literal { dst, .. } => (0, 0, reg(dst), 0),
            Load { dst, address, format, slot, wait_mask, .. } =>
                (wait_mask, reg(address.index), span(dst, format), slot),
            Store { data, address, format, wait_mask, .. } =>
                (wait_mask, reg(address.index) | span(data, format), 0, 0),
            Wait(mask) => (mask, 0, 0, 0),
            DeviceFence { wait_mask } | Push { wait_mask, .. }
            | JumpNone { wait_mask, .. } | Pop { wait_mask } => (wait_mask, 0, 0, 0),
            Float { dst, a, b, wait_slot, .. } => (wait(wait_slot), reg(a.reg) | reg(b.reg), reg(dst), 0),
            Fma { dst, a, b, c, wait_slot } =>
                (wait(wait_slot), reg(a.reg) | reg(b.reg) | reg(c.reg), reg(dst), 0),
            HalfConvert { dst, src, wait_slot, .. } => (wait(wait_slot), reg(src.reg), reg(dst), 0),
            Bitop { dst, a, b, .. } => (0, reg(a.reg) | reg(b.reg), reg(dst), 0),
            Shift { dst, src, wait_mask, .. } => (wait_mask, reg(src.reg), reg(dst), 0),
            Iadd { dst, a, b, wait_mask, .. } => (wait_mask, reg(a.reg) | reg(b.reg), reg(dst), 0),
            Imad { dst, a, b, c, wait_mask } =>
                (wait_mask, reg(a.reg) | reg(b.reg) | reg(c.reg), reg(dst), 0),
            Compare { a, b, wait_slot, .. } => (wait(wait_slot), reg(a.reg) | reg(b.reg), 0, 0),
            Stop => (0, 0, 0, 0),
        };
        Footprint { wait_mask, reads, writes, slot }
    }

    /// Whether outstanding results have to retire first: a skipped path must not bypass a wait.
    pub fn is_boundary(self) -> bool {
        use ComputeInstruction::*;
        matches!(self, Push { .. } | JumpNone { .. } | Pop { .. } | DeviceFence { .. } | Stop)
    }

    /// Decode exactly one canonical instruction. Re-encoding checks every
    /// constant, reserved bit, file selector, width and complementary live bit.
    pub fn decode(bytes: &[u8]) -> Result<Self, ComputeError> {
        use ComputeError::Invalid;
        use ComputeInstruction::*;
        if !matches!(bytes.len(), 2 | 4 | 6 | 8 | 10 | 12 | 14) {
            return Err(Invalid("invalid Apple9 compute instruction length"));
        }
        let mut le = [0u8; 16];
        le[..bytes.len()].copy_from_slice(bytes);
        let word = u128::from_le_bytes(le);
        let bits = |at: u32, n: u32| ((word >> at) & ((1 << n) - 1)) as u8;
        let bit = |at| bits(at, 1) != 0;
        let wait_mask = bits(12, 6);
        let wait_slot = bits(45, 3);
        let dst = bits(25, 7);
        let compact = bits(4, 4) | bits(22, 2) << 4;
        let dst2 = compact | bits(44, 1) << 6;
        let src = |at, hi| Source { reg: bits(at, 6) | bits(hi, 1) << 6, live: bit(at + 6) };
        let wide = |at| Source { reg: bits(at, 7), live: bit(at + 7) };
        let op = bits(16, 3);
        let inst = match le[0] {
            0x0e => Stop,
            0x06 => Wait(bits(10, 6)),
            0x07 => DeviceFence { wait_mask },
            0x67 | 0xe7 => {
                let load = le[0] == 0x67;
                let format = DeviceFormat::decode(bits(64, 6)).ok_or(Invalid("unknown Apple9 device format"))?;
                let shift = bits(if load { 97 } else { 95 }, 3);
                let address = DeviceAddress {
                    base: DeviceBase::Uniform(le[4]),
                    index: bits(40, 7),
                    index_shift: if shift == 0 { 4 } else { shift - 1 },
                    byte_offset: (word >> if load { 77 } else { 75 }) as u16,
                };
                if load {
                    Load { dst, address, format, index_live: !bit(47), slot: bits(70, 3) + 1,
                        has_next: bit(20), wait_mask }
                } else {
                    Store { data: dst, address, format, release_index: bit(48), wait_mask }
                }
            }
            0x0f => match le[1] & 15 {
                // Sign-extend the six displacement bytes at +3.
                1 => JumpNone { displacement: ((word >> 8) as i64) >> 16, wait_mask },
                5 => Push { bank: bits(26, 3), invert: bit(29), wait_mask },
                6 => Pop { wait_mask },
                _ => return Err(Invalid("unsupported Apple9 compute control flow")),
            },
            0x27 | 0xa7 => Shift { right: bit(7), dst,
                src: Source { reg: bits(42, 7), live: !bit(72) }, shift: bits(50, 5), width: bits(84, 6), wait_mask },
            0x9f if le[1] & 15 == 0 => Imad { dst, a: wide(42), b: wide(51), c: wide(60), wait_mask },
            0x1f | 0x9f => {
                let shift = bits(62, 1) | bits(76, 1) << 1;
                Iadd { subtract: !bit(7), dst, a: wide(42), b: wide(51),
                    shift: if !bit(64) && shift == 0 { 4 } else { shift }, wait_mask }
            }
            _ => match le[0] & 15 {
                0x0c if op == 2 => {
                    let value = u32::from(le[1] & 0x7f)
                        | (u32::from(le[4] & 0x1e) << 6) | (u32::from(le[5] & 0x0c) << 9)
                        | (u32::from(le[6]) << 13) | (u32::from(le[7] & 15) << 21)
                        | (u32::from(le[3] & 0xfe) << 24);
                    Literal { dst: compact | bits(19, 1) << 6, value }
                }
                0x0c => {
                    // The long form uses bit 16 for length. All known selectors
                    // have a zero at that position in the short form too.
                    let selector = ((word >> 8) as u16) & 0x3eff;
                    let &(id, _) = ComputeId::SELECTORS.iter().find(|&&(_, sr)| sr == selector)
                        .ok_or(Invalid("unknown Apple9 compute special register"))?;
                    ReadId { dst: compact | bits(60, 1) << 6, id, slot: bits(29, 3) + 1 }
                }
                0x01 | 0x09 if !bit(3) || !bit(8) => HalfConvert {
                    dst: dst2, src: src(9, 40), widen: bit(3), high: bit(34) || bit(35), wait_slot,
                },
                0x09 if op == 6 => Fma { dst: compact | bits(60, 1) << 6,
                    a: src(9, 56), b: src(25, 58), c: src(41, 38), wait_slot: bits(61, 3) },
                0x09 => {
                    let op = match (op, bit(43)) {
                        (4, false) => Apple9Float2Op::Fadd,
                        (4, true) => Apple9Float2Op::Fsub,
                        (5, false) => Apple9Float2Op::Fmul,
                        _ => return Err(Invalid("unsupported Apple9 float operation")),
                    };
                    Float { op, dst: dst2, a: src(9, 40), b: src(25, 42), wait_slot }
                }
                0x0b => {
                    let op = match op {
                        2 => Apple9Bitop::And,
                        3 => Apple9Bitop::Xor,
                        4 => Apple9Bitop::Or,
                        _ => return Err(Invalid("unsupported Apple9 compact bit operation")),
                    };
                    Bitop { op, dst: compact, a: Source { reg: bits(9, 6), live: bit(15) },
                        b: Source { reg: bits(25, 6), live: bit(31) } }
                }
                0x0a => {
                    use Apple9PredCond::*;
                    let cond = match le[4] {
                        2 => Fgt, 3 => Flt, 4 => Ugt, 5 => Ult, 6 => Igt, 7 => Ilt,
                        _ => return Err(Invalid("unsupported Apple9 comparison")),
                    };
                    Compare { cond, bank: bits(5, 3), invert: bit(4),
                        a: Source { live: !bit(19), ..src(9, 40) },
                        b: Source { live: !bit(20), ..src(25, 42) }, wait_slot }
                }
                _ => return Err(Invalid("unsupported Apple9 compute instruction")),
            },
        };
        if !inst.with_encoding(|encoded| encoded == bytes)? {
            return Err(Invalid("noncanonical Apple9 compute instruction"));
        }
        Ok(inst)
    }
}

/// Validate a direct compute shader against the number of buffer arguments
/// (excluding the group-count pointer). Accept straight-line code and nested
/// G1a guards, with each JMP_NONE targeting its matching POP. This conservative
/// subset requires drained scoreboards at mask boundaries, device fences and
/// STOP, so a skipped path cannot bypass a required wait. Only the device drain
/// is known. A synchronization request must pass `ComputeCapability::require`.
pub fn validate_apple9_compute_stage(bytes: &[u8], resource_count: usize) -> Result<(), &'static str> {
    use ComputeInstruction::*;
    if !(1..=APPLE9_COMPUTE_DIRECT_MAX_RESOURCES).contains(&resource_count) {
        return Err("invalid Apple9 compute resource count");
    }
    let mut pending = [0u128; 6];
    let mut guards = Vec::new();

    walk_apple9_stage(bytes, None, |at, bytes| {
        let inst = ComputeInstruction::decode(bytes).map_err(|error| match error {
            ComputeError::Invalid(reason) => reason,
            ComputeError::Operand(_) => "invalid Apple9 compute operand",
            ComputeError::UnverifiedEncoding(_) => "unverified Apple9 compute encoding",
        })?;
        if let Load { address, .. } | Store { address, .. } = inst {
            let DeviceBase::Uniform(binding) = address.base else {
                return Err("unverified Apple9 register addressing");
            };
            if usize::from(binding) >= resource_count + APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE {
                return Err("unbound Apple9 compute resource");
            }
        }

        // Each scoreboard slot can carry multiple outstanding destinations.
        // Retire inline dependencies before checking both reads and overwrites.
        let Footprint { wait_mask, reads, writes, slot: producer } = inst.footprint();
        let mut busy = 0;
        for (i, regs) in pending.iter_mut().enumerate() {
            if wait_mask & (1 << i) != 0 {
                *regs = 0;
            }
            busy |= *regs;
        }
        if busy & (reads | writes) != 0 {
            return Err("Apple9 compute GPR used before wait");
        }
        if producer != 0 {
            pending[usize::from(producer - 1)] |= writes;
        }
        if busy != 0 && inst.is_boundary() {
            return Err("outstanding Apple9 compute dependency at boundary");
        }
        match inst {
            Push { .. } => guards.push(None),
            JumpNone { displacement, .. } => {
                let Some(target @ None) = guards.last_mut() else {
                    return Err("unexpected Apple9 compute guard jump");
                };
                let delta = usize::try_from(displacement).map_err(|_| "backward Apple9 compute guard")?;
                *target = Some(at.checked_add(delta).ok_or("Apple9 compute guard overflow")?);
            }
            Pop { .. } => match guards.pop() {
                None => return Err("unmatched Apple9 compute POP"),
                Some(Some(target)) if target != at => return Err("Apple9 compute guard misses POP"),
                _ => {}
            },
            DeviceFence { .. } if !guards.is_empty() => return Err("masked Apple9 device fence"),
            Stop if !guards.is_empty() => return Err("unterminated Apple9 compute guard"),
            _ => {}
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::ComputeInstruction::*;
    use crate::payload::ComputeFillPattern;

    fn last(reg: u8) -> Source { Source { reg, live: false } }

    fn address(binding: u8) -> DeviceAddress {
        DeviceAddress { base: DeviceBase::Uniform(binding), index: 0, index_shift: 2, byte_offset: 0 }
    }

    fn encode(ops: &[ComputeInstruction]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &op in ops {
            let at = bytes.len();
            op.push(&mut bytes).unwrap();
            assert_eq!(ComputeInstruction::decode(&bytes[at..]), Ok(op));
        }
        bytes
    }

    fn rejects(op: ComputeInstruction) {
        let mut bytes = isa::encode_halt().to_vec();
        assert!(op.push(&mut bytes).is_err());
        assert_eq!(bytes, isa::encode_halt());
    }

    fn pending(cap: ComputeCapability) {
        assert_eq!(cap.status(), EncodingStatus::PendingCalibration);
        assert_eq!(cap.require(), Err(ComputeError::UnverifiedEncoding(cap)));
    }

    #[test]
    fn exact_id_selectors_and_scoreboard_slots() {
        use ComputeId::*;
        for (id, selector) in [(GlobalX, 0xa0), (GlobalY, 0xa1), (GlobalZ, 0xa2),
            (ThreadgroupX, 0x9c), (ThreadgroupY, 0x9d)]
        {
            assert_eq!(ComputeCapability::ReadId(id).require(), Ok(()));
            assert_eq!(encode(&[ReadId { dst: 0, id, slot: 1 }]), [0x0c, selector, 0x10, 0x06]);
            assert_eq!(encode(&[ReadId { dst: 95, id, slot: 6 }]),
                [0xfc, selector, 0x51, 0xa6, 0, 0, 0, 0x10]);
            for dst in [0, 15, 16, 63, 64, 95] {
                for slot in 1..=6 {
                    let bytes = encode(&[ReadId { dst, id, slot }, Wait(1 << (slot - 1)), Stop]);
                    assert_eq!(validate_apple9_compute_stage(&bytes, 1), Ok(()));
                }
            }
        }
        for id in [LocalX, LocalY, LocalZ, ThreadgroupZ, Grid, SimdLane, SimdGroup] {
            let cap = ComputeCapability::ReadId(id);
            pending(cap);
            let mut out = Vec::new();
            assert_eq!((ReadId { dst: 0, id, slot: 1 }).push(&mut out), Err(ComputeError::UnverifiedEncoding(cap)));
            assert!(out.is_empty());
        }
        for (dst, slot) in [(96, 1), (0, 0), (64, 7)] {
            rejects(ReadId { dst, id: GlobalX, slot });
        }
        assert!(ComputeInstruction::decode(&isa::encode_get_sr32_lo(0, sr::VERTEX_ID, 1).unwrap()).is_err());
    }

    #[test]
    fn device_formats_offsets_and_register_spans() {
        for (bits, components, code, regs) in [
            (8, 1, 0x21, 1), (16, 1, 1, 1), (16, 2, 9, 1), (16, 4, 7, 2),
            (32, 1, 0x11, 1), (32, 2, 0x19, 2), (32, 3, 0x1d, 3), (32, 4, 0x17, 4),
        ] {
            let format = DeviceFormat::new(bits, components).unwrap();
            assert_eq!(format.registers(), regs);
            for access in [Access::Load, Access::Store] {
                assert_eq!(ComputeCapability::UniformDevice(access, format).require(), Ok(()));
                pending(ComputeCapability::RegisterDevice(access, format));
                pending(ComputeCapability::Local(access, format));
            }
            for index_shift in 0..=4 {
                let address = DeviceAddress { base: DeviceBase::Uniform(18), index: 91,
                    index_shift, byte_offset: 0xfffc };
                let load = |dst| Load { dst, address, format, index_live: true, slot: 6,
                    has_next: false, wait_mask: 0x3f };
                let store = |data| Store { data, address, format, release_index: true, wait_mask: 0x20 };
                let last = APPLE9_GPR_COUNT - regs;
                let bytes = encode(&[load(last), store(last), Stop]);
                assert_eq!(bytes[8] & 63, code);
                assert_eq!(bytes[22], code);
                assert_eq!(validate_apple9_compute_stage(&bytes, 18), Ok(()));
                rejects(load(last + 1));
                rejects(store(last + 1));
            }
        }
        for (bits, n) in [(8, 2), (16, 3), (32, 0), (32, 5), (64, 1), (128, 1)] {
            assert!(DeviceFormat::new(bits, n).is_err());
        }
    }

    #[test]
    fn reject_invalid_addresses_and_graphics_table_loads() {
        let format = DeviceFormat::new(32, 1).unwrap();
        let load = |address| Load { dst: 1, address, format, index_live: false, slot: 1,
            has_next: false, wait_mask: 0 };
        let store = |address| Store { data: 2, address, format, release_index: false, wait_mask: 0 };
        for addr in [address(19), DeviceAddress { index: 96, ..address(1) },
            DeviceAddress { index_shift: 5, ..address(1) }, DeviceAddress { byte_offset: 2, ..address(1) }]
        {
            rejects(load(addr));
            rejects(store(addr));
        }
        rejects(store(address(0)));
        for low in [1, 94, 95, 96] {
            let addr = DeviceAddress { base: DeviceBase::RegisterPair(low), ..address(1) };
            for (access, op) in [(Access::Load, load(addr)), (Access::Store, store(addr))] {
                let mut out = Vec::new();
                let result = op.push(&mut out);
                if low == 94 {
                    assert_eq!(result, Err(ComputeError::UnverifiedEncoding(
                        ComputeCapability::RegisterDevice(access, format))));
                } else {
                    assert!(matches!(result, Err(ComputeError::Invalid(_))));
                }
                assert!(out.is_empty());
            }
        }
        let mut pointer = isa::encode_pointer_load(18, 2, 0, 2).unwrap().to_vec();
        pointer.extend_from_slice(&isa::encode_halt());
        assert_eq!(isa::validate_apple9_stage(&pointer), Ok(()));
        assert!(validate_apple9_compute_stage(&pointer, 1).is_err());
        for pos in [1, 6, 7, 8, 11, 12, 13] {
            let mut bytes = encode(&[load(address(1)), Wait(1), Stop]);
            bytes[pos] ^= match pos { 6 => 0x20, 8 => 1, 11 => 0x40, _ => 1 };
            assert!(validate_apple9_compute_stage(&bytes, 1).is_err(), "byte {pos}");
        }
    }

    #[test]
    fn vector_add_exact_bytes_and_inline_dependencies() {
        // Exactly one thread per element. Three direct buffer roots after groups.
        let format = DeviceFormat::new(32, 1).unwrap();
        let bytes = encode(&[
            ReadId { dst: 0, id: ComputeId::GlobalX, slot: 1 },
            Load { dst: 1, address: address(1), format, index_live: true,
                slot: 1, has_next: true, wait_mask: 1 },
            Load { dst: 2, address: address(2), format, index_live: true,
                slot: 1, has_next: false, wait_mask: 0 },
            Float { op: Apple9Float2Op::Fadd, dst: 3, a: last(1), b: last(2), wait_slot: 1 },
            Store { data: 3, address: address(3), format, release_index: true, wait_mask: 0 },
            DeviceFence { wait_mask: 0 },
            Stop,
        ]);
        assert_eq!(bytes, [
            0x0c, 0xa0, 0x10, 0x06,
            0x67, 0x10, 0x54, 2, 1, 0, 0x20, 0, 0x11, 0, 0, 0x40, 0x46, 0,
            0x67, 0, 0x44, 4, 2, 0, 0x20, 0, 0x11, 0, 0, 0x40, 0x46, 0,
            0x39, 3, 0x3c, 5, 0, 0x20,
            0xe7, 0, 0x54, 6, 3, 0, 0x21, 0, 0x11, 0, 0, 0x90, 0x11, 0,
            7, 4, 0x54, 0x84, 0x0a, 0,
            0x0e, 0, 0, 0,
        ]);
        assert_eq!(validate_apple9_compute_stage(&bytes, 3), Ok(()));
        let stats = isa::apple9_stage_stats(&bytes).unwrap();
        assert_eq!((stats.instructions, stats.device_loads, stats.waits), (7, 2, 0));
        for count in [0, 2, 19] {
            assert!(validate_apple9_compute_stage(&bytes, count).is_err());
        }
        for end in 0..bytes.len() {
            assert!(validate_apple9_compute_stage(&bytes[..end], 3).is_err());
        }
        for at in [5, 37] {
            let mut missing_wait = bytes.clone();
            missing_wait[at] = 0;
            assert_eq!(validate_apple9_compute_stage(&missing_wait, 3), Err("Apple9 compute GPR used before wait"));
        }
    }

    #[test]
    fn canonical_widths_and_reserved_bits() {
        let a = Source { reg: 17, live: true };
        let b = last(18);
        let c = last(90);
        let instructions = [
            (Wait(63), 2),
            (Bitop { op: Apple9Bitop::Xor, dst: 63, a, b }, 4),
            (Compare { cond: Apple9PredCond::Ilt, bank: 5, invert: true, a, b: c, wait_slot: 6 }, 6),
            (Fma { dst: 95, a, b, c, wait_slot: 6 }, 8),
            (JumpNone { displacement: -42, wait_mask: 63 }, 10),
            (Imad { dst: 95, a, b, c, wait_mask: 63 }, 12),
            (Load { dst: 0, address: address(1), format: DeviceFormat::new(8, 1).unwrap(),
                index_live: false, slot: 1, has_next: false, wait_mask: 0 }, 14),
        ];
        for (inst, len) in instructions {
            let mut bytes = encode(&[inst]);
            assert_eq!(bytes.len(), len);
            assert!(ComputeInstruction::decode(&bytes[..len - 2]).is_err());
            bytes.extend_from_slice(&[0, 0]);
            assert!(ComputeInstruction::decode(&bytes).is_err());
        }
        rejects(Bitop { op: Apple9Bitop::Or, dst: 7, a, b: last(a.reg) });
        let mut malformed = encode(&[Float { op: Apple9Float2Op::Fmul, dst: 4, a, b, wait_slot: 0 }]);
        malformed[2] ^= 8; // live and discard at once
        assert!(ComputeInstruction::decode(&malformed).is_err());
    }

    #[test]
    fn g1a_fills_guards_padding_and_stop() {
        for pattern in [ComputeFillPattern::Solid(0xff33_66cc), ComputeFillPattern::XyGradient] {
            let program = isa::build_apple9_compute_fill_shader(1920, 1080, 1920, pattern).unwrap();
            assert_eq!(validate_apple9_compute_stage(&program.bytes, 1), Ok(()));
            let mut padded = program.finish_with_prefetch_pad();
            assert_eq!(validate_apple9_compute_stage(&padded, 1), Ok(()));
            *padded.last_mut().unwrap() = 1;
            assert!(validate_apple9_compute_stage(&padded, 1).is_err());
        }
        let push = Push { bank: 0, invert: false, wait_mask: 0 };
        let pop = Pop { wait_mask: 0 };
        let fence = DeviceFence { wait_mask: 0 };
        let skip_pop = JumpNone { displacement: 16, wait_mask: 0 };
        for ops in [&[pop, Stop][..], &[push, Stop], &[push, fence, pop, Stop],
            &[push, skip_pop, pop, Stop], &[Stop, Stop], &[fence]]
        {
            assert!(validate_apple9_compute_stage(&encode(ops), 1).is_err());
        }
        for bytes in [&[0x0e, 0, 1, 0][..], &[6, 0, 0x0e, 0, 0, 0], &[0x88, 0],
            &super::super::desc::APPLE9_CDM_TAIL_BARRIER.to_le_bytes()]
        {
            assert!(validate_apple9_compute_stage(bytes, 1).is_err());
        }
        let mut tile = isa::encode_tile_fence(0x300, 0).unwrap().to_vec();
        tile.extend_from_slice(&isa::encode_halt());
        assert!(validate_apple9_compute_stage(&tile, 1).is_err());
    }

    #[test]
    fn scoreboard_rejects_partial_waits_and_vector_overwrites() {
        let load = Load { dst: 64, address: address(1), format: DeviceFormat::new(32, 4).unwrap(),
            index_live: false, slot: 6, has_next: false, wait_mask: 0 };
        let id = ReadId { dst: 10, id: ComputeId::GlobalY, slot: 1 };
        let overwrite = Literal { dst: 67, value: 0 };
        for ops in [&[load, Stop][..], &[load, Wait(1), overwrite, Stop], &[load, overwrite, Wait(32), Stop],
            &[load, id, DeviceFence { wait_mask: 1 }, Wait(32), Stop]]
        {
            assert!(validate_apple9_compute_stage(&encode(ops), 1).is_err());
        }
        let good = encode(&[load, id, DeviceFence { wait_mask: 33 }, overwrite, Stop]);
        assert_eq!(validate_apple9_compute_stage(&good, 1), Ok(()));
        rejects(Wait(0));
        rejects(Wait(64));
        rejects(DeviceFence { wait_mask: 64 });
    }

    #[test]
    fn scattered_alu_fields_and_half_selection() {
        for value in [0, u32::MAX, 0xcafe_00ff, 0x3f80_0000] {
            encode(&[Literal { dst: 95, value }]);
        }
        for shift in 0..=4 {
            for subtract in [false, true] {
                encode(&[Iadd { subtract, dst: 95, a: last(67), b: last(94), shift, wait_mask: 63 }]);
            }
        }
        let a = Source { reg: 86, live: true };
        let b = last(65);
        for wait_slot in 0..=6 {
            for op in [Apple9Float2Op::Fadd, Apple9Float2Op::Fsub, Apple9Float2Op::Fmul] {
                encode(&[Float { op, dst: 95, a, b, wait_slot }]);
            }
            encode(&[Fma { dst: 94, a, b, c: last(78), wait_slot }]);
            for widen in [true, false] {
                for high in [true, false] {
                    let bytes = encode(&[HalfConvert { dst: 95, src: a, widen, high, wait_slot }, Stop]);
                    assert_eq!(bytes[4], if !high { 0 } else if widen { 8 } else { 4 });
                    assert_eq!(validate_apple9_compute_stage(&bytes, 1), Ok(()));
                }
            }
        }
        rejects(HalfConvert { dst: 95, src: last(96), widen: false, high: false, wait_slot: 0 });
        rejects(Float { op: Apple9Float2Op::Fadd, dst: 0, a, b, wait_slot: 7 });
        for widen in [true, false] {
            let bad_half = isa::encode_half_conv(1, 0, widen, widen, !widen, true, 0).unwrap();
            assert!(ComputeInstruction::decode(&bad_half).is_err());
        }
    }

    #[test]
    fn reduction_and_counter_prerequisites_fail_closed() {
        use ComputeCapability as Cap;
        use MemorySpace::*;
        // A tiled reduction must publish the tile, rendezvous, then read a peer.
        // Neither the device drain nor WAIT can establish threadgroup visibility.
        let word = DeviceFormat::new(32, 1).unwrap();
        for cap in [Cap::Local(Access::Store, word), Cap::ThreadgroupBarrier,
            Cap::MemoryBarrier { space: Threadgroup, scope: MemoryScope::Threadgroup },
            Cap::Local(Access::Load, word)]
        {
            pending(cap);
        }
        for exchange in [Exchange::ShuffleXor, Exchange::Shuffle, Exchange::ShuffleDown,
            Exchange::ShuffleUp, Exchange::QuadBroadcast, Exchange::Ballot]
        {
            pending(Cap::Exchange(exchange));
        }
        // Even a relaxed counter must be atomic in the requested address space.
        for space in [Device, Threadgroup] {
            let scope = if space == Device { MemoryScope::Device } else { MemoryScope::Threadgroup };
            pending(Cap::MemoryBarrier { space, scope });
            for op in [AtomicOp::Add, AtomicOp::Min, AtomicOp::Max, AtomicOp::Exchange,
                AtomicOp::CompareExchange { failure: MemoryOrder::Relaxed }]
            {
                pending(Cap::Atomic { op, space, scope, order: MemoryOrder::Relaxed });
            }
        }
        assert_eq!(Cap::DeviceFence.require(), Ok(()));
        pending(Cap::Iadd64);
        pending(Cap::Imad64);
    }

    #[test]
    fn scalar_half_conversion_does_not_enable_packed_or_matrix_ops() {
        use ComputeCapability as Cap;
        use FloatType::*;
        assert_eq!(Cap::Convert { from: F16, to: F32 }.require(), Ok(()));
        assert_eq!(Cap::Convert { from: F32, to: F16 }.require(), Ok(()));
        pending(Cap::Convert { from: Bf16, to: F32 });
        pending(Cap::Convert { from: F32, to: Bf16 });
        for input in [F16, Bf16, F32] {
            for op in [FloatOp::Add, FloatOp::Sub, FloatOp::Mul, FloatOp::Fma] {
                assert_eq!(Cap::ScalarF32(op).require(), Ok(()));
                pending(Cap::Packed(input, op));
            }
            pending(Cap::MatrixLaneLayout(input));
            for accumulator in [F16, Bf16, F32] {
                pending(Cap::Matrix8x8 { input, accumulator });
            }
        }
    }
}
