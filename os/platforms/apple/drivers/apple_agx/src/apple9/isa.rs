// SPDX-License-Identifier: MIT OR Apache-2.0
//! Apple9 (`G16G`/`G17`) binary shader ISA encoders and verified bring-up shaders.
//!
//! Bit layouts follow MIT-licensed Mesa `src/gravity/compiler/agx_apple9_{encoding.h,isa.py,pack.c}`
//! and are unit-tested against the published golden vectors.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::desc::PixelFormat;
use crate::isa::IsaError;
use crate::payload::ComputeFillPattern;

pub use super::isa_ext::{
    apple9_stage_stats,
    encode_coverage, encode_derivative, encode_f2i32, encode_fmul_project, encode_fspecial,
    encode_half_conv, encode_i2f32, encode_isub, encode_iter_flat, encode_logic_ext,
    encode_loop_mask_pop, encode_loop_mask_update, encode_minmax, encode_pack_rgb10a2,
    encode_pred_cmp_ext, encode_select, encode_texture_sample_2d_implicit, push_float2_ext,
    push_get_sr32, push_mov_gpr, push_pub_mov, push_shift_var, push_spill_load, push_spill_store,
    validate_apple9_stage, Apple9FSpecialOp, Apple9LogicOp, Apple9MinMaxOp, Apple9PredExtCond,
    Apple9SelectCond, Apple9ShiftOp, Apple9StageStats,
};

/// Maximum architectural 32-bit GPR count on Apple9 (`r0..r95`).
pub const APPLE9_GPR_COUNT: u8 = 96;
/// Maximum publication / coordinate registers (`cr0..cr255`).
pub const APPLE9_PUB_COUNT: u16 = 256;
/// Required USC instruction prefetch pad past `HALT` (1 KiB of `0x0006` traps).
pub const APPLE9_PREFETCH_PAD_BYTES: usize = 1024;

/// Apple9 32-bit special register selectors (`GET_SR`, `datapath = 0x10` in bits `[13:8]`).
pub mod sr {
    pub const WORKGROUP_ID_X: u16 = 0x109c;
    pub const WORKGROUP_ID_Y: u16 = 0x109d;
    pub const TILE_ID_X: u16 = 0x109c;
    pub const TILE_ID_Y: u16 = 0x109d;
    pub const GLOBAL_ID_X: u16 = 0x10a0;
    pub const GLOBAL_ID_Y: u16 = 0x10a1;
    pub const GLOBAL_ID_Z: u16 = 0x10a2;
    pub const PIXEL_COORD_X: u16 = 0x10a0;
    pub const PIXEL_COORD_Y: u16 = 0x10a1;
    pub const SAMPLE_MASK: u16 = 0x10c2;
    pub const INSTANCE_ID: u16 = 0x10d8;
    pub const VERTEX_ID: u16 = 0x10dd;
}

/// Short predicate comparison conditions (`PREDICATE_COMPARE`, 6 B form).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9PredCond {
    Fgt = 0x02,
    Flt = 0x03,
    Ugt = 0x04,
    Ult = 0x05,
    Igt = 0x06,
    Ilt = 0x07,
}

/// 4-byte compact bitwise ops (`bitop4`, opcode `0x0b`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9Bitop {
    And = 2,
    Xor = 3,
    Or = 4,
}

/// 6-byte FP32 two-source arithmetic ops (`pack_float2`, opcode `0x09`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apple9Float2Op {
    Fadd,
    Fsub,
    Fmul,
}

/// `UNPACK_NORM` format mode constants (`agx_apple9_ir.h`).
pub mod unpack_mode {
    pub const SRGB8: u8 = 1;
    pub const SNORM16: u8 = 2;
    pub const SNORM8: u8 = 3;
    pub const UNORM16: u8 = 4;
    pub const SRGB8_LINEAR: u8 = 5;
    pub const UNORM8: u8 = 6;
}

#[inline]
pub(crate) fn set_bits(buf: &mut [u8], start: usize, width: usize, value: u64) {
    debug_assert!(width <= 64);
    debug_assert!(width == 64 || value < (1u64 << width));
    let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
    let v = value & mask;
    for bit in 0..width {
        let byte = (start + bit) / 8;
        let shift = (start + bit) % 8;
        buf[byte] &= !(1u8 << shift);
        buf[byte] |= (((v >> bit) & 1) as u8) << shift;
    }
}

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

/// 4-byte `HALT` / `STOP` (`0e 00 00 00`).
pub const fn encode_halt() -> [u8; 4] {
    [0x0e, 0x00, 0x00, 0x00]
}

/// 2-byte standalone scoreboard `WAIT(mask6)` (`mask6` in `1..=0x3f`).
pub fn encode_wait(mask6: u8) -> Result<[u8; 2], IsaError> {
    if mask6 == 0 || mask6 > 0x3f {
        return Err(invalid_field("wait_mask", u64::from(mask6)));
    }
    let mut b = [0x06, 0x00];
    set_bits(&mut b, 10, 6, u64::from(mask6));
    Ok(b)
}

/// 8-byte 32-bit literal materialization into `r0..r95` (`agx_apple9_encode_literal32`).
pub fn encode_literal32(dst: u8, value: u32) -> Result<[u8; 8], IsaError> {
    if dst >= APPLE9_GPR_COUNT {
        return Err(IsaError::RegisterOutOfRange { reg: dst, max: APPLE9_GPR_COUNT - 1 });
    }
    Ok([
        ((dst & 0x0f) << 4) | 0x0c,
        0x80 | (value as u8 & 0x7f),
        (((dst >> 4) & 3) << 6) | (((dst >> 6) & 1) << 3) | 0x02,
        ((value >> 24) as u8) & 0xfe,
        ((value >> 6) as u8) & 0x1e,
        ((value >> 9) as u8) & 0x0c,
        (value >> 13) as u8,
        ((value >> 21) as u8) & 0x0f,
    ])
}

/// 14-byte launch entry-table pointer load (`agx_apple9_encode_pointer_load`), pending on slot 2.
pub fn encode_pointer_load(dst: u8, base: u8, offset: u8, count: u8) -> Result<[u8; 14], IsaError> {
    if (count != 1 && count != 2) || usize::from(dst) > usize::from(APPLE9_GPR_COUNT) - 2 * usize::from(count) || base > 94 {
        return Err(invalid_field("pointer_load", u64::from(dst)));
    }
    Ok([
        0x67,
        0x00,
        0x54,
        dst << 1,
        base,
        0x00,
        0x00,
        0x00,
        if count == 2 { 0x57 } else { 0x59 },
        0x00,
        offset,
        0x40,
        0x26,
        0x00,
    ])
}

