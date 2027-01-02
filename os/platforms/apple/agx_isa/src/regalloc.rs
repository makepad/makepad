//! Allocate scalar live intervals in the G16G word register file. The low
//! registers hold stage inputs, address and texture tuples, and blend temporaries.

use makepad_os_amd_isa::{MirOp, MirProg, VReg};
use std::collections::BTreeSet;
use std::ops::Range;

use crate::encode::Register;

mod values;
pub(crate) use values::reuse_values;

pub(crate) const FIRST_VALUE: u8 = 14;
/// Hardware per-invocation scratch ceiling encoded by 8-byte `SPILL_LOAD` (`word 0..1023`).
pub(crate) const MAX_SPILL_WORDS: u16 = 1024;
/// Reads outstanding on one scoreboard slot. Eight is the deepest use proven on hardware (the
/// publications of the WM quad vertex shader).
pub(crate) const MAX_IN_FLIGHT: usize = 8;
/// `TEXTURE_SAMPLE` only addresses destinations below this register.
pub(crate) const SAMPLE_LIMIT: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Location {
    Reg(Register),
    Spill(u16),
}

#[derive(Default)]
pub(crate) struct Operands {
    pub uses: Vec<VReg>,
    pub defs: Vec<VReg>,
}

impl Operands {
    pub fn read(&mut self, op: &MirOp) -> Result<(), String> {
        use MirOp::*;
        self.uses.clear();
        self.defs.clear();
        match *op {
            Const { dst, .. } | LoadUniform { dst, .. } | LoadVertexId { dst }
                | LoadInstanceId { dst } | InterpVarying { dst, .. } => self.defs.push(dst),
            Mov { dst, src } | Unary { dst, src, .. } | Deriv { dst, src, .. } => {
                self.defs.push(dst);
                self.uses.push(src);
            }
            Binary { dst, a, b, .. } => { self.defs.push(dst); self.uses.extend([a, b]); }
            Fma { dst, a, b, c } | Select { dst, a, b, cond: c } => {
                self.defs.push(dst);
                self.uses.extend([a, b, c]);
            }
            LoadAttrVec4 { dsts, .. } | LoadFragCoord { dsts } => self.defs.extend(dsts.into_iter().flatten()),
            TexSample { coord_x, coord_y, extra, dsts, .. } => {
                self.uses.extend([coord_x, coord_y]);
                self.uses.extend(extra);
                self.defs.extend(dsts.into_iter().flatten());
            }
            ExportPos { xyzw } | ExportParam { xyzw, .. } | ExportMrt { rgba: xyzw, .. } => {
                self.uses.extend(xyzw.into_iter().flatten());
            }
            BranchIfZero { cond, .. } | BranchIfNonZero { cond, .. } => self.uses.push(cond),
            Discard | Jump(_) | Label(_) => {}
            _ => return Err(format!("compute operation in AGX draw stage: {op:?}")),
        }
        Ok(())
    }
}

/// Visits every input `VReg` operand of `op` in place (used by copy propagation & rematerialization).
fn visit_uses_mut(op: &mut MirOp, mut f: impl FnMut(&mut VReg)) {
    use MirOp::*;
    match op {
        Mov { src, .. } | Unary { src, .. } | Deriv { src, .. } => f(src),
        Binary { a, b, .. } => {
            f(a);
            f(b);
        }
        Fma { a, b, c, .. } | Select { a, b, cond: c, .. } => {
            f(a);
            f(b);
            f(c);
        }
        TexSample { coord_x, coord_y, extra, .. } => {
            f(coord_x);
            f(coord_y);
            if let Some(e) = extra {
                f(e);
            }
        }
        ExportPos { xyzw } | ExportParam { xyzw, .. } | ExportMrt { rgba: xyzw, .. } => {
            for v in xyzw.iter_mut().flatten() {
                f(v);
            }
        }
        BranchIfZero { cond, .. } | BranchIfNonZero { cond, .. } => f(cond),
        _ => {}
    }
}

