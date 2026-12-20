// SPDX-License-Identifier: MIT OR Apache-2.0
//! Extended Apple9 (`G16G`/`G17`) binary shader ISA encoders for general `ShaderIR` compilation.
//!
//! Bit layouts follow MIT-licensed Mesa `src/gravity/compiler/agx_apple9_{isa.py,pack.c}` and
//! are unit-tested against the published golden vectors.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use super::isa::{
    encode_mov4, set_bits, Apple9Float2Op, APPLE9_GPR_COUNT, APPLE9_PUB_COUNT,
};
use crate::isa::IsaError;

#[inline]
fn invalid_field(field: &'static str, value: u64) -> IsaError {
    IsaError::FieldOverflow { field, value }
}

#[inline]
fn set_dep_mask_12_17(buf: &mut [u8], wait_mask: u8) -> Result<(), IsaError> {
    if wait_mask & !0x3f != 0 {
        return Err(invalid_field("wait_mask", u64::from(wait_mask)));
    }
    set_bits(buf, 12, 6, u64::from(wait_mask));
    Ok(())
}

#[inline]
fn set_dep_mask_45_61(buf: &mut [u8], wait_mask: u8) -> Result<(), IsaError> {
    if wait_mask & !0x3f != 0 {
        return Err(invalid_field("wait_mask", u64::from(wait_mask)));
    }
    set_bits(buf, 45, 3, u64::from(wait_mask & 7));
    set_bits(buf, 61, 3, u64::from((wait_mask >> 3) & 7));
    Ok(())
}

#[inline]
fn check_slot(slot: u8) -> Result<u8, IsaError> {
    if !(1..=6).contains(&slot) {
        return Err(IsaError::WaitSlotOutOfRange(slot));
    }
    Ok(slot - 1)
}

#[inline]
fn check_wait_slot(wait_slot: u8) -> Result<(), IsaError> {
    if wait_slot > 6 {
        return Err(IsaError::WaitSlotOutOfRange(wait_slot));
    }
    Ok(())
}

/// Extended 10-byte bitwise logical ops (`r0..r95`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apple9LogicOp {
    And,
    AndNot,
    Or,
    Xor,
}

/// Variable-count 32-bit integer shift ops (`r0..r95`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apple9ShiftOp {
    Shl,
    Ushr,
    Ishr,
}

/// 10-byte FP32 special/rounding unit ops (`FSPECIAL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apple9FSpecialOp {
    Rcp,
    Rsqrt,
    SqrtFactor,
    SinFactor,
    Exp2,
    Log2,
    Floor,
    Ceil,
    Trunc,
    RoundEven,
}

/// 6-byte two-source min/max ops (`MINMAX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9MinMaxOp {
    Fmax = 0,
    Fmin = 1,
    Umax = 4,
    Umin = 5,
    Imax = 6,
    Imin = 7,
}

/// 10-byte `SELECT` comparison condition codes (`AGX_APPLE9_SELECT_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9SelectCond {
    Feq = 0x00,
    Fgt = 0x02,
    Flt = 0x03,
    Ugt = 0x04,
    Ult = 0x05,
    Igt = 0x06,
    Ilt = 0x07,
}

/// 10-byte extended `PREDICATE_COMPARE` condition codes (`AGX_APPLE9_PREDICATE_EXT_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9PredExtCond {
    Feq = 0x00,
    Fge = 0x02,
    Fle = 0x03,
    Ieq = 0x07,
}

/// 10-byte extended bitwise op on `r0..r95` (`pack_logic_extended`).
#[allow(clippy::too_many_arguments)]
pub fn encode_logic_ext(
    op: Apple9LogicOp,
    dst: u8,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("logic_ext", u64::from(dst)));
    }
    let (l0, l1) = if s0 == s1 && (live0 || live1) { (true, true) } else { (live0, live1) };
    let (b2, b4, b5) = match op {
        Apple9LogicOp::And => (0x1fu8, 0x00u8, 0x00u8),
        Apple9LogicOp::AndNot => (0x1eu8, 0x02u8, 0x00u8),
        Apple9LogicOp::Or => (0x1fu8, 0x02u8, 0x08u8),
        Apple9LogicOp::Xor => (0x1eu8, 0x02u8, 0x08u8),
    };
    let mut b = [0x0b, 0x05, b2, 0x01, b4, b5, 0, 0, 0, 0];
    if l1 {
        set_bits(&mut b, 21, 1, 1);
    }
    // scat2 dst (4..8, 22..24, 44)
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    // scat2 s0 (9..15, hi=40, cache=15, disc=19)
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    if l0 {
        set_bits(&mut b, 15, 1, 1);
        set_bits(&mut b, 19, 1, 0);
    }
    // scat2 s1 (25..31, hi=42, cache=31, disc=20)
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 42, 1, u64::from((s1 >> 6) & 1));
    if l1 {
        set_bits(&mut b, 31, 1, 1);
        set_bits(&mut b, 20, 1, 0);
    }
    set_dep_mask_45_61(&mut b, wait_mask)?;
    Ok(b)
}

/// Appends a 32-bit GPR-to-GPR move for full `r0..r95` (`4 B` when `dst < 64`, `10 B` otherwise).
pub fn push_mov_gpr(
    out: &mut Vec<u8>,
    dst: u8,
    src: u8,
    src_live: bool,
    wait_slot: u8,
) -> Result<(), IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("mov_gpr", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    if dst < 64 {
        out.extend_from_slice(&encode_mov4(
            dst,
            u16::from(src),
            false,
            false,
            false,
            false,
            src_live,
            !src_live,
            wait_slot,
        )?);
    } else {
        let mask = if wait_slot == 0 { 0 } else { 1u8 << (wait_slot - 1) };
        out.extend_from_slice(&encode_logic_ext(
            Apple9LogicOp::Or,
            dst,
            src,
            src,
            src_live,
            src_live,
            mask,
        )?);
    }
    Ok(())
}

/// Appends a `GET_SR` for any destination `r0..r95` (`4 B` for `< 64`, `8 B` for `64..96`).
pub fn push_get_sr32(out: &mut Vec<u8>, dst: u8, sr_sel: u16, slot: u8) -> Result<(), IsaError> {
    if dst < 64 {
        out.extend_from_slice(&super::isa::encode_get_sr32_lo(dst, sr_sel, slot)?);
    } else {
        out.extend_from_slice(&super::isa::encode_get_sr32_hi(dst, sr_sel, slot)?);
    }
    Ok(())
}

