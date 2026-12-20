//! Control words: stall counts and scoreboards for in-order issue.
//!
//! Fixed-latency results are covered by stalls: an instruction issues no earlier than
//! `isa.fixed_latency` cycles after the ALU op whose result it reads, and
//! `isa.pred_guard_latency` cycles after the compare whose predicate it reads (the stall is
//! put on the preceding instruction, with NOPs for delays above 15). Variable-latency
//! results use exclusive write scoreboards. SB5 protects pending source reads and may
//! be shared by multiple producers. An ordinary wait drains all reads assigned to SB5.
//! Async groups own SB0 for the entire function. Block-entry and conservative waits
//! drain only ordinary scoreboards, preserving the outstanding async-group count.
//! Fixed results and predicate writes settle before the next block.
//!
//! The conservative schedule uses a 15-cycle stall and waits on ordinary scoreboards
//! before each instruction, apart from the fixed three-word async-copy preamble.

use crate::isa::*;
use crate::mir::*;
use crate::SchedMode;

pub type Scheduled = Vec<Block<(PhysInst, CtrlWord)>>;

const ALL_SB: u8 = 0x3f;
const RD_SB: u8 = 5;

fn async_op(op: Opc) -> bool {
    matches!(op, Opc::Ldgsts { .. } | Opc::Ldgdepbar | Opc::Depbar { .. })
}

fn ordinary_mask(has_async: bool) -> u8 { ALL_SB & !u8::from(has_async) }

/// Cycles between a scoreboard's producer and its first waiter.
const SB_SETUP: u32 = 2;
/// Issue stall after `LDGSTS` (and from `LDGDEPBAR` to a subsequent `LDGSTS`; `ptxas` SM120: 199/199 `st = 4`).
const LDGSTS_LATENCY: u32 = 4;
/// Post-wait stall after `DEPBAR.LE` (`ptxas` SM120: 238/238 `st = 4, y = 0`).
const DEPBAR_LATENCY: u32 = 4;
/// Cycles from `BAR.SYNC.DEFER_BLOCKING` / `WARPSYNC` to any memory, sync, or control op
/// (`ptxas` SM120: 66/66 direct followers `st >= 6`; pure ALU ops may still issue at `st = 1`).
const BAR_SYNC_LATENCY: u32 = 6;
/// The pseudo register for the memory descriptor (`UR4`) in the hazard tables.
const DESC: usize = 256;

fn regs_read(i: &PhysInst) -> Vec<usize> {
    let mut out = Vec::new();
    for (r, w) in i.reg_uses() {
        if r != RZ {
            out.extend(r as usize..r as usize + w as usize);
        }
    }
    if i.opc.uses_desc() {
        out.push(DESC);
    }
    out
}

fn regs_written(i: &PhysInst) -> Vec<usize> {
    let mut out = Vec::new();
    if let Some((d, w)) = i.reg_def() {
        if d != RZ {
            out.extend(d as usize..d as usize + w as usize);
        }
    }
    if matches!(i.opc, Opc::LdcuDesc { .. }) {
        out.push(DESC);
    }
    out
}

fn preds_read(i: &PhysInst) -> Vec<usize> {
    i.pred_uses().into_iter().filter(|&p| p != PT).map(|p| p as usize).collect()
}

fn drains(op: &Opc) -> bool {
    matches!(op, Opc::BarSync | Opc::Warpsync { .. } | Opc::Bsync { .. } | Opc::Exit)
}

fn yield_for(stall: u8) -> bool {
    stall < 12
}

fn fence(op: Opc) -> bool {
    op.is_branch() || matches!(op, Opc::Warpsync { .. } | Opc::Depbar { .. } | Opc::BarSync | Opc::Bssy { .. } | Opc::Bsync { .. })
}

fn bar_sync_follower(op: Opc) -> bool {
    op.is_branch()
        || op.is_store()
        || matches!(
            op,
            Opc::Lds { .. }
                | Opc::Ldsm { .. }
                | Opc::Ldg { .. }
                | Opc::BarSync
                | Opc::Warpsync { .. }
                | Opc::Bsync { .. }
                | Opc::Ldgdepbar
                | Opc::Depbar { .. }
        )
}