/// Collects the input `VReg`s read by `op` (up to 4 in draw MIR).
pub(crate) fn op_uses(op: &MirOp) -> ([VReg; 4], usize) {
    let mut out = [VReg(0); 4];
    let mut len = 0usize;
    let mut push = |v: VReg| {
        if len < out.len() {
            out[len] = v;
            len += 1;
        }
    };
    use MirOp::*;
    match *op {
        Mov { src, .. } | Unary { src, .. } | Deriv { src, .. } => push(src),
        Binary { a, b, .. } => {
            push(a);
            push(b);
        }
        Fma { a, b, c, .. } | Select { a, b, cond: c, .. } => {
            push(a);
            push(b);
            push(c);
        }
        TexSample { coord_x, coord_y, extra, .. } => {
            push(coord_x);
            push(coord_y);
            if let Some(e) = extra {
                push(e);
            }
        }
        ExportPos { xyzw } | ExportParam { xyzw, .. } | ExportMrt { rgba: xyzw, .. } => {
            for v in xyzw.into_iter().flatten() {
                push(v);
            }
        }
        BranchIfZero { cond, .. } | BranchIfNonZero { cond, .. } => push(cond),
        _ => {}
    }
    (out, len)
}

/// A label and the instruction following a transfer both start a basic block.
/// The synthetic exit is the index just after the final block.
pub(crate) struct Blocks {
    pub starts: Vec<usize>,
    targets: Vec<Option<usize>>,
}

impl Blocks {
    pub fn new(prog: &MirProg) -> Result<Self, String> {
        use MirOp::*;
        let mut starts = vec![0, prog.ops.len()];
        let mut targets = vec![None; prog.num_labels as usize];
        for (i, op) in prog.ops.iter().enumerate() {
            if let Label(l) = op {
                starts.push(i);
                targets[l.0 as usize] = Some(i);
            }
            if matches!(op, Discard | Jump(_) | BranchIfZero { .. } | BranchIfNonZero { .. }) { starts.push(i + 1); }
        }
        starts.sort_unstable();
        starts.dedup();
        for pos in targets.iter_mut().flatten() {
            *pos = starts.binary_search(pos).map_err(|_| "missing AGX block")?;
        }
        Ok(Self { starts, targets })
    }

    pub fn target(&self, l: makepad_os_amd_isa::Label) -> Result<usize, String> {
        self.targets[l.0 as usize].ok_or_else(|| "undefined AGX label".into())
    }
}

