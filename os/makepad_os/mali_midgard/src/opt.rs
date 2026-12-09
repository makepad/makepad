//! Midgard MIR optimization passes:
//! 1. Per-block SSA value forwarding, constant folding, algebraic identities, `SrcMod` folding,
//!    and pure UBO/attr/varying/FragCoord/ALU common subexpression elimination (`simplify_mir`).
//! 2. Per-block backward dead-store elimination for overwritten mutable locals (breaks giant
//!    `Sdf2d` struct live ranges and cuts register pressure).
//! 3. Zero-cost `OutMod::ClampPos` / `OutMod::Clamp0_1` fusion (`max(x, 0.0)` / `clamp(x, 0.0, 1.0)`).
//! 4. 1-cycle hardware `Fma` fusion (`VMUL -> r24 -> VADD` in one Midgard bundle).

use std::collections::BTreeMap;

use crate::isa::{f16_to_f32, f32_to_f16, AluOp, OutMod, SrcMod};
use crate::pack::{FmaC, MirOp, MirPrecision, MirProg, VReg};

/// Link generic varying slots using only lanes that reach live fragment code.
pub(crate) fn eliminate_dead_varyings(
    vs: &mut MirProg,
    fs: &mut MirProg,
) -> Vec<(u16, u8, crate::isa::VaryInterp, bool)> {
    let probe = crate::pack::dce_mir(&simplify_mir(fs, 0, false, false));
    let mut live = BTreeMap::new();
    for op in probe.ops {
        if let MirOp::LoadVaryVec4 { vary_index, dsts, interp, prec } = op {
            if vary_index != 0 {
                let entry = live.entry(vary_index).or_insert((0u8, interp, prec, 0u16));
                for (i, dst) in dsts.iter().enumerate() {
                    if dst.is_some() {
                        entry.0 |= 1 << i;
                    }
                }
            }
        }
    }
    let mut descriptors = Vec::with_capacity(live.len());
    for (i, (mask, interp, prec, slot)) in live.values_mut().enumerate() {
        *slot = i as u16 + 1;
        descriptors.push((*slot, 8 - mask.leading_zeros() as u8, *interp, *prec == MirPrecision::F16));
    }
    let trim = |index: &mut u16, lanes: &mut [Option<VReg>; 4]| {
        if *index == 0 {
            return true;
        }
        let Some(&(mask, _, _, slot)) = live.get(index) else { return false };
        *index = slot;
        for (i, lane) in lanes.iter_mut().enumerate() {
            if mask & (1 << i) == 0 {
                *lane = None;
            }
        }
        true
    };
    fs.ops.retain_mut(|op| match op {
        MirOp::LoadVaryVec4 { vary_index, dsts, .. } => trim(vary_index, dsts),
        _ => true,
    });
    vs.ops.retain_mut(|op| match op {
        MirOp::StoreVaryVec4 { vary_index, srcs, .. } => trim(vary_index, srcs),
        _ => true,
    });
    descriptors
}

const F32_POS_ZERO: u32 = 0x0000_0000;
const F32_NEG_ZERO: u32 = 0x8000_0000;
const F32_ONE: u32 = 0x3F80_0000;
const F32_NEG_ONE: u32 = 0xBF80_0000;

#[inline]
fn is_f32_zero(bits: u32) -> bool {
    bits == F32_POS_ZERO || bits == F32_NEG_ZERO
}

#[inline]
pub(crate) fn is_commutative_alu(op: AluOp) -> bool {
    matches!(
        op,
        AluOp::Fadd
            | AluOp::Fmul
            | AluOp::Fmin
            | AluOp::Fmax
            | AluOp::Feq
            | AluOp::Fne
            | AluOp::Iadd
            | AluOp::Imul
            | AluOp::Imin
            | AluOp::Umin
            | AluOp::Imax
            | AluOp::Umax
            | AluOp::Iand
            | AluOp::Ior
            | AluOp::Ixor
            | AluOp::Ieq
            | AluOp::Ine
    )
}

#[inline]
pub(crate) fn is_float_input_alu(op: AluOp) -> bool {
    matches!(
        op,
        AluOp::Fadd
            | AluOp::Fmul
            | AluOp::Fmin
            | AluOp::Fmax
            | AluOp::Feq
            | AluOp::Fne
            | AluOp::Flt
            | AluOp::Fle
            | AluOp::Fmov
            | AluOp::Ffloor
            | AluOp::Fceil
            | AluOp::Fround
            | AluOp::Ftrunc
            | AluOp::Frcp
            | AluOp::Frsqrt
            | AluOp::Fsqrt
            | AluOp::Fexp2
            | AluOp::Flog2
            | AluOp::Fsin
            | AluOp::Fcos
    )
}

#[inline]
pub(crate) fn is_float_out_alu(op: AluOp) -> bool {
    !op.is_integer_out()
}

#[inline]
pub(crate) fn fold_float_mod(mut bits: u32, m: SrcMod) -> u32 {
    if m.abs {
        bits &= 0x7FFF_FFFF;
    }
    if m.neg {
        bits ^= 0x8000_0000;
    }
    bits
}

#[inline]
fn apply_outmod_f32(v: f32, outmod: OutMod) -> f32 {
    match outmod {
        OutMod::None => v,
        OutMod::ClampPos => v.max(0.0),
        OutMod::ClampM1_1 => v.clamp(-1.0, 1.0),
        OutMod::Clamp0_1 => v.clamp(0.0, 1.0),
    }
}

/// Compose `outer(inner(x))` for Midgard float source modifiers (`abs` and `neg`).
#[inline]
fn compose_src_mod(outer: SrcMod, inner: SrcMod) -> SrcMod {
    if outer.abs {
        SrcMod { abs: true, neg: outer.neg, ..SrcMod::NONE }
    } else {
        SrcMod { abs: inner.abs, neg: outer.neg ^ inner.neg, ..SrcMod::NONE }
    }
}

fn eval_const_unary(op: AluOp, src: u32, mod1: SrcMod, outmod: OutMod) -> Option<u32> {
    let r = match op {
        AluOp::Fmov => {
            let v = f32::from_bits(fold_float_mod(src, mod1));
            apply_outmod_f32(v, outmod).to_bits()
        }
        AluOp::Imov => src,
        AluOp::Inot => !src,
        AluOp::Ffloor => apply_outmod_f32(f32::from_bits(fold_float_mod(src, mod1)).floor(), outmod).to_bits(),
        AluOp::Fceil => apply_outmod_f32(f32::from_bits(fold_float_mod(src, mod1)).ceil(), outmod).to_bits(),
        AluOp::Fround => apply_outmod_f32(f32::from_bits(fold_float_mod(src, mod1)).round(), outmod).to_bits(),
        AluOp::Ftrunc => apply_outmod_f32(f32::from_bits(fold_float_mod(src, mod1)).trunc(), outmod).to_bits(),
        AluOp::Fsqrt => {
            let v = f32::from_bits(fold_float_mod(src, mod1));
            if v < 0.0 {
                return None;
            }
            apply_outmod_f32(v.sqrt(), outmod).to_bits()
        }
        AluOp::Frcp => {
            let v = f32::from_bits(fold_float_mod(src, mod1));
            if v == 0.0 {
                return None;
            }
            apply_outmod_f32(1.0 / v, outmod).to_bits()
        }
        AluOp::Frsqrt => {
            let v = f32::from_bits(fold_float_mod(src, mod1));
            if v <= 0.0 {
                return None;
            }
            apply_outmod_f32(1.0 / v.sqrt(), outmod).to_bits()
        }
        AluOp::F2i => (f32::from_bits(fold_float_mod(src, mod1)) as i32) as u32,
        AluOp::F2u => f32::from_bits(fold_float_mod(src, mod1)) as u32,
        AluOp::I2f => apply_outmod_f32((src as i32) as f32, outmod).to_bits(),
        AluOp::U2f => apply_outmod_f32(src as f32, outmod).to_bits(),
        _ => return None,
    };
    Some(r)
}