/// Appends a `PUB_MOV` copying `r(gpr_src) -> cr(cr_dst)` for full `cr0..cr255`, `r0..r95`.
pub fn push_pub_mov(
    out: &mut Vec<u8>,
    cr_dst: u8,
    gpr_src: u8,
    src_live: bool,
    slot: u8,
    wait_mask: u8,
) -> Result<(), IsaError> {
    if u16::from(cr_dst) >= APPLE9_PUB_COUNT || gpr_src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("pub_mov", u64::from(cr_dst)));
    }
    let slot0 = check_slot(slot)?;
    if cr_dst < 64 && slot == 1 && wait_mask.count_ones() <= 1 {
        let wait_slot = if wait_mask == 0 { 0 } else { wait_mask.trailing_zeros() as u8 + 1 };
        out.extend_from_slice(&super::isa::encode_pub_mov4(cr_dst, gpr_src, src_live, wait_slot)?);
    } else {
        // 10-byte PUB_MOV (`VirPackRule("PUB_MOV", 10, {0: 0x0B, 1: 0x01, 2: 0x27, 4: 0x42})`).
        let mut b = [0x0b, 0x01, 0x27, 0x00, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00];
        set_bits(&mut b, 4, 4, u64::from(cr_dst & 0x0f));
        set_bits(&mut b, 22, 2, u64::from((cr_dst >> 4) & 3));
        set_bits(&mut b, 44, 1, u64::from((cr_dst >> 6) & 1));
        set_bits(&mut b, 50, 1, u64::from((cr_dst >> 7) & 1));
        set_bits(&mut b, 9, 6, u64::from(gpr_src & 0x3f));
        set_bits(&mut b, 40, 1, u64::from((gpr_src >> 6) & 1));
        set_bits(&mut b, 15, 1, u64::from(src_live));
        set_bits(&mut b, 19, 1, u64::from(!src_live));
        set_bits(&mut b, 58, 3, u64::from(slot0));
        set_dep_mask_45_61(&mut b, wait_mask)?;
        out.extend_from_slice(&b);
    }
    Ok(())
}

/// 10-byte 32-bit integer subtract (`dst = s0 - (s1 << lsl)`, `lsl` in `0..=4`).
pub fn encode_isub(
    dst: u8,
    s0: u8,
    s1: u8,
    lsl: u8,
    live0: bool,
    live1: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    let mut b = super::isa::encode_iadd(dst, s0, s1, lsl, live0, live1, wait_mask)?;
    b[0] = 0x1f;
    Ok(b)
}

/// Appends a variable-count 32-bit shift (`ISHL`/`USHR` = 12 B, `ISHR` = 10 B).
#[allow(clippy::too_many_arguments)]
pub fn push_shift_var(
    out: &mut Vec<u8>,
    op: Apple9ShiftOp,
    dst: u8,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_mask: u8,
) -> Result<(), IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("shift_var", u64::from(dst)));
    }
    match op {
        Apple9ShiftOp::Shl | Apple9ShiftOp::Ushr => {
            let mut b = [0x27, 0x00, 0x54, 0x00, 0x02, 0x00, 0x00, 0x00, 0xf0, 0x10, 0x01, 0x00];
            set_bits(&mut b, 7, 1, u64::from(op == Apple9ShiftOp::Ushr));
            set_bits(&mut b, 25, 7, u64::from(dst));
            set_bits(&mut b, 42, 7, u64::from(s0));
            set_bits(&mut b, 51, 7, u64::from(s1));
            set_bits(&mut b, 72, 1, u64::from(!live0));
            set_bits(&mut b, 73, 1, u64::from(!live1));
            set_bits(&mut b, 82, 1, 1); // variable shift
            set_dep_mask_12_17(&mut b, wait_mask)?;
            out.extend_from_slice(&b);
        }
        Apple9ShiftOp::Ishr => {
            let mut b = [0xa7, 0x01, 0x54, 0x00, 0x02, 0x00, 0x00, 0x18, 0x62, 0x00];
            set_bits(&mut b, 25, 7, u64::from(dst));
            set_bits(&mut b, 42, 7, u64::from(s0));
            set_bits(&mut b, 51, 7, u64::from(s1));
            set_bits(&mut b, 61, 1, 0); // !variable = false
            set_bits(&mut b, 62, 1, u64::from(!live0));
            set_bits(&mut b, 63, 1, u64::from(!live1));
            set_bits(&mut b, 71, 1, 1); // variable = true
            set_dep_mask_12_17(&mut b, wait_mask)?;
            out.extend_from_slice(&b);
        }
    }
    Ok(())
}

/// 6-byte `HALF_CONV`: `widen = true` converts FP16 -> FP32, `false` converts FP32 -> FP16.
pub fn encode_half_conv(
    dst: u8,
    src: u8,
    widen: bool,
    dst_hi: bool,
    src_hi: bool,
    live0: bool,
    wait_slot: u8,
) -> Result<[u8; 6], IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("half_conv", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x01, 0x01, 0x1c, 0x81, 0x00, 0x02];
    set_bits(&mut b, 3, 1, u64::from(widen));
    set_bits(&mut b, 8, 1, u64::from(!widen));
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    set_bits(&mut b, 9, 6, u64::from(src & 0x3f));
    set_bits(&mut b, 40, 1, u64::from((src >> 6) & 1));
    set_bits(&mut b, 15, 1, u64::from(live0));
    set_bits(&mut b, 19, 1, u64::from(!live0));
    set_bits(&mut b, 34, 1, u64::from(dst_hi));
    set_bits(&mut b, 35, 1, u64::from(src_hi));
    set_bits(&mut b, 45, 3, u64::from(wait_slot));
    Ok(b)
}