/// Reduces live GPR pressure before pruning & allocation:
/// 1. Propagates single-def `Mov` copies within a basic block (or from non-looped entry block 0).
/// 2. Rematerializes long-lived single-def `Const` values directly before each use so hoisted
///    float/int literals never pin GPRs across the shader.
pub(crate) fn optimize_mir(prog: &mut MirProg, rematerialize: bool) -> Result<(), String> {
    let blocks = Blocks::new(prog)?;
    let n_vregs = prog.num_vregs as usize;
    let mut def_count = vec![0u32; n_vregs];
    let mut def_idx = vec![0usize; n_vregs];
    let mut def_block = vec![0usize; n_vregs];

    let mut op_block = vec![0usize; prog.ops.len()];
    for (b, w) in blocks.starts.windows(2).enumerate() {
        for slot in &mut op_block[w[0]..w[1]] {
            *slot = b;
        }
    }
    let block0_is_target = prog.ops.iter().any(|op| match op {
        MirOp::Jump(l) | MirOp::BranchIfZero { target: l, .. } | MirOp::BranchIfNonZero { target: l, .. } => {
            blocks.target(*l).ok() == Some(0)
        }
        _ => false,
    });

    let mut operands = Operands::default();
    for (i, op) in prog.ops.iter().enumerate() {
        operands.read(op)?;
        let b = op_block[i];
        for &d in &operands.defs {
            let idx = d.0 as usize;
            def_count[idx] = def_count[idx].saturating_add(1);
            def_idx[idx] = i;
            def_block[idx] = b;
        }
    }
    // 1. Single-def copy propagation when `src` dominates `dst` safely.
    let mut alias: Vec<Option<VReg>> = vec![None; n_vregs];
    let mut previous_read = vec![None; n_vregs];
    for (i, op) in prog.ops.iter().enumerate() {
        if let MirOp::Mov { dst, src } = *op {
            let (d, s) = (dst.0 as usize, src.0 as usize);
            if d != s && def_count[d] == 1 && def_count[s] == 1 && def_idx[s] < i {
                // In the same block the two definitions always execute together.
                // A loop may still read the previous copy after src is overwritten.
                let same_block = def_block[s] == def_block[d]
                    && previous_read[d] != Some(def_block[d]);
                let from_entry = def_block[s] == 0 && !block0_is_target;
                if same_block || from_entry {
                    alias[d] = Some(alias[s].unwrap_or(src));
                }
            }
        }
        operands.read(op)?;
        for &v in &operands.uses { previous_read[v.0 as usize] = Some(op_block[i]); }
    }
    if alias.iter().any(Option::is_some) {
        for op in &mut prog.ops {
            visit_uses_mut(op, |v| *v = alias[v.0 as usize].unwrap_or(*v));
        }
    }
    if !rematerialize { return Ok(()); }

    // Only duplicate literals if register pressure would require spilling.
    let mut last_use = vec![0usize; n_vregs];
    let mut use_in_other_block = vec![false; n_vregs];
    for (i, op) in prog.ops.iter().enumerate() {
        operands.read(op)?;
        let b = op_block[i];
        for &u in &operands.uses {
            let idx = u.0 as usize;
            last_use[idx] = last_use[idx].max(i);
            if def_count[idx] == 1 && def_block[idx] != b {
                use_in_other_block[idx] = true;
            }
        }
    }

    let mut remat_bits: Vec<Option<u32>> = vec![None; n_vregs];
    let mut any_remat = false;
    for (i, op) in prog.ops.iter().enumerate() {
        if let MirOp::Const { dst, bits } = *op {
            let d = dst.0 as usize;
            if def_count[d] == 1 && (use_in_other_block[d] || last_use[d].saturating_sub(i) > 2) {
                remat_bits[d] = Some(bits);
                any_remat = true;
            }
        }
    }
    if any_remat {
        let old_ops = std::mem::take(&mut prog.ops);
        let mut new_ops = Vec::with_capacity(old_ops.len() + old_ops.len() / 4);
        for mut op in old_ops {
            let mut local_map: [(u32, VReg); 4] = [(0, VReg(0)); 4];
            let mut local_len = 0usize;
            visit_uses_mut(&mut op, |v| {
                let idx = v.0 as usize;
                if let Some(&Some(bits)) = remat_bits.get(idx) {
                    if let Some(&(_, fresh)) = local_map[..local_len].iter().find(|&&(old, _)| old == v.0) {
                        *v = fresh;
                    } else {
                        let fresh = prog.vreg();
                        new_ops.push(MirOp::Const { dst: fresh, bits });
                        if local_len < local_map.len() {
                            local_map[local_len] = (v.0, fresh);
                            local_len += 1;
                        }
                        *v = fresh;
                    }
                }
            });
            new_ops.push(op);
        }
        prog.ops = new_ops;
    }
    Ok(())
}