/// 10-byte signed relative branch (`any = true` -> `JMP_EXEC_ANY`, `false` -> `JMP_EXEC_NONE`).
pub fn encode_branch(any: bool, displacement: i64, wait_mask: u8) -> Result<[u8; 10], IsaError> {
    if (displacement & 1) != 0 || displacement < -(1i64 << 47) || displacement >= (1i64 << 47) {
        return Err(invalid_field("branch_disp", displacement as u64));
    }
    let mut b = [0u8; 10];
    b[0] = 0x0f;
    b[1] = if any { 0x00 } else { 0x01 };
    b[2] = 0x54;
    let raw = displacement as u64;
    for byte in 0..6 {
        b[3 + byte] = (raw >> (8 * byte)) as u8;
    }
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// Unified 4-byte 32-bit `MOV` / `ZERO` (`agx_apple9_encode_mov4`, opcode `0x0b`).
#[allow(clippy::too_many_arguments)]
pub fn encode_mov4(
    dst: u8,
    src: u16,
    is_zero: bool,
    dst_is_uniform_or_cr: bool,
    src_is_uniform: bool,
    dst_cache: bool,
    src_cache: bool,
    src_discard: bool,
    wait_slot: u8,
) -> Result<[u8; 4], IsaError> {
    if dst >= 64 || wait_slot > 6 {
        return Err(invalid_field("mov4.dst", u64::from(dst)));
    }
    if is_zero {
        if src != 0 || src_is_uniform || src_cache || src_discard || wait_slot != 0 {
            return Err(invalid_field("mov4.zero", u64::from(src)));
        }
    } else if src_is_uniform {
        if src >= 256 || dst_is_uniform_or_cr || src_cache || src_discard {
            return Err(invalid_field("mov4.uniform", u64::from(src)));
        }
    } else if src >= 128 || (src_cache && src_discard) {
        return Err(invalid_field("mov4.src", u64::from(src)));
    }
    let mut word = 0x0bu32;
    word |= u32::from(dst & 0x0f) << 4;
    if !is_zero {
        word |= u32::from(src & 0x3f) << 9;
        if !src_is_uniform {
            word |= u32::from(src_cache) << 15;
        }
        word |= 1u32 << 16;
        word |= if src_is_uniform { u32::from((src >> 6) & 1) } else { u32::from(src_discard) } << 19;
        word |= if src_is_uniform { u32::from((src >> 7) & 1) } else { u32::from((src >> 6) & 1) } << 28;
    }
    word |= u32::from(dst_cache) << 21;
    word |= u32::from((dst >> 4) & 3) << 22;
    word |= u32::from(dst_is_uniform_or_cr) << 26;
    word |= u32::from(src_is_uniform) << 27;
    word |= u32::from(wait_slot) << 29;
    Ok(word.to_le_bytes())
}

/// 4-byte launch argument transfer `r(src) -> cr(dst)` (`agx_apple9_encode_argument_word`).
pub fn encode_argument_word(dst: u8, src: u8, wait_slot2: bool) -> Result<[u8; 4], IsaError> {
    if dst >= 64 || src >= 64 {
        return Err(invalid_field("argument_word", u64::from(dst)));
    }
    encode_mov4(dst, u16::from(src), false, true, false, false, false, true, if wait_slot2 { 2 } else { 0 })
}

/// 4-byte `PUB_MOV` copying `r(src) -> cr(dst)` (`dst < 64`, produces on scoreboard slot 1).
pub fn encode_pub_mov4(cr_dst: u8, gpr_src: u8, src_live: bool, wait_slot: u8) -> Result<[u8; 4], IsaError> {
    if cr_dst >= 64 || gpr_src >= APPLE9_GPR_COUNT {
        return Err(invalid_field("pub_mov4", u64::from(cr_dst)));
    }
    encode_mov4(cr_dst, u16::from(gpr_src), false, true, false, true, src_live, !src_live, wait_slot)
}

/// 4-byte compact bitwise `AND`/`XOR`/`OR` on `r0..r63` (`agx_apple9_encode_bitop4`).
pub fn encode_bitop4(
    op: Apple9Bitop,
    dst: u8,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
) -> Result<[u8; 4], IsaError> {
    if dst >= 64 || s0 >= 64 || s1 >= 64 {
        return Err(invalid_field("bitop4", u64::from(dst)));
    }
    let (l0, l1) = if s0 == s1 { (live0 || live1, live0 || live1) } else { (live0, live1) };
    let mut word = 0x0bu32;
    word |= u32::from(dst & 0x0f) << 4;
    word |= 1u32 << 8;
    word |= u32::from(s0 & 0x3f) << 9;
    word |= u32::from(l0) << 15;
    word |= u32::from(op as u8) << 16;
    word |= u32::from(!l0) << 19;
    word |= u32::from(!l1) << 20;
    word |= 1u32 << 21; // dst_cache
    word |= u32::from((dst >> 4) & 3) << 22;
    word |= 1u32 << 24;
    word |= u32::from(s1 & 0x3f) << 25;
    word |= u32::from(l1) << 31;
    Ok(word.to_le_bytes())
}

/// 10-byte extended bitwise op with an 8-bit unsigned immediate (`IAND`/`IOR`/`IXOR`).
pub fn encode_logic_imm_u8(
    op: Apple9Bitop,
    dst: u8,
    s0: u8,
    imm8: u8,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || wait_mask > 0x3f {
        return Err(invalid_field("logic_imm_u8", u64::from(dst)));
    }
    let (b2, b4, b5) = match op {
        Apple9Bitop::And => (0x1fu8, 0x00u8, 0x00u8),
        Apple9Bitop::Or => (0x1fu8, 0x02u8, 0x08u8),
        Apple9Bitop::Xor => (0x1eu8, 0x02u8, 0x08u8),
    };
    let mut b = [0x0b, 0x05, b2, 0x01, b4, b5, 0, 0, 0, 0];
    // Scattered dst (scat2: 4..8, 22..24, 44).
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    // Scattered s0 (lo=9, cache=15, disc=19, file=39=0, hi=40).
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 15, 1, u64::from(live0));
    set_bits(&mut b, 19, 1, u64::from(!live0));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    // Inline u8 immediate (a9_scat2_imm_u8 with b24=true).
    set_bits(&mut b, 21, 1, 0);
    set_bits(&mut b, 20, 1, u64::from(imm8 >> 7));
    set_bits(&mut b, 24, 1, 1);
    set_bits(&mut b, 25, 6, u64::from((imm8 >> 1) & 0x3f));
    set_bits(&mut b, 31, 1, 1);
    set_bits(&mut b, 36, 1, u64::from(imm8 & 1));
    set_bits(&mut b, 41, 1, 1);
    set_bits(&mut b, 42, 1, 0);
    // DEP_MASK_45_47_61_63
    set_bits(&mut b, 45, 3, u64::from(wait_mask & 7));
    set_bits(&mut b, 61, 3, u64::from((wait_mask >> 3) & 7));
    Ok(b)
}

/// 4-byte 32-bit `GET_SR` (`dst < 64`, produces on scoreboard `slot` in `1..=6`).
pub fn encode_get_sr32_lo(dst: u8, sr_sel: u16, slot: u8) -> Result<[u8; 4], IsaError> {
    if dst >= 64 || ((sr_sel >> 8) & 0xc0) != 0 {
        return Err(invalid_field("get_sr32_lo", u64::from(sr_sel)));
    }
    let slot0 = check_slot(slot)?;
    let mut b = [0x0c, 0x00, 0x00, 0x06];
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 8, 8, u64::from(sr_sel & 0xff));
    set_bits(&mut b, 16, 6, u64::from((sr_sel >> 8) & 0x3f));
    set_bits(&mut b, 29, 3, u64::from(slot0));
    Ok(b)
}

/// 8-byte 32-bit `GET_SR` (`dst < 96`, produces on scoreboard `slot` in `1..=6`).
pub fn encode_get_sr32_hi(dst: u8, sr_sel: u16, slot: u8) -> Result<[u8; 8], IsaError> {
    if dst >= APPLE9_GPR_COUNT || ((sr_sel >> 8) & 0xc1) != 0 {
        return Err(invalid_field("get_sr32_hi", u64::from(sr_sel)));
    }
    let slot0 = check_slot(slot)?;
    let mut b = [0x0c, 0x00, 0x01, 0x06, 0, 0, 0, 0];
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 60, 1, u64::from((dst >> 6) & 1));
    set_bits(&mut b, 8, 8, u64::from(sr_sel & 0xff));
    set_bits(&mut b, 17, 5, u64::from((sr_sel >> 9) & 0x1f));
    set_bits(&mut b, 29, 3, u64::from(slot0));
    Ok(b)
}

/// 10-byte 32-bit integer add (`dst = s0 + (s1 << lsl)`, `lsl` in `0..=4`).
pub fn encode_iadd(
    dst: u8,
    s0: u8,
    s1: u8,
    lsl: u8,
    live0: bool,
    live1: bool,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT || lsl > 4 {
        return Err(invalid_field("iadd", u64::from(dst)));
    }
    let mut b = [0x9f, 0x01, 0x54, 0, 0x02, 0, 0, 0xa8, 0x17, 0x05];
    set_bits(&mut b, 25, 7, u64::from(dst));
    // s0: value=42, live=49, disc=65, file=72=1
    set_bits(&mut b, 42, 7, u64::from(s0));
    set_bits(&mut b, 49, 1, u64::from(live0));
    set_bits(&mut b, 65, 1, u64::from(!live0));
    set_bits(&mut b, 72, 1, 1);
    // s1: value=51, live=58, disc=66, file=74=1
    set_bits(&mut b, 51, 7, u64::from(s1));
    set_bits(&mut b, 58, 1, u64::from(live1));
    set_bits(&mut b, 66, 1, u64::from(!live1));
    set_bits(&mut b, 74, 1, 1);
    if lsl != 0 {
        set_bits(&mut b, 64, 1, 0);
        set_bits(&mut b, 62, 1, u64::from(lsl & 1));
        set_bits(&mut b, 76, 1, u64::from((lsl >> 1) & 1));
    }
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 12-byte 32-bit integer multiply-add (`dst = s0 * s1 + s2`).
#[allow(clippy::too_many_arguments)]
pub fn encode_imad(
    dst: u8,
    s0: u8,
    s1: u8,
    s2: u8,
    live0: bool,
    live1: bool,
    live2: bool,
    wait_mask: u8,
) -> Result<[u8; 12], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT || s2 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("imad", u64::from(dst)));
    }
    let mut b = [0x9f, 0x00, 0x54, 0, 0x02, 0, 0, 0, 0xd0, 0x2f, 0x2a, 0];
    set_bits(&mut b, 25, 7, u64::from(dst));
    for (idx, (reg, live)) in [(s0, live0), (s1, live1), (s2, live2)].into_iter().enumerate() {
        let vb = 42 + 9 * idx;
        set_bits(&mut b, vb, 7, u64::from(reg));
        set_bits(&mut b, vb + 7, 1, u64::from(live));
        set_bits(&mut b, 73 + idx, 1, u64::from(!live));
        set_bits(&mut b, 81 + 2 * idx, 1, 1);
    }
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 12-byte logical shift left/right by a 5-bit immediate (`is_ushr = false` -> `ISHL`, `true` -> `USHR`).
pub fn encode_shift_imm(
    is_ushr: bool,
    dst: u8,
    s0: u8,
    shift5: u8,
    width6: u8,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 12], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || shift5 > 31 || width6 > 63 {
        return Err(invalid_field("shift_imm", u64::from(shift5)));
    }
    let mut b = [0x27, 0x00, 0x54, 0x00, 0x02, 0x00, 0x00, 0x00, 0xf0, 0x10, 0x01, 0x00];
    set_bits(&mut b, 7, 1, u64::from(is_ushr));
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(s0));
    set_bits(&mut b, 50, 5, u64::from(shift5));
    set_bits(&mut b, 72, 1, u64::from(!live0));
    set_bits(&mut b, 84, 6, u64::from(width6));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte short `PREDICATE_COMPARE` (`bank` in `0..6`, GPR vs GPR, optional wait slot `0..=6`).