/// 10-byte FP32 special / rounding op (`pack_fspecial`, `imm = 3`).
pub fn encode_fspecial(
    op: Apple9FSpecialOp,
    dst: u8,
    src: u8,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("fspecial", u64::from(dst)));
    }
    let (family, func, prec, round, reciprocal) = match op {
        Apple9FSpecialOp::Rcp => (1u8, 0u8, 0x48u8, 0x20u8, true),
        Apple9FSpecialOp::Rsqrt => (1, 1, 0x40, 0x00, false),
        Apple9FSpecialOp::SqrtFactor => (0, 1, 0x40, 0x00, false),
        Apple9FSpecialOp::SinFactor => (0, 3, 0x40, 0x00, false),
        Apple9FSpecialOp::Exp2 => (1, 2, 0x40, 0x00, false),
        Apple9FSpecialOp::Log2 => (0, 2, 0x40, 0x00, false),
        Apple9FSpecialOp::Floor => (0, 0, 0x40, 0x02, false),
        Apple9FSpecialOp::Ceil => (0, 0, 0x40, 0x04, false),
        Apple9FSpecialOp::Trunc => (0, 0, 0x40, 0x06, false),
        Apple9FSpecialOp::RoundEven => (0, 0, 0x40, 0x00, false),
    };
    let b6 = if reciprocal {
        if live0 { 0x00u8 } else { 0x10 }
    } else if live0 {
        0x90
    } else {
        0xb0
    };
    let mut b = [0x2f, 0x00, 0x54, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00];
    set_bits(&mut b, 7, 1, u64::from(family));
    set_bits(&mut b, 8, 8, u64::from(func));
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(src));
    set_bits(&mut b, 49, 7, u64::from(b6 >> 1));
    set_bits(&mut b, 56, 8, u64::from(prec));
    set_bits(&mut b, 64, 8, u64::from(round));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 8-byte 32-bit integer to FP32 conversion (`I2F32` / `U2F32`).
pub fn encode_i2f32(
    dst: u8,
    src: u8,
    signed: bool,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 8], IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("i2f32", u64::from(dst)));
    }
    let mut b = [0xa7, 0x07, 0x54, 0x00, 0x03, 0x00, 0x80, 0x00];
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(src));
    set_bits(&mut b, 50, 2, 3); // 32-bit int -> f32
    set_bits(&mut b, 53, 1, u64::from(!live0));
    set_bits(&mut b, 56, 8, if signed { 0x60 } else { 0x20 });
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 10-byte FP32 to 32-bit integer conversion (`F2I32` / `F2U32`).
pub fn encode_f2i32(
    dst: u8,
    src: u8,
    signed: bool,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("f2i32", u64::from(dst)));
    }
    let mut b = [0x27, 0x07, 0x54, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x00];
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(src));
    set_bits(&mut b, 49, 1, u64::from(live0));
    set_bits(&mut b, 50, 1, 1); // 32-bit wide destination
    set_bits(&mut b, 53, 1, u64::from(!live0));
    set_bits(&mut b, 56, 8, if signed { 0x48 } else { 0x08 });
    set_bits(&mut b, 64, 8, if signed { 0x03 } else { 0x02 });
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte two-source `MINMAX` (`FMIN`/`FMAX`/`IMIN`/`IMAX`/`UMIN`/`UMAX`, `r0..r95`).
#[allow(clippy::too_many_arguments)]
pub fn encode_minmax(
    op: Apple9MinMaxOp,
    dst: u8,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_slot: u8,
) -> Result<[u8; 6], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("minmax", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x02, 0x01, 0x1e, 0x05, op as u8, 0x00];
    set_bits(&mut b, 21, 1, 1);
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    if live0 {
        set_bits(&mut b, 15, 1, 1);
        set_bits(&mut b, 19, 1, 0);
    }
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 42, 1, u64::from((s1 >> 6) & 1));
    if live1 {
        set_bits(&mut b, 31, 1, 1);
        set_bits(&mut b, 20, 1, 0);
    }
    set_bits(&mut b, 45, 3, u64::from(wait_slot));
    Ok(b)
}

/// 10-byte 4-source compare-and-select: `dst = cmp(a, b) ? if_true : if_false`.
///
/// Note on `equality`:
/// - `Feq + true` = float `==`, `Fgt + true` = float `>=`.
/// - `Ilt + true` = integer `==` (verified on T8132; `Igt + true` is NOT equality).
#[allow(clippy::too_many_arguments)]
pub fn encode_select(
    cond: Apple9SelectCond,
    equality: bool,
    dst: u8,
    cmp_a: u8,
    cmp_b: u8,
    if_true: u8,
    if_false: u8,
    live_mask: u8,
    wait_slot: u8,
) -> Result<[u8; 10], IsaError> {
    let regs = [cmp_a, cmp_b, if_true, if_false];
    if dst >= APPLE9_GPR_COUNT || regs.iter().any(|&r| r >= APPLE9_GPR_COUNT) {
        return Err(invalid_field("select", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x02, 0x01, 0x1f, 0x01, 0x82, 0x00, cond as u8, 0x00, 0x80, 0x00];
    if equality {
        b[4] |= 0x04;
    }
    // scat4 dst (4..8, 22..24, 60)
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 60, 1, u64::from((dst >> 6) & 1));
    // scat4 gprs
    const LO: [usize; 4] = [9, 25, 41, 73];
    const CACHE: [usize; 4] = [15, 31, 47, 79];
    const DISC: [usize; 4] = [19, 20, 39, 71];
    const HI: [usize; 4] = [56, 58, 38, 70];
    for (s, &reg) in regs.iter().enumerate() {
        let live = (live_mask >> s) & 1 != 0;
        set_bits(&mut b, LO[s], 6, u64::from(reg & 0x3f));
        set_bits(&mut b, HI[s], 1, u64::from((reg >> 6) & 1));
        if live {
            set_bits(&mut b, CACHE[s], 1, 1);
            set_bits(&mut b, DISC[s], 1, 0);
        }
    }
    set_bits(&mut b, 61, 3, u64::from(wait_slot));
    Ok(b)
}

/// 10-byte extended `PREDICATE_COMPARE` (`FEQ`/`FGE`/`FLE`/`IEQ`, optional `invert`).
#[allow(clippy::too_many_arguments)]
pub fn encode_pred_cmp_ext(
    cond: Apple9PredExtCond,
    bank: u8,
    invert: bool,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_slot: u8,
) -> Result<[u8; 10], IsaError> {
    if bank >= 6 || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("pred_cmp_ext", u64::from(bank)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x0a, 0x00, 0x22, 0x00, 0x06, 0x00, cond as u8, 0x00, 0x00, 0x00];
    set_bits(&mut b, 4, 1, u64::from(invert));
    set_bits(&mut b, 5, 3, u64::from(bank));
    set_bits(&mut b, 8, 1, 1);
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 16, 1, 1); // extended form
    set_bits(&mut b, 19, 1, u64::from(!live0));
    set_bits(&mut b, 20, 1, u64::from(!live1));
    set_bits(&mut b, 24, 1, 1);
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 56, 1, u64::from((s0 >> 6) & 1));
    set_bits(&mut b, 58, 1, u64::from((s1 >> 6) & 1));
    set_bits(&mut b, 61, 3, u64::from(wait_slot));
    Ok(b)
}