/// Backward liveness removes a definition only if every successor ignores it.
/// This also drops unused initial values of globals and inlined function locals.
pub(crate) fn prune(prog: &mut MirProg) -> Result<(), String> {
    use MirOp::*;
    let blocks = Blocks::new(prog)?;
    let count = blocks.starts.len() - 1;
    let mut preds = vec![Vec::new(); count+1];
    let mut succs = vec![Vec::new(); count];
    for (i, edges) in succs.iter_mut().enumerate() {
        let end = blocks.starts[i+1];
        match &prog.ops[end-1] {
            Discard => {}
            Jump(l) => edges.push(blocks.target(*l)?),
            BranchIfZero { target, .. } | BranchIfNonZero { target, .. } => {
                edges.extend([i+1, blocks.target(*target)?]);
            }
            _ => edges.push(i+1),
        }
        for &s in edges.iter() { preds[s].push(i); }
    }

    let mut incoming = vec![BTreeSet::<u32>::new(); count+1];
    let mut pending: BTreeSet<_> = (0..count).collect();
    let mut keep = vec![false; prog.ops.len()];
    let mut operands = Operands::default();
    while let Some(block) = pending.pop_last() {
        let mut live = BTreeSet::new();
        for s in &succs[block] { live.extend(&incoming[*s]); }
        for i in (blocks.starts[block]..blocks.starts[block+1]).rev() {
            operands.read(&prog.ops[i])?;
            keep[i] = operands.defs.is_empty() || operands.defs.iter().any(|r| live.contains(&r.0));
            if keep[i] {
                for r in &operands.defs { live.remove(&r.0); }
                live.extend(operands.uses.iter().map(|r| r.0));
            }
        }
        if incoming[block] != live {
            incoming[block] = live;
            pending.extend(&preds[block]);
        }
    }
    let mut decisions = keep.into_iter();
    prog.ops.retain(|_| decisions.next() == Some(true));
    Ok(())
}

/// Consecutive uniform words starting at `ops[at]` that one vector load fetches. A gap may be
/// padding or an unused lane.
pub(crate) fn uniform_run(ops: &[MirOp], at: usize) -> Range<usize> {
    let word = |i: usize| match ops.get(i) {
        Some(&MirOp::LoadUniform { byte_offset, .. }) => Some(byte_offset),
        _ => None,
    };
    let n = (1..4).take_while(|&n| word(at + n).is_some_and(|w| w.checked_sub(4 * n as u32) == word(at))).count();
    at..at + 1 + n
}

/// Destinations of one vector read, wanted in consecutive registers below `limit`.
struct Tuple { regs: Vec<usize>, limit: u8 }

/// Vector reads whose destinations all begin at the read. Any other destination may hold an
/// older value while its neighbours are being chosen.
fn tuples(prog: &MirProg, intervals: &[(usize, usize)], max_regs: u8) -> Vec<Tuple> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < prog.ops.len() {
        let mut next = at + 1;
        let (dsts, limit): (Vec<Option<(VReg, usize)>>, u8) = match prog.ops[at] {
            MirOp::TexSample { dsts, .. } => (dsts.map(|v| v.map(|v| (v, at))).to_vec(), max_regs.min(SAMPLE_LIMIT)),
            MirOp::LoadAttrVec4 { dsts, .. } => {
                let n = dsts.iter().rposition(Option::is_some).map_or(0, |i| i + 1);
                (dsts[..n].iter().map(|v| v.map(|v| (v, at))).collect(), max_regs)
            }
            MirOp::LoadUniform { .. } => {
                let run = uniform_run(&prog.ops, at);
                next = run.end;
                (run.map(|i| match prog.ops[i] {
                    MirOp::LoadUniform { dst, .. } => Some((dst, i)),
                    _ => None,
                }).collect(), max_regs)
            }
            _ => (Vec::new(), 0),
        };
        let regs: Vec<_> = dsts.iter().flatten().filter(|(v, i)| intervals[v.0 as usize].0 == *i)
            .map(|(v, _)| v.0 as usize).collect();
        let distinct = regs.iter().collect::<BTreeSet<_>>().len() == dsts.len();
        if regs.len() > 1 && distinct { out.push(Tuple { regs, limit }); }
        at = next;
    }
    out
}

pub(crate) struct Allocation {
    locations: Vec<Location>,
    pub count: u8,
    pub spill_words: u16,
}