#[allow(clippy::too_many_arguments)]
pub fn encode_pred_cmp_short(
    cond: Apple9PredCond,
    bank: u8,
    invert: bool,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_slot: u8,
) -> Result<[u8; 6], IsaError> {
    if bank >= 6 || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("pred_cmp", u64::from(bank)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x0a, 0x00, 0x22, 0x00, 0x00, 0x00];
    set_bits(&mut b, 4, 1, u64::from(invert));
    set_bits(&mut b, 5, 3, u64::from(bank));
    set_bits(&mut b, 8, 1, 1); // 32-bit w0
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 19, 1, u64::from(!live0));
    set_bits(&mut b, 20, 1, u64::from(!live1));
    set_bits(&mut b, 24, 1, 1); // 32-bit w1
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 32, 8, u64::from(cond as u8));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    set_bits(&mut b, 42, 1, u64::from((s1 >> 6) & 1));
    set_bits(&mut b, 45, 3, u64::from(wait_slot));
    Ok(b)
}

/// 4-byte `EXEC_MASK_PUSH` consuming predicate `bank` (`0..6`).
pub fn encode_exec_mask_push(bank: u8, invert: bool, wait_mask: u8) -> Result<[u8; 4], IsaError> {
    if bank >= 6 {
        return Err(invalid_field("exec_mask_push", u64::from(bank)));
    }
    let mut b = [0x0f, 0x05, 0x54, (0x01 + 4 * bank) | if invert { 0x20 } else { 0 }];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte `EXEC_MASK_POP` (depth 1).
pub fn encode_exec_mask_pop(wait_mask: u8) -> Result<[u8; 6], IsaError> {
    let mut b = [0x0f, 0x06, 0x04, 0x01, 0x00, 0x00];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// Apple9 device transfers. A pair of 16-bit components occupies one GPR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceFormat {
    bits: u8,
    components: u8,
    code: u8,
}

impl DeviceFormat {
    pub const ALL: [Self; 8] = [
        Self { bits: 8, components: 1, code: 0x21 },
        Self { bits: 16, components: 1, code: 0x01 },
        Self { bits: 16, components: 2, code: 0x09 },
        Self { bits: 16, components: 4, code: 0x07 },
        Self { bits: 32, components: 1, code: 0x11 },
        Self { bits: 32, components: 2, code: 0x19 },
        Self { bits: 32, components: 3, code: 0x1d },
        Self { bits: 32, components: 4, code: 0x17 },
    ];

    pub fn new(bits: u8, components: u8) -> Result<Self, IsaError> {
        Self::ALL.into_iter().find(|f| f.bits == bits && f.components == components)
            .ok_or_else(|| invalid_field("device_mem_fmt", u64::from(bits)))
    }

    pub(super) fn decode(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.code == code)
    }

    pub const fn bits(self) -> u8 { self.bits }
    pub const fn components(self) -> u8 { self.components }
    pub const fn registers(self) -> u8 {
        (self.bits * self.components).div_ceil(32)
    }
}

/// 14-byte `DEVICE_LOAD` using a uniform pointer-pair binding (`binding = 0` -> `u0_u1`, `1` -> `u2_u3`, `2` -> `u4_u5`).
#[allow(clippy::too_many_arguments)]
pub fn encode_device_load_uniform(
    dst: u8,
    binding: u8,
    idx_reg: u8,
    idx_live: bool,
    bits: u8,
    comps: u8,
    index_shift: u8,
    byte_offset: u16,
    slot: u8,
    has_next: bool,
    wait_mask: u8,
) -> Result<[u8; 14], IsaError> {
    let fmt = DeviceFormat::new(bits, comps)?;
    if dst > APPLE9_GPR_COUNT - fmt.registers() || idx_reg >= APPLE9_GPR_COUNT || index_shift > 4 {
        return Err(invalid_field("device_load", u64::from(dst)));
    }
    let slot0 = check_slot(slot)?;
    let enc_idx = if idx_live { idx_reg } else { 0x80 | idx_reg };
    let mut b = [0u8; 14];
    b[0] = 0x67;
    b[2] = 0x44;
    b[11] = 0x40;
    set_bits(&mut b, 20, 1, u64::from(has_next));
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 32, 8, u64::from(binding));
    set_bits(&mut b, 40, 8, u64::from(enc_idx));
    set_bits(&mut b, 53, 1, 1); // has_idx
    set_bits(&mut b, 64, 6, u64::from(fmt.code));
    set_bits(&mut b, 70, 3, u64::from(slot0));
    set_bits(&mut b, 96, 8, 0x40); // base tail
    // pack_memory_address for DEVICE_LOAD: base = 75
    set_bits(&mut b, 77, 16, u64::from(byte_offset));
    set_bits(&mut b, 97, 3, u64::from(if index_shift == 4 { 0 } else { index_shift + 1 }));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 14-byte `DEVICE_STORE` using a uniform pointer-pair binding (`binding = 1` -> `u2_u3`).
#[allow(clippy::too_many_arguments)]
pub fn encode_device_store_uniform(
    data_reg: u8,
    binding: u8,
    idx_reg: u8,
    release_idx: bool,
    bits: u8,
    comps: u8,
    index_shift: u8,
    byte_offset: u16,
    wait_mask: u8,
) -> Result<[u8; 14], IsaError> {
    let fmt = DeviceFormat::new(bits, comps)?;
    if data_reg > APPLE9_GPR_COUNT - fmt.registers() || idx_reg >= APPLE9_GPR_COUNT || index_shift > 4 {
        return Err(invalid_field("device_store", u64::from(data_reg)));
    }
    let mut b = [0u8; 14];
    b[0] = 0xe7;
    b[2] = 0x54;
    b[6] = 0x20;
    set_bits(&mut b, 25, 7, u64::from(data_reg));
    set_bits(&mut b, 32, 8, u64::from(binding));
    set_bits(&mut b, 40, 8, u64::from(idx_reg));
    set_bits(&mut b, 48, 1, u64::from(release_idx));
    set_bits(&mut b, 64, 8, u64::from(fmt.code));
    set_bits(&mut b, 88, 8, 0x10);
    set_bits(&mut b, 96, 8, 0x10);
    // pack_memory_address for DEVICE_STORE: base = 73
    set_bits(&mut b, 75, 16, u64::from(byte_offset));
    set_bits(&mut b, 95, 3, u64::from(if index_shift == 4 { 0 } else { index_shift + 1 }));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 8-byte `VARY_STORE` exporting publication register `cr_src` to UVS `slot`.
pub fn encode_vary_store(cr_src: u8, uvs_slot: u16, wait_mask: u8) -> Result<[u8; 8], IsaError> {
    if uvs_slot >= 512 {
        return Err(invalid_field("uvs_slot", u64::from(uvs_slot)));
    }
    let mut b = [0x57, 0x06, 0x54, 0x00, 0x00, 0x40, 0x00, 0x00];
    set_bits(&mut b, 25, 8, u64::from(cr_src));
    set_bits(&mut b, 37, 9, u64::from(uvs_slot));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 10-byte pixel-center linear `ITER` (`dst = interpolate(cf_slot)`).
pub fn encode_iter_linear(dst: u8, cf_slot: u8) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || cf_slot >= 128 {
        return Err(invalid_field("iter_linear", u64::from(cf_slot)));
    }
    let mut b = [0x2f, 0x05, 0x54, 0x00, 0x03, 0x00, 0x00, 0x02, 0x10, 0x00];
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 41, 7, u64::from(cf_slot));
    Ok(b)
}