/// 4-byte `LOOP_MASK_UPDATE` consuming predicate `bank` (`0..6`).
pub fn encode_loop_mask_update(bank: u8, invert: bool, wait_mask: u8) -> Result<[u8; 4], IsaError> {
    if bank >= 6 {
        return Err(invalid_field("loop_mask_update", u64::from(bank)));
    }
    let mut b = [0x8f, 0x04, 0x54, (0x02 + 4 * bank) | if invert { 0x20 } else { 0 }];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte `LOOP_MASK_POP`.
pub fn encode_loop_mask_pop(wait_mask: u8) -> Result<[u8; 6], IsaError> {
    let mut b = [0x0f, 0x06, 0x04, 0x02, 0x00, 0x00];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte async `ITER_FLAT`: writes 3 consecutive GPRs `dst..dst+3` on `slot`; the flat scalar
/// resides in `dst + 2` (`a9_iter_flat`).
pub fn encode_iter_flat(dst: u8, cf_slot: u8, slot: u8) -> Result<[u8; 6], IsaError> {
    if dst > APPLE9_GPR_COUNT - 3 || cf_slot >= 128 {
        return Err(invalid_field("iter_flat", u64::from(dst)));
    }
    let slot0 = check_slot(slot)?;
    let mut b = [0x1f, 0x03, 0x54, 0x00, 0x00, 0x00];
    set_bits(&mut b, 24, 7, u64::from(dst));
    set_bits(&mut b, 31, 9, u64::from(cf_slot));
    set_bits(&mut b, 40, 8, u64::from(slot0));
    Ok(b)
}

/// 8-byte `FMUL_PROJECT` (`dst = iter(cf_slot) * rcp_w`, paired with shade-7 perspective CF).
pub fn encode_fmul_project(
    dst: u8,
    s0: u8,
    s1: u8,
    cf_slot: u8,
    live0: bool,
    live1: bool,
) -> Result<[u8; 8], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT || cf_slot >= 128 {
        return Err(invalid_field("fmul_project", u64::from(cf_slot)));
    }
    let mut b = [0x09, 0x05, 0x1c, 0x01, 0x00, 0x00, 0x00, 0x00];
    set_bits(&mut b, 16, 3, 7);
    set_bits(&mut b, 21, 1, 1);
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    if live0 {
        set_bits(&mut b, 15, 1, 1);
        set_bits(&mut b, 19, 1, 0);
    }
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    if live1 {
        set_bits(&mut b, 31, 1, 1);
        set_bits(&mut b, 20, 1, 0);
    }
    // `bytes[5]` holds `cf_slot`; high register bits move to `bytes[7]`.
    b[5] = cf_slot;
    b[7] = ((s0 >> 6) & 1) | (((s1 >> 6) & 1) << 2) | (((dst >> 6) & 1) << 4);
    Ok(b)
}

/// 10-byte screen-space derivative (`dy = false` -> `dFdx`, `true` -> `dFdy`).
pub fn encode_derivative(
    dy: bool,
    dst: u8,
    src: u8,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("derivative", u64::from(dst)));
    }
    let mut b = [0x37, 0x05, 0x54, 0x00, 0x03, 0x00, 0x90, 0x40, 0x00, 0x00];
    set_bits(&mut b, 9, 1, u64::from(dy));
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(src));
    set_bits(&mut b, 49, 1, u64::from(live0));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 14-byte narrow 2D `TEXTURE_SAMPLE` using implicit derivatives (`mode = 0x0000`).
pub fn encode_texture_sample_2d_implicit(
    dst: u8,
    cr_coord: u8,
    tex_idx: u8,
    samp_idx: u8,
    slot: u8,
    wait_slot: u8,
) -> Result<[u8; 14], IsaError> {
    let mut b = super::isa::encode_texture_sample_2d_lod0(dst, cr_coord, tex_idx, samp_idx, slot, wait_slot)?;
    // Replace immediate LOD mode `0x0009` with implicit-LOD 2D mode `0x0000`.
    set_bits(&mut b, 48, 16, 0x0000);
    Ok(b)
}