fn eval_const_binary(op: AluOp, a: u32, b: u32, mod_a: SrcMod, mod_b: SrcMod, outmod: OutMod) -> Option<u32> {
    let fa = f32::from_bits(fold_float_mod(a, mod_a));
    let fb = f32::from_bits(fold_float_mod(b, mod_b));
    let r = match op {
        AluOp::Fadd => apply_outmod_f32(fa + fb, outmod).to_bits(),
        AluOp::Fmul => apply_outmod_f32(fa * fb, outmod).to_bits(),
        AluOp::Fmin => apply_outmod_f32(fa.min(fb), outmod).to_bits(),
        AluOp::Fmax => apply_outmod_f32(fa.max(fb), outmod).to_bits(),
        AluOp::Feq => if fa == fb { !0u32 } else { 0 },
        AluOp::Fne => if fa != fb { !0u32 } else { 0 },
        AluOp::Flt => if fa < fb { !0u32 } else { 0 },
        AluOp::Fle => if fa <= fb { !0u32 } else { 0 },
        AluOp::Iadd => a.wrapping_add(b),
        AluOp::Isub => a.wrapping_sub(b),
        AluOp::Imul => a.wrapping_mul(b),
        AluOp::Imin => ((a as i32).min(b as i32)) as u32,
        AluOp::Umin => a.min(b),
        AluOp::Imax => ((a as i32).max(b as i32)) as u32,
        AluOp::Umax => a.max(b),
        AluOp::Iand => a & b,
        AluOp::Ior => a | b,
        AluOp::Ixor => a ^ b,
        AluOp::Ishl => a.wrapping_shl(b & 31),
        AluOp::Ishr => ((a as i32).wrapping_shr(b & 31)) as u32,
        AluOp::Ushr => a.wrapping_shr(b & 31),
        AluOp::Ieq => if a == b { !0u32 } else { 0 },
        AluOp::Ine => if a != b { !0u32 } else { 0 },
        AluOp::Ult => if a < b { !0u32 } else { 0 },
        AluOp::Ule => if a <= b { !0u32 } else { 0 },
        AluOp::Ilt => if (a as i32) < (b as i32) { !0u32 } else { 0 },
        AluOp::Ile => if (a as i32) <= (b as i32) { !0u32 } else { 0 },
        _ => return None,
    };
    Some(r)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CseKey {
    Unary(u8, u8, u32, u8, u8),
    Binary(u8, u8, u32, u32, u8, u8, u8),
    BinaryImm(u8, u8, u32, u8, u32, u8),
    Deriv(bool, u32),
}

/// Per-block SSA value forwarding, constant folding, algebraic simplification, `SrcMod` folding,
/// bounded load/ALU CSE, optional same-block UBO merging, and per-block dead-store elimination.
///
/// Precision-safe: never copy-propagates or CSEs across `F32 <-> F16` precision boundaries.
/// Pass `enable_load_cse = false` after load rematerialization so CSE never re-hoists loads that
/// `optimize_mir` intentionally rematerialized to fit inside Mali's register file.
pub(crate) fn simplify_mir(
    prog: &MirProg,
    max_alu_cse_dist: usize,
    enable_load_cse: bool,
    merge_ubo: bool,
) -> MirProg {
    let nv = prog.next_vreg as usize;
    let mut def_count = vec![0u32; nv];
    for op in &prog.ops {
        crate::pack::visit_defs(op, |v| {
            def_count[v.0 as usize] = def_count[v.0 as usize].saturating_add(1);
        });
    }
    let is_immutable = |v: VReg| -> bool { (v.0 as usize) < nv && def_count[v.0 as usize] == 1 };
    let same_prec = |a: VReg, b: VReg| -> bool { prog.prec(a) == prog.prec(b) };
    let quantize = |dst: VReg, bits: u32, is_float: bool| -> u32 {
        if is_float && prog.prec(dst) == MirPrecision::F16 {
            f16_to_f32(f32_to_f16(f32::from_bits(bits))).to_bits()
        } else {
            bits
        }
    };

    let mut out_ops: Vec<MirOp> = Vec::with_capacity(prog.ops.len());
    // Per-block state (strictly cleared on every Label / Jump / BranchIf / Discard).
    let mut val_of: BTreeMap<u32, VReg> = BTreeMap::new();
    let mut const_of: BTreeMap<u32, u32> = BTreeMap::new();
    let mut mod_of: BTreeMap<u32, (VReg, SrcMod)> = BTreeMap::new();
    let mut widen_mov: BTreeMap<u32, VReg> = BTreeMap::new();
    let mut ubo_cache: BTreeMap<(u16, u16), [Option<VReg>; 4]> = BTreeMap::new();
    let mut attr_cache: BTreeMap<u16, [Option<VReg>; 4]> = BTreeMap::new();
    let mut vary_cache: BTreeMap<(u16, u8, u8), [Option<VReg>; 4]> = BTreeMap::new();
    let mut frag_cache: [Option<VReg>; 4] = [None; 4];
    let mut alu_cache: BTreeMap<CseKey, (VReg, usize)> = BTreeMap::new();

    macro_rules! clear_block {
        () => {
            val_of.clear();
            const_of.clear();
            mod_of.clear();
            widen_mov.clear();
            ubo_cache.clear();
            attr_cache.clear();
            vary_cache.clear();
            frag_cache = [None; 4];
            alu_cache.clear();
        };
    }

    for op in &prog.ops {
        let resolve = |v: VReg, val_of: &BTreeMap<u32, VReg>| -> VReg {
            val_of.get(&v.0).copied().unwrap_or(v)
        };

        match *op {
            MirOp::Label(_) | MirOp::Discard => {
                clear_block!();
                out_ops.push(op.clone());
            }
            MirOp::Jump(_) => {
                out_ops.push(op.clone());
                clear_block!();
            }
            MirOp::BranchIf { cond, jump_if_zero, target } => {
                let c = resolve(cond, &val_of);
                if let Some(&bits) = const_of.get(&c.0) {
                    if (bits == 0) == jump_if_zero {
                        out_ops.push(MirOp::Jump(target));
                    }
                } else {
                    out_ops.push(MirOp::BranchIf { cond: c, jump_if_zero, target });
                }
                clear_block!();
            }
            MirOp::Const { dst, bits } => {
                let bits = quantize(dst, bits, true);
                if is_immutable(dst) {
                    const_of.insert(dst.0, bits);
                } else {
                    val_of.remove(&dst.0);
                    const_of.insert(dst.0, bits);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::Const { dst, bits });
            }
            MirOp::Mov { dst, src } => {
                let s = resolve(src, &val_of);
                if dst == s {
                    continue;
                }
                if !same_prec(dst, s) {
                    // Never copy-propagate across `F32 <-> F16` precision boundaries.
                    if let Some(&bits) = const_of.get(&s.0) {
                        let q = quantize(dst, bits, true);
                        const_of.insert(dst.0, q);
                        val_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                        widen_mov.remove(&dst.0);
                        out_ops.push(MirOp::Const { dst, bits: q });
                    } else {
                        val_of.remove(&dst.0);
                        const_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                        if prog.prec(dst) == MirPrecision::F32
                            && prog.prec(s) == MirPrecision::F16
                            && is_immutable(dst)
                            && is_immutable(s)
                        {
                            widen_mov.insert(dst.0, s);
                        } else {
                            widen_mov.remove(&dst.0);
                        }
                        out_ops.push(MirOp::Mov { dst, src: s });
                    }
                    continue;
                }
                widen_mov.remove(&dst.0);
                if let Some(&bits) = const_of.get(&s.0) {
                    const_of.insert(dst.0, bits);
                    mod_of.remove(&dst.0);
                    if is_immutable(s) {
                        val_of.insert(dst.0, s);
                    } else {
                        val_of.remove(&dst.0);
                    }
                    out_ops.push(MirOp::Const { dst, bits });
                } else {
                    const_of.remove(&dst.0);
                    if is_immutable(s) {
                        val_of.insert(dst.0, s);
                        if let Some(&m) = mod_of.get(&s.0) {
                            mod_of.insert(dst.0, m);
                        } else {
                            mod_of.remove(&dst.0);
                        }
                    } else {
                        val_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                    }
                    out_ops.push(MirOp::Mov { dst, src: s });
                }
            }
            MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset } => {
                if !enable_load_cse {
                    for d in dsts.into_iter().flatten() {
                        if !is_immutable(d) {
                            val_of.remove(&d.0);
                            const_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            widen_mov.remove(&d.0);
                        }
                    }
                    out_ops.push(MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset });
                    continue;
                }
                let entry = ubo_cache.entry((ubo_idx, byte_offset)).or_insert([None; 4]);
                let mut need = [None; 4];
                let mut any_need = false;
                for lane in 0..4 {
                    let Some(d) = dsts[lane] else { continue };
                    if let Some(prev) = entry[lane] {
                        if is_immutable(prev) && same_prec(d, prev) {
                            if is_immutable(d) {
                                val_of.insert(d.0, prev);
                                continue;
                            } else {
                                val_of.insert(d.0, prev);
                                const_of.remove(&d.0);
                                mod_of.remove(&d.0);
                                widen_mov.remove(&d.0);
                                out_ops.push(MirOp::Mov { dst: d, src: prev });
                                continue;
                            }
                        }
                    }
                    need[lane] = Some(d);
                    any_need = true;
                    if is_immutable(d) {
                        entry[lane] = Some(d);
                    } else {
                        val_of.remove(&d.0);
                        const_of.remove(&d.0);
                        mod_of.remove(&d.0);
                        widen_mov.remove(&d.0);
                    }
                }
                if any_need {
                    out_ops.push(MirOp::LoadUboVec4 { dsts: need, ubo_idx, byte_offset });
                }
            }
            MirOp::LoadAttrVec4 { dsts, attr_index } => {
                if !enable_load_cse {
                    for d in dsts.into_iter().flatten() {
                        if !is_immutable(d) {
                            val_of.remove(&d.0);
                            const_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            widen_mov.remove(&d.0);
                        }
                    }
                    out_ops.push(MirOp::LoadAttrVec4 { dsts, attr_index });
                    continue;
                }
                let entry = attr_cache.entry(attr_index).or_insert([None; 4]);
                let mut need = [None; 4];
                let mut any_need = false;
                for lane in 0..4 {
                    let Some(d) = dsts[lane] else { continue };
                    if let Some(prev) = entry[lane] {
                        if is_immutable(prev) && same_prec(d, prev) {
                            val_of.insert(d.0, prev);
                            if !is_immutable(d) {
                                const_of.remove(&d.0);
                                mod_of.remove(&d.0);
                                widen_mov.remove(&d.0);
                                out_ops.push(MirOp::Mov { dst: d, src: prev });
                            }
                            continue;
                        }
                    }
                    need[lane] = Some(d);
                    any_need = true;
                    if is_immutable(d) {
                        entry[lane] = Some(d);
                    } else {
                        val_of.remove(&d.0);
                        const_of.remove(&d.0);
                        mod_of.remove(&d.0);
                        widen_mov.remove(&d.0);
                    }
                }
                if any_need {
                    out_ops.push(MirOp::LoadAttrVec4 { dsts: need, attr_index });
                }
            }
            MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec } => {
                if !enable_load_cse {
                    for d in dsts.into_iter().flatten() {
                        if !is_immutable(d) {
                            val_of.remove(&d.0);
                            const_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            widen_mov.remove(&d.0);
                        }
                    }
                    out_ops.push(MirOp::LoadVaryVec4 { dsts, vary_index, interp, prec });
                    continue;
                }
                let entry = vary_cache.entry((vary_index, interp as u8, prec as u8)).or_insert([None; 4]);
                let mut need = [None; 4];
                let mut any_need = false;
                for lane in 0..4 {
                    let Some(d) = dsts[lane] else { continue };
                    if let Some(prev) = entry[lane] {
                        if is_immutable(prev) && same_prec(d, prev) {
                            val_of.insert(d.0, prev);
                            if !is_immutable(d) {
                                const_of.remove(&d.0);
                                mod_of.remove(&d.0);
                                widen_mov.remove(&d.0);
                                out_ops.push(MirOp::Mov { dst: d, src: prev });
                            }
                            continue;
                        }
                    }
                    need[lane] = Some(d);
                    any_need = true;
                    if is_immutable(d) {
                        entry[lane] = Some(d);
                    } else {
                        val_of.remove(&d.0);
                        const_of.remove(&d.0);
                        mod_of.remove(&d.0);
                        widen_mov.remove(&d.0);
                    }
                }
                if any_need {
                    out_ops.push(MirOp::LoadVaryVec4 { dsts: need, vary_index, interp, prec });
                }
            }
            MirOp::LoadFragCoord { dsts } => {
                if !enable_load_cse {
                    for d in dsts.into_iter().flatten() {
                        if !is_immutable(d) {
                            val_of.remove(&d.0);
                            const_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            widen_mov.remove(&d.0);
                        }
                    }
                    out_ops.push(MirOp::LoadFragCoord { dsts });
                    continue;
                }
                let mut need = [None; 4];
                let mut any_need = false;
                for lane in 0..4 {
                    let Some(d) = dsts[lane] else { continue };
                    if let Some(prev) = frag_cache[lane] {
                        if is_immutable(prev) && same_prec(d, prev) {
                            val_of.insert(d.0, prev);
                            if !is_immutable(d) {
                                const_of.remove(&d.0);
                                mod_of.remove(&d.0);
                                widen_mov.remove(&d.0);
                                out_ops.push(MirOp::Mov { dst: d, src: prev });
                            }
                            continue;
                        }
                    }
                    need[lane] = Some(d);
                    any_need = true;
                    if is_immutable(d) {
                        frag_cache[lane] = Some(d);
                    } else {
                        val_of.remove(&d.0);
                        const_of.remove(&d.0);
                        mod_of.remove(&d.0);
                        widen_mov.remove(&d.0);
                    }
                }
                if any_need {
                    out_ops.push(MirOp::LoadFragCoord { dsts: need });
                }
            }
            MirOp::Unary { op: u, dst, src, mut mod1, outmod } => {
                let mut s = resolve(src, &val_of);
                if is_float_input_alu(u) {
                    if let Some(&(base, inner_m)) = mod_of.get(&s.0) {
                        if is_immutable(base) && same_prec(s, base) {
                            s = base;
                            mod1 = compose_src_mod(mod1, inner_m);
                        }
                    }
                }
                if let Some(&bits) = const_of.get(&s.0) {
                    if let Some(folded) = eval_const_unary(u, bits, mod1, outmod) {
                        let q = quantize(dst, folded, !u.is_integer_out());
                        const_of.insert(dst.0, q);
                        val_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                        widen_mov.remove(&dst.0);
                        out_ops.push(MirOp::Const { dst, bits: q });
                        continue;
                    }
                }
                if u == AluOp::Fmov && mod1 == SrcMod::NONE && outmod == OutMod::None {
                    if same_prec(dst, s) && is_immutable(s) {
                        val_of.insert(dst.0, s);
                    } else {
                        val_of.remove(&dst.0);
                    }
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    if prog.prec(dst) == MirPrecision::F32
                        && prog.prec(s) == MirPrecision::F16
                        && is_immutable(dst)
                        && is_immutable(s)
                    {
                        widen_mov.insert(dst.0, s);
                    } else {
                        widen_mov.remove(&dst.0);
                    }
                    out_ops.push(MirOp::Mov { dst, src: s });
                    continue;
                }
                if max_alu_cse_dist > 0 && is_immutable(s) {
                    let key = CseKey::Unary(u as u8, prog.prec(dst) as u8, s.0, mod1.bits(), outmod as u8);
                    if let Some(&(prev, pos)) = alu_cache.get(&key) {
                        if out_ops.len().saturating_sub(pos) <= max_alu_cse_dist {
                            val_of.insert(dst.0, prev);
                            if !is_immutable(dst) {
                                const_of.remove(&dst.0);
                                mod_of.remove(&dst.0);
                                widen_mov.remove(&dst.0);
                                out_ops.push(MirOp::Mov { dst, src: prev });
                            }
                            continue;
                        }
                    }
                    if is_immutable(dst) {
                        alu_cache.insert(key, (dst, out_ops.len()));
                    }
                }
                const_of.remove(&dst.0);
                widen_mov.remove(&dst.0);
                if is_immutable(dst) {
                    if u == AluOp::Fmov && outmod == OutMod::None && is_immutable(s) && same_prec(dst, s) {
                        mod_of.insert(dst.0, (s, mod1));
                    }
                } else {
                    val_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                }
                out_ops.push(MirOp::Unary { op: u, dst, src: s, mod1, outmod });
            }
            MirOp::Binary { op: b, dst, a, b: rhs, mut mod_a, mut mod_b, outmod } => {
                let mut ra = resolve(a, &val_of);
                let mut rb = resolve(rhs, &val_of);
                if is_float_input_alu(b) {
                    if let Some(&(base, im)) = mod_of.get(&ra.0) {
                        if is_immutable(base) && same_prec(ra, base) {
                            ra = base;
                            mod_a = compose_src_mod(mod_a, im);
                        }
                    }
                    if let Some(&(base, im)) = mod_of.get(&rb.0) {
                        if is_immutable(base) && same_prec(rb, base) {
                            rb = base;
                            mod_b = compose_src_mod(mod_b, im);
                        }
                    }
                }
                let ca = const_of.get(&ra.0).copied();
                let cb = const_of.get(&rb.0).copied();
                if let (Some(va), Some(vb)) = (ca, cb) {
                    if let Some(folded) = eval_const_binary(b, va, vb, mod_a, mod_b, outmod) {
                        let q = quantize(dst, folded, !b.is_integer_out());
                        const_of.insert(dst.0, q);
                        val_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                        widen_mov.remove(&dst.0);
                        out_ops.push(MirOp::Const { dst, bits: q });
                        continue;
                    }
                }
                if let Some(sim) = simplify_binary_algebraic(b, dst, ra, rb, ca, cb, mod_a, mod_b, outmod) {
                    widen_mov.remove(&dst.0);
                    match sim {
                        MirOp::Const { dst: d, bits } => {
                            let q = quantize(d, bits, !b.is_integer_out());
                            const_of.insert(d.0, q);
                            val_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            out_ops.push(MirOp::Const { dst: d, bits: q });
                        }
                        MirOp::Mov { dst: d, src: s } => {
                            const_of.remove(&d.0);
                            mod_of.remove(&d.0);
                            if same_prec(d, s) && is_immutable(s) {
                                val_of.insert(d.0, s);
                                if !is_immutable(d) {
                                    out_ops.push(MirOp::Mov { dst: d, src: s });
                                }
                            } else {
                                val_of.remove(&d.0);
                                out_ops.push(MirOp::Mov { dst: d, src: s });
                            }
                        }
                        MirOp::Unary { op: u, dst: d, src: s, mod1, outmod: om } => {
                            const_of.remove(&d.0);
                            if is_immutable(d) && u == AluOp::Fmov && om == OutMod::None && is_immutable(s) && same_prec(d, s) {
                                mod_of.insert(d.0, (s, mod1));
                            } else if !is_immutable(d) {
                                val_of.remove(&d.0);
                                mod_of.remove(&d.0);
                            }
                            out_ops.push(MirOp::Unary { op: u, dst: d, src: s, mod1, outmod: om });
                        }
                        other => {
                            if !is_immutable(dst) {
                                val_of.remove(&dst.0);
                                const_of.remove(&dst.0);
                                mod_of.remove(&dst.0);
                            }
                            out_ops.push(other);
                        }
                    }
                    continue;
                }
                if is_commutative_alu(b) && ra.0 > rb.0 {
                    core::mem::swap(&mut ra, &mut rb);
                    core::mem::swap(&mut mod_a, &mut mod_b);
                }
                if max_alu_cse_dist > 0 && is_immutable(ra) && is_immutable(rb) {
                    let key = CseKey::Binary(b as u8, prog.prec(dst) as u8, ra.0, rb.0, mod_a.bits(), mod_b.bits(), outmod as u8);
                    if let Some(&(prev, pos)) = alu_cache.get(&key) {
                        if out_ops.len().saturating_sub(pos) <= max_alu_cse_dist {
                            val_of.insert(dst.0, prev);
                            if !is_immutable(dst) {
                                const_of.remove(&dst.0);
                                mod_of.remove(&dst.0);
                                widen_mov.remove(&dst.0);
                                out_ops.push(MirOp::Mov { dst, src: prev });
                            }
                            continue;
                        }
                    }
                    if is_immutable(dst) {
                        alu_cache.insert(key, (dst, out_ops.len()));
                    }
                }
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::Binary { op: b, dst, a: ra, b: rb, mod_a, mod_b, outmod });
            }
            MirOp::BinaryImm { op: b, dst, a, mut mod_a, imm_bits, outmod } => {
                let mut ra = resolve(a, &val_of);
                if is_float_input_alu(b) {
                    if let Some(&(base, im)) = mod_of.get(&ra.0) {
                        if is_immutable(base) && same_prec(ra, base) {
                            ra = base;
                            mod_a = compose_src_mod(mod_a, im);
                        }
                    }
                }
                if let Some(&va) = const_of.get(&ra.0) {
                    if let Some(folded) = eval_const_binary(b, va, imm_bits, mod_a, SrcMod::NONE, outmod) {
                        let q = quantize(dst, folded, !b.is_integer_out());
                        const_of.insert(dst.0, q);
                        val_of.remove(&dst.0);
                        mod_of.remove(&dst.0);
                        widen_mov.remove(&dst.0);
                        out_ops.push(MirOp::Const { dst, bits: q });
                        continue;
                    }
                }
                if max_alu_cse_dist > 0 && is_immutable(ra) {
                    let key = CseKey::BinaryImm(b as u8, prog.prec(dst) as u8, ra.0, mod_a.bits(), imm_bits, outmod as u8);
                    if let Some(&(prev, pos)) = alu_cache.get(&key) {
                        if out_ops.len().saturating_sub(pos) <= max_alu_cse_dist {
                            val_of.insert(dst.0, prev);
                            if !is_immutable(dst) {
                                const_of.remove(&dst.0);
                                mod_of.remove(&dst.0);
                                widen_mov.remove(&dst.0);
                                out_ops.push(MirOp::Mov { dst, src: prev });
                            }
                            continue;
                        }
                    }
                    if is_immutable(dst) {
                        alu_cache.insert(key, (dst, out_ops.len()));
                    }
                }
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::BinaryImm { op: b, dst, a: ra, mod_a, imm_bits, outmod });
            }
            MirOp::Fma { dst, a, b, mod_a, mod_b, c, mod_c, outmod } => {
                let ra = resolve(a, &val_of);
                let rb = resolve(b, &val_of);
                let rc = match c {
                    FmaC::Reg(v) => FmaC::Reg(resolve(v, &val_of)),
                    FmaC::Imm(bits) => FmaC::Imm(bits),
                };
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::Fma { dst, a: ra, b: rb, mod_a, mod_b, c: rc, mod_c, outmod });
            }
            MirOp::Select { dst, cond, a, b } => {
                let rc = resolve(cond, &val_of);
                let ra = resolve(a, &val_of);
                let rb = resolve(b, &val_of);
                if ra == rb {
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                    if same_prec(dst, ra) && is_immutable(ra) {
                        val_of.insert(dst.0, ra);
                        if let Some(&bits) = const_of.get(&ra.0) {
                            const_of.insert(dst.0, bits);
                        } else {
                            const_of.remove(&dst.0);
                        }
                        if !is_immutable(dst) {
                            out_ops.push(MirOp::Mov { dst, src: ra });
                        }
                    } else {
                        val_of.remove(&dst.0);
                        const_of.remove(&dst.0);
                        out_ops.push(MirOp::Mov { dst, src: ra });
                    }
                    continue;
                }
                if let Some(&cbits) = const_of.get(&rc.0) {
                    let chosen = if cbits != 0 { ra } else { rb };
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                    if same_prec(dst, chosen) && is_immutable(chosen) {
                        val_of.insert(dst.0, chosen);
                        if let Some(&bits) = const_of.get(&chosen.0) {
                            const_of.insert(dst.0, bits);
                        } else {
                            const_of.remove(&dst.0);
                        }
                        if !is_immutable(dst) {
                            out_ops.push(MirOp::Mov { dst, src: chosen });
                        }
                    } else {
                        val_of.remove(&dst.0);
                        const_of.remove(&dst.0);
                        out_ops.push(MirOp::Mov { dst, src: chosen });
                    }
                    continue;
                }
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::Select { dst, cond: rc, a: ra, b: rb });
            }
            MirOp::Deriv { dy, dst, src } => {
                let rs = resolve(src, &val_of);
                if max_alu_cse_dist > 0 && is_immutable(rs) {
                    let key = CseKey::Deriv(dy, rs.0);
                    if let Some(&(prev, pos)) = alu_cache.get(&key) {
                        if out_ops.len().saturating_sub(pos) <= max_alu_cse_dist && same_prec(dst, prev) {
                            val_of.insert(dst.0, prev);
                            if !is_immutable(dst) {
                                const_of.remove(&dst.0);
                                mod_of.remove(&dst.0);
                                widen_mov.remove(&dst.0);
                                out_ops.push(MirOp::Mov { dst, src: prev });
                            }
                            continue;
                        }
                    }
                    if is_immutable(dst) {
                        alu_cache.insert(key, (dst, out_ops.len()));
                    }
                }
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::Deriv { dy, dst, src: rs });
            }
            MirOp::StoreVaryVec4 { mut srcs, vary_index, prec } => {
                for s in &mut srcs {
                    if let Some(v) = s {
                        *v = resolve(*v, &val_of);
                    }
                }
                out_ops.push(MirOp::StoreVaryVec4 { srcs, vary_index, prec });
            }
            MirOp::FragWriteOut { mut rgba } => {
                for s in &mut rgba {
                    if let Some(v) = s {
                        let r = resolve(*v, &val_of);
                        *v = widen_mov.get(&r.0).copied().unwrap_or(r);
                    }
                }
                out_ops.push(MirOp::FragWriteOut { rgba });
            }
            MirOp::TexSample {
                op: to,
                vertex_stage,
                texture_idx,
                sampler_idx,
                coord_x,
                coord_y,
                extra,
                dsts,
            } => {
                let cx = resolve(coord_x, &val_of);
                let cy = resolve(coord_y, &val_of);
                let ex = extra.map(|v| resolve(v, &val_of));
                for d in dsts.into_iter().flatten() {
                    if !is_immutable(d) {
                        val_of.remove(&d.0);
                        const_of.remove(&d.0);
                        mod_of.remove(&d.0);
                        widen_mov.remove(&d.0);
                    }
                }
                out_ops.push(MirOp::TexSample {
                    op: to,
                    vertex_stage,
                    texture_idx,
                    sampler_idx,
                    coord_x: cx,
                    coord_y: cy,
                    extra: ex,
                    dsts,
                });
            }
            MirOp::ReadPushUniform { dst, vec4_idx, lane } => {
                if !is_immutable(dst) {
                    val_of.remove(&dst.0);
                    const_of.remove(&dst.0);
                    mod_of.remove(&dst.0);
                    widen_mov.remove(&dst.0);
                }
                out_ops.push(MirOp::ReadPushUniform { dst, vec4_idx, lane });
            }
        }
    }

    // Per-block backward dead-store elimination: drops overwritten writes to mutable locals
    // within the same straight-line block whose previous value is never read before being overwritten!
    let mut keep = vec![true; out_ops.len()];
    let mut overwritten: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    for i in (0..out_ops.len()).rev() {
        let op = &out_ops[i];
        if matches!(op, MirOp::Label(_) | MirOp::Jump(_) | MirOp::BranchIf { .. } | MirOp::Discard) {
            overwritten.clear();
            continue;
        }
        let pure_single_dst = match *op {
            MirOp::Const { dst, .. }
            | MirOp::Mov { dst, .. }
            | MirOp::ReadPushUniform { dst, .. }
            | MirOp::Unary { dst, .. }
            | MirOp::Binary { dst, .. }
            | MirOp::BinaryImm { dst, .. }
            | MirOp::Fma { dst, .. }
            | MirOp::Select { dst, .. }
            | MirOp::Deriv { dst, .. } => Some(dst),
            _ => None,
        };
        if let Some(d) = pure_single_dst {
            if overwritten.contains(&d.0) {
                keep[i] = false;
                continue;
            }
        }
        crate::pack::visit_uses(op, |v| {
            overwritten.remove(&v.0);
        });
        if let Some(d) = pure_single_dst {
            overwritten.insert(d.0);
        }
    }
    let filtered: Vec<MirOp> = out_ops
        .into_iter()
        .zip(keep)
        .filter_map(|(op, k)| k.then_some(op))
        .collect();

    let merged = if merge_ubo { merge_same_block_ubo_loads(filtered, nv) } else { filtered };

    MirProg {
        ops: merged,
        next_vreg: prog.next_vreg,
        vreg_prec: prog.vreg_prec.clone(),
        next_label: prog.next_label,
        uniform_reg_count: prog.uniform_reg_count,
        ubo_count: prog.ubo_count,
        uses_discard: prog.uses_discard,
        reads_fragcoord: prog.reads_fragcoord,
    }
}