/// 14-byte narrow 2D `TEXTURE_SAMPLE` at explicit immediate LOD `0.0` (4 channels RGBA -> `dst..dst+4`).
pub fn encode_texture_sample_2d_lod0(
    dst: u8,
    cr_coord: u8,
    tex_idx: u8,
    samp_idx: u8,
    slot: u8,
    wait_slot: u8,
) -> Result<[u8; 14], IsaError> {
    if dst >= 64 || dst > APPLE9_GPR_COUNT - 4 || cr_coord >= 32 || (cr_coord & 1) != 0 || tex_idx >= 32 || samp_idx >= 17 {
        return Err(invalid_field("texture_sample", u64::from(dst)));
    }
    let tag = check_slot(slot)?;
    check_wait_slot(wait_slot)?;
    let mut b = [0u8; 14];
    b[0] = 0x05;
    b[1] = 0x80;
    b[2] = 0x0c;
    b[3] = 0xa0;
    b[4] = 0x10;
    b[12] = 0x01;
    // dst: (3,5), (22,1)
    set_bits(&mut b, 3, 5, u64::from(dst & 0x1f));
    set_bits(&mut b, 22, 1, u64::from((dst >> 5) & 1));
    // coord: (8,3), (24,2)
    set_bits(&mut b, 8, 3, u64::from(cr_coord & 7));
    set_bits(&mut b, 24, 2, u64::from((cr_coord >> 3) & 3));
    // tex: (71,1), (11,4), (68,3)
    set_bits(&mut b, 71, 1, u64::from(tex_idx & 1));
    set_bits(&mut b, 11, 4, u64::from((tex_idx >> 1) & 0x0f));
    set_bits(&mut b, 68, 3, u64::from((tex_idx >> 5) & 7));
    // samp: (72,1), (32,4)
    set_bits(&mut b, 72, 1, u64::from(samp_idx & 1));
    set_bits(&mut b, 32, 4, u64::from((samp_idx >> 1) & 0x0f));
    // sel = selectors[0xf] = 7 -> (27,2)=3, (37,1)=1, (86,1)=0
    set_bits(&mut b, 27, 2, 3);
    set_bits(&mut b, 37, 1, 1);
    set_bits(&mut b, 86, 1, 0);
    // dep index 39..41
    set_bits(&mut b, 39, 3, u64::from(wait_slot));
    // producer tag
    set_bits(&mut b, 42, 3, u64::from(tag));
    set_bits(&mut b, 45, 3, u64::from(tag));
    // imm_lod = true, uq4.2 = 0 -> mode = 0x0009, b10 = 0x10, b11 = 0
    set_bits(&mut b, 48, 16, 0x0009);
    set_bits(&mut b, 80, 6, 0x10);
    set_bits(&mut b, 88, 8, 0x00);
    Ok(b)
}

/// 10-byte `PACK_NORM_PART` (`pair = 0` low half, `1` high half; `b9 = 0xc2` for UNORM8).
pub fn encode_pack_norm_part(
    dst: u8,
    s0: u8,
    s1: u8,
    pair_hi: bool,
    b9: u8,
    wait_mask: u8,
) -> Result<[u8; 10], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("pack_norm_part", u64::from(dst)));
    }
    let mut b = [0x97, 0x04, 0x54, 0x00, 0x02, 0x00, 0x00, 0x00, 0x44, b9];
    set_bits(&mut b, 24, 1, u64::from(pair_hi));
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 42, 7, u64::from(s0));
    set_bits(&mut b, 51, 7, u64::from(s1));
    // Both sources are 32-bit FP32 -> field value 2 at bits 59..60 and 61..62.
    set_bits(&mut b, 59, 2, 2);
    set_bits(&mut b, 61, 2, 2);
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 20-byte `PACK_UNORM_4X8`: packs four FP32 channels `[r, g, b, a]` into one `RGBA8` `u32` word.
pub fn encode_pack_unorm_4x8(
    dst: u8,
    r: u8,
    g: u8,
    b_ch: u8,
    a: u8,
    wait_mask: u8,
) -> Result<[u8; 20], IsaError> {
    if dst == r || dst == g || dst == b_ch || dst == a {
        return Err(invalid_field("pack_unorm_4x8", u64::from(dst)));
    }
    let lo = encode_pack_norm_part(dst, r, g, false, 0xc2, wait_mask)?;
    let hi = encode_pack_norm_part(dst, b_ch, a, true, 0xc2, 0)?;
    let mut out = [0u8; 20];
    out[..10].copy_from_slice(&lo);
    out[10..].copy_from_slice(&hi);
    Ok(out)
}

/// 6-byte `TILE_ACCESS` (`0x600` color preamble, `0x700` EOT image preamble, `0x80c` exclusive tile lock).
pub fn encode_tile_access(mode: u16) -> Result<[u8; 6], IsaError> {
    if !(mode == 0x600 || mode == 0x700 || mode == 0xf00 || mode == 1 || (mode & !0xfc) == 0x800) {
        return Err(invalid_field("tile_access", u64::from(mode)));
    }
    Ok([0x87, 0x02, 0x54, (mode & 0xff) as u8, (mode >> 8) as u8, 0x00])
}