impl Allocation {
    pub fn get(&self, v: VReg) -> Register {
        match self.locations[v.0 as usize] {
            Location::Reg(r) => r,
            Location::Spill(_) => unreachable!("spill-free caller queried a spilled VReg"),
        }
    }

    pub fn loc(&self, v: VReg) -> Location {
        self.locations[v.0 as usize]
    }

    pub fn scratch_bytes(&self) -> u16 {
        if self.spill_words == 0 {
            0
        } else {
            ((u32::from(self.spill_words) * 4).next_multiple_of(16)) as u16
        }
    }

    pub fn new(prog: &MirProg) -> Result<Self, String> {
        Self::allocate(prog, 128, false)
    }

    pub fn new_with_limit(prog: &MirProg, max_regs: u8) -> Result<Self, String> {
        Self::allocate(prog, max_regs, false)
    }

    /// Tries spill-free allocation in `FIRST_VALUE..max_regs`; if register pressure overflows,
    /// retries in `FIRST_VALUE..(max_regs - reserve_spill_tmps)` and spills furthest-end intervals
    /// into hardware per-invocation scratch words (`0..MAX_SPILL_WORDS`), leaving the top
    /// `reserve_spill_tmps` GPRs exclusively for reload/store temporaries.
    pub fn new_with_spill(prog: &MirProg, max_regs: u8, reserve_spill_tmps: u8) -> Result<Self, String> {
        if let Ok(alloc) = Self::allocate(prog, max_regs, false) {
            return Ok(alloc);
        }
        let usable = max_regs.saturating_sub(reserve_spill_tmps);
        let mut alloc = Self::allocate(prog, usable, true)?;
        if alloc.spill_words > 0 {
            alloc.count = max_regs;
        }
        Ok(alloc)
    }