fn merge_same_block_ubo_loads(ops: Vec<MirOp>, nv: usize) -> Vec<MirOp> {
    let mut def_count = vec![0u32; nv];
    for op in &ops {
        crate::pack::visit_defs(op, |v| {
            def_count[v.0 as usize] = def_count[v.0 as usize].saturating_add(1);
        });
    }
    let mut out = ops;
    let mut first_idx: BTreeMap<(u16, u16), usize> = BTreeMap::new();
    let mut keep = vec![true; out.len()];
    for i in 0..out.len() {
        match out[i] {
            MirOp::Label(_) | MirOp::Jump(_) | MirOp::BranchIf { .. } | MirOp::Discard => {
                first_idx.clear();
            }
            MirOp::LoadUboVec4 { dsts, ubo_idx, byte_offset } => {
                if dsts.into_iter().flatten().any(|v| def_count[v.0 as usize] != 1) {
                    continue;
                }
                let key = (ubo_idx, byte_offset);
                if let Some(&pi) = first_idx.get(&key) {
                    if let MirOp::LoadUboVec4 { dsts: mut prev_dsts, .. } = out[pi] {
                        let mut can_merge = true;
                        for lane in 0..4 {
                            if prev_dsts[lane].is_some() && dsts[lane].is_some() {
                                can_merge = false;
                                break;
                            }
                        }
                        if can_merge {
                            for lane in 0..4 {
                                if dsts[lane].is_some() {
                                    prev_dsts[lane] = dsts[lane];
                                }
                            }
                            out[pi] = MirOp::LoadUboVec4 { dsts: prev_dsts, ubo_idx, byte_offset };
                            keep[i] = false;
                        }
                    }
                } else {
                    first_idx.insert(key, i);
                }
            }
            _ => {}
        }
    }
    out.into_iter().zip(keep).filter_map(|(op, k)| k.then_some(op)).collect()
}