/// 6-byte `TILE_FENCE` (`0x020c` tile lock release, `0x0300` block-image-store drain).
pub fn encode_tile_fence(mode: u16, wait_mask: u8) -> Result<[u8; 6], IsaError> {
    if !(mode == 0x300 || mode == 1 || (mode & !0xfc) == 0 || (mode & !0xfc) == 0x200) {
        return Err(invalid_field("tile_fence", u64::from(mode)));
    }
    let mut b = [0x07, 0x02, 0x54, (mode & 0xff) as u8, (mode >> 8) as u8, 0x00];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte FP32 `FADD`/`FSUB`/`FMUL` (`pack_float2`, optional wait slot `0..=6`).
#[allow(clippy::too_many_arguments)]
pub fn encode_float2(
    op: Apple9Float2Op,
    dst: u8,
    s0: u8,
    s1: u8,
    live0: bool,
    live1: bool,
    wait_slot: u8,
) -> Result<[u8; 6], IsaError> {
    if dst >= APPLE9_GPR_COUNT || s0 >= APPLE9_GPR_COUNT || s1 >= APPLE9_GPR_COUNT {
        return Err(invalid_field("float2", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x09u8, 0x05, 0x1c, 0x01, 0x00, 0x00];
    set_bits(&mut b, 16, 3, if op == Apple9Float2Op::Fmul { 5 } else { 4 });
    if op == Apple9Float2Op::Fsub {
        set_bits(&mut b, 43, 1, 1);
    }
    set_bits(&mut b, 21, 1, 1);
    // scat2 dst (hi=44)
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 44, 1, u64::from((dst >> 6) & 1));
    // scat2 s0 (lo=9, cache=15, disc=19, hi=40)
    set_bits(&mut b, 9, 6, u64::from(s0 & 0x3f));
    set_bits(&mut b, 40, 1, u64::from((s0 >> 6) & 1));
    if live0 {
        set_bits(&mut b, 15, 1, 1);
        set_bits(&mut b, 19, 1, 0);
    }
    // scat2 s1 (lo=25, cache=31, disc=20, hi=42)
    set_bits(&mut b, 25, 6, u64::from(s1 & 0x3f));
    set_bits(&mut b, 42, 1, u64::from((s1 >> 6) & 1));
    if live1 {
        set_bits(&mut b, 31, 1, 1);
        set_bits(&mut b, 20, 1, 0);
    }
    set_bits(&mut b, 45, 3, u64::from(wait_slot));
    Ok(b)
}

/// 8-byte FP32 `FFMA` (`dst = s0 * s1 + s2`, optional wait slot `0..=6`).
#[allow(clippy::too_many_arguments)]
pub fn encode_ffma(
    dst: u8,
    s0: u8,
    s1: u8,
    s2: u8,
    live0: bool,
    live1: bool,
    live2: bool,
    wait_slot: u8,
) -> Result<[u8; 8], IsaError> {
    if dst >= APPLE9_GPR_COUNT
        || s0 >= APPLE9_GPR_COUNT
        || s1 >= APPLE9_GPR_COUNT
        || s2 >= APPLE9_GPR_COUNT
    {
        return Err(invalid_field("ffma", u64::from(dst)));
    }
    check_wait_slot(wait_slot)?;
    let mut b = [0x09u8, 0x01, 0x1e, 0x05, 0x81, 0x08, 0x02, 0x00];
    set_bits(&mut b, 21, 1, 1);
    // scat4 dst (hi=60)
    set_bits(&mut b, 4, 4, u64::from(dst & 0x0f));
    set_bits(&mut b, 22, 2, u64::from((dst >> 4) & 3));
    set_bits(&mut b, 60, 1, u64::from((dst >> 6) & 1));
    // scat4 gprs (lo=[9,25,41], cache=[15,31,47], disc=[19,20,39], hi=[56,58,38])
    const LO: [usize; 3] = [9, 25, 41];
    const CACHE: [usize; 3] = [15, 31, 47];
    const DISC: [usize; 3] = [19, 20, 39];
    const HI: [usize; 3] = [56, 58, 38];
    for (s, (r, live)) in [(s0, live0), (s1, live1), (s2, live2)].into_iter().enumerate() {
        set_bits(&mut b, LO[s], 6, u64::from(r & 0x3f));
        set_bits(&mut b, HI[s], 1, u64::from((r >> 6) & 1));
        if live {
            set_bits(&mut b, CACHE[s], 1, 1);
            set_bits(&mut b, DISC[s], 1, 0);
        }
    }
    set_bits(&mut b, 61, 3, u64::from(wait_slot));
    Ok(b)
}

/// 8-byte `UNPACK_NORM`: unpacks two packed 8-bit channels from `src` into 2 consecutive FP32
/// GPRs `dst..dst+2` (`high_half = false` -> low 2 bytes `[R, G]`, `true` -> high 2 bytes `[B, A]`).
pub fn encode_unpack_norm(
    dst: u8,
    src: u8,
    high_half: bool,
    mode: u8,
    live0: bool,
    wait_mask: u8,
) -> Result<[u8; 8], IsaError> {
    if dst > APPLE9_GPR_COUNT - 2 || src >= APPLE9_GPR_COUNT || mode > 7 {
        return Err(invalid_field("unpack_norm", u64::from(dst)));
    }
    let mut b = [0x17u8, 0x04, 0x54, 0x00, 0x00, 0x00, 0x04, 0x8a];
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 41, 1, u64::from(high_half));
    set_bits(&mut b, 42, 7, u64::from(src));
    set_bits(&mut b, 49, 1, u64::from(live0));
    set_bits(&mut b, 52, 1, u64::from(!live0));
    set_bits(&mut b, 60, 3, u64::from(mode));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 12-byte 1x MSAA `TILE_LOAD` reading tilebuffer word `word_offset` into `dst` (async on `slot`).
pub fn encode_tile_load(
    dst: u8,
    word_offset: u8,
    slot: u8,
    wait_mask: u8,
) -> Result<[u8; 12], IsaError> {
    if dst >= APPLE9_GPR_COUNT || word_offset > 63 {
        return Err(invalid_field("tile_load", u64::from(word_offset)));
    }
    let slot0 = check_slot(slot)?;
    let mut b = [0x67u8, 0x0e, 0x54, 0x00, 0x00, 0x00, 0x01, 0x4e, 0x00, 0x00, 0x00, 0x00];
    set_bits(&mut b, 25, 7, u64::from(dst));
    set_bits(&mut b, 41, 6, u64::from(word_offset));
    set_bits(&mut b, 63, 3, u64::from(slot0));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 12-byte `TILE_STORE` (2-source form with explicit sample mask GPR `mask_reg`).
pub fn encode_tile_store(
    data_reg: u8,
    mask_reg: u8,
    live_mask_reg: bool,
    word_offset: u8,
    wait_mask: u8,
) -> Result<[u8; 12], IsaError> {
    if data_reg >= APPLE9_GPR_COUNT || mask_reg >= APPLE9_GPR_COUNT || word_offset > 63 {
        return Err(invalid_field("tile_store", u64::from(word_offset)));
    }
    let mut b = [0xe7, 0x06, 0x54, 0, 0, 0, 0, 0x4e, 0, 0, 0, 0x08];
    set_bits(&mut b, 25, 7, u64::from(data_reg));
    set_bits(&mut b, 41, 6, u64::from(word_offset));
    set_bits(&mut b, 48, 8, u64::from(mask_reg) << 1);
    set_bits(&mut b, 67, 1, u64::from(!live_mask_reg));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 12-byte 2D non-MSAA `BLOCK_IMAGE_STORE` (`cr_base` 4-aligned: `[x_px, y_px, tile_off << 16]`).
pub fn encode_block_image_store_2d(
    cr_base: u8,
    image_idx: u8,
    tile_format: u8,
    slot: u8,
    wait_mask: u8,
) -> Result<[u8; 12], IsaError> {
    if cr_base > 252 || (cr_base & 3) != 0 || tile_format > 15 {
        return Err(invalid_field("block_image_store", u64::from(cr_base)));
    }
    let slot0 = check_slot(slot)?;
    let enc_slot = if slot0 < 4 { slot0 } else { slot0 + 1 };
    let mut b = [0u8; 12];
    b[0] = 0x57;
    b[2] = 0x54;
    b[7] = 0x80;
    b[10] = 0x01;
    set_bits(&mut b, 25, 8, u64::from(cr_base));
    set_bits(&mut b, 44, 8, u64::from(image_idx));
    set_bits(&mut b, 60, 3, u64::from(enc_slot));
    set_bits(&mut b, 64, 12, 0x5a8); // 2D non-layered, 1x non-MSAA
    set_bits(&mut b, 76, 4, u64::from(tile_format));
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// 6-byte `DEVICE_FENCE` (`b3=0x84, b4=0x0a` for device memory drain).
pub fn encode_device_fence(wait_mask: u8) -> Result<[u8; 6], IsaError> {
    let mut b = [0x07, 0x04, 0x54, 0x84, 0x0a, 0x00];
    set_dep_mask_12_17(&mut b, wait_mask)?;
    Ok(b)
}

/// Assembled Apple9 shader binary with publication high-water mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Apple9Program {
    pub bytes: Vec<u8>,
    pub publication_count: u16,
}

impl Apple9Program {
    /// Returns the binary followed by a 1 KiB mapped USC instruction prefetch pad (`0x0006` traps).
    pub fn finish_with_prefetch_pad(&self) -> Vec<u8> {
        let padded_len = (self.bytes.len() + APPLE9_PREFETCH_PAD_BYTES).next_multiple_of(64);
        let mut out = Vec::with_capacity(padded_len);
        out.extend_from_slice(&self.bytes);
        while out.len() + 2 <= padded_len {
            out.extend_from_slice(&0x0006u16.to_le_bytes());
        }
        if out.len() < padded_len {
            out.push(0);
        }
        out
    }
}

/// Apple9 block-export tile format nibble (`agx_apple9_block_export_format`). The tile holds each
/// sample in the PBE format's own encoding and the PBE converts nothing: every format exports
/// raw. Verified on M4 for 4-byte RGBA8 tiles; the 1-, 2-, 8- and 16-byte formats are
/// NEEDS-PROBE (that the store reads the PBE format's bytes from the low end of each sample).
pub const fn apple9_block_export_format(format: PixelFormat) -> u8 {
    match format {
        PixelFormat::R8G8B8A8Unorm
        | PixelFormat::B8G8R8A8Unorm
        | PixelFormat::X8R8G8B8Unorm
        | PixelFormat::B8G8R8A8Srgb
        | PixelFormat::R8G8B8A8Srgb
        | PixelFormat::R10G10B10A2Unorm
        | PixelFormat::X2R10G10B10Unorm
        | PixelFormat::R32G32B32A32Float
        | PixelFormat::R16G16B16A16Float
        | PixelFormat::R32Float
        | PixelFormat::R32Uint
        | PixelFormat::R8Unorm
        | PixelFormat::R8G8Unorm => 7,
    }
}

/// Tilebuffer bytes of one `format` sample: one 32-bit word for formats up to 4 bytes (R8 and
/// RG8 use its low bytes), two words for RGBA16F, four for RGBA32F.
pub const fn apple9_tile_bytes(format: PixelFormat) -> u8 {
    match format.bytes_per_pixel() {
        0..=4 => 4,
        n => n as u8,
    }
}

/// The tile words of one `format` sample holding `rgba` (logical channel order; the PBE swizzle
/// places memory lanes), and how many of the four it uses.
pub fn pack_apple9_tile_words(format: PixelFormat, rgba: [f32; 4]) -> ([u32; 4], usize) {
    let unorm8 = pack_rgba8_unorm_word(rgba);
    let half = |a: f32, b: f32| u32::from(crate::desc::f16_bits(a)) | (u32::from(crate::desc::f16_bits(b)) << 16);
    match format {
        PixelFormat::R8G8B8A8Unorm
        | PixelFormat::B8G8R8A8Unorm
        | PixelFormat::X8R8G8B8Unorm
        | PixelFormat::B8G8R8A8Srgb
        | PixelFormat::R8G8B8A8Srgb => ([unorm8, 0, 0, 0], 1),
        PixelFormat::R8Unorm => ([unorm8 & 0xff, 0, 0, 0], 1),
        PixelFormat::R8G8Unorm => ([unorm8 & 0xffff, 0, 0, 0], 1),
        PixelFormat::R10G10B10A2Unorm | PixelFormat::X2R10G10B10Unorm => ([pack_rgb10a2_word(rgba), 0, 0, 0], 1),
        PixelFormat::R32Float => ([rgba[0].to_bits(), 0, 0, 0], 1),
        PixelFormat::R32Uint => ([rgba[0].max(0.0) as u32, 0, 0, 0], 1),
        PixelFormat::R16G16B16A16Float => ([half(rgba[0], rgba[1]), half(rgba[2], rgba[3]), 0, 0], 2),
        PixelFormat::R32G32B32A32Float => (rgba.map(f32::to_bits), 4),
    }
}

/// Packs `[r, g, b, a]` normalized floats (`0.0..=1.0`) into a logical `R8G8B8A8_UNORM` tile word.
pub fn pack_rgba8_unorm_word(rgba: [f32; 4]) -> u32 {
    let quant = |v: f32| -> u32 {
        let clamped = v.clamp(0.0, 1.0);
        (clamped * 255.0 + 0.5) as u32
    };
    quant(rgba[0]) | (quant(rgba[1]) << 8) | (quant(rgba[2]) << 16) | (quant(rgba[3]) << 24)
}

fn pack_rgb10a2_word(rgba: [f32; 4]) -> u32 {
    let q10 = |v: f32| -> u16 { (v.clamp(0.0, 1.0) * 1023.0 + 0.5) as u16 };
    let q2 = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 3.0 + 0.5) as u8 };
    crate::desc::pack_rgb10a2(q10(rgba[0]), q10(rgba[1]), q10(rgba[2]), q2(rgba[3])).unwrap_or(0)
}

/// Builds the G1a Apple9 compute fill shader (`binding = 1` = `u2_u3` target framebuffer VA).
pub fn build_apple9_compute_fill_shader(
    width: u32,
    height: u32,
    stride_pixels: u32,
    pattern: ComputeFillPattern,
) -> Result<Apple9Program, IsaError> {
    let mut code = Vec::with_capacity(256);
    // r0 = global_id.x, r1 = global_id.y (async on slot 1).
    code.extend_from_slice(&encode_get_sr32_lo(0, sr::GLOBAL_ID_X, 1)?);
    code.extend_from_slice(&encode_get_sr32_lo(1, sr::GLOBAL_ID_Y, 1)?);
    code.extend_from_slice(&encode_literal32(2, width)?);
    code.extend_from_slice(&encode_literal32(3, height)?);
    code.extend_from_slice(&encode_literal32(4, stride_pixels)?);
    code.extend_from_slice(&encode_wait(0x01)?);

    // Outer guard: if (x < width)
    code.extend_from_slice(&encode_pred_cmp_short(Apple9PredCond::Ult, 0, false, 0, 2, true, false, 0)?);
    code.extend_from_slice(&encode_exec_mask_push(0, false, 0)?);
    let outer_jmp_at = code.len();
    code.extend_from_slice(&[0u8; 10]);

    // Inner guard: if (y < height)
    code.extend_from_slice(&encode_pred_cmp_short(Apple9PredCond::Ult, 0, false, 1, 3, true, false, 0)?);
    code.extend_from_slice(&encode_exec_mask_push(0, false, 0)?);
    let inner_jmp_at = code.len();
    code.extend_from_slice(&[0u8; 10]);

    // r5 = y * stride_pixels + x
    code.extend_from_slice(&encode_imad(5, 1, 4, 0, true, false, true, 0)?);

    // r6 = pixel value
    match pattern {
        ComputeFillPattern::Solid(px) => {
            code.extend_from_slice(&encode_literal32(6, px)?);
        }
        ComputeFillPattern::XyGradient => {
            // r12 = 0xff; r7 = x & 0xff, r8 = y & 0xff (golden-vector 4B bitwise path).
            code.extend_from_slice(&encode_literal32(12, 0xff)?);
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::And, 7, 0, 12, false, true)?);
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::And, 8, 1, 12, false, false)?);
            // r9 = r8 << 8
            code.extend_from_slice(&encode_shift_imm(false, 9, 8, 8, 0, true, 0)?);
            // r6 = r7 | r9
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::Or, 6, 7, 9, true, false)?);
            // r10 = r7 ^ r8
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::Xor, 10, 7, 8, false, false)?);
            // r10 = r10 << 16
            code.extend_from_slice(&encode_shift_imm(false, 10, 10, 16, 0, false, 0)?);
            // r6 = r6 | r10
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::Or, 6, 6, 10, false, false)?);
            // r11 = 0xff00_0000; r6 = r6 | r11
            code.extend_from_slice(&encode_literal32(11, 0xff00_0000)?);
            code.extend_from_slice(&encode_bitop4(Apple9Bitop::Or, 6, 6, 11, false, false)?);
        }
    }

    // Store r6 to binding 1 (u2_u3 = target framebuffer VA) at index r5 (shift 2 = *4 bytes).
    code.extend_from_slice(&encode_device_store_uniform(6, 1, 5, true, 32, 1, 2, 0, 0)?);

    let pop_inner_at = code.len();
    code.extend_from_slice(&encode_exec_mask_pop(0)?);
    let pop_outer_at = code.len();
    code.extend_from_slice(&encode_exec_mask_pop(0)?);
    code.extend_from_slice(&encode_halt());

    let inner_disp = (pop_inner_at as i64) - (inner_jmp_at as i64);
    let outer_disp = (pop_outer_at as i64) - (outer_jmp_at as i64);
    code[inner_jmp_at..inner_jmp_at + 10].copy_from_slice(&encode_branch(false, inner_disp, 0)?);
    code[outer_jmp_at..outer_jmp_at + 10].copy_from_slice(&encode_branch(false, outer_disp, 0)?);

    Ok(Apple9Program { bytes: code, publication_count: 0 })
}