    fn allocate(prog: &MirProg, max_regs: u8, allow_spill: bool) -> Result<Self, String> {
        let mut intervals = vec![(usize::MAX, 0); prog.num_vregs as usize];
        let mut labels = vec![None; prog.num_labels as usize];
        let mut operands = Operands::default();
        for (i, op) in prog.ops.iter().enumerate() {
            if let MirOp::Label(l) = op { labels[l.0 as usize] = Some(i); }
            operands.read(op)?;
            for v in operands.uses.iter().chain(&operands.defs) {
                let (begin, end) = &mut intervals[v.0 as usize];
                *begin = (*begin).min(i);
                *end = i;
            }
        }
        for (i, op) in prog.ops.iter().enumerate() {
            let label = match op {
                MirOp::Jump(l) | MirOp::BranchIfZero { target: l, .. } | MirOp::BranchIfNonZero { target: l, .. } => l,
                _ => continue,
            };
            let head = labels[label.0 as usize].ok_or("undefined AGX branch label")?;
            if head < i {
                for (start, end) in &mut intervals {
                    if *start <= head && head <= *end { *end = (*end).max(i); }
                }
            }
        }
        // Samples issued together must not share a destination, not even one that is never read.
        let mut at = 0;
        while at < prog.ops.len() {
            let run = prog.ops[at..].iter().take(MAX_IN_FLIGHT)
                .take_while(|op| matches!(op, MirOp::TexSample { .. })).count();
            for op in &prog.ops[at..at + run] {
                operands.read(op)?;
                for v in &operands.defs {
                    let end = &mut intervals[v.0 as usize].1;
                    *end = (*end).max(at + run - 1);
                }
            }
            at += run.max(1);
        }
        let tuples = tuples(prog, &intervals, max_regs);
        let mut tuple_at = vec![None; intervals.len()];
        for (i, t) in tuples.iter().enumerate() {
            for &v in &t.regs { tuple_at[v] = Some(i); }
        }
        let mut tried = vec![false; tuples.len()];
        let mut placed = vec![false; intervals.len()];
        let mut order: Vec<_> = (0..intervals.len()).filter(|&v| intervals[v].0 != usize::MAX).collect();
        order.sort_unstable_by_key(|&v| (intervals[v].0, v));
        let mut locations = vec![Location::Reg(Register::new(FIRST_VALUE)?); intervals.len()];
        let mut free: BTreeSet<u8> = (FIRST_VALUE..max_regs).collect();
        let mut active = BTreeSet::<(usize, u8, usize)>::new();
        let mut free_spills = Vec::<(usize, u16)>::new();
        let mut active_spills = BTreeSet::<(usize, u16)>::new();
        let mut spill_words = 0u16;
        let alloc_spill = |iv_start: usize, iv_end: usize, free_spills: &mut Vec<(usize, u16)>, active_spills: &mut BTreeSet<(usize, u16)>, spill_words: &mut u16| -> Result<u16, String> {
            let slot = if let Some(pos) = free_spills.iter().position(|&(prev_end, _)| prev_end < iv_start) {
                free_spills.swap_remove(pos).1
            } else {
                let s = *spill_words;
                if s >= MAX_SPILL_WORDS {
                    return Err("AGX shader exceeds hardware scratch spill limit".into());
                }
                *spill_words = s + 1;
                s
            };
            active_spills.insert((iv_end, slot));
            Ok(slot)
        };
        let mut count = FIRST_VALUE;
        for v in order {
            if placed[v] { continue; }
            let (start, end) = intervals[v];
            while let Some(&(last, r, _)) = active.first() {
                if last >= start { break; }
                active.pop_first();
                free.insert(r);
            }
            while let Some(&(last, slot)) = active_spills.first() {
                if last >= start { break; }
                active_spills.pop_first();
                free_spills.push((last, slot));
            }
            // The first lane to begin places the whole read, or leaves each lane to itself.
            if let Some(t) = tuple_at[v].filter(|&i| !std::mem::replace(&mut tried[i], true)).map(|i| &tuples[i]) {
                let n = t.regs.len() as u8;
                let base = (FIRST_VALUE..(t.limit + 1).saturating_sub(n)).find(|&b| (b..b + n).all(|r| free.contains(&r)));
                if let Some(base) = base {
                    for (r, &v) in (base..).zip(&t.regs) {
                        free.remove(&r);
                        locations[v] = Location::Reg(Register::new(r)?);
                        active.insert((intervals[v].1, r, v));
                        placed[v] = true;
                    }
                    count = count.max(base + n);
                    continue;
                }
            }
            // At a move the old and new names can share a word when their
            // intervals meet at precisely this instruction.
            let transfer = match prog.ops[start] {
                MirOp::Mov { dst, src } if dst.0 as usize == v
                    && intervals[src.0 as usize].0 < start && intervals[src.0 as usize].1 == start => {
                    if let Location::Reg(old_reg) = locations[src.0 as usize] {
                        let old = old_reg.index();
                        active.remove(&(start, old, src.0 as usize)).then_some(old)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(r) = transfer.or_else(|| free.pop_first()) {
                locations[v] = Location::Reg(Register::new(r)?);
                active.insert((end, r, v));
                count = count.max(r + 1);
            } else if allow_spill {
                // Poletto-Sarkar furthest-end eviction: keep the shorter live range in a GPR.
                if let Some(&(victim_end, victim_r, victim_v)) = active.last() {
                    if victim_end > end {
                        active.pop_last();
                        let victim_start = intervals[victim_v].0;
                        let slot = alloc_spill(victim_start, victim_end, &mut free_spills, &mut active_spills, &mut spill_words)?;
                        locations[victim_v] = Location::Spill(slot);
                        locations[v] = Location::Reg(Register::new(victim_r)?);
                        active.insert((end, victim_r, v));
                        count = count.max(victim_r + 1);
                        continue;
                    }
                }
                let slot = alloc_spill(start, end, &mut free_spills, &mut active_spills, &mut spill_words)?;
                locations[v] = Location::Spill(slot);
            } else {
                return Err(format!("AGX shader exceeds the {max_regs}-word register file"));
            }
        }
        Ok(Self { locations, count, spill_words })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_amd_isa::MirAluOp;

    #[test]
    fn overwritten_initializers_do_not_fill_registers_at_a_join() {
        let mut prog = MirProg::default();
        let cond = prog.vreg();
        let sum = prog.vreg();
        let join = prog.label();
        prog.push(MirOp::LoadUniform { dst: cond, byte_offset: 0 });
        prog.push(MirOp::Const { dst: sum, bits: 0 });
        let mut locals = Vec::new();
        for _ in 0..128 {
            let dst = prog.vreg();
            prog.push(MirOp::Const { dst, bits: 0 });
            locals.push(dst);
        }
        prog.push(MirOp::BranchIfZero { cond, target: join });
        prog.push(MirOp::Const { dst: sum, bits: 1 });
        prog.push(MirOp::Label(join));
        for (i,dst) in locals.into_iter().enumerate() {
            prog.push(MirOp::LoadUniform { dst, byte_offset: 4 + 4*i as u32 });
            prog.push(MirOp::Binary { op: MirAluOp::Iadd, dst: sum, a: sum, b: dst });
        }
        prog.push(MirOp::ExportMrt { target: 0, rgba: [Some(sum); 4] });
        prune(&mut prog).unwrap();
        assert_eq!(prog.ops.iter().filter(|op| matches!(op, MirOp::Const { .. })).count(), 2);
        assert!(Allocation::new(&prog).unwrap().count <= FIRST_VALUE + 3);
    }

    #[test]
    fn rematerialize_hoisted_constants_avoids_register_overflow() {
        let mut prog = MirProg::default();
        let mut consts = Vec::new();
        for i in 0..120u32 {
            let c = prog.vreg();
            prog.push(MirOp::Const { dst: c, bits: (i as f32).to_bits() });
            consts.push(c);
        }
        let mut acc = prog.vreg();
        prog.push(MirOp::LoadUniform { dst: acc, byte_offset: 0 });
        for c in consts {
            let next = prog.vreg();
            prog.push(MirOp::Binary { op: MirAluOp::Fadd, dst: next, a: acc, b: c });
            acc = next;
        }
        prog.push(MirOp::ExportMrt { target: 0, rgba: [Some(acc); 4] });
        optimize_mir(&mut prog, true).unwrap();
        prune(&mut prog).unwrap();
        let alloc = Allocation::new_with_spill(&prog, 96, 4).unwrap();
        assert_eq!(alloc.spill_words, 0);
        assert!(alloc.count <= FIRST_VALUE + 4);
    }

    #[test]
    fn live_values_above_96_spill_cleanly_to_scratch() {
        let mut prog = MirProg::default();
        let mut vals = Vec::new();
        for i in 0..120u32 {
            let v = prog.vreg();
            prog.push(MirOp::LoadUniform { dst: v, byte_offset: i * 4 });
            vals.push(v);
        }
        let mut acc = vals[0];
        for &v in &vals[1..] {
            let next = prog.vreg();
            prog.push(MirOp::Binary { op: MirAluOp::Fadd, dst: next, a: acc, b: v });
            acc = next;
        }
        prog.push(MirOp::ExportMrt { target: 0, rgba: [Some(acc); 4] });
        let alloc = Allocation::new_with_spill(&prog, 96, 4).unwrap();
        assert!(alloc.spill_words >= 40);
        assert_eq!(alloc.count, 96);
        assert!(alloc.scratch_bytes() % 16 == 0 && alloc.scratch_bytes() >= alloc.spill_words * 4);
        for v in vals {
            if let Location::Reg(r) = alloc.loc(v) {
                assert!(r.index() < 92, "spilled shader must leave r92..r95 free as spill tmps");
            }
        }
    }
}