/// Lower `MirOp::Select { dst, cond, a, b }` into silicon-proven bitwise ops (`Ine` only if
/// `cond` is not already a comparison bitmask, then `Iand` for 0-arm selects or `Ixor`/`Iand`/`Ixor`
/// for general selects) BEFORE register allocation and 4-wide SIMD packing!
///
/// Consecutive `Select` ops (e.g., `vec4` conditional selects) are lowered vector-step-first so
/// all 4 lanes pack into 3 single 4-wide SIMD bundles instead of 20 scalar bundles!
pub(crate) fn lower_selects(prog: &mut MirProg, max_group: usize) {
    if !prog.ops.iter().any(|op| matches!(op, MirOp::Select { .. })) {
        return;
    }
    let nv = prog.next_vreg as usize;
    let mut def_count = vec![0u32; nv];
    let mut const_val: Vec<Option<u32>> = vec![None; nv];
    let mut is_mask = vec![false; nv];

    for op in &prog.ops {
        crate::pack::visit_defs(op, |v| {
            def_count[v.0 as usize] = def_count[v.0 as usize].saturating_add(1);
        });
    }
    for op in &prog.ops {
        match *op {
            MirOp::Const { dst, bits } if def_count[dst.0 as usize] == 1 => {
                const_val[dst.0 as usize] = Some(bits);
                if bits == 0 || bits == !0u32 {
                    is_mask[dst.0 as usize] = true;
                }
            }
            MirOp::Binary { op: b, dst, a, b: rhs, .. } if def_count[dst.0 as usize] == 1 => {
                let cmp = matches!(
                    b,
                    AluOp::Feq
                        | AluOp::Fne
                        | AluOp::Flt
                        | AluOp::Fle
                        | AluOp::Ieq
                        | AluOp::Ine
                        | AluOp::Ult
                        | AluOp::Ule
                        | AluOp::Ilt
                        | AluOp::Ile
                );
                let mask_logic = matches!(b, AluOp::Iand | AluOp::Ior | AluOp::Ixor)
                    && is_mask[a.0 as usize]
                    && is_mask[rhs.0 as usize];
                if cmp || mask_logic {
                    is_mask[dst.0 as usize] = true;
                }
            }
            MirOp::BinaryImm { op: b, dst, .. } if def_count[dst.0 as usize] == 1 => {
                if matches!(
                    b,
                    AluOp::Feq
                        | AluOp::Fne
                        | AluOp::Flt
                        | AluOp::Fle
                        | AluOp::Ieq
                        | AluOp::Ine
                        | AluOp::Ult
                        | AluOp::Ule
                        | AluOp::Ilt
                        | AluOp::Ile
                ) {
                    is_mask[dst.0 as usize] = true;
                }
            }
            MirOp::Unary { op: AluOp::Inot, dst, src, .. }
                if def_count[dst.0 as usize] == 1 && is_mask[src.0 as usize] =>
            {
                is_mask[dst.0 as usize] = true;
            }
            _ => {}
        }
    }

    let orig = core::mem::take(&mut prog.ops);
    let mut out = Vec::with_capacity(orig.len() + 32);
    let mut i = 0usize;
    while i < orig.len() {
        if !matches!(orig[i], MirOp::Select { .. }) {
            out.push(orig[i].clone());
            i += 1;
            continue;
        }
        // Gather consecutive independent `Select` ops of matching precision for vector-step-first lowering.
        let first_prec = match orig[i] {
            MirOp::Select { dst, .. } => prog.prec(dst),
            _ => unreachable!(),
        };
        let group_limit = if first_prec == MirPrecision::F16 && max_group >= 4 {
            8
        } else {
            max_group.max(1)
        };
        let mut group: Vec<(VReg, VReg, VReg, VReg)> = Vec::with_capacity(group_limit);
        while i < orig.len() && group.len() < group_limit {
            let MirOp::Select { dst, cond, a, b } = orig[i] else { break };
            if prog.prec(dst) != first_prec {
                break;
            }
            // Avoid merging if this select reads a `dst` written by an earlier select in the group.
            if group.iter().any(|&(pd, _, _, _)| pd == cond || pd == a || pd == b || pd == dst) {
                break;
            }
            group.push((dst, cond, a, b));
            i += 1;
        }

        // Step 1: ensure every condition is a 32-bit all-0 / all-1 bitmask (dedup shared cond!).
        let mut mask_cache: Vec<(VReg, VReg)> = Vec::new();
        let mut masks: Vec<VReg> = Vec::with_capacity(group.len());
        for &(_, cond, _, _) in &group {
            if (cond.0 as usize) < is_mask.len() && is_mask[cond.0 as usize] {
                masks.push(cond);
            } else if let Some(&(_, m)) = mask_cache.iter().find(|&&(c, _)| c == cond) {
                masks.push(m);
            } else {
                let m = prog.vreg();
                out.push(MirOp::BinaryImm {
                    op: AluOp::Ine,
                    dst: m,
                    a: cond,
                    mod_a: SrcMod::NONE,
                    imm_bits: 0,
                    outmod: OutMod::None,
                });
                mask_cache.push((cond, m));
                masks.push(m);
            }
        }

        // Fast-path: check if all selects in `group` have `b == 0` (e.g. `step(edge, x)`).
        let is_zero = |v: VReg| (v.0 as usize) < const_val.len() && const_val[v.0 as usize] == Some(0);
        if group.iter().all(|&(_, _, _, b)| is_zero(b)) {
            for (k, &(dst, _, a, _)) in group.iter().enumerate() {
                out.push(MirOp::Binary {
                    op: AluOp::Iand,
                    dst,
                    a: masks[k],
                    b: a,
                    mod_a: SrcMod::NONE,
                    mod_b: SrcMod::NONE,
                    outmod: OutMod::None,
                });
            }
            continue;
        }
        if group.iter().all(|&(_, _, a, _)| is_zero(a)) {
            let mut inv_masks = Vec::with_capacity(group.len());
            for &m in &masks {
                let im = prog.vreg();
                out.push(MirOp::Unary {
                    op: AluOp::Inot,
                    dst: im,
                    src: m,
                    mod1: SrcMod::NONE,
                    outmod: OutMod::None,
                });
                inv_masks.push(im);
            }
            for (k, &(dst, _, _, b)) in group.iter().enumerate() {
                out.push(MirOp::Binary {
                    op: AluOp::Iand,
                    dst,
                    a: inv_masks[k],
                    b,
                    mod_a: SrcMod::NONE,
                    mod_b: SrcMod::NONE,
                    outmod: OutMod::None,
                });
            }
            continue;
        }

        // General branchless bit-exact select: `dst = ((a ^ b) & mask) ^ b` (vector-step-first!).
        let mut xors = Vec::with_capacity(group.len());
        for &(dst, _, a, b) in &group {
            let t = prog.vreg_with_prec(prog.prec(dst));
            out.push(MirOp::Binary {
                op: AluOp::Ixor,
                dst: t,
                a,
                b,
                mod_a: SrcMod::NONE,
                mod_b: SrcMod::NONE,
                outmod: OutMod::None,
            });
            xors.push(t);
        }
        let mut ands = Vec::with_capacity(group.len());
        for (k, &t) in xors.iter().enumerate() {
            let t2 = prog.vreg_with_prec(prog.prec(group[k].0));
            out.push(MirOp::Binary {
                op: AluOp::Iand,
                dst: t2,
                a: masks[k],
                b: t,
                mod_a: SrcMod::NONE,
                mod_b: SrcMod::NONE,
                outmod: OutMod::None,
            });
            ands.push(t2);
        }
        for (k, &(dst, _, _, b)) in group.iter().enumerate() {
            out.push(MirOp::Binary {
                op: AluOp::Ixor,
                dst,
                a: ands[k],
                b,
                mod_a: SrcMod::NONE,
                mod_b: SrcMod::NONE,
                outmod: OutMod::None,
            });
        }
    }
    prog.ops = out;
}