/// Builds the G1b Apple9 background clear shader: the packed clear color goes to tilebuffer word 0
/// and, for wider formats, the words after it.
pub fn build_apple9_bg_clear_shader(
    clear_rgba: [f32; 4],
    format: PixelFormat,
) -> Result<Apple9Program, IsaError> {
    let (words, count) = pack_apple9_tile_words(format, clear_rgba);
    let mut code = Vec::with_capacity(64 + 20 * count);
    code.extend_from_slice(&encode_tile_access(0x600)?);
    code.extend_from_slice(&encode_tile_access(0x80c)?);
    code.extend_from_slice(&encode_literal32(0, words[0])?);
    code.extend_from_slice(&encode_literal32(1, 1)?); // sample mask = 1 (1x MSAA)
    // Every store but the last keeps the mask alive for the next one.
    code.extend_from_slice(&encode_tile_store(0, 1, count > 1, 0, 0)?);
    for (i, &word) in words.iter().enumerate().take(count).skip(1) {
        let reg = 1 + i as u8;
        code.extend_from_slice(&encode_literal32(reg, word)?);
        code.extend_from_slice(&encode_tile_store(reg, 1, i + 1 < count, i as u8, 0)?);
    }
    code.extend_from_slice(&encode_tile_fence(0x020c, 0)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 0 })
}

/// Builds the G1b/G2 Apple9 End-of-Tile (`eot`) `BLOCK_IMAGE_STORE` shader exporting tile word 0
/// through `PBE` slot 0 (`textures[0]`).
pub fn build_apple9_eot_store_shader(format: PixelFormat) -> Result<Apple9Program, IsaError> {
    let tile_fmt = apple9_block_export_format(format);
    let mut code = Vec::with_capacity(128);
    code.extend_from_slice(&encode_tile_access(0x700)?);
    code.extend_from_slice(&encode_get_sr32_lo(0, sr::TILE_ID_X, 1)?);
    code.extend_from_slice(&encode_get_sr32_lo(1, sr::TILE_ID_Y, 1)?);
    code.extend_from_slice(&encode_literal32(2, 0)?); // tile_byte_offset << 16 = 0
    code.extend_from_slice(&encode_wait(0x01)?);
    // x_px = tile_id.x * 32, y_px = tile_id.y * 32
    code.extend_from_slice(&encode_shift_imm(false, 0, 0, 5, 0, false, 0)?);
    code.extend_from_slice(&encode_shift_imm(false, 1, 1, 5, 0, false, 0)?);
    // Publish (x_px, y_px, 0) into 4-aligned cr0..cr2 (async on slot 1).
    code.extend_from_slice(&encode_pub_mov4(0, 0, false, 0)?);
    code.extend_from_slice(&encode_pub_mov4(1, 1, false, 0)?);
    code.extend_from_slice(&encode_pub_mov4(2, 2, false, 0)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // Export tile via PBE 0 on scoreboard slot 1, then drain with TILE_FENCE(0x300, wait=slot1).
    code.extend_from_slice(&encode_block_image_store_2d(0, 0, tile_fmt, 1, 0)?);
    code.extend_from_slice(&encode_tile_fence(0x0300, 0x01)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 4 })
}

/// Builds the G2 Apple9 textured-quad vertex shader.
///
/// Expects `roots[2]` (`u4_u5`, `binding = 2`) to point to a vertex buffer of 32-byte vertices
/// (`[pos.x, pos.y, pos.z, pos.w, u, v, 0.0, 0.0]`), exporting UVS slots `0..3` = position and
/// `4..5` = `(u, v)`.
pub fn build_apple9_textured_quad_vs() -> Result<Apple9Program, IsaError> {
    let mut code = Vec::with_capacity(192);
    // r0 = vertex_id (slot 1)
    code.extend_from_slice(&encode_get_sr32_lo(0, sr::VERTEX_ID, 1)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // r1 = vertex_id * 8 (dword index for 32-byte stride vertices)
    code.extend_from_slice(&encode_shift_imm(false, 1, 0, 3, 0, false, 0)?);
    // r4..r7 = pos.xyzw (4x32b from binding 2, idx=r1, shift=2 (*4B), offset=0, slot 1)
    code.extend_from_slice(&encode_device_load_uniform(4, 2, 1, true, 32, 4, 2, 0, 1, true, 0)?);
    // r8..r9 = uv (2x32b from binding 2, idx=r1, shift=2 (*4B), offset=16, slot 1)
    code.extend_from_slice(&encode_device_load_uniform(8, 2, 1, false, 32, 2, 2, 16, 1, false, 0)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // Publish pos.xyzw + uv to cr0..cr5 (async on slot 1).
    for i in 0..6u8 {
        code.extend_from_slice(&encode_pub_mov4(i, 4 + i, false, 0)?);
    }
    code.extend_from_slice(&encode_wait(0x01)?);
    // Export UVS slots 0..3 (pos) and 4..5 (uv).
    for i in 0..6u8 {
        code.extend_from_slice(&encode_vary_store(i, u16::from(i), 0)?);
    }
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 6 })
}

