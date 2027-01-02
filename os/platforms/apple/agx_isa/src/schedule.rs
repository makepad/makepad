// SPDX-License-Identifier: MIT OR Apache-2.0
//! Batch independent texture samples and device loads before register allocation, so one
//! scoreboard wait covers many round trips. An operation never leaves its basic block: it runs
//! under the same execution mask, with the same helper lanes, and never crosses a discard.

use makepad_os_amd_isa::{MirOp, MirProg};
use std::collections::HashMap;

use crate::regalloc::{Blocks, Operands, MAX_IN_FLIGHT};

/// Uniform words one batch may keep live, a full complement of four-word loads.
const MAX_UNIFORM_WORDS: usize = 4 * MAX_IN_FLIGHT;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read { Sample, Attribute, Uniform(u32) }

fn read_kind(op: &MirOp) -> Option<Read> {
    match *op {
        MirOp::TexSample { .. } => Some(Read::Sample),
        MirOp::LoadAttrVec4 { .. } => Some(Read::Attribute),
        MirOp::LoadUniform { byte_offset, .. } => Some(Read::Uniform(byte_offset)),
        _ => None,
    }
}

fn is_export(op: &MirOp) -> bool {
    matches!(op, MirOp::ExportPos { .. } | MirOp::ExportParam { .. } | MirOp::ExportMrt { .. })
}

/// Keep the source order, but issue each asynchronous read together with the later ones in its
/// block that do not depend on a pending result. Their address arithmetic moves along.
pub(crate) fn batch_reads(prog: &mut MirProg) -> Result<(), String> {
    use MirOp::*;
    let blocks = Blocks::new(prog)?;
    let mut out = Vec::with_capacity(prog.ops.len());
    for range in blocks.starts.windows(2) {
        let (mut start, mut end) = (range[0], range[1]);
        if start < end && matches!(prog.ops[start], Label(_)) {
            out.push(prog.ops[start].clone());
            start += 1;
        }
        if start < end && matches!(prog.ops[end - 1], Discard | Jump(_) | BranchIfZero { .. } | BranchIfNonZero { .. }) {
            end -= 1;
        }
        batch_block(&prog.ops[start..end], &mut out)?;
        out.extend_from_slice(&prog.ops[end..range[1]]);
    }
    prog.ops = out;
    fill_tuples(prog);
    Ok(())
}

/// For every operation, the earlier ones it must follow: producers of its inputs, and readers
/// and writers of the registers it overwrites. Draw MIR is not SSA. Exports keep their order.
fn predecessors(ops: &[MirOp]) -> Result<Vec<Vec<usize>>, String> {
    let mut writer = HashMap::<u32, usize>::new();
    let mut readers = HashMap::<u32, Vec<usize>>::new();
    let mut operands = Operands::default();
    let mut export = None;
    let mut preds = Vec::with_capacity(ops.len());
    for (i, op) in ops.iter().enumerate() {
        operands.read(op)?;
        let mut before = Vec::new();
        for v in &operands.uses {
            before.extend(writer.get(&v.0));
            readers.entry(v.0).or_default().push(i);
        }
        for v in &operands.defs {
            before.extend(writer.insert(v.0, i));
            before.extend(readers.remove(&v.0).into_iter().flatten().filter(|&r| r != i));
        }
        if is_export(op) { before.extend(export.replace(i)); }
        preds.push(before);
    }
    Ok(preds)
}

fn batch_block(ops: &[MirOp], out: &mut Vec<MirOp>) -> Result<(), String> {
    let kinds: Vec<_> = ops.iter().map(read_kind).collect();
    if kinds.iter().flatten().count() < 2 {
        out.extend_from_slice(ops);
        return Ok(());
    }
    let preds = predecessors(ops)?;
    let mut done = vec![false; ops.len()];
    // Whether an operation has to wait for a read that is not in an earlier batch.
    let mut blocked = vec![false; ops.len()];
    for at in 0..ops.len() {
        if done[at] { continue; }
        if kinds[at].is_none() {
            done[at] = true;
            out.push(ops[at].clone());
            continue;
        }
        let mut batch = Vec::new();
        let (mut samples, mut attributes, mut words) = (0, 0, 0);
        for i in at..ops.len() {
            if done[i] { continue; }
            blocked[i] = preds[i].iter().any(|&p| !done[p] && (kinds[p].is_some() || blocked[p]));
            let Some(kind) = kinds[i].filter(|_| !blocked[i]) else { continue };
            let (used, limit) = match kind {
                Read::Sample => (&mut samples, MAX_IN_FLIGHT),
                Read::Attribute => (&mut attributes, MAX_IN_FLIGHT),
                Read::Uniform(_) => (&mut words, MAX_UNIFORM_WORDS),
            };
            if *used < limit {
                *used += 1;
                batch.push(i);
            }
        }
        // Address arithmetic first, in source order.
        let mut slice = Vec::new();
        let mut stack: Vec<usize> = batch.iter().flat_map(|&i| &preds[i]).copied().collect();
        while let Some(i) = stack.pop() {
            if !std::mem::replace(&mut done[i], true) {
                slice.push(i);
                stack.extend(&preds[i]);
            }
        }
        slice.sort_unstable();
        out.extend(slice.into_iter().map(|i| ops[i].clone()));
        // Publishing coordinates waits on the slot loads complete on, so samples go first.
        // Uniforms in address order share vector loads.
        batch.sort_by_key(|&i| match kinds[i] {
            Some(Read::Uniform(offset)) => (2, offset),
            Some(Read::Attribute) => (1, 0),
            _ => (0, 0),
        });
        for i in batch {
            done[i] = true;
            out.push(ops[i].clone());
        }
    }
    Ok(())
}