/// 6-byte `COVERAGE` updating sample coverage / executing fragment discard from `cr_src`.
pub fn encode_coverage(cr_src: u8, wait_mask: u8) -> Result<[u8; 6], IsaError> {
    if u16::from(cr_src) >= APPLE9_PUB_COUNT {
        return Err(invalid_field("coverage", u64::from(cr_src)));
    }
    let mut b = [0x57, 0x04, 0x54, 0x00, 0x00, 0x01];
    set_bits(&mut b, 25, 8, u64::from(cr_src));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 14-byte `PACK_FORMAT` packing four FP32 channels `[r, g, b, a]` into `R10G10B10A2_UNORM`.
#[allow(clippy::too_many_arguments)]
pub fn encode_pack_rgb10a2(
    dst: u8,
    r: u8,
    g: u8,
    b_ch: u8,
    a: u8,
    live_mask: u8,
    wait_mask: u8,
) -> Result<[u8; 14], IsaError> {
    let srcs = [r, g, b_ch, a];
    if dst >= APPLE9_GPR_COUNT || srcs.iter().any(|&s| s >= APPLE9_GPR_COUNT) {
        return Err(invalid_field("pack_rgb10a2", u64::from(dst)));
    }
    let mut b = [0xa7, 0x06, 0x54, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xa0, 0x2a, 0x88, 0x24, 0x11];
    set_bits(&mut b, 25, 7, u64::from(dst));
    for (i, &s) in srcs.iter().enumerate() {
        let live = (live_mask >> i) & 1 != 0;
        set_bits(&mut b, 42 + 9 * i, 7, u64::from(s));
        set_bits(&mut b, 49 + 9 * i, 1, u64::from(live));
        set_bits(&mut b, 86 + i, 1, u64::from(!live));
    }
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// Appends an extended FP32 `FADD`/`FSUB`/`FMUL` supporting `abs`/`neg`/`sat` and 6-bit wait mask.
#[allow(clippy::too_many_arguments)]
pub fn push_float2_ext(
    out: &mut Vec<u8>,
    op: Apple9Float2Op,
    dst: u8,
    s0: u8,
    s1: u8,
    abs0: bool,
    neg0: bool,
    abs1: bool,
    neg1: bool,
    sat: bool,
    live0: bool,
    live1: bool,
    wait_mask: u8,
) -> Result<(), IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("float2_ext", u64::from(dst)));
    }
    if wait_mask & !0x3f != 0 {
        return Err(invalid_field("wait_mask", u64::from(wait_mask)));
    }
    let has_abs = abs0 || abs1;
    let extended = has_abs || neg0 || sat || wait_mask.count_ones() >= 2;
    if !extended && !neg1 {
        let wait_slot = if wait_mask == 0 { 0 } else { wait_mask.trailing_zeros() as u8 + 1 };
        out.extend_from_slice(&super::isa::encode_float2(op, dst, s0, s1, live0, live1, wait_slot)?);
        return Ok(());
    }
    let mut b = [0x09u8, 0x05, 0x1c, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0];
    set_bits(&mut b, 16, 3, if op == Apple9Float2Op::Fmul { 5 } else { 4 });
    if (op == Apple9Float2Op::Fsub) ^ neg1 {
        set_bits(&mut b, 43, 1, 1);
    }
    set_bits(&mut b, 21, 1, 1);
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    if live0 {
        set_bits(&mut b, 15, 1, 1);
        set_bits(&mut b, 19, 1, 0);
    }
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 42, 1, u64::from((s1 >> 6) & 1));
    if live1 {
        set_bits(&mut b, 31, 1, 1);
        set_bits(&mut b, 20, 1, 0);
    }
    if extended {
        set_bits(&mut b, 32, 2, if has_abs { 2 } else { 1 });
        set_bits(&mut b, 49, 1, u64::from(neg0));
        if has_abs {
            set_bits(&mut b, 64, 2, u64::from(abs0) | (u64::from(abs1) << 1));
        }
        if sat {
            set_bits(&mut b, 57, 1, 1);
        }
        set_dep_mask_45_61(&mut b, wait_mask)?;
        let len = if has_abs {
            if op == Apple9Float2Op::Fmul { 12 } else { 10 }
        } else {
            8
        };
        out.extend_from_slice(&b[..len]);
    } else {
        let wait_slot = if wait_mask == 0 { 0 } else { wait_mask.trailing_zeros() as u8 + 1 };
        set_bits(&mut b, 45, 3, u64::from(wait_slot));
        out.extend_from_slice(&b[..6]);
    }
    Ok(())
}

/// Appends an async per-invocation `SPILL_STORE` (`4 B` compact or `10 B` extended) into hardware
/// scratch word `word` (`0..=2047`, 32-bit word offset) on scoreboard `slot` (`1..=6`).
pub fn push_spill_store(
    out: &mut Vec<u8>,
    word: u16,
    src: u8,
    live: bool,
    slot: u8,
    wait_mask: u8,
) -> Result<(), IsaError> {
    if src >= APPLE9_GPR_COUNT || word >= 2048 {
        return Err(invalid_field("spill_store", u64::from(word)));
    }
    if wait_mask & !0x3f != 0 {
        return Err(invalid_field("wait_mask", u64::from(wait_mask)));
    }
    let slot0 = check_slot(slot)?;
    if word < 64 && slot == 1 && wait_mask.count_ones() <= 1 {
        let wait_slot = if wait_mask == 0 { 0 } else { wait_mask.trailing_zeros() as u8 + 1 };
        let mut b = [0x0bu8, 0x00, 0x01, 0x02];
        set_bits(&mut b, 4, 4, u64::from(word & 0x0f));
        set_bits(&mut b, 22, 2, u64::from((word >> 4) & 3));
        set_bits(&mut b, 9, 6, u64::from(src & 0x3f));
        set_bits(&mut b, 28, 1, u64::from((src >> 6) & 1));
        set_bits(&mut b, 19, 1, u64::from(!live));
        set_bits(&mut b, 29, 3, u64::from(wait_slot));
        out.extend_from_slice(&b);
    } else {
        let mut b = [0x0bu8, 0x01, 0x07, 0x00, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00];
        set_bits(&mut b, 4, 4, u64::from(word & 0x0f));
        set_bits(&mut b, 22, 2, u64::from((word >> 4) & 3));
        set_bits(&mut b, 44, 1, u64::from((word >> 6) & 1));
        set_bits(&mut b, 50, 4, u64::from((word >> 7) & 0x0f));
        set_bits(&mut b, 9, 6, u64::from(src & 0x3f));
        set_bits(&mut b, 40, 1, u64::from((src >> 6) & 1));
        set_bits(&mut b, 19, 1, u64::from(!live));
        set_bits(&mut b, 58, 3, u64::from(slot0));
        set_dep_mask_45_61(&mut b, wait_mask)?;
        out.extend_from_slice(&b);
    }
    Ok(())
}

/// Appends an async per-invocation `SPILL_LOAD` (`4 B` compact or `8 B` extended) from hardware
/// scratch word `word` (`0..=1023`, 32-bit word offset) into `dst` (`r0..r95`) on `slot` (`1..=6`).
pub fn push_spill_load(
    out: &mut Vec<u8>,
    dst: u8,
    word: u16,
    slot: u8,
    wait_mask: u8,
) -> Result<(), IsaError> {
    if dst >= APPLE9_GPR_COUNT || word >= 1024 {
        return Err(invalid_field("spill_load", u64::from(word)));
    }
    if wait_mask & !0x3f != 0 {
        return Err(invalid_field("wait_mask", u64::from(wait_mask)));
    }
    let slot0 = check_slot(slot)?;
    if dst < 64 && word < 64 && wait_mask == 0 {
        let mut b = [0x0cu8, 0x80, 0x00, 0x07];
        set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
        set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
        set_bits(&mut b, 9, 6, u64::from(word & 0x3f));
        set_bits(&mut b, 29, 3, u64::from(slot0));
        out.extend_from_slice(&b);
    } else {
        let mut b = [0x0cu8, 0x80, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00];
        set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
        set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
        set_bits(&mut b, 60, 1, u64::from((dst >> 6) & 1));
        set_bits(&mut b, 9, 6, u64::from(word & 0x3f));
        set_bits(&mut b, 33, 4, u64::from((word >> 6) & 0x0f));
        set_bits(&mut b, 29, 3, u64::from(slot0));
        set_dep_mask_45_61(&mut b, wait_mask)?;
        out.extend_from_slice(&b);
    }
    Ok(())
}