#[allow(clippy::too_many_arguments)]
fn simplify_binary_algebraic(
    op: AluOp,
    dst: VReg,
    a: VReg,
    b: VReg,
    ca: Option<u32>,
    cb: Option<u32>,
    mod_a: SrcMod,
    mod_b: SrcMod,
    outmod: OutMod,
) -> Option<MirOp> {
    let pass_val = |x: VReg, mx: SrcMod| -> MirOp {
        if mx == SrcMod::NONE && outmod == OutMod::None {
            MirOp::Mov { dst, src: x }
        } else {
            MirOp::Unary { op: AluOp::Fmov, dst, src: x, mod1: mx, outmod }
        }
    };
    match op {
        AluOp::Fadd => {
            if cb.is_some_and(is_f32_zero) {
                return Some(pass_val(a, mod_a));
            }
            if ca.is_some_and(is_f32_zero) {
                return Some(pass_val(b, mod_b));
            }
        }
        AluOp::Fmul => {
            if cb.is_some_and(is_f32_zero) || ca.is_some_and(is_f32_zero) {
                return Some(MirOp::Const { dst, bits: F32_POS_ZERO });
            }
            if let Some(vb) = cb {
                let eff = fold_float_mod(vb, mod_b);
                if eff == F32_ONE {
                    return Some(pass_val(a, mod_a));
                }
                if eff == F32_NEG_ONE {
                    let flipped = SrcMod { abs: mod_a.abs, neg: !mod_a.neg, ..SrcMod::NONE };
                    return Some(pass_val(a, flipped));
                }
            }
            if let Some(va) = ca {
                let eff = fold_float_mod(va, mod_a);
                if eff == F32_ONE {
                    return Some(pass_val(b, mod_b));
                }
                if eff == F32_NEG_ONE {
                    let flipped = SrcMod { abs: mod_b.abs, neg: !mod_b.neg, ..SrcMod::NONE };
                    return Some(pass_val(b, flipped));
                }
            }
        }
        AluOp::Iadd | AluOp::Ior | AluOp::Ixor => {
            if cb == Some(0) {
                return Some(MirOp::Mov { dst, src: a });
            }
            if ca == Some(0) {
                return Some(MirOp::Mov { dst, src: b });
            }
        }
        AluOp::Isub | AluOp::Ishl | AluOp::Ishr | AluOp::Ushr => {
            if cb == Some(0) {
                return Some(MirOp::Mov { dst, src: a });
            }
        }
        AluOp::Imul => {
            if cb == Some(0) || ca == Some(0) {
                return Some(MirOp::Const { dst, bits: 0 });
            }
            if cb == Some(1) {
                return Some(MirOp::Mov { dst, src: a });
            }
            if ca == Some(1) {
                return Some(MirOp::Mov { dst, src: b });
            }
        }
        AluOp::Iand => {
            if cb == Some(0) || ca == Some(0) {
                return Some(MirOp::Const { dst, bits: 0 });
            }
            if cb == Some(!0u32) {
                return Some(MirOp::Mov { dst, src: a });
            }
            if ca == Some(!0u32) {
                return Some(MirOp::Mov { dst, src: b });
            }
        }
        _ => {}
    }
    None
}