/// Vector reads write whole register tuples. Name the unused lanes, so the allocator can give
/// the read its own destination instead of a shared temporary that has to be copied out.
fn fill_tuples(prog: &mut MirProg) {
    let mut ops = std::mem::take(&mut prog.ops);
    for op in &mut ops {
        let lanes = match op {
            MirOp::TexSample { dsts, .. } => &mut dsts[..],
            MirOp::LoadAttrVec4 { dsts, .. } => {
                let n = dsts.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
                &mut dsts[..n]
            }
            _ => continue,
        };
        for lane in lanes { lane.get_or_insert_with(|| prog.vreg()); }
    }
    prog.ops = ops;
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_amd_isa::{MirAluOp, TexSampleKind, VReg};

    fn sample(p: &mut MirProg, coord: VReg) -> VReg {
        let dst = p.vreg();
        p.push(MirOp::TexSample {
            kind: TexSampleKind::Implicit, tex_slot: 0, samp_slot: 0, coord_x: coord, coord_y: coord,
            extra: None, dsts: [Some(dst), None, None, None],
        });
        dst
    }

    fn add(p: &mut MirProg, a: VReg, b: VReg) -> VReg {
        let dst = p.vreg();
        p.push(MirOp::Binary { op: MirAluOp::Fadd, dst, a, b });
        dst
    }

    fn samples(p: &MirProg) -> Vec<usize> {
        p.ops.iter().enumerate().filter(|(_, op)| matches!(op, MirOp::TexSample { .. })).map(|(i, _)| i).collect()
    }

    #[test]
    fn independent_samples_join_and_dependent_ones_follow_their_coordinates() {
        let mut p = MirProg::default();
        let uv = p.vreg();
        p.push(MirOp::Const { dst: uv, bits: 0 });
        let a = sample(&mut p, uv);
        let a = add(&mut p, a, a);
        let moved = add(&mut p, uv, uv);
        let b = sample(&mut p, moved);
        let sum = add(&mut p, a, b);
        let c = sample(&mut p, sum);
        p.push(MirOp::ExportMrt { target: 0, rgba: [Some(c); 4] });
        batch_reads(&mut p).unwrap();
        // uv, uv + uv, both samples, a + a, the sum, then the sample which reads it.
        assert_eq!(samples(&p), [2, 3, 6]);
        assert!(matches!(p.ops[1], MirOp::Binary { dst, .. } if dst == moved));
        for op in &p.ops {
            if let MirOp::TexSample { dsts, .. } = op { assert!(dsts.iter().all(Option::is_some)); }
        }
    }

    #[test]
    fn overwritten_coordinates_and_control_flow_stay_in_order() {
        let mut p = MirProg::default();
        let uv = p.vreg();
        p.push(MirOp::Const { dst: uv, bits: 0 });
        let a = sample(&mut p, uv);
        // The second sample needs the new coordinate, which depends on the first result.
        p.push(MirOp::Mov { dst: uv, src: a });
        let b = sample(&mut p, uv);
        p.push(MirOp::Discard);
        let c = sample(&mut p, a);
        p.push(MirOp::ExportMrt { target: 0, rgba: [Some(a), Some(b), Some(c), Some(c)] });
        batch_reads(&mut p).unwrap();
        assert_eq!(samples(&p), [1, 3, 5]);
        assert!(matches!(p.ops[4], MirOp::Discard));
    }

    #[test]
    fn long_runs_split_into_bounded_batches() {
        let mut p = MirProg::default();
        let uv = p.vreg();
        p.push(MirOp::Const { dst: uv, bits: 0 });
        let mut sum = uv;
        for _ in 0..MAX_IN_FLIGHT + 3 {
            let s = sample(&mut p, uv);
            sum = add(&mut p, sum, s);
        }
        p.push(MirOp::ExportMrt { target: 0, rgba: [Some(sum); 4] });
        batch_reads(&mut p).unwrap();
        let first: Vec<_> = (1..=MAX_IN_FLIGHT).collect();
        let second = 2 * MAX_IN_FLIGHT + 1;
        assert_eq!(samples(&p), [first, vec![second, second + 1, second + 2]].concat());
    }
}