/// Static counts for one encoded stage, including `HALT` and excluding prefetch padding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Apple9StageStats {
    pub body_bytes: usize,
    pub instructions: usize,
    /// Standalone scoreboard waits. Inline dependency masks do not emit a wait instruction.
    pub waits: usize,
    pub texture_samples: usize,
    /// One per device read, independent of binding or vector width.
    pub device_loads: usize,
    /// Relative jumps, including both forward and backward targets.
    pub branches: usize,
}

/// Validates a stage and counts each encoded instruction once, independent of control flow.
pub fn apple9_stage_stats(bytes: &[u8]) -> Result<Apple9StageStats, &'static str> {
    let mut stats = Apple9StageStats::default();
    walk_apple9_stage(bytes, Some(&mut stats), |_, _| Ok(()))?;
    Ok(stats)
}

/// Validates an Apple9 shader binary in the compiler's emitted instruction subset: instruction
/// boundaries, signed relative branch targets, `HALT`, and `0x0006` trap padding.
pub fn validate_apple9_stage(bytes: &[u8]) -> Result<(), &'static str> {
    walk_apple9_stage(bytes, None, |_, _| Ok(()))
}

/// Visit complete instructions, including HALT, with their byte offsets. The stage-specific
/// checks share the compiler's instruction boundaries, branch checks and padding rules.
pub(super) fn walk_apple9_stage(
    bytes: &[u8],
    mut stats: Option<&mut Apple9StageStats>,
    mut visit: impl FnMut(usize, &[u8]) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut starts = Vec::new();
    let mut targets = Vec::new();
    let mut at = 0usize;
    while at + 2 <= bytes.len() {
        starts.push(at);
        let b0 = bytes[at];
        let b1 = bytes[at + 1];
        if b0 == 0x0e {
            if bytes.get(at..at + 4) != Some(&[0x0e, 0x00, 0x00, 0x00]) {
                return Err("malformed Apple9 HALT");
            }
            let pad = &bytes[at + 4..];
            if pad.len() % 2 != 0 || pad.chunks_exact(2).any(|w| w != [0x06, 0x00]) {
                return Err("invalid Apple9 trap padding");
            }
            for target in &targets {
                if starts.binary_search(target).is_err() {
                    return Err("Apple9 branch target outside instruction boundary");
                }
            }
            if let Some(stats) = stats {
                stats.body_bytes = at + 4;
                stats.instructions = starts.len();
                stats.branches = targets.len();
            }
            return visit(at, &bytes[at..at + 4]);
        }
        let b2 = *bytes.get(at + 2).unwrap_or(&0);
        let len = match b0 {
            0x06 => {
                if let Some(stats) = stats.as_deref_mut() {
                    stats.waits += usize::from(b1 >> 2 != 0);
                }
                2
            }
            0x0f => match b1 & 0x0f {
                0x00 | 0x01 => {
                    let tail = bytes.get(at + 3..at + 9).ok_or("truncated Apple9 branch")?;
                    let mut raw = 0u64;
                    for (i, &byte) in tail.iter().enumerate() {
                        raw |= u64::from(byte) << (8 * i);
                    }
                    // Sign-extend 48-bit displacement.
                    let disp = ((raw << 16) as i64) >> 16;
                    if (disp & 1) != 0 {
                        return Err("unaligned Apple9 branch displacement");
                    }
                    let target = at.checked_add_signed(disp as isize).ok_or("Apple9 branch overflow")?;
                    targets.push(target);
                    10
                }
                0x04 | 0x05 => 4,
                0x06 => 6,
                _ => return Err("unknown Apple9 0x0f control opcode"),
            },
            0x8f if (b1 & 0x0f) == 0x04 => 4,
            0x1f => match b1 & 0x0f {
                0x01 => 10,
                0x03 => 6,
                _ => return Err("unknown Apple9 0x1f opcode"),
            },
            0x9f => match b1 & 0x0f {
                0x00 => 12,
                0x01 => 10,
                _ => return Err("unknown Apple9 0x9f opcode"),
            },
            0x2f => match b1 & 0x0f {
                0x00 | 0x01 | 0x02 | 0x03 | 0x05 => 10,
                _ => return Err("unknown Apple9 0x2f opcode"),
            },
            0xaf => match b1 & 0x0f {
                0x00 | 0x01 | 0x02 => 10,
                _ => return Err("unknown Apple9 0xaf opcode"),
            },
            0x07 | 0x87 => 6,
            0x17 => 8,
            0x97 => 10,
            0x27 => match b1 & 0x0f {
                0x00 => 12,
                0x07 => 10,
                _ => return Err("unknown Apple9 0x27 opcode"),
            },
            0xa7 => match b1 & 0x0f {
                0x00 => 12,
                0x01 => 10,
                0x06 => 14,
                0x07 => 8,
                _ => return Err("unknown Apple9 0xa7 opcode"),
            },
            0x37 => 10,
            0x57 => match b1 & 0x0f {
                0x00 => 12,
                0x04 => 6,
                0x06 => 8,
                _ => return Err("unknown Apple9 0x57 opcode"),
            },
            0x67 => match b1 & 0x0f {
                0x00 => {
                    if let Some(stats) = stats.as_deref_mut() {
                        stats.device_loads += 1;
                    }
                    14
                }
                0x06 | 0x0e => 12,
                _ => return Err("unknown Apple9 0x67 opcode"),
            },
            0xe7 => match b1 & 0x0f {
                0x00 => 14,
                0x06 => 12,
                _ => return Err("unknown Apple9 0xe7 opcode"),
            },
            _ => match b0 & 0x0f {
                0x0b => {
                    if (b1 & 1) == 0 {
                        4
                    } else {
                        match b2 & 0x07 {
                            2..=4 => 4,
                            6 | 7 => 10,
                            _ => return Err("unknown Apple9 0x0b opcode"),
                        }
                    }
                }
                0x0c => match b2 & 0x07 {
                    0 => 4,
                    1 | 2 => 8,
                    _ => return Err("unknown Apple9 0x0c opcode"),
                },
                0x01 => 6,
                0x09 => match b2 & 0x07 {
                    4 | 5 => {
                        let b4 = *bytes.get(at + 4).ok_or("truncated Apple9 float2")?;
                        match b4 & 3 {
                            0 => 6,
                            1 => 8,
                            2 => if (b2 & 7) == 5 { 12 } else { 10 },
                            _ => return Err("unknown Apple9 float2 length"),
                        }
                    }
                    6 | 7 => 8,
                    _ => return Err("unknown Apple9 0x09 opcode"),
                },
                0x02 => match b2 & 0x07 {
                    6 => 6,
                    7 => 10,
                    _ => return Err("unknown Apple9 0x02 opcode"),
                },
                0x0a => if (b2 & 1) != 0 { 10 } else { 6 },
                _ if (b0 & 0x07) == 0x05 => {
                    if let Some(stats) = stats.as_deref_mut() {
                        stats.texture_samples += 1;
                    }
                    14
                }
                _ => return Err("unknown Apple9 opcode"),
            },
        };
        if at + len > bytes.len() {
            return Err("truncated Apple9 instruction");
        }
        visit(at, &bytes[at..at + len])?;
        at += len;
    }
    Err("Apple9 stage ends without HALT")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple9::isa::{encode_branch, encode_halt, encode_literal32, sr};

    #[test]
    fn stage_stats_count_instructions_through_halt() {
        use crate::apple9::isa::{
            encode_device_load_uniform, encode_device_store_uniform, encode_exec_mask_pop,
            encode_exec_mask_push, encode_pointer_load, encode_texture_sample_2d_lod0,
            encode_tile_load, encode_wait, Apple9Program,
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&encode_pointer_load(4, 0, 0, 2).unwrap());
        for binding in 0..3 {
            bytes.extend_from_slice(&encode_device_load_uniform(
                8, binding, 0, true, 32, 4, 2, 0, 1, true, 0x3f,
            ).unwrap());
        }
        bytes.extend_from_slice(&encode_device_store_uniform(8, 1, 0, true, 32, 4, 2, 0, 1).unwrap());
        bytes.extend_from_slice(&encode_tile_load(0, 0, 1, 1).unwrap());
        bytes.extend_from_slice(&encode_texture_sample_2d_lod0(0, 0, 0, 0, 2, 1).unwrap());
        bytes.extend_from_slice(&encode_texture_sample_2d_implicit(47, 2, 1, 1, 3, 2).unwrap());
        bytes.extend_from_slice(&encode_exec_mask_push(0, false, 1).unwrap());
        bytes.extend_from_slice(&encode_exec_mask_pop(2).unwrap());
        bytes.extend_from_slice(&encode_wait(0x3f).unwrap());
        bytes.extend_from_slice(&encode_branch(true, 20, 1).unwrap());
        bytes.extend_from_slice(&encode_branch(false, -10, 2).unwrap());
        bytes.extend_from_slice(&encode_halt());
        let expected = Apple9StageStats {
            body_bytes: bytes.len(),
            instructions: 14,
            waits: 1,
            texture_samples: 2,
            device_loads: 4,
            branches: 2,
        };
        assert_eq!(apple9_stage_stats(&bytes), Ok(expected));
        let padded = Apple9Program { bytes, publication_count: 0 }.finish_with_prefetch_pad();
        assert_eq!(apple9_stage_stats(&padded), Ok(expected));
    }

    #[test]
    fn stage_stats_reject_truncation_and_invalid_padding() {
        let mut bytes = encode_texture_sample_2d_implicit(4, 0, 0, 0, 1, 0).unwrap().to_vec();
        bytes.extend_from_slice(&encode_halt());
        for end in 0..bytes.len() {
            let err = validate_apple9_stage(&bytes[..end]).unwrap_err();
            assert_eq!(apple9_stage_stats(&bytes[..end]), Err(err));
        }
        bytes.extend_from_slice(&encode_halt());
        assert_eq!(apple9_stage_stats(&bytes), Err("invalid Apple9 trap padding"));
    }

    #[test]
    fn extended_isa_encodings_and_validator_match_mit_spec() {
        // I2F32 (signed) dst=r4 src=r2 live=true
        let i2f = encode_i2f32(4, 2, true, true, 0).unwrap();
        assert_eq!(i2f, [0xa7, 0x07, 0x54, 0x08, 0x03, 0x08, 0x8c, 0x60]);
        // F2I32 (unsigned) dst=r5 src=r3 live=false
        let f2u = encode_f2i32(5, 3, false, false, 0).unwrap();
        assert_eq!(f2u[0], 0x27);
        assert_eq!(f2u[7], 0x08);
        assert_eq!(f2u[8], 0x02);
        // FSPECIAL FRCP dst=r7 src=r1 live=false
        let rcp = encode_fspecial(Apple9FSpecialOp::Rcp, 7, 1, false, 0).unwrap();
        assert_eq!(rcp, [0xaf, 0x00, 0x54, 0x0e, 0x03, 0x04, 0x10, 0x48, 0x20, 0x00]);
        // FSPECIAL FFLOOR dst=r8 src=r2 live=true
        let flr = encode_fspecial(Apple9FSpecialOp::Floor, 8, 2, true, 0).unwrap();
        assert_eq!(flr, [0x2f, 0x00, 0x54, 0x10, 0x03, 0x08, 0x90, 0x40, 0x02, 0x00]);
        // FSPECIAL FSQRT_FACTOR dst=r1 src=r21 live=true
        let sqf = encode_fspecial(Apple9FSpecialOp::SqrtFactor, 1, 21, true, 0).unwrap();
        assert_eq!(sqf, [0x2f, 0x01, 0x54, 0x02, 0x03, 0x54, 0x90, 0x40, 0x00, 0x00]);
        // SELECT IEQ (ILT | EQUALITY)
        let sel = encode_select(Apple9SelectCond::Ilt, true, 9, 1, 2, 3, 4, 0xf, 0).unwrap();
        assert_eq!(sel[0] & 0x0f, 0x02);
        assert_eq!(sel[4] & 0x04, 0x04);
        assert_eq!(sel[6], 0x07);
        // ITER_FLAT dst=r1 cf=2 slot=1
        let itf = encode_iter_flat(1, 2, 1).unwrap();
        assert_eq!(itf, [0x1f, 0x03, 0x54, 0x01, 0x01, 0x00]);
        // FMUL_PROJECT dst=r64 s0=r65 s1=r66 cf=3
        let proj = encode_fmul_project(64, 65, 66, 3, true, true).unwrap();
        assert_eq!(proj[5], 3);
        assert_eq!(proj[7], 0x15);
        // DERIVATIVE dFdy dst=r10 src=r11
        let dy = encode_derivative(true, 10, 11, true, 0).unwrap();
        assert_eq!(dy[0], 0x37);
        assert_eq!(dy[1] & 0x0f, 0x07);
        // COVERAGE cr0
        let cov = encode_coverage(0, 0).unwrap();
        assert_eq!(cov, [0x57, 0x04, 0x54, 0x00, 0x00, 0x01]);
        // PACK_RGB10A2
        let p10 = encode_pack_rgb10a2(8, 4, 5, 6, 7, 0, 0).unwrap();
        assert_eq!(p10[0], 0xa7);
        assert_eq!(p10[13], 0x11);
        // SPILL_LOAD golden vector: dst=r4, word=0, slot=6 -> [0x4c, 0x80, 0x00, 0xa7]
        let mut spill_vec = Vec::new();
        push_spill_load(&mut spill_vec, 4, 0, 6, 0).unwrap();
        assert_eq!(spill_vec, [0x4c, 0x80, 0x00, 0xa7]);
        spill_vec.clear();
        push_spill_load(&mut spill_vec, 92, 70, 1, 0).unwrap();
        assert_eq!(spill_vec.len(), 8);
        spill_vec.clear();
        push_spill_store(&mut spill_vec, 0, 92, false, 1, 0).unwrap();
        assert_eq!(spill_vec.len(), 4);
        spill_vec.clear();
        push_spill_store(&mut spill_vec, 70, 95, false, 1, 0).unwrap();
        assert_eq!(spill_vec.len(), 10);

        // Assemble a program exercising every new opcode family + branch + HALT + pad and validate.
        let mut prog = Vec::new();
        push_spill_store(&mut prog, 0, 92, false, 1, 0).unwrap();
        push_spill_store(&mut prog, 70, 95, true, 2, 0x03).unwrap();
        push_spill_load(&mut prog, 4, 0, 6, 0).unwrap();
        push_spill_load(&mut prog, 92, 70, 1, 0).unwrap();
        push_get_sr32(&mut prog, 0, sr::VERTEX_ID, 1).unwrap();
        push_get_sr32(&mut prog, 70, sr::INSTANCE_ID, 1).unwrap();
        push_mov_gpr(&mut prog, 64, 0, true, 1).unwrap();
        push_pub_mov(&mut prog, 72, 64, true, 2, 0).unwrap();
        prog.extend_from_slice(&encode_isub(5, 64, 70, 0, true, true, 0).unwrap());
        push_shift_var(&mut prog, Apple9ShiftOp::Shl, 6, 5, 0, true, true, 0).unwrap();
        push_shift_var(&mut prog, Apple9ShiftOp::Ishr, 7, 6, 0, true, true, 0).unwrap();
        prog.extend_from_slice(&encode_half_conv(8, 7, false, false, false, true, 0).unwrap());
        prog.extend_from_slice(&encode_half_conv(9, 8, true, false, false, true, 0).unwrap());
        prog.extend_from_slice(&i2f);
        prog.extend_from_slice(&f2u);
        prog.extend_from_slice(&rcp);
        prog.extend_from_slice(&flr);
        prog.extend_from_slice(&encode_minmax(Apple9MinMaxOp::Fmin, 10, 4, 9, true, true, 0).unwrap());
        prog.extend_from_slice(&sel);
        prog.extend_from_slice(&encode_pred_cmp_ext(Apple9PredExtCond::Ieq, 0, false, 1, 2, true, true, 0).unwrap());
        prog.extend_from_slice(&encode_loop_mask_update(0, false, 0).unwrap());
        let br_at = prog.len();
        prog.extend_from_slice(&encode_branch(true, 10, 0).unwrap());
        let after_br = prog.len();
        assert_eq!(after_br - br_at, 10);
        prog.extend_from_slice(&encode_loop_mask_pop(0).unwrap());
        prog.extend_from_slice(&itf);
        prog.extend_from_slice(&proj);
        prog.extend_from_slice(&dy);
        prog.extend_from_slice(&cov);
        prog.extend_from_slice(&p10);
        prog.extend_from_slice(&encode_texture_sample_2d_implicit(4, 0, 0, 0, 2, 0).unwrap());
        push_float2_ext(&mut prog, Apple9Float2Op::Fmul, 11, 4, 5, true, false, false, true, true, true, true, 0).unwrap();
        prog.extend_from_slice(&encode_literal32(12, 0x3f80_0000).unwrap());
        prog.extend_from_slice(&encode_halt());
        while prog.len() % 128 != 0 {
            prog.extend_from_slice(&0x0006u16.to_le_bytes());
        }
        assert_eq!(validate_apple9_stage(&prog), Ok(()));
        // Corrupt first byte -> rejected
        let mut bad = prog.clone();
        bad[0] = 0xff;
        assert!(validate_apple9_stage(&bad).is_err());
        assert_eq!(apple9_stage_stats(&bad), Err("unknown Apple9 opcode"));
        // Bad branch target -> rejected
        let mut bad_br = prog;
        bad_br[br_at..br_at + 10].copy_from_slice(&encode_branch(true, 12, 0).unwrap());
        assert!(validate_apple9_stage(&bad_br).is_err());
        assert_eq!(apple9_stage_stats(&bad_br), Err("Apple9 branch target outside instruction boundary"));
    }
}
