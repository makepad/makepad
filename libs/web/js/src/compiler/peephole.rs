//! Post-emission single-pass peephole optimizer and `Op::Nop` compaction (`Slice 4`).
//!
//! Safety invariants:
//! 1. Every jump target (`Jump`, `JumpIf*`, `PushCatch`, `PushFinally`, `ForInNext`)
//!    and every `strict_ranges` boundary `(lo, hi)` is marked in `is_target`.
//!    No fusion pattern ever spans across an interior `is_target` index.
//! 2. Loop-header `CheckFuel` is folded into back-edge `JumpBack` ONLY when every
//!    control-flow edge targeting it is a strictly backward `Op::Jump` (keeping
//!    function prologue `CheckFuel` and `do..while` headers intact).
//! 3. `AddLocalPop(s)` fuses `[Add, SetLocal(s), Pop]` on already-evaluated
//!    `[old_lhs, rhs]`, preserving ECMA-262 LHS-before-RHS evaluation order.

use super::FnState;
use crate::bytecode::Op;

/// Returns `(target_pc, is_unconditional_jump)` for any pre-peephole control-flow op.
#[inline]
fn pre_target(op: Op) -> Option<(u32, bool)> {
    match op {
        Op::Jump(t) => Some((t, true)),
        Op::JumpIfFalse(t)
        | Op::JumpIfTrue(t)
        | Op::JumpIfNullish(t)
        | Op::JumpIfNotNullish(t)
        | Op::JumpIfNotUndefined(t)
        | Op::PushCatch(t)
        | Op::PushFinally(t)
        | Op::ForInNext(t) => Some((t, false)),
        _ => None,
    }
}

/// Rewrites any jump/handler PC operand through `old_to_new`.
#[inline]
fn remap_op(op: Op, old_to_new: &[u32]) -> Op {
    let map = |t: u32| old_to_new[t as usize];
    match op {
        Op::Jump(t) => Op::Jump(map(t)),
        Op::JumpBack(t) => Op::JumpBack(map(t)),
        Op::JumpIfFalse(t) => Op::JumpIfFalse(map(t)),
        Op::JumpIfTrue(t) => Op::JumpIfTrue(map(t)),
        Op::JumpIfNullish(t) => Op::JumpIfNullish(map(t)),
        Op::JumpIfNotNullish(t) => Op::JumpIfNotNullish(map(t)),
        Op::JumpIfNotUndefined(t) => Op::JumpIfNotUndefined(map(t)),
        Op::PushCatch(t) => Op::PushCatch(map(t)),
        Op::PushFinally(t) => Op::PushFinally(map(t)),
        Op::ForInNext(t) => Op::ForInNext(map(t)),
        Op::LtJumpIfFalse(t) => Op::LtJumpIfFalse(map(t)),
        Op::LeJumpIfFalse(t) => Op::LeJumpIfFalse(map(t)),
        Op::GtJumpIfFalse(t) => Op::GtJumpIfFalse(map(t)),
        Op::GeJumpIfFalse(t) => Op::GeJumpIfFalse(map(t)),
        Op::StrictEqJumpIfFalse(t) => Op::StrictEqJumpIfFalse(map(t)),
        Op::StrictNeqJumpIfFalse(t) => Op::StrictNeqJumpIfFalse(map(t)),
        other => other,
    }
}