// A writer depends on the previous writer and all intervening readers. Treat global
// and shared memory as separate resources so aliasing addresses keep program order.
fn order_slice(code: &[PhysInst], isa: &dyn SassIsa, load_limit: usize, out: &mut Vec<PhysInst>) {
    if code.len() <= 1 {
        out.extend_from_slice(code);
        return;
    }
    let n = code.len();
    let mut writer: [Option<usize>; DESC + 12] = [None; DESC + 12];
    let mut readers: Vec<Vec<usize>> = vec![vec![]; writer.len()];
    let mut succ = vec![Vec::new(); n];
    let mut degree = vec![0; n];
    let mut weight = Vec::with_capacity(n);
    let load = |i: &PhysInst| matches!(i.opc, Opc::Ldg { .. } | Opc::Lds { .. } | Opc::Ldsm { .. });
    for (k, i) in code.iter().enumerate() {
        let mut r = regs_read(i);
        r.extend(preds_read(i).into_iter().map(|p| DESC + 1 + p));
        let mut w = regs_written(i);
        w.extend(i.pd.filter(|&p| p != PT).map(|p| DESC + 1 + p as usize));
        // Lanes where the guard is false keep the previous destination value.
        if i.guard.is_some() { r.extend_from_slice(&w); }
        match i.opc {
            Opc::Ldg { .. } => r.push(DESC + 9),
            Opc::Lds { .. } | Opc::Ldsm { .. } => r.push(DESC + 10),
            Opc::Atomg { .. } | Opc::Stg { .. } => w.push(DESC + 9),
            Opc::Atoms { .. } | Opc::Sts { .. } => w.push(DESC + 10),
            Opc::Ldgsts { .. } => {
                r.push(DESC + 9);
                w.extend([DESC + 10, DESC + 11]);
            }
            Opc::Ldgdepbar => w.push(DESC + 11),
            // Attribute stores and the kill keep their program order.
            Opc::Ast { .. } | Opc::Kill => w.push(DESC + 9),
            _ => {}
        }
        let mut deps = Vec::new();
        for &slot in r.iter().chain(&w) {
            deps.extend(writer[slot]);
        }
        for &slot in &w {
            deps.append(&mut readers[slot]);
            writer[slot] = Some(k);
        }
        for slot in r {
            if writer[slot] != Some(k) {
                readers[slot].push(k);
            }
        }
        deps.sort_unstable();
        deps.dedup();
        degree[k] = deps.len();
        for j in deps {
            succ[j].push(k);
        }
        weight.push(match i.opc {
            Opc::Ldg { .. } | Opc::Ldgsts { .. } | Opc::Atomg { .. } => 40,
            Opc::Lds { .. } | Opc::Ldsm { .. } | Opc::Atoms { .. } => 20,
            Opc::Hmma { .. } => 30,
            Opc::Tex { .. } | Opc::Txd { .. } => 40,
            Opc::Ald { .. } | Opc::Ipa { .. } => 12,
            Opc::Mufu(_) | Opc::Shfl { .. } => 16,
            Opc::Popc | Opc::F2I { .. } | Opc::Frnd(_) | Opc::Ldc { .. } | Opc::LdcuDesc { .. } | Opc::S2R(_) => 12,
            _ => u32::from(isa.fixed_latency(&i.opc)).max(1),
        });
    }
    let mut height = weight.clone();
    for j in (0..n).rev() {
        height[j] += succ[j].iter().map(|&k| height[k]).max().unwrap_or(0);
    }
    let mut ready: Vec<_> = (0..n).filter(|&j| degree[j] == 0).collect();
    let mut earliest = vec![0u32; n];
    let mut t = 0;
    let mut pending_loads: Vec<(usize, usize)> = Vec::new();
    while !ready.is_empty() {
        let idx = (0..ready.len())
            .max_by_key(|&idx| {
                let j = ready[idx];
                (earliest[j] <= t, pending_loads.len() < load_limit && load(&code[j]), height[j], std::cmp::Reverse(j))
            })
            .unwrap();
        let j = ready.swap_remove(idx);
        let uses = regs_read(&code[j]);
        let defs = regs_written(&code[j]);
        pending_loads.retain(|(first, end)| !uses.iter().chain(&defs).any(|r| first <= r && r < end));
        if load(&code[j]) {
            if let Some((r, width)) = code[j].reg_def() {
                pending_loads.push((usize::from(r), usize::from(r) + usize::from(width)));
            }
        }
        out.push(code[j]);
        t = t.max(earliest[j]);
        for &k in &succ[j] {
            earliest[k] = earliest[k].max(t + weight[j]);
            degree[k] -= 1;
            if degree[k] == 0 {
                ready.push(k);
            }
        }
        t += 1;
    }
}