/// Fuse zero-cost Midgard `OutMod::ClampPos` / `OutMod::Clamp0_1` (`max(x, 0.0)`, `clamp(x, 0.0, 1.0)`)
/// and 1-cycle hardware `Fma` (`a * b + c` via `VMUL -> r24 -> VADD`)!
pub(crate) fn fuse_outmod_and_fma(prog: &mut MirProg) {
    let nv = prog.next_vreg as usize;
    let mut def_count = vec![0u32; nv];
    let mut def_idx = vec![usize::MAX; nv];
    let mut use_count = vec![0u32; nv];
    let mut block_of = vec![0u32; prog.ops.len()];
    let mut cur_block = 0u32;

    for (i, op) in prog.ops.iter().enumerate() {
        if matches!(op, MirOp::Label(_) | MirOp::Jump(_) | MirOp::BranchIf { .. } | MirOp::Discard) {
            cur_block += 1;
        }
        block_of[i] = cur_block;
        crate::pack::visit_defs(op, |v| {
            let k = v.0 as usize;
            def_count[k] = def_count[k].saturating_add(1);
            def_idx[k] = i;
        });
        crate::pack::visit_uses(op, |v| {
            let k = v.0 as usize;
            use_count[k] = use_count[k].saturating_add(1);
        });
    }

    // Pass 1: Fuse `Fmax(x, 0.0)` -> `OutMod::ClampPos` and `Fmin(ClampPos(x), 1.0)` -> `OutMod::Clamp0_1`!
    let mut fused_alias: Vec<Option<VReg>> = vec![None; nv];
    for i in 0..prog.ops.len() {
        let MirOp::BinaryImm { op: b, dst, a, mod_a, imm_bits, outmod } = prog.ops[i] else {
            continue;
        };
        if mod_a != SrcMod::NONE || outmod != OutMod::None {
            continue;
        }
        let a = fused_alias[a.0 as usize].unwrap_or(a);
        if prog.prec(dst) != prog.prec(a) {
            continue;
        }
        let ak = a.0 as usize;
        if def_count[ak] != 1 || use_count[ak] != 1 {
            continue;
        }
        let pi = def_idx[ak];
        if pi == usize::MAX || block_of[pi] != block_of[i] {
            continue;
        }
        if b == AluOp::Fmax && imm_bits == F32_POS_ZERO {
            if upgrade_producer_outmod(&mut prog.ops[pi], OutMod::None, OutMod::ClampPos) {
                if def_count[dst.0 as usize] == 1 {
                    fused_alias[dst.0 as usize] = Some(a);
                }
                prog.ops[i] = MirOp::Mov { dst, src: a };
            }
        } else if b == AluOp::Fmin && imm_bits == F32_ONE {
            if upgrade_producer_outmod(&mut prog.ops[pi], OutMod::ClampPos, OutMod::Clamp0_1) {
                if def_count[dst.0 as usize] == 1 {
                    fused_alias[dst.0 as usize] = Some(a);
                }
                prog.ops[i] = MirOp::Mov { dst, src: a };
            }
        }
    }

    // Pass 2: Fuse single-use `p = Fmul(a, b)` into consuming `Fadd(p, c)` / `Fadd(c, p)` / `Fadd(p, imm)`
    // within the same basic block (`MirOp::Fma` -> 1-cycle `VMUL -> r24 -> VADD`!).
    // Re-check def/use counts after OutMod moves.
    use_count.fill(0);
    for op in &prog.ops {
        crate::pack::visit_uses(op, |v| {
            use_count[v.0 as usize] = use_count[v.0 as usize].saturating_add(1);
        });
    }
    let fma_prec_ok = |prog: &MirProg, p: VReg, dst: VReg, ma: VReg, mb: VReg, c: FmaC| -> bool {
        if prog.prec(p) == MirPrecision::F16 {
            let c_ok = match c {
                FmaC::Reg(vc) => prog.prec(vc) == MirPrecision::F16,
                FmaC::Imm(_) => true,
            };
            prog.prec(dst) == MirPrecision::F16
                && prog.prec(ma) == MirPrecision::F16
                && prog.prec(mb) == MirPrecision::F16
                && c_ok
        } else {
            true
        }
    };
    for i in 0..prog.ops.len() {
        let fma_candidate = match prog.ops[i] {
            MirOp::Binary { op: AluOp::Fadd, dst, a, b, mod_a, mod_b, outmod } => {
                if let Some((pi, ma, mb, m_a, m_b)) =
                    try_extract_fmul(&prog.ops, &def_count, &def_idx, &use_count, &block_of, i, a, mod_a)
                {
                    if def_count[ma.0 as usize] == 1
                        && def_count[mb.0 as usize] == 1
                        && fma_prec_ok(prog, a, dst, ma, mb, FmaC::Reg(b))
                    {
                        let m_a = if mod_a.neg { SrcMod { abs: m_a.abs, neg: !m_a.neg, ..SrcMod::NONE } } else { m_a };
                        Some((pi, MirOp::Fma { dst, a: ma, b: mb, mod_a: m_a, mod_b: m_b, c: FmaC::Reg(b), mod_c: mod_b, outmod }))
                    } else {
                        None
                    }
                } else if let Some((pi, ma, mb, m_a, m_b)) =
                    try_extract_fmul(&prog.ops, &def_count, &def_idx, &use_count, &block_of, i, b, mod_b)
                {
                    if def_count[ma.0 as usize] == 1
                        && def_count[mb.0 as usize] == 1
                        && fma_prec_ok(prog, b, dst, ma, mb, FmaC::Reg(a))
                    {
                        let m_a = if mod_b.neg { SrcMod { abs: m_a.abs, neg: !m_a.neg, ..SrcMod::NONE } } else { m_a };
                        Some((pi, MirOp::Fma { dst, a: ma, b: mb, mod_a: m_a, mod_b: m_b, c: FmaC::Reg(a), mod_c: mod_a, outmod }))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            MirOp::BinaryImm { op: AluOp::Fadd, dst, a, mod_a, imm_bits, outmod } => {
                if let Some((pi, ma, mb, m_a, m_b)) =
                    try_extract_fmul(&prog.ops, &def_count, &def_idx, &use_count, &block_of, i, a, mod_a)
                {
                    if def_count[ma.0 as usize] == 1
                        && def_count[mb.0 as usize] == 1
                        && fma_prec_ok(prog, a, dst, ma, mb, FmaC::Imm(imm_bits))
                    {
                        let m_a = if mod_a.neg { SrcMod { abs: m_a.abs, neg: !m_a.neg, ..SrcMod::NONE } } else { m_a };
                        Some((pi, MirOp::Fma { dst, a: ma, b: mb, mod_a: m_a, mod_b: m_b, c: FmaC::Imm(imm_bits), mod_c: SrcMod::NONE, outmod }))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((pi, fma_op)) = fma_candidate {
            // Note: `prog.ops[pi]` becomes dead and will be removed by the trailing `dce_mir`.
            let _ = pi;
            prog.ops[i] = fma_op;
        }
    }
}

fn upgrade_producer_outmod(op: &mut MirOp, expected: OutMod, target: OutMod) -> bool {
    match op {
        MirOp::Unary { op: u, outmod, .. } if is_float_out_alu(*u) && *outmod == expected => {
            *outmod = target;
            true
        }
        MirOp::Binary { op: b, outmod, .. } if is_float_out_alu(*b) && *outmod == expected => {
            *outmod = target;
            true
        }
        MirOp::BinaryImm { op: b, outmod, .. } if is_float_out_alu(*b) && *outmod == expected => {
            *outmod = target;
            true
        }
        MirOp::Fma { outmod, .. } if *outmod == expected => {
            *outmod = target;
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn try_extract_fmul(
    ops: &[MirOp],
    def_count: &[u32],
    def_idx: &[usize],
    use_count: &[u32],
    block_of: &[u32],
    cur_i: usize,
    v: VReg,
    v_mod: SrcMod,
) -> Option<(usize, VReg, VReg, SrcMod, SrcMod)> {
    if v_mod.abs {
        return None;
    }
    let k = v.0 as usize;
    if def_count[k] != 1 || use_count[k] != 1 {
        return None;
    }
    let pi = def_idx[k];
    if pi == usize::MAX || pi >= cur_i || block_of[pi] != block_of[cur_i] {
        return None;
    }
    match ops[pi] {
        MirOp::Binary { op: AluOp::Fmul, a, b, mod_a, mod_b, outmod: OutMod::None, .. } => {
            Some((pi, a, b, mod_a, mod_b))
        }
        _ => None,
    }
}

fn terminates_block(op: &MirOp) -> bool {
    matches!(op, MirOp::Jump(_) | MirOp::BranchIf { .. } | MirOp::Discard | MirOp::FragWriteOut { .. })
}

struct Blocks {
    block: Vec<usize>,
    ends: Vec<usize>,
    idom: Vec<usize>,
    rank: Vec<usize>,
    loop_depth: Vec<usize>,
    loop_region: Vec<usize>,
}

impl Blocks {
    fn new(prog: &MirProg) -> Self {
        let n = prog.ops.len();
        let mut block = Vec::with_capacity(n);
        let mut ends = Vec::new();
        let mut labels = vec![usize::MAX; prog.next_label as usize];
        for (i, op) in prog.ops.iter().enumerate() {
            if i != 0 && (matches!(op, MirOp::Label(_)) || terminates_block(&prog.ops[i-1])) {
                ends.push(i);
            }
            block.push(ends.len());
            if let MirOp::Label(l) = op { labels[l.0 as usize] = ends.len(); }
        }
        ends.push(n);
        let nb = ends.len();
        let mut succ = vec![Vec::new(); nb];
        let mut pred = vec![Vec::new(); nb];
        // Structured loops occupy contiguous instruction ranges. Equal depth alone
        // does not distinguish sibling loops, so motion also checks intervening headers.
        let mut diff = vec![0isize; nb + 1];
        let mut loop_boundary = vec![false; nb + 1];
        for (b, &end) in ends.iter().enumerate() {
            let tail = &prog.ops[end - 1];
            if let MirOp::Jump(l) | MirOp::BranchIf { target: l, .. } = tail {
                if let Some(&to) = labels.get(l.0 as usize).filter(|&&t| t < nb) {
                    succ[b].push(to);
                    if to <= b {
                        diff[to] += 1;
                        diff[b + 1] -= 1;
                        loop_boundary[to] = true;
                        loop_boundary[b + 1] = true;
                    }
                }
            }
            if b + 1 < nb && (!terminates_block(tail) || matches!(tail, MirOp::BranchIf { .. })) {
                succ[b].push(b + 1);
            }
            for &to in &succ[b] { pred[to].push(b); }
        }
        let mut depth = 0;
        let loop_depth = diff[..nb].iter().map(|d| { depth += d; depth as usize }).collect();

        let mut region = 0;
        let loop_region = loop_boundary[..nb].iter().map(|&boundary| {
            region += usize::from(boundary);
            region
        }).collect();

        // Cooper-Harvey-Kennedy immediate dominators, iterated in reverse postorder.
        let mut post = Vec::new();
        let mut seen = vec![false; nb];
        let mut stack = vec![(0, false)];
        while let Some((b, exit)) = stack.pop() {
            if exit { post.push(b); continue; }
            if core::mem::replace(&mut seen[b], true) { continue; }
            stack.push((b, true));
            stack.extend(succ[b].iter().map(|&s| (s, false)));
        }
        post.reverse();
        let mut rank = vec![usize::MAX; nb];
        for (i, &b) in post.iter().enumerate() { rank[b] = i; }
        let mut cfg = Self { block, ends, idom: vec![usize::MAX; nb], rank, loop_depth, loop_region };
        cfg.idom[0] = 0;
        loop {
            let mut changed = false;
            for &b in &post[1..] {
                let dom = pred[b].iter().copied().filter(|&p| cfg.idom[p] != usize::MAX)
                    .reduce(|a, p| cfg.lca(a,p)).unwrap();
                changed |= cfg.idom[b] != dom;
                cfg.idom[b] = dom;
            }
            if !changed { break; }
        }
        cfg
    }

    fn lca(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            if self.rank[a] > self.rank[b] { a = self.idom[a]; }
            else { b = self.idom[b]; }
        }
        a
    }
}

fn sinkable(op: &MirOp) -> bool {
    matches!(op, MirOp::Const { .. } | MirOp::Mov { .. } | MirOp::ReadPushUniform { .. }
        | MirOp::LoadUboVec4 { .. } | MirOp::LoadAttrVec4 { .. } | MirOp::LoadVaryVec4 { .. }
        | MirOp::LoadFragCoord { .. } | MirOp::Unary { .. } | MirOp::Binary { .. }
        | MirOp::BinaryImm { .. } | MirOp::Fma { .. } | MirOp::Select { .. })
}

/// Place pure SSA definitions at the nearest common dominator of their uses.
pub fn sink_pure_defs(prog: &mut MirProg) -> usize {
    order_defs(prog, true)
}

/// Schedule independent expression trees inside their block, highest register need first.
pub fn sethi_ullman_order(prog: &mut MirProg) {
    order_defs(prog, false);
}

fn order_defs(prog: &mut MirProg, cross_blocks: bool) -> usize {
    use crate::pack::{visit_defs, visit_uses};
    let n = prog.ops.len();
    if n < 2 { return 0; }
    let cfg = Blocks::new(prog);
    let mut placed = cfg.block.clone();
    let mut defs = vec![None; prog.next_vreg as usize];
    let mut mutable = vec![false; defs.len()];
    let mut users = vec![Vec::new(); defs.len()];
    for (i, op) in prog.ops.iter().enumerate() {
        visit_uses(op, |v| users[v.0 as usize].push(i));
        visit_defs(op, |v| {
            let k = v.0 as usize;
            mutable[k] |= defs[k].replace(i).is_some();
        });
    }

    let mut movable = vec![false; n];
    for (i, op) in prog.ops.iter().enumerate().rev() {
        let orig = cfg.block[i];
        if !sinkable(op) || cfg.idom[orig] == usize::MAX { continue; }
        let mut ok = true;
        visit_uses(op, |v| {
            let k = v.0 as usize;
            ok &= !mutable[k] && defs[k].is_none_or(|d| d < i && cfg.idom[cfg.block[d]] != usize::MAX
                && cfg.lca(orig, cfg.block[d]) == cfg.block[d]);
        });
        let mut target: Option<usize> = None;
        visit_defs(op, |v| {
            let k = v.0 as usize;
            ok &= !mutable[k];
            for &u in &users[k] {
                if u <= i || cfg.idom[placed[u]] == usize::MAX { ok = false; break; }
                target = Some(target.map_or(placed[u], |t| cfg.lca(t, placed[u])));
            }
        });
        let Some(mut t) = target else { continue };
        if !ok || cfg.lca(t, orig) != orig { continue; }
        if cross_blocks && t >= orig {
            while t != orig && (t < orig || cfg.loop_depth[t] > cfg.loop_depth[orig] || cfg.loop_region[t] != cfg.loop_region[orig]) {
                t = cfg.idom[t];
            }
            placed[i] = t;
        }
        movable[i] = true;
    }

    // Within each chosen block, emit a producer on demand at its first scheduled
    // consumer. Shared subexpressions are emitted once. Values live into successor
    // blocks have an implicit use immediately before the terminator.
    // Keep sibling lane operations together. Walking four independent color
    // accumulator chains separately would retain three lanes of *every* vec4 load.
    let op_half_weight = |op: &MirOp| -> usize {
        let mut w = 0usize;
        visit_defs(op, |v| {
            w += if prog.prec(v) == MirPrecision::F16 { 1 } else { 2 };
        });
        w.max(1)
    };
    let expression_order = |vector_groups: bool| {
        let mut group: Vec<usize> = (0..n).collect();
        let mut width = vec![1; n];
        let mut half_weight: Vec<usize> = prog.ops.iter().map(op_half_weight).collect();
        if vector_groups {
            for i in 1..n {
                let g = group[i - 1];
                if !movable[i] || !movable[g] || placed[g] != placed[i] {
                    continue;
                }
                let Some((sig, dst_i)) = crate::pack::alu_sig(prog, &prog.ops[i]) else { continue };
                let max_w = if prog.prec(dst_i) == MirPrecision::F16 { 8 } else { 4 };
                if width[g] == max_w {
                    continue;
                }
                if !crate::pack::alu_sig(prog, &prog.ops[g]).is_some_and(|(other, _)| other == sig) {
                    continue;
                }
                let mut independent = true;
                visit_uses(&prog.ops[i], |v| {
                    independent &= !defs[v.0 as usize].is_some_and(|d| d >= g && d < i)
                });
                if independent {
                    group[i] = g;
                    width[g] += 1;
                    half_weight[g] += half_weight[i];
                }
            }
        }
        let mut inputs = vec![Vec::new(); n];
        let mut live_out = vec![Vec::new(); cfg.ends.len()];
        let mut need = half_weight.clone();
        let mut external = vec![false; n];
        for (i, op) in prog.ops.iter().enumerate() {
            let g = group[i];
            visit_uses(op, |v| {
                if let Some(d) = defs[v.0 as usize].filter(|&d| movable[d]) {
                    let d = group[d];
                    if placed[d] == placed[i] {
                        if !inputs[g].contains(&d) {
                            inputs[g].push(d);
                        }
                    } else {
                        external[d] = true;
                    }
                }
            });
            if i + 1 == g + width[g] && !cross_blocks {
                inputs[g].sort_by_key(|&d| core::cmp::Reverse(need[d].saturating_sub(half_weight[d])));
                let mut held = 0;
                for &d in &inputs[g] {
                    need[g] = need[g].max(held + need[d]);
                    held += half_weight[d];
                }
                need[g] = need[g].max(half_weight[g]);
            }
        }
        for (i, &out) in external.iter().enumerate() {
            if out {
                live_out[placed[i]].push(i);
            }
        }

        let mut seen = vec![false; n];
        let mut order = Vec::with_capacity(n);
        let mut stack = Vec::new();
        let mut emit = |root: usize| {
            stack.push((root, false));
            while let Some((i, exit)) = stack.pop() {
                if exit {
                    order.extend(i..i + width[i]);
                    continue;
                }
                if core::mem::replace(&mut seen[i], true) {
                    continue;
                }
                stack.push((i, true));
                stack.extend(inputs[i].iter().rev().map(|&d| (d, false)));
            }
        };
        let mut start = 0;
        for (b, &end) in cfg.ends.iter().enumerate() {
            let term = terminates_block(&prog.ops[end - 1]);
            for i in start..end - usize::from(term) {
                if !movable[i] {
                    emit(i);
                }
            }
            for &i in &live_out[b] {
                emit(i);
            }
            if term {
                emit(end - 1);
            }
            start = end;
        }
        order
    };
    // A vec4 load is one producer with up to four live outputs. Strahler numbers
    // are exact for trees, so compare actual interval half-lane peaks when scheduling a DAG.
    let mut order = expression_order(true);
    let scalar = expression_order(false);
    let grouped_peak = crate::pack::peak_in_order(prog, &order);
    let scalar_peak = crate::pack::peak_in_order(prog, &scalar);
    if scalar_peak <= grouped_peak {
        order = scalar;
    }
    if crate::pack::peak_half_lanes(prog) < scalar_peak.min(grouped_peak) {
        return 0;
    }
    debug_assert_eq!(order.len(), n);
    let changed = order.iter().enumerate().filter(|&(i, &old)| i != old && movable[old]).count();
    if changed != 0 {
        let mut old: Vec<_> = prog.ops.drain(..).map(Some).collect();
        prog.ops.extend(order.into_iter().map(|i| old[i].take().unwrap()));
    }
    changed
}