/// Builds the G2 Apple9 textured-quad fragment shader.
///
/// Interpolates linear `u, v` from CF slots `1, 2`, samples `texture 0` / `sampler 0` at LOD 0,
/// packs RGBA8 UNORM into tilebuffer word 0, and releases the tile lock.
pub fn build_apple9_textured_quad_fs(format: PixelFormat) -> Result<Apple9Program, IsaError> {
    if !matches!(
        format,
        PixelFormat::R8G8B8A8Unorm | PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm
    ) {
        return Err(invalid_field("fs.format", format as u64));
    }
    let mut code = Vec::with_capacity(128);
    // Interpolate linear UV from CF slots 1 and 2 into r0, r1.
    code.extend_from_slice(&encode_iter_linear(0, 1)?);
    code.extend_from_slice(&encode_iter_linear(1, 2)?);
    // Publish UV into cr0..cr1 (slot 1), then wait.
    code.extend_from_slice(&encode_pub_mov4(0, 0, false, 0)?);
    code.extend_from_slice(&encode_pub_mov4(1, 1, false, 0)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // Sample 2D texture 0 with sampler 0 at LOD 0 into r4..r7 (slot 2), then wait.
    code.extend_from_slice(&encode_texture_sample_2d_lod0(4, 0, 0, 0, 2, 0)?);
    code.extend_from_slice(&encode_wait(0x02)?);
    // Pack FP32 [r4, r5, r6, r7] -> RGBA8 UNORM u32 in r8.
    code.extend_from_slice(&encode_pack_unorm_4x8(8, 4, 5, 6, 7, 0)?);
    // Store packed pixel into tilebuffer word 0 (sample mask = 1).
    code.extend_from_slice(&encode_literal32(9, 1)?);
    code.extend_from_slice(&encode_tile_access(0x600)?);
    code.extend_from_slice(&encode_tile_access(0x80c)?);
    code.extend_from_slice(&encode_tile_store(8, 9, false, 0, 0)?);
    code.extend_from_slice(&encode_tile_fence(0x020c, 0)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 2 })
}

/// Builds the unified Apple9 WM quad vertex shader.
///
/// Expects `roots[2]` (`binding = 2`) to point to a vertex buffer of 32-byte vertices
/// (`[pos.x, pos.y, pos.z, pos.w, a0, a1, a2, a3]`). Exports `UVS 0..3 = pos.xyzw` and
/// `UVS 4..7 = a0..a3` (`publication_count = 8`). Works identically for solid fills
/// (`a0..a3 = rgba`) and textured blits (`a0..a2 = u, v, alpha`).
pub fn build_apple9_wm_quad_vs() -> Result<Apple9Program, IsaError> {
    let mut code = Vec::with_capacity(224);
    code.extend_from_slice(&encode_get_sr32_lo(0, sr::VERTEX_ID, 1)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // r1 = vertex_id * 8 (dword index for 32-byte stride vertices)
    code.extend_from_slice(&encode_shift_imm(false, 1, 0, 3, 0, false, 0)?);
    // r4..r7 = pos.xyzw, r8..r11 = attr0..attr3
    code.extend_from_slice(&encode_device_load_uniform(4, 2, 1, true, 32, 4, 2, 0, 1, true, 0)?);
    code.extend_from_slice(&encode_device_load_uniform(8, 2, 1, false, 32, 4, 2, 16, 1, false, 0)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    for i in 0..8u8 {
        code.extend_from_slice(&encode_pub_mov4(i, 4 + i, false, 0)?);
    }
    code.extend_from_slice(&encode_wait(0x01)?);
    for i in 0..8u8 {
        code.extend_from_slice(&encode_vary_store(i, u16::from(i), 0)?);
    }
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 8 })
}

/// Builds the Apple9 opaque solid-color quad fragment shader (`CF1..4 = [r, g, b, a]`).
pub fn build_apple9_solid_quad_fs(format: PixelFormat) -> Result<Apple9Program, IsaError> {
    if !matches!(
        format,
        PixelFormat::R8G8B8A8Unorm | PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm
    ) {
        return Err(invalid_field("solid_fs.format", format as u64));
    }
    let mut code = Vec::with_capacity(128);
    for i in 0..4u8 {
        code.extend_from_slice(&encode_iter_linear(i, 1 + i)?);
    }
    code.extend_from_slice(&encode_pack_unorm_4x8(8, 0, 1, 2, 3, 0)?);
    code.extend_from_slice(&encode_literal32(9, 1)?);
    code.extend_from_slice(&encode_tile_access(0x600)?);
    code.extend_from_slice(&encode_tile_access(0x80c)?);
    code.extend_from_slice(&encode_tile_store(8, 9, false, 0, 0)?);
    code.extend_from_slice(&encode_tile_fence(0x020c, 0)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 0 })
}