fn pred_ready(i: &PhysInst, issued: &[Option<u32>; 8], isa: &dyn SassIsa) -> u32 {
    let time = |p: Option<(u8, bool)>, latency: u8| p.and_then(|(p, _)| issued[p as usize]).map_or(0, |t| t + u32::from(latency));
    let select = matches!(i.opc, Opc::Sel | Opc::FSel);
    let waw = i.pd.filter(|&p| p != PT).and_then(|p| issued[p as usize]).map_or(0, |t| t + u32::from(isa.pred_sel_latency()));
    time(i.guard, isa.pred_guard_latency())
        .max(time(i.ps, if select { isa.pred_sel_latency() } else { isa.pred_guard_latency() }))
        .max(waw)
}

struct State {
    ready: Vec<u32>,
    p_issue: [Option<u32>; 8],
    wsb: Vec<u8>,
    rsb: Vec<u8>,
    sb_set: [u32; 6],
    active: u8,
}

impl State {
    fn new() -> Self {
        Self { ready: vec![0; DESC + 1], p_issue: [None; 8], wsb: vec![0; DESC + 1], rsb: vec![0; DESC + 1], sb_set: [0; 6], active: 0 }
    }
    fn alloc(&self, wait: &mut u8, has_async: bool) -> u8 {
        let still_open = self.active & !*wait;
        let b = (u8::from(has_async)..RD_SB)
            .min_by_key(|&s| {
                let open = (still_open >> s) & 1;
                (open, if open == 0 { 0 } else { self.sb_set[s as usize] }, s)
            })
            .unwrap();
        *wait |= self.active & (1 << b);
        b
    }
    fn clear(&mut self, mask: u8) {
        if self.active & mask != 0 {
            for s in self.wsb.iter_mut().chain(&mut self.rsb) {
                *s &= !mask;
            }
            self.active &= !mask;
        }
    }
}

fn delay(list: &mut Vec<(PhysInst, CtrlWord)>, last_issue: u32, need: u32, conservative: bool, ordinary: u8) -> u32 {
    let mut t = last_issue;
    while let Some((prev_inst, prev)) = list.last_mut() {
        prev.stall = if conservative { 15 } else { need.saturating_sub(t).clamp(1, 15) as u8 };
        prev.yield_hint = yield_for(prev.stall) && !matches!(prev_inst.opc, Opc::Depbar { .. });
        t += u32::from(prev.stall);
        if t >= need {
            break;
        }
        list.push((PhysInst::new(Opc::Nop), CtrlWord { wait_mask: if conservative { ordinary } else { 0 }, ..CtrlWord::default() }));
    }
    t
}

/// Last static write to each register in this block (after instruction ordering).
fn last_writes<'a>(code: impl Iterator<Item = &'a PhysInst>) -> [Option<usize>; DESC + 1] {
    let mut writes = [None; DESC + 1];
    for (k, i) in code.enumerate() {
        for r in regs_written(i) { writes[r] = Some(k); }
    }
    writes
}

fn cfg_successors<T>(blocks: &[Block<T>], bi: usize, inst: impl Fn(&T) -> &PhysInst) -> Result<Vec<usize>, String> {
    let last = blocks[bi].insts.iter().rev().map(inst).find(|i| i.opc != Opc::Nop);
    let mut succ = Vec::new();
    let mut falls = true;
    if let Some(i) = last {
        match i.opc {
            Opc::Bra { target } => {
                if target as usize >= blocks.len() { return Err(format!("block {bi}: invalid branch target {target}")); }
                succ.push(target as usize);
                falls = i.guard.is_some();
            }
            Opc::Exit => falls = i.guard.is_some(),
            _ => {}
        }
    }
    if falls && bi + 1 < blocks.len() && !succ.contains(&(bi + 1)) { succ.push(bi + 1); }
    Ok(succ)
}

