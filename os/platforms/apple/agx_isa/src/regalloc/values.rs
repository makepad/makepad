// SPDX-License-Identifier: MIT OR Apache-2.0
//! Local value numbering before Apple9 register allocation. Draw MIR can
//! redefine a register inside an inlined expression. Number its contents,
//! and start fresh at each join to respect the execution mask.

use super::{visit_uses_mut, Blocks, MirOp, MirProg, Operands, VReg};
use std::collections::HashMap;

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
                if let Some(k) = key { known.insert(k, id); }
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
                Binary { op, dst, a, b } => {
                    let (x, y) = (read(a), read(b));
                    r[dst.0 as usize] = match op {
                        MirAluOp::Iadd => x.wrapping_add(y),
                        MirAluOp::Ixor => x ^ y,
                        MirAluOp::Ine => if x != y { u32::MAX } else { 0 },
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