/// Builds the Apple9 alpha-blended textured-quad fragment shader (`out.rgb = dst + a * (src - dst)`).
///
/// Requires `ordered_tile_access = true` (`PPP grp+0x50` bit `29`). When `use_tex_alpha` is false,
/// constant blend alpha is interpolated linearly from `CF3` (e.g. `FLOATING_ALPHA / 255.0`);
/// when true, per-texel alpha from `texture 0` (`r7`) is used (e.g. hardware cursor sprite).
pub fn build_apple9_textured_blend_fs(
    format: PixelFormat,
    use_tex_alpha: bool,
) -> Result<Apple9Program, IsaError> {
    if !matches!(
        format,
        PixelFormat::R8G8B8A8Unorm | PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm
    ) {
        return Err(invalid_field("blend_fs.format", format as u64));
    }
    let mut code = Vec::with_capacity(256);
    // Interpolate UV into r0, r1 (and optional constant alpha into r2).
    code.extend_from_slice(&encode_iter_linear(0, 1)?);
    code.extend_from_slice(&encode_iter_linear(1, 2)?);
    if !use_tex_alpha {
        code.extend_from_slice(&encode_iter_linear(2, 3)?);
    }
    code.extend_from_slice(&encode_pub_mov4(0, 0, false, 0)?);
    code.extend_from_slice(&encode_pub_mov4(1, 1, false, 0)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // Sample texture 0 / sampler 0 at LOD 0 into r4..r7 (slot 2).
    code.extend_from_slice(&encode_texture_sample_2d_lod0(4, 0, 0, 0, 2, 0)?);
    // Acquire exclusive color tile lock and load existing tilebuffer word 0 into r14 (slot 3).
    code.extend_from_slice(&encode_tile_access(0x600)?);
    code.extend_from_slice(&encode_tile_access(0x80c)?);
    code.extend_from_slice(&encode_tile_load(14, 0, 3, 0)?);
    // Wait for both texture sample (slot 2 = bit 1) and tile load (slot 3 = bit 2).
    code.extend_from_slice(&encode_wait(0x02 | 0x04)?);
    // Unpack existing tilebuffer RGBA8 word r14 -> FP32 dst [r10=R, r11=G, r12=B, r13=A].
    code.extend_from_slice(&encode_unpack_norm(10, 14, false, unpack_mode::UNORM8, true, 0)?);
    code.extend_from_slice(&encode_unpack_norm(12, 14, true, unpack_mode::UNORM8, false, 0)?);
    // Blend RGB: out[c] = dst[c] + alpha * (src[c] - dst[c]).
    let a_reg = if use_tex_alpha { 7u8 } else { 2u8 };
    for c in 0..3u8 {
        let keep_a = c < 2;
        code.extend_from_slice(&encode_float2(Apple9Float2Op::Fsub, 16 + c, 4 + c, 10 + c, false, true, 0)?);
        code.extend_from_slice(&encode_ffma(16 + c, a_reg, 16 + c, 10 + c, keep_a, false, false, 0)?);
    }
    code.extend_from_slice(&encode_literal32(19, 1.0f32.to_bits())?);
    code.extend_from_slice(&encode_pack_unorm_4x8(8, 16, 17, 18, 19, 0)?);
    code.extend_from_slice(&encode_literal32(9, 1)?);
    code.extend_from_slice(&encode_tile_store(8, 9, false, 0, 0)?);
    code.extend_from_slice(&encode_tile_fence(0x020c, 0)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 2 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_vectors_match_mit_apple9_isa_tests() {
        // test-apple9-isa.cpp: mov4 r1,r0 wait=6 -> {0x1b, 0x80, 0x01, 0xc0}
        assert_eq!(
            encode_mov4(1, 0, false, false, false, false, true, false, 6).unwrap(),
            [0x1b, 0x80, 0x01, 0xc0]
        );
        // mov4 cr16,r6 -> {0x0b, 0x8c, 0x61, 0x04}
        assert_eq!(encode_pub_mov4(16, 6, true, 0).unwrap(), [0x0b, 0x8c, 0x61, 0x04]);
        // imm32 r95, 0xCAFE00FF -> {0xfc, 0xff, 0x4a, 0xca, 0x02, 0x00, 0xf0, 0x07}
        assert_eq!(
            encode_literal32(95, 0xcafe_00ff).unwrap(),
            [0xfc, 0xff, 0x4a, 0xca, 0x02, 0x00, 0xf0, 0x07]
        );
        // iand4 r2, r10, r8 -> {0x2b, 0x95, 0x22, 0x91}
        assert_eq!(
            encode_bitop4(Apple9Bitop::And, 2, 10, 8, true, true).unwrap(),
            [0x2b, 0x95, 0x22, 0x91]
        );
        // ior4 r9, r10, r8 -> {0x9b, 0x95, 0x24, 0x91}
        assert_eq!(
            encode_bitop4(Apple9Bitop::Or, 9, 10, 8, true, true).unwrap(),
            [0x9b, 0x95, 0x24, 0x91]
        );
        // ixor4 r62, kill(r63), kill(r62) -> {0xeb, 0x7f, 0xfb, 0x7d}
        assert_eq!(
            encode_bitop4(Apple9Bitop::Xor, 62, 63, 62, false, false).unwrap(),
            [0xeb, 0x7f, 0xfb, 0x7d]
        );
        // iadd lsl1 r6, r0, r4 -> {0x9f, 0x01, 0x54, 0x0c, 0x02, 0x00, 0x22, 0xec, 0x10, 0x05}
        assert_eq!(
            encode_iadd(6, 0, 4, 1, true, true, 0).unwrap(),
            [0x9f, 0x01, 0x54, 0x0c, 0x02, 0x00, 0x22, 0xec, 0x10, 0x05]
        );
        // bfi / ishl r7, kill(r4), imm=5 | (7<<8) -> {0x27, 0x00, 0x54, 0x0e, 0x02, 0x10, 0x14, 0x00, 0xf0, 0x11, 0x71, 0x00}
        assert_eq!(
            encode_shift_imm(false, 7, 4, 5, 7, false, 0).unwrap(),
            [0x27, 0x00, 0x54, 0x0e, 0x02, 0x10, 0x14, 0x00, 0xf0, 0x11, 0x71, 0x00]
        );
        // get_sr4 r0, 0x10a0, slot=1 -> {0x0c, 0xa0, 0x10, 0x06}
        assert_eq!(encode_get_sr32_lo(0, sr::GLOBAL_ID_X, 1).unwrap(), [0x0c, 0xa0, 0x10, 0x06]);
        // get_sr8 r95, 0x10dd, slot=1 -> {0xfc, 0xdd, 0x51, 0x06, 0x00, 0x00, 0x00, 0x10}
        assert_eq!(
            encode_get_sr32_hi(95, sr::VERTEX_ID, 1).unwrap(),
            [0xfc, 0xdd, 0x51, 0x06, 0x00, 0x00, 0x00, 0x10]
        );
        // tile_fence 0x300, wait_mask=0x25 -> b[1]=0x52, b[2]=0x56
        let tf = encode_tile_fence(0x0300, 0x25).unwrap();
        assert_eq!(tf, [0x07, 0x52, 0x56, 0x00, 0x03, 0x00]);
        // block_image_store slots 1..6 -> b[7] in {0x80, 0x90, 0xa0, 0xb0, 0xd0, 0xe0}
        let exp_b7 = [0x80u8, 0x90, 0xa0, 0xb0, 0xd0, 0xe0];
        for (i, &want) in exp_b7.iter().enumerate() {
            let bis = encode_block_image_store_2d(252, 20, 7, (i + 1) as u8, 0x2a).unwrap();
            assert_eq!(bis[7], want);
            assert_eq!(((bis[1] >> 4) & 0x0f) | ((bis[2] & 0x03) << 4), 0x2a);
        }
        // pack_srgb_4x8 reference shape for pack_norm_part:
        let p0 = encode_pack_norm_part(4, 1, 2, false, 0x22, 0).unwrap();
        let p1 = encode_pack_norm_part(4, 3, 5, true, 0xa2, 0).unwrap();
        assert_eq!(p0, [0x97, 0x04, 0x54, 0x08, 0x02, 0x04, 0x10, 0x50, 0x44, 0x22]);
        assert_eq!(p1, [0x97, 0x04, 0x54, 0x09, 0x02, 0x0c, 0x28, 0x50, 0x44, 0xa2]);
        // texture_sample 2D imm_lod=0 -> wait slot encoded in bits 39..41
        for slot in 0..=6u8 {
            let tex = encode_texture_sample_2d_lod0(4, 0, 0, 0, 4, slot).unwrap();
            assert_eq!((tex[4] >> 7) | ((tex[5] & 3) << 1), slot);
            assert_eq!(tex[6], 0x09);
            assert_eq!(tex[7], 0x00);
        }
        // test-apple9-isa.cpp: unpack_norm srgb f32 dst=r2 src=kill(r5)
        assert_eq!(
            encode_unpack_norm(2, 5, false, unpack_mode::SRGB8, false, 0).unwrap(),
            [0x17, 0x04, 0x54, 0x04, 0x00, 0x14, 0x14, 0x9a]
        );
        // unpack_norm unorm8 high half -> byte 7 = 0x8a | (6 << 4) = 0xea, bit 41 = 1
        let un8_hi = encode_unpack_norm(12, 14, true, unpack_mode::UNORM8, false, 0).unwrap();
        assert_eq!(un8_hi[7], 0xea);
        assert_eq!((un8_hi[5] >> 1) & 1, 1);
        // tile_load 1x color tile slot=3 (slot0=2=0b010) and slot=4 (slot0=3=0b011) at bits 63..65
        let tl = encode_tile_load(14, 0, 3, 0x05).unwrap();
        assert_eq!(tl[0], 0x67);
        assert_eq!(tl[6], 0x01);
        assert_eq!(tl[7], 0x4e); // 0x4e | ((2 & 1) << 7)
        assert_eq!(tl[8] & 3, 1); // (2 >> 1)
        assert_eq!(((tl[1] >> 4) & 0x0f) | ((tl[2] & 3) << 4), 0x05);
        let tl4 = encode_tile_load(14, 0, 4, 0x05).unwrap();
        assert_eq!(tl4[7], 0xce); // 0x4e | ((3 & 1) << 7)
        assert_eq!(tl4[8] & 3, 1); // (3 >> 1)
        // float2 fsub + ffma sanity checks
        let fsub = encode_float2(Apple9Float2Op::Fsub, 16, 4, 10, false, true, 0).unwrap();
        assert_eq!(fsub[0], 0x09);
        assert_eq!((fsub[5] >> 3) & 1, 1); // neg s1 bit 43
        let ffma = encode_ffma(5, 0, 1, 2, false, true, true, 0).unwrap();
        assert_eq!(ffma[0], 0x59);
        assert_eq!(ffma[4] & 1, 1); // 8B form bit 32
    }

    #[test]
    fn milestone_shaders_assemble_cleanly() {
        let solid = build_apple9_compute_fill_shader(64, 64, 64, ComputeFillPattern::Solid(0xff33_66cc)).unwrap();
        assert!(solid.bytes.ends_with(&encode_halt()));
        let grad = build_apple9_compute_fill_shader(1920, 1080, 1920, ComputeFillPattern::XyGradient).unwrap();
        assert!(grad.bytes.len() > solid.bytes.len());
        let bg = build_apple9_bg_clear_shader([0.2, 0.4, 0.8, 1.0], PixelFormat::B8G8R8A8Unorm).unwrap();
        assert!(bg.bytes.ends_with(&encode_halt()));
        let eot = build_apple9_eot_store_shader(PixelFormat::B8G8R8A8Unorm).unwrap();
        assert!(eot.bytes.ends_with(&encode_halt()));
        let vs = build_apple9_textured_quad_vs().unwrap();
        assert_eq!(vs.publication_count, 6);
        let fs = build_apple9_textured_quad_fs(PixelFormat::B8G8R8A8Unorm).unwrap();
        assert_eq!(fs.publication_count, 2);
        let wm_vs = build_apple9_wm_quad_vs().unwrap();
        assert_eq!(wm_vs.publication_count, 8);
        assert!(wm_vs.bytes.ends_with(&encode_halt()));
        let solid_fs = build_apple9_solid_quad_fs(PixelFormat::B8G8R8A8Unorm).unwrap();
        assert_eq!(solid_fs.publication_count, 0);
        let blend_fs = build_apple9_textured_blend_fs(PixelFormat::B8G8R8A8Unorm, false).unwrap();
        assert_eq!(blend_fs.publication_count, 2);
        let cursor_fs = build_apple9_textured_blend_fs(PixelFormat::B8G8R8A8Unorm, true).unwrap();
        assert_eq!(cursor_fs.publication_count, 2);
        assert!(blend_fs.bytes.len() > cursor_fs.bytes.len());
    }
}