// Start at successors, so writes earlier in the issuing block only count on a cycle.
fn reachable_writes_after<T>(blocks: &[Block<T>], inst: impl Fn(&T) -> &PhysInst + Copy) -> Result<Vec<[bool; DESC + 1]>, String> {
    let succ = (0..blocks.len()).map(|bi| cfg_successors(blocks, bi, inst)).collect::<Result<Vec<_>, _>>()?;
    let writes: Vec<Vec<usize>> = blocks.iter().map(|b| {
        let last = last_writes(b.insts.iter().map(inst));
        (0..=DESC).filter(|&r| last[r].is_some()).collect()
    }).collect();
    let mut after = vec![[false; DESC + 1]; blocks.len()];
    for (bi, mask) in after.iter_mut().enumerate() {
        let mut seen = vec![false; blocks.len()];
        let mut todo = succ[bi].clone();
        while let Some(b) = todo.pop() {
            if std::mem::replace(&mut seen[b], true) { continue; }
            for &r in &writes[b] { mask[r] = true; }
            todo.extend_from_slice(&succ[b]);
        }
    }
    Ok(after)
}

fn needs_rd_bar(reads: &[usize], k: usize, writes_result: bool, last: &[Option<usize>; DESC + 1], after: &[bool; DESC + 1]) -> bool {
    reads.iter().any(|&r| last[r].is_some_and(|j| j > k) || (!writes_result && after[r]))
}

fn warmup() -> PhysInst {
    let mut i = PhysInst::new(Opc::Lds { width: MemWidth::B32, offset: 0 });
    i.guard = Some((PT, true));
    i
}