/// True when `ops[j]` (`GetLocal`) begins a higher-value fusion that should not
/// have its leading `GetLocal` stolen by `GetLocal2` at `j - 1`.
#[inline]
fn next_starts_better_fusion(ops: &[Op], is_target: &[bool], j: usize) -> bool {
    let n = ops.len();
    if j + 3 <= n
        && !is_target[j + 1]
        && !is_target[j + 2]
        && matches!((ops[j], ops[j + 1], ops[j + 2]), (Op::GetLocal(_), Op::GetLocal(_), Op::GetElem))
    {
        return true;
    }
    if j + 2 <= n && !is_target[j + 1] {
        match (ops[j], ops[j + 1]) {
            (Op::GetLocal(_), Op::GetPropIC(_)) | (Op::GetLocal(_), Op::Sub) => return true,
            (Op::GetLocal(_), Op::Add) => {
                // If `[GetLocal(a), GetLocal(b), Add, SetLocal(s), Pop]`, allow `GetLocal2(a, b)`
                // so `[Add, SetLocal(s), Pop]` fuses into `AddLocalPop(s)` (2 ops total vs 3).
                let followed_by_set_pop = j + 4 <= n
                    && !is_target[j + 2]
                    && !is_target[j + 3]
                    && matches!((ops[j + 2], ops[j + 3]), (Op::SetLocal(_), Op::Pop));
                if !followed_by_set_pop {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Runs the 3-pass peephole optimizer in-place over `state`.
/// Cost: O(`state.ops.len()`), linear single pass + relocation.
pub(super) fn optimize(state: &mut FnState) {
    let ops = &state.ops;
    let n = ops.len();
    if n == 0 {
        return;
    }

    // Pass 1: discover all branch/handler/strict-range targets and foldable loop-header CheckFuels.
    let mut is_target = vec![false; n + 1];
    let mut back_jumps_to = vec![0u32; n + 1];
    let mut non_back_edges_to = vec![false; n + 1];

    for (pc, &op) in ops.iter().enumerate() {
        if let Some((t, is_uncond_jmp)) = pre_target(op) {
            let tu = t as usize;
            if tu <= n {
                is_target[tu] = true;
                if is_uncond_jmp && pc > tu {
                    back_jumps_to[tu] += 1;
                } else {
                    non_back_edges_to[tu] = true;
                }
            }
        }
    }
    for &(lo, hi) in &state.strict_ranges {
        if (lo as usize) <= n {
            is_target[lo as usize] = true;
        }
        if (hi as usize) <= n {
            is_target[hi as usize] = true;
        }
    }

    let mut fold_check_fuel = vec![false; n];
    for i in 1..n {
        if ops[i] == Op::CheckFuel && back_jumps_to[i] > 0 && !non_back_edges_to[i] {
            fold_check_fuel[i] = true;
        }
    }

    // Pass 2: greedy single-pass fusion + Nop / folded CheckFuel elimination.
    let mut new_ops = Vec::with_capacity(n);
    let mut old_to_new = vec![0u32; n + 1];
    let mut i = 0;

    while i < n {
        let new_pc = new_ops.len() as u32;
        old_to_new[i] = new_pc;

        match ops[i] {
            Op::Nop => {
                i += 1;
                continue;
            }
            Op::CheckFuel if fold_check_fuel[i] => {
                i += 1;
                continue;
            }
            Op::Jump(t) if (t as usize) < i && fold_check_fuel[t as usize] => {
                new_ops.push(Op::JumpBack(t));
                i += 1;
                continue;
            }
            _ => {}
        }

        // 3-instruction fusions (no interior jump/strict targets).
        if i + 3 <= n && !is_target[i + 1] && !is_target[i + 2] {
            let fused3 = match (ops[i], ops[i + 1], ops[i + 2]) {
                (Op::GetLocal(a), Op::GetLocal(b), Op::GetElem) => Some(Op::GetLocalElem(a, b)),
                (Op::Add, Op::SetLocal(s), Op::Pop) => Some(Op::AddLocalPop(s)),
                (Op::Dup, Op::GetPropIC(ic), Op::Swap) => Some(Op::GetMethodIC(ic)),
                _ => None,
            };
            if let Some(op) = fused3 {
                new_ops.push(op);
                old_to_new[i + 1] = new_pc;
                old_to_new[i + 2] = new_pc;
                i += 3;
                continue;
            }
        }

        // 2-instruction fusions (no interior jump/strict target at i + 1).
        if i + 2 <= n && !is_target[i + 1] {
            let fused2 = match (ops[i], ops[i + 1]) {
                (Op::SetLocal(s), Op::Pop) => Some(Op::SetLocalPop(s)),
                (Op::GetLocal(a), Op::GetPropIC(ic)) => Some(Op::GetLocalPropIC(a, ic)),
                (Op::PushI32(k), Op::Add) => Some(Op::AddI32(k)),
                (Op::PushI32(k), Op::Sub) => Some(Op::SubI32(k)),
                (Op::GetLocal(s), Op::Add) => Some(Op::AddLocal(s)),
                (Op::GetLocal(s), Op::Sub) => Some(Op::SubLocal(s)),
                (Op::Add, Op::SetLocalPop(s)) => Some(Op::AddLocalPop(s)),
                (Op::Lt, Op::JumpIfFalse(t)) => Some(Op::LtJumpIfFalse(t)),
                (Op::Le, Op::JumpIfFalse(t)) => Some(Op::LeJumpIfFalse(t)),
                (Op::Gt, Op::JumpIfFalse(t)) => Some(Op::GtJumpIfFalse(t)),
                (Op::Ge, Op::JumpIfFalse(t)) => Some(Op::GeJumpIfFalse(t)),
                (Op::StrictEq, Op::JumpIfFalse(t)) => Some(Op::StrictEqJumpIfFalse(t)),
                (Op::StrictNeq, Op::JumpIfFalse(t)) => Some(Op::StrictNeqJumpIfFalse(t)),
                (Op::GetLocal(a), Op::GetLocal(b)) if !next_starts_better_fusion(ops, &is_target, i + 1) => {
                    Some(Op::GetLocal2(a, b))
                }
                _ => None,
            };
            if let Some(op) = fused2 {
                new_ops.push(op);
                old_to_new[i + 1] = new_pc;
                i += 2;
                continue;
            }
        }

        new_ops.push(ops[i]);
        i += 1;
    }
    old_to_new[n] = new_ops.len() as u32;

    // Pass 3: relocate all jump/handler targets, line_table, callee_names, and strict_ranges.
    for op in &mut new_ops {
        *op = remap_op(*op, &old_to_new);
    }

    let mut new_lines: Vec<(u32, u32)> = Vec::with_capacity(state.line_table.len());
    for &(old_pc, line) in &state.line_table {
        let mapped = old_to_new[(old_pc as usize).min(n)];
        if let Some(last) = new_lines.last_mut() {
            if last.0 == mapped {
                last.1 = line;
                continue;
            }
            if last.1 == line {
                continue;
            }
        }
        new_lines.push((mapped, line));
    }
    state.line_table = new_lines;

    for (pc, _) in &mut state.callee_names {
        *pc = old_to_new[(*pc as usize).min(n)];
    }

    for (lo, hi) in &mut state.strict_ranges {
        *lo = old_to_new[(*lo as usize).min(n)];
        *hi = old_to_new[(*hi as usize).min(n)];
    }
    state.strict_ranges.retain(|&(lo, hi)| lo < hi);

    state.ops = new_ops;
}
