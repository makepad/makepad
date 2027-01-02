// SPDX-License-Identifier: MIT OR Apache-2.0
//! Local value numbering before Apple9 register allocation. Draw MIR can
//! redefine a register inside an inlined expression. Number its contents,
//! and start fresh at each join to respect the execution mask.

use super::{visit_uses_mut, Blocks, MirOp, MirProg, Operands, VReg};
use makepad_os_amd_isa::MirAluOp;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Expression {
    Literal(u32),
    Uniform(u32),
    Varying(u8, u8, u8),
    Unary(u8, usize),
    Binary(u8, usize, usize),
    Fma(usize, usize, usize),
    Select(usize, usize, usize),
}

/// What the block knows about its numbered values: how each was computed, and which are f32
/// values that an f16 represents exactly.
#[derive(Default)]
struct Facts {
    how: HashMap<usize, Expression>,
    halves: HashSet<usize>,
}

impl Facts {
    fn is(&self, id: usize, bits: u32) -> bool { self.how.get(&id) == Some(&Expression::Literal(bits)) }

    fn binary(&self, id: usize, op: MirAluOp) -> Option<(usize, usize)> {
        match self.how.get(&id) {
            Some(&Expression::Binary(o, a, b)) if o == op as u8 => Some((a, b)),
            _ => None,
        }
    }

    /// `x` if the value is `x << 16`.
    fn shifted(&self, id: usize) -> Option<usize> {
        self.binary(id, MirAluOp::Ishl).filter(|&(_, n)| self.is(n, 16)).map(|(x, _)| x)
    }

    /// `x` if the value is `x & 0xffff`.
    fn masked(&self, id: usize) -> Option<usize> {
        self.binary(id, MirAluOp::Iand).filter(|&(_, m)| self.is(m, 0xffff)).map(|(x, _)| x)
    }

    /// A value with the same low 16 bits, looking through half packing and unpacking.
    fn low_half(&self, mut id: usize) -> usize {
        loop {
            id = if let Some(x) = self.masked(id) {
                x
            } else if let Some((a, b)) = self.binary(id, MirAluOp::Ior) {
                if self.shifted(b).is_some() { a } else if self.shifted(a).is_some() { b } else { return id }
            } else if let Some((w, _)) = self.binary(id, MirAluOp::Ushr).filter(|&(_, n)| self.is(n, 16)) {
                // The other operand only has low bits, so the upper half is the shifted one.
                match self.binary(w, MirAluOp::Ior) {
                    Some((a, b)) if self.masked(a).is_some() => match self.shifted(b) { Some(x) => x, None => return id },
                    _ => return id,
                }
            } else {
                return id;
            };
        }
    }

    fn learn(&mut self, id: usize, e: Expression) {
        use MirAluOp::*;
        let half = |i: usize| self.halves.contains(&i);
        let op = |o: u8, set: &[MirAluOp]| set.iter().any(|&s| s as u8 == o);
        let exact = match e {
            Expression::Literal(bits) => half_literal(bits) == Some(bits),
            Expression::Unary(o, a) => o == F16ToF32 as u8
                || op(o, &[Fmov, Fabs, Fneg, Ffloor, Fceil, Fround, Ftrunc]) && half(a),
            Expression::Binary(o, a, b) => op(o, &[Fmin, Fmax]) && half(a) && half(b),
            Expression::Select(_, a, b) => half(a) && half(b),
            _ => false,
        };
        if exact { self.halves.insert(id); }
        self.how.insert(id, e);
    }

    /// Simplify `F16ToF32(src)`: skip the packing, and skip a rounding that cannot change its
    /// input. Subnormal results stay with the hardware conversion.
    fn widen(&self, dst: VReg, src: VReg, id: usize, holder: impl Fn(usize) -> Option<VReg>) -> MirOp {
        let low = self.low_half(id);
        if let Some(&Expression::Unary(o, wide)) = self.how.get(&low) {
            if o == MirAluOp::F32ToF16 as u8 {
                if let Some(&Expression::Literal(bits)) = self.how.get(&wide) {
                    if let Some(bits) = half_literal(bits) { return MirOp::Const { dst, bits }; }
                }
                if let Some(src) = holder(wide).filter(|_| self.halves.contains(&wide)) {
                    return MirOp::Mov { dst, src };
                }
            }
        }
        MirOp::Unary { op: MirAluOp::F16ToF32, dst, src: holder(low).unwrap_or(src) }
    }
}