/// Schedules the allocated blocks.
pub fn schedule(blocks: &[Block<PhysInst>], isa: &dyn SassIsa, mode: SchedMode) -> Result<Scheduled, String> {
    let conservative = mode == SchedMode::Conservative;
    let has_async = blocks.iter().flat_map(|b| &b.insts).any(|i| async_op(i.opc));
    let ordinary = ordinary_mask(has_async);
    let load_limit = 5 - usize::from(has_async);
    let has_ldgsts = blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i.opc, Opc::Ldgsts { .. }));
    let written_after = reachable_writes_after(blocks, |i| i)?;
    let mut out = Vec::new();
    for (bi, b) in blocks.iter().enumerate() {
        let mut st = State::new();
        let mut list: Vec<(PhysInst, CtrlWord)> = Vec::new();
        // issue cycle of the last instruction in `list`
        let mut last_issue = 0u32;
        let mut ordered = Vec::with_capacity(b.insts.len());
        let code = if conservative {
            &b.insts
        } else {
            let mut start = 0;
            for (j, i) in b.insts.iter().enumerate() {
                if fence(i.opc) {
                    order_slice(&b.insts[start..j], isa, load_limit, &mut ordered);
                    ordered.push(*i);
                    start = j + 1;
                }
            }
            order_slice(&b.insts[start..], isa, load_limit, &mut ordered);
            &ordered
        };
        let last = last_writes(code.iter());
        let mut async_commit = None;
        let mut ldgsts_issue = None;
        let mut depbar_issue = None;
        let mut bar_sync = None;
        for (k, i) in code.iter().enumerate() {
            let reads = regs_read(i);
            let writes = regs_written(i);
            let mut wait = 0;
            let mut need = pred_ready(i, &st.p_issue, isa);
            for &r in reads.iter().chain(&writes) {
                wait |= st.wsb[r];
                need = need.max(st.ready[r]);
            }
            for &r in &writes {
                wait |= st.rsb[r];
            }
            if drains(&i.opc) {
                wait |= st.active;
            }
            if k == 0 || conservative {
                wait = ordinary;
            }
            // Padding for an outgoing branch has to execute before control transfers.
            if i.opc.is_branch() {
                need = need.max(*st.ready.iter().max().unwrap());
                for t in st.p_issue.iter().flatten() {
                    need = need.max(*t + u32::from(isa.pred_guard_latency()));
                }
            }
            let var = isa.is_var_latency_producer(&i.opc);
            let wr = if i.opc == Opc::Ldgdepbar { 0 }
                else if var && !writes.is_empty() { st.alloc(&mut wait, has_async) } else { SB_NONE };
            let rd = if (var || isa.is_var_latency_mem_store(&i.opc)) && !reads.is_empty()
                && (conservative || needs_rd_bar(&reads, k, wr != SB_NONE, &last, &written_after[bi])) { RD_SB } else { SB_NONE };
            if let Some(commit) = async_commit {
                if matches!(i.opc, Opc::Depbar { .. }) { need = need.max(commit + SB_SETUP); }
                if matches!(i.opc, Opc::Ldgsts { .. }) || i.opc.is_branch() { need = need.max(commit + LDGSTS_LATENCY); }
            }
            if let Some(t) = ldgsts_issue { need = need.max(t + LDGSTS_LATENCY); }
            if let Some(t) = depbar_issue { need = need.max(t + DEPBAR_LATENCY); }
            if let Some(t) = bar_sync {
                if bar_sync_follower(i.opc) { need = need.max(t + BAR_SYNC_LATENCY); }
            }
            if !conservative && matches!(i.opc, Opc::Hmma { .. }) && list.last().is_some_and(|(prev, _)| matches!(prev.opc, Opc::Hmma { .. })) {
                need = need.max(last_issue + 8);
            }
            for s in 0..6 {
                if wait >> s & 1 == 1 && st.active >> s & 1 == 1 {
                    need = need.max(st.sb_set[s as usize] + SB_SETUP);
                }
            }
            let issue = delay(&mut list, last_issue, need, conservative, ordinary);
            if i.opc == Opc::Ldgdepbar { async_commit = Some(issue); }
            if matches!(i.opc, Opc::Ldgsts { .. }) { ldgsts_issue = Some(issue); }
            if matches!(i.opc, Opc::Depbar { .. }) { depbar_issue = Some(issue); }
            if matches!(i.opc, Opc::BarSync | Opc::Warpsync { .. }) { bar_sync = Some(issue); }
            st.clear(wait);
            let ctrl = CtrlWord { stall: 1, yield_hint: true, wr_bar: wr, rd_bar: rd, wait_mask: wait, reuse: 0 };
            for &r in &writes {
                st.wsb[r] = if wr == SB_NONE { 0 } else { 1 << wr };
                st.ready[r] = if wr == SB_NONE { issue + u32::from(isa.fixed_latency(&i.opc)) } else { 0 };
            }
            if rd != SB_NONE {
                for &r in &reads {
                    st.rsb[r] |= 1 << rd;
                }
            }
            for sb in [wr, rd].into_iter().filter(|&s| s != SB_NONE && (ordinary >> s) & 1 != 0) {
                st.sb_set[sb as usize] = issue;
                st.active |= 1 << sb;
            }
            if let Some(p) = i.pd.filter(|&p| p != PT) {
                st.p_issue[p as usize] = Some(issue);
            }
            list.push((*i, ctrl));
            last_issue = issue;
        }
        // let every fixed-latency result land (and every new scoreboard settle) before the
        // next block's first instruction, which waits on all scoreboards
        if !list.is_empty() {
            let mut need = (last_issue + 1)
                .max(async_commit.map_or(0, |t| t + LDGSTS_LATENCY))
                .max(ldgsts_issue.map_or(0, |t| t + LDGSTS_LATENCY))
                .max(depbar_issue.map_or(0, |t| t + DEPBAR_LATENCY))
                .max(bar_sync.map_or(0, |t| t + BAR_SYNC_LATENCY));
            for t in st.p_issue.iter().flatten() {
                need = need.max(*t + u32::from(isa.pred_guard_latency()));
            }
            for &t in &st.ready {
                need = need.max(t);
            }
            for s in 0..6 {
                if st.active >> s & 1 == 1 {
                    need = need.max(st.sb_set[s] + SB_SETUP);
                }
            }
            delay(&mut list, last_issue, need, conservative, ordinary);
        }
        if has_ldgsts && bi == 0 {
            let at = list.iter().position(|(i, _)| matches!(i.opc, Opc::Ldgsts { .. }))
                .unwrap_or_else(|| list.iter().position(|(i, _)| i.opc.is_branch()).unwrap_or(list.len()));
            let mut prefix = Vec::new();
            if at == 0 { prefix.push((PhysInst::new(Opc::Nop), CtrlWord { wait_mask: ordinary, ..Default::default() })); }
            prefix.extend([(warmup(), CtrlWord::default()); 3]);
            list.splice(at..at, prefix);
        }
        out.push(Block { insts: list });
    }
    Ok(out)
}

/// Re-checks a schedule from its control words alone: every read or write of a register a
/// variable-latency op still owns waits on that op's scoreboard (at least two cycles after
/// it), every fixed-latency result and predicate is ready when read, `BAR.SYNC`/`BSYNC`/`EXIT`
/// find no open scoreboard, and every block starts clean and ends with its results landed.
pub fn verify_schedule(blocks: &Scheduled, isa: &dyn SassIsa) -> Result<(), String> {
    let has_async = blocks.iter().flat_map(|b| &b.insts).any(|(i, _)| async_op(i.opc));
    let ordinary = ordinary_mask(has_async);
    let written_after = reachable_writes_after(blocks, |(i, _)| i)?;
    for (bi, b) in blocks.iter().enumerate() {
        let last = last_writes(b.insts.iter().map(|(i, _)| i));
        let mut async_commit = None;
        let mut ldgsts_issue = None;
        let mut depbar_issue = None;
        let mut bar_sync = None;
        let mut ready = vec![0u32; DESC + 1];
        let mut p_issue = [None; 8];
        let mut wsb: Vec<Option<(u8, usize)>> = vec![None; DESC + 1];
        let mut rsb = vec![0u8; DESC + 1];
        let mut set_at = [0u32; 6];
        let mut open_wr = 0u8;
        let mut open_rd = 0u8;
        let mut t = 0u32;
        let mut prev_stall = 0u32;
        for (k, (i, c)) in b.insts.iter().enumerate() {
            if k > 0 {
                t += prev_stall;
            }
            if !(1..=15).contains(&c.stall) {
                return Err(format!("block {bi} inst {k}: stall 0"));
            }
            if k == 0 && c.wait_mask & ordinary != ordinary {
                return Err(format!("block {bi}: the first instruction does not wait on every scoreboard"));
            }
            if c.wait_mask & !ordinary != 0 { return Err(format!("block {bi} inst {k}: invalid ordinary wait mask")); }
            for s in 0..6u8 {
                if c.wait_mask >> s & 1 == 1 {
                    if (open_wr | open_rd) >> s & 1 == 1 && t < set_at[s as usize] + SB_SETUP {
                        return Err(format!("block {bi} inst {k}: waits on SB{s} {} cycles after it was set", t - set_at[s as usize]));
                    }
                    for read in &mut rsb {
                        *read &= !(1 << s);
                    }
                    for e in &mut wsb {
                        if e.is_some_and(|(b, _)| b == s) {
                            *e = None;
                        }
                    }
                    open_wr &= !(1 << s);
                    open_rd &= !(1 << s);
                }
            }
            let reads = regs_read(i);
            let writes = regs_written(i);
            for &r in reads.iter().chain(&writes) {
                if let Some((s, at)) = wsb[r] {
                    return Err(format!("block {bi}: inst {k} ({:?}) touches R{r} written by inst {at} without waiting on SB{s}", i.opc));
                }
            }
            for &r in &writes {
                if rsb[r] != 0 {
                    return Err(format!("block {bi} inst {k}: R{r} still read on scoreboards {:#x}", rsb[r]));
                }
            }
            for &r in reads.iter().chain(&writes) {
                if t < ready[r] {
                    return Err(format!("block {bi} inst {k}: R{r} touched at {t}, ready at {}", ready[r]));
                }
            }
            if t < pred_ready(i, &p_issue, isa) {
                return Err(format!("block {bi} inst {k}: predicate still pending"));
            }
            let commit = i.opc == Opc::Ldgdepbar;
            let open = open_wr | open_rd;
            if c.wr_bar != SB_NONE && ((!commit && (c.wr_bar >= RD_SB || (ordinary >> c.wr_bar) & 1 == 0 || open & (1 << c.wr_bar) != 0))
                || c.wr_bar == c.rd_bar) {
                return Err(format!("block {bi} inst {k}: illegal write scoreboard SB{}", c.wr_bar));
            }
            if c.rd_bar != SB_NONE && (c.rd_bar != RD_SB || open_wr & (1 << RD_SB) != 0) {
                return Err(format!("block {bi} inst {k}: illegal read scoreboard SB{}", c.rd_bar));
            }
            if drains(&i.opc) && open != 0 {
                return Err(format!("block {bi}: {:?} with open scoreboards {open:#x}", i.opc));
            }
            let var = isa.is_var_latency_producer(&i.opc);
            let write_bar = var && !writes.is_empty();
            let read_bar = (isa.is_var_latency_mem_store(&i.opc) || var) && !reads.is_empty();
            if commit {
                if c.wr_bar != 0 || c.rd_bar != SB_NONE { return Err(format!("block {bi} inst {k}: invalid LDGDEPBAR control")); }
                async_commit = Some(t);
            } else if (c.wr_bar != SB_NONE) != write_bar { return Err(format!("block {bi} inst {k}: invalid write scoreboard on {:?}", i.opc)); }
            if matches!(i.opc, Opc::Depbar { .. }) && async_commit.is_some_and(|commit| t < commit + SB_SETUP) {
                return Err(format!("block {bi} inst {k}: async counter still pending"));
            }
            if (matches!(i.opc, Opc::Ldgsts { .. }) || i.opc.is_branch()) && async_commit.is_some_and(|commit| t < commit + LDGSTS_LATENCY) {
                return Err(format!("block {bi} inst {k}: {:?} issued {} cycles after LDGDEPBAR", i.opc, t - async_commit.unwrap()));
            }
            if ldgsts_issue.is_some_and(|at| t < at + LDGSTS_LATENCY) {
                return Err(format!("block {bi} inst {k}: issued {} cycles after LDGSTS", t - ldgsts_issue.unwrap()));
            }
            if depbar_issue.is_some_and(|at| t < at + DEPBAR_LATENCY) {
                return Err(format!("block {bi} inst {k}: issued {} cycles after DEPBAR", t - depbar_issue.unwrap()));
            }
            if bar_sync_follower(i.opc) && bar_sync.is_some_and(|at| t < at + BAR_SYNC_LATENCY) {
                return Err(format!("block {bi} inst {k}: {:?} issued {} cycles after barrier", i.opc, t - bar_sync.unwrap()));
            }
            if matches!(i.opc, Opc::Depbar { .. }) && c.yield_hint {
                return Err(format!("block {bi} inst {k}: DEPBAR must not set yield_hint"));
            }
            if (!read_bar && c.rd_bar != SB_NONE) || (read_bar && c.rd_bar == SB_NONE && needs_rd_bar(&reads, k, write_bar, &last, &written_after[bi])) {
                return Err(format!("block {bi} inst {k}: invalid read scoreboard on {:?}", i.opc));
            }
            if write_bar {
                for &r in &writes {
                    wsb[r] = Some((c.wr_bar, k));
                    ready[r] = 0;
                }
                set_at[c.wr_bar as usize] = t;
                open_wr |= 1 << c.wr_bar;
            } else {
                for &r in &writes {
                    ready[r] = t + isa.fixed_latency(&i.opc) as u32;
                }
            }
            if let Some(p) = i.pd {
                if p != PT {
                    p_issue[p as usize] = Some(t);
                }
            }
            if c.rd_bar != SB_NONE {
                for &r in &reads {
                    rsb[r] |= 1 << c.rd_bar;
                }
                set_at[c.rd_bar as usize] = set_at[c.rd_bar as usize].max(t);
                open_rd |= 1 << c.rd_bar;
            }
            if matches!(i.opc, Opc::Ldgsts { .. }) { ldgsts_issue = Some(t); }
            if matches!(i.opc, Opc::Depbar { .. }) { depbar_issue = Some(t); }
            if matches!(i.opc, Opc::BarSync | Opc::Warpsync { .. }) { bar_sync = Some(t); }
            prev_stall = c.stall as u32;
        }
        if let Some((_, c)) = b.insts.last() {
            let next = t + c.stall as u32;
            if async_commit.is_some_and(|commit| next < commit + LDGSTS_LATENCY) {
                return Err(format!("block {bi}: async commit stall pending at block end"));
            }
            if ldgsts_issue.is_some_and(|at| next < at + LDGSTS_LATENCY) {
                return Err(format!("block {bi}: LDGSTS issue stall pending at block end"));
            }
            if depbar_issue.is_some_and(|at| next < at + DEPBAR_LATENCY) {
                return Err(format!("block {bi}: DEPBAR stall pending at block end"));
            }
            if bar_sync.is_some_and(|at| next < at + BAR_SYNC_LATENCY) {
                return Err(format!("block {bi}: barrier stall pending at block end"));
            }
            if p_issue.iter().flatten().any(|&t| t + u32::from(isa.pred_guard_latency()) > next) {
                return Err(format!("block {bi}: predicate pending at block end"));
            }
            if let Some(r) = ready.iter().position(|&x| x > next) {
                return Err(format!("block {bi}: a result (slot {r}) lands after the block ends"));
            }
            for s in 0..6 {
                if (open_wr | open_rd) >> s & 1 == 1 && next < set_at[s] + SB_SETUP {
                    return Err(format!("block {bi}: SB{s} set too close to the block end"));
                }
            }
        }
    }
    Ok(())
}