/// An f32 literal rounded to f16 and widened again, if the result is zero or normal.
fn half_literal(bits: u32) -> Option<u32> {
    let h = u32::from(apple_agx::desc::f16_bits(f32::from_bits(bits)));
    let sign = (h & 0x8000) << 16;
    match (h >> 10) & 0x1f {
        0 if h & 0x3ff == 0 && bits << 1 == 0 => Some(sign),
        0 | 0x1f => None,
        e => Some(sign | (e + 112) << 23 | (h & 0x3ff) << 13),
    }
}

/// Keep copies until backwards liveness proves them dead. Overwriting
/// their source or leaving the block can still require the saved value.
pub(crate) fn reuse_values(prog: &mut MirProg) -> Result<(), String> {
    use MirOp::*;
    let mut operands = Operands::default();
    let mut known = HashMap::new();
    let n = prog.num_vregs as usize;
    let mut values: Vec<usize> = (0..n).collect();
    let mut holders: Vec<VReg> = (0..prog.num_vregs).map(VReg).collect();
    let mut changed: Vec<usize> = Vec::new();
    let blocks = Blocks::new(prog)?;
    for range in blocks.starts.windows(2) {
        known.clear();
        let mut facts = Facts::default();
        for i in changed.drain(..) { values[i] = i; }
        holders.truncate(n);
        for op in &mut prog.ops[range[0]..range[1]] {
            let value = |v: VReg| values[v.0 as usize];
            let available = |id: usize| {
                let src = holders[id];
                (value(src) == id).then_some(src)
            };
            visit_uses_mut(op, |v| {
                if let Some(src) = available(value(*v)) { *v = src; }
            });
            if let Select { dst, a, b, .. } = *op {
                if a == b { *op = Mov { dst, src: a }; }
            }
            if let Unary { op: MirAluOp::F16ToF32, dst, src } = *op {
                *op = facts.widen(dst, src, value(src), available);
            }
            // Keep operand order, precision and the distinction between
            // multiply/add and FMA. Texture reads and derivatives stay put.
            let key = match *op {
                Const { bits, .. } => Some(Expression::Literal(bits)),
                LoadUniform { byte_offset, .. } => Some(Expression::Uniform(byte_offset)),
                InterpVarying { param_idx, chan, mode, .. } => Some(Expression::Varying(param_idx, chan, mode as u8)),
                Unary { op, src, .. } => Some(Expression::Unary(op as u8, value(src))),
                Binary { op, a, b, .. } => Some(Expression::Binary(op as u8, value(a), value(b))),
                Fma { a, b, c, .. } => Some(Expression::Fma(value(a), value(b), value(c))),
                Select { cond, a, b, .. } => Some(Expression::Select(value(cond), value(a), value(b))),
                _ => None,
            };
            operands.read(op)?;
            if let Some(src) = key.and_then(|k| known.get(&k).copied()).and_then(available) {
                *op = Mov { dst: operands.defs[0], src };
            }
            let copy = if let Mov { src, .. } = *op { Some(value(src)) } else { None };
            for &dst in &operands.defs {
                let id = copy.unwrap_or_else(|| {
                    holders.push(dst);
                    holders.len() - 1
                });
                if let Some(k) = key {
                    known.insert(k, id);
                    if copy.is_none() { facts.learn(id, k); }
                }
                let i = dst.0 as usize;
                values[i] = id;
                changed.push(i);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_amd_isa::{Label as BlockLabel, MirAluOp};
    use MirOp::*;

    fn widened(word: u32) -> u32 {
        let (sign, e, m) = ((word & 0x8000) << 16, (word >> 10) & 0x1f, word & 0x3ff);
        sign | match e {
            0 => (m as f32 * 2f32.powi(-24)).to_bits(),
            0x1f => 0x7f80_0000 | m << 13,
            _ => (e + 112) << 23 | m << 13,
        }
    }

    #[test]
    fn half_rounding_drops_its_packing_but_never_a_rounding_step() {
        use MirAluOp::*;
        // pack_half2(vec2(a, b)) then unpack_half2: how the front end rounds two f16 lanes.
        fn round(p: &mut MirProg, a: VReg, b: VReg) -> [VReg; 2] {
            let [lo, hi, mask, low, sixteen, high, word, x, y, rx, ry] = std::array::from_fn(|_| p.vreg());
            p.push(Unary { op: F32ToF16, dst: lo, src: a });
            p.push(Unary { op: F32ToF16, dst: hi, src: b });
            p.push(Const { dst: mask, bits: 0xffff });
            p.push(Binary { op: Iand, dst: low, a: lo, b: mask });
            p.push(Const { dst: sixteen, bits: 16 });
            p.push(Binary { op: Ishl, dst: high, a: hi, b: sixteen });
            p.push(Binary { op: Ior, dst: word, a: low, b: high });
            p.push(Binary { op: Iand, dst: x, a: word, b: mask });
            p.push(Binary { op: Ushr, dst: y, a: word, b: sixteen });
            p.push(Unary { op: F16ToF32, dst: rx, src: x });
            p.push(Unary { op: F16ToF32, dst: ry, src: y });
            [rx, ry]
        }
        let mut p = MirProg::default();
        let [a, b, third, product, negated] = std::array::from_fn(|_| p.vreg());
        p.push(LoadUniform { dst: a, byte_offset: 0 });
        p.push(LoadUniform { dst: b, byte_offset: 4 });
        p.push(Const { dst: third, bits: (1f32 / 3.0).to_bits() });
        let [x, y] = round(&mut p, a, b);
        p.push(Binary { op: Fmul, dst: product, a: x, b: y });
        let [product, third] = round(&mut p, product, third);
        // Negation cannot leave the f16 range, so its rounding disappears.
        p.push(Unary { op: Fneg, dst: negated, src: x });
        let [negated, same] = round(&mut p, negated, y);
        p.push(ExportMrt { target: 0, rgba: [product, third, negated, same].map(Some) });
        let mut optimized = p.clone();
        reuse_values(&mut optimized).unwrap();
        super::super::prune(&mut optimized).unwrap();
        let count = |f: fn(&MirOp) -> bool| optimized.ops.iter().filter(|op| f(op)).count();
        assert_eq!(count(|op| matches!(op, Unary { op: F32ToF16, .. })), 3);
        assert_eq!(count(|op| matches!(op, Unary { op: F16ToF32, .. })), 3);
        assert_eq!(count(|op| matches!(op, Binary { op: Iand | Ior | Ishl | Ushr, .. })), 0);
        let cases = [0f32, -0.0, 1.0, 0.1, 1.0 / 3.0, 65519.0, 65520.0, 1e-5, 3e-8, 1e-10, 2049.0, f32::INFINITY, -7.77];
        for a in cases {
            for b in cases {
                let inputs = [a.to_bits(), b.to_bits(), 0, 0];
                let nan = |v: [u32; 4]| v.map(|v| if f32::from_bits(v).is_nan() { f32::NAN.to_bits() } else { v });
                assert_eq!(nan(run(&p, inputs)), nan(run(&optimized, inputs)), "{a} {b}");
            }
        }
    }

    // Independent scalar oracle for the integer and floating point operations
    // in the programs below. Compare bits, including signed zeros and NaNs.
    fn run(p: &MirProg, inputs: [u32; 4]) -> [u32; 4] {
        let mut r = vec![0u32; p.num_vregs as usize];
        let blocks = Blocks::new(p).unwrap();
        let mut pc = 0;
        for _ in 0..p.ops.len() * 8 {
            let read = |v: VReg| r[v.0 as usize];
            let op = &p.ops[pc];
            pc += 1;
            match *op {
                LoadUniform { dst, byte_offset } => r[dst.0 as usize] = inputs[byte_offset as usize / 4],
                Const { dst, bits } => r[dst.0 as usize] = bits,
                Mov { dst, src } => r[dst.0 as usize] = read(src),
                Unary { op, dst, src } => r[dst.0 as usize] = match op {
                    MirAluOp::F32ToF16 => apple_agx::desc::f16_bits(f32::from_bits(read(src))).into(),
                    MirAluOp::F16ToF32 => widened(read(src)),
                    MirAluOp::Fneg => read(src) ^ 0x8000_0000,
                    _ => panic!("unexpected {op:?}"),
                },
                Binary { op, dst, a, b } => {
                    let (x, y) = (read(a), read(b));
                    r[dst.0 as usize] = match op {
                        MirAluOp::Iadd => x.wrapping_add(y),
                        MirAluOp::Ixor => x ^ y,
                        MirAluOp::Ine => if x != y { u32::MAX } else { 0 },
                        MirAluOp::Iand => x & y,
                        MirAluOp::Ior => x | y,
                        MirAluOp::Ishl => x << y,
                        MirAluOp::Ushr => x >> y,
                        MirAluOp::Fmul => (f32::from_bits(x) * f32::from_bits(y)).to_bits(),
                        _ => panic!("unexpected {op:?}"),
                    };
                }
                Select { dst, cond, a, b } => r[dst.0 as usize] = read(if read(cond) != 0 { a } else { b }),
                Label(_) => {}
                BranchIfZero { cond, target } => {
                    if read(cond) == 0 { pc = blocks.starts[blocks.target(target).unwrap()]; }
                }
                BranchIfNonZero { cond, target } => {
                    if read(cond) != 0 { pc = blocks.starts[blocks.target(target).unwrap()]; }
                }
                ExportMrt { rgba, .. } => return rgba.map(|v| read(v.unwrap())),
                _ => panic!("unexpected {op:?}"),
            }
        }
        panic!("test shader did not terminate")
    }

    #[test]
    fn optimized_draw_keeps_loop_carried_values_and_per_draw_uniforms() {
        use MirAluOp::*;
        let mut p = MirProg::default();
        let [a, b, x, y, copy, s, t, i, one, limit, cond] = std::array::from_fn(|_| p.vreg());
        p.num_labels = 2;
        for (dst, byte_offset) in [(a, 0), (b, 4), (i, 8), (limit, 12)] {
            p.push(LoadUniform { dst, byte_offset });
        }
        p.push(Const { dst: one, bits: 1 });
        p.push(Binary { op: Fmul, dst: x, a, b });
        p.push(Mov { dst: copy, src: a });
        p.push(Binary { op: Fmul, dst: y, a: copy, b });
        p.push(Select { dst: s, cond: a, a: x, b: y });
        p.push(Label(BlockLabel(0)));
        p.push(Binary { op: Ixor, dst: t, a: s, b: i });
        p.push(Mov { dst: copy, src: t });
        p.push(Binary { op: Ine, dst: cond, a, b });
        p.push(BranchIfZero { cond, target: BlockLabel(1) });
        p.push(Binary { op: Iadd, dst: a, a, b: one });
        p.push(Label(BlockLabel(1)));
        p.push(Binary { op: Ixor, dst: s, a: copy, b: a });
        p.push(Binary { op: Iadd, dst: i, a: i, b: one });
        p.push(Binary { op: Ine, dst: cond, a: i, b: limit });
        p.push(BranchIfNonZero { cond, target: BlockLabel(0) });
        p.push(ExportMrt { target: 0, rgba: [s, x, y, a].map(Some) });
        let mut optimized = p.clone();
        super::super::prune(&mut optimized).unwrap();
        reuse_values(&mut optimized).unwrap();
        super::super::optimize_mir(&mut optimized, false).unwrap();
        super::super::prune(&mut optimized).unwrap();
        assert!(optimized.ops.len() < p.ops.len());
        let cases = [0, 1, 0x80000000, 0x3f800000, 0x7f800000, 0x7fc00123, u32::MAX];
        for a in cases {
            for b in cases {
                for n in 1..=5 {
                    let inputs = [a, b, 0, n];
                    assert_eq!(run(&p, inputs), run(&optimized, inputs), "{inputs:x?}");
                }
            }
        }
    }

    #[test]
    fn scalar_lanes_share_loads_and_math() {
        let mut p = MirProg::default();
        let [a, b, c, x, y] = std::array::from_fn(|_| p.vreg());
        p.push(LoadUniform { dst: a, byte_offset: 4 });
        p.push(Mov { dst: b, src: a });
        p.push(LoadUniform { dst: c, byte_offset: 4 });
        p.push(Binary { op: MirAluOp::Fmul, dst: x, a, b });
        p.push(Binary { op: MirAluOp::Fmul, dst: y, a: b, b: c });
        p.push(ExportMrt { target: 0, rgba: [Some(x), Some(y), Some(b), Some(c)] });
        reuse_values(&mut p).unwrap();
        super::super::prune(&mut p).unwrap();
        assert_eq!(p.ops.len(), 3);
        assert_eq!(p.ops[2], ExportMrt { target: 0, rgba: [Some(x), Some(x), Some(a), Some(a)] });
    }

    #[test]
    fn overwritten_values_and_control_flow_break_aliases() {
        let mut p = MirProg::default();
        let [a, b, c, d, x, y] = std::array::from_fn(|_| p.vreg());
        p.num_labels = 1;
        p.push(LoadUniform { dst: a, byte_offset: 4 });
        p.push(Mov { dst: b, src: a });
        p.push(Unary { op: MirAluOp::Fneg, dst: x, src: a });
        p.push(Const { dst: a, bits: 0 });
        p.push(Unary { op: MirAluOp::Fneg, dst: y, src: a });
        p.push(LoadUniform { dst: c, byte_offset: 4 });
        p.push(BranchIfZero { cond: b, target: BlockLabel(0) });
        p.push(Label(BlockLabel(0)));
        p.push(LoadUniform { dst: d, byte_offset: 4 });
        p.push(ExportMrt { target: 0, rgba: [Some(x), Some(y), Some(b), Some(d)] });
        let before = p.ops.clone();
        reuse_values(&mut p).unwrap();
        assert_eq!(p.ops, before);
    }
}
