//! Scalarize private by-value parameters and return buffers while the full
//! set of call sites is available. The external ABI and table stay fixed.
#![forbid(unsafe_code)]

use relax_backend::{passes::{self, mem_size, SlotScan}, regalloc::term_uses, rir::*};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy)]
struct Cell {
    off: i32,
    mem: Mem,
}

impl Cell {
    fn cls(self) -> Cls {
        match self.mem { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 }
    }
}

struct Plan {
    index: usize,
    output: bool,
    partial: bool,
    cells: Vec<Cell>,
    // Original instruction coordinates. None denotes a derived address.
    uses: Vec<(usize, usize, Option<usize>)>,
}

// Can a path reach a return without defining all result fields? Each bit
// travels along an edge at most once and is killed by the first write.
fn partial(f: &Func, fields: usize, uses: &[(usize, usize, Option<usize>)]) -> bool {
    let mut written = vec![0u16; f.blocks.len()];
    for &(b, _, field) in uses {
        if let Some(i) = field { written[b] |= 1 << i; }
    }
    let mut missing = vec![0u16; f.blocks.len()];
    missing[0] = ((1u32 << fields) - 1) as u16;
    let mut todo = vec![0];
    while let Some(b) = todo.pop() {
        let rest = missing[b] & !written[b];
        if rest == 0 { continue; }
        if matches!(f.blocks[b].term, any_ret!()) { return true; }
        for next in f.blocks[b].term.succs(&f.ops) {
            let n = next as usize;
            if rest & !missing[n] != 0 {
                missing[n] |= rest;
                todo.push(n);
            }
        }
    }
    false
}

fn analyze(f: &Func, index: usize, output: bool, limit: usize) -> Option<Plan> {
    let p = f.params[index];
    let mut defined = vec![false; f.vregs.len()];
    let mut multiple = vec![false; f.vregs.len()];
    let mut def = |v: VReg| {
        let j = v.0 as usize;
        multiple[j] |= defined[j];
        defined[j] = true;
    };
    f.param_vregs().for_each(&mut def);
    for i in f.blocks.iter().flat_map(|b| b.insts) { i.defs(&f.ops, &mut def); }
    if multiple[p.vreg.0 as usize] { return None; }

    let bytes = if output { 16 } else { 12 };
    let mut addr = vec![None; f.vregs.len()];
    addr[p.vreg.0 as usize] = Some(0i32);
    // Bodies are in layout order. A derived address we miss here will
    // disqualify the parameter on the separate use check below.
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        let (d, a, k) = match *i {
            Inst::Mov(d, a) => (d, a, 0),
            Inst::IBinI(IOp::Add, ty, d, a, k) if ty.bits >= 32 && (0..bytes as i64).contains(&k) => (d, a, k as i32),
            _ => continue,
        };
        if let Some(base) = addr[a.0 as usize] {
            if multiple[d.0 as usize] || base + k >= bytes { return None; }
            addr[d.0 as usize] = Some(base + k);
        }
    }
    let at = |v: VReg| addr[v.0 as usize];
    let mut cells: Vec<Cell> = Vec::new();
    let mut uses = Vec::new();
    let mut term = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        term_uses(&f.ops, &b.term, &mut term);
        if term.iter().any(|&v| at(v).is_some()) { return None; }
        for (ii, i) in b.insts.iter().enumerate() {
            let (mem, base, off) = match *i {
                Inst::Mov(d, _) | Inst::IBinI(IOp::Add, _, d, ..) if at(d).is_some() => {
                    uses.push((bi, ii, None));
                    continue;
                }
                Inst::Store(m, a, off, v) if output && at(a).is_some() && at(v).is_none() => (m, a, off),
                Inst::Load(m, _, a, off) if !output && at(a).is_some() => (m, a, off),
                _ => {
                    let mut escapes = false;
                    i.for_uses(&f.ops, |v| escapes |= at(v).is_some());
                    if escapes { return None; }
                    continue;
                }
            };
            let off = at(base)?.checked_add(off)?;
            if !matches!(mem, Mem::Int(1 | 2 | 4 | 8, _) | Mem::F32 | Mem::F64)
                || off < 0 || off > bytes - mem_size(mem) { return None; }
            let j = if let Some(j) = cells.iter().position(|c| c.off == off && c.mem == mem) {
                j
            } else {
                if cells.len() >= limit || cells.iter().any(|c| c.off < off + mem_size(mem) && off < c.off + mem_size(c.mem)) {
                    return None;
                }
                cells.push(Cell { off, mem });
                cells.len() - 1
            };
            uses.push((bi, ii, Some(j)));
        }
    }
    if cells.is_empty() { return None; }
    let partial = output && partial(f, cells.len(), &uses);
    Some(Plan { index, output, partial, cells, uses })
}

impl Plan {
    fn accepts(&self, f: &Func, bi: usize, ii: usize, args: &[VReg], results: &[VReg],
               scan: &mut Option<SlotScan>, dom: &mut Option<passes::DomTree>) -> bool {
        let Some(&v) = args.get(self.index) else { return false };
        if self.output {
            if !results.is_empty() { return false; }
            if !self.partial { return true; }
        }
        let sc = scan.get_or_insert_with(|| passes::slot_scan(f));
        let (s, offset) = sc.vs[v.0 as usize];
        let s = s as usize;
        let Some(slot) = f.slots.get(s) else { return false };
        if offset != 0 || sc.esc_other[s] || sc.call_args[s] != [(bi, ii, self.index as u32)]
            || self.cells.iter().any(|c| (c.off + mem_size(c.mem)) as u32 > slot.size) {
            return false;
        }
        if !self.output { return slot.arg(); }
        // Zeroing the absent payload is valid only for a fresh result.
        // Slot coalescing can leave the ret flag on a reused buffer.
        if sc.ret_call[s] != Some((bi, ii)) || sc.writes[s] != 0 { return false; }
        let tree = dom.get_or_insert_with(|| passes::DomTree::build(f));
        for (b, block) in f.blocks.iter().enumerate() {
            if b != bi && tree.pre[bi] <= tree.pre[b] && tree.post[bi] >= tree.post[b] { continue; }
            for i in block.insts.iter().take(if b == bi { ii } else { block.insts.len() }) {
                match *i {
                    Inst::Load(_, _, a, _) | Inst::LoadX(_, _, a, ..) | Inst::VLoad(_, a, _)
                    | Inst::VLoadX(_, a, ..) | Inst::Copy(_, a, _) if sc.vs[a.0 as usize].0 as usize == s => return false,
                    _ => {}
                }
            }
        }
        true
    }

    fn rewrite(&self, f: &mut Func) {
        let p = f.params.remove(self.index);
        f.unmark(p.vreg, NONNULL | NOALIAS | OWNED);
        f.clear_deref(p.vreg);
        f.retain_ranges(|x| x.0 != p.vreg);
        let regs: Vec<_> = self.cells.iter().map(|c| f.vreg(c.cls())).collect();
        for &(bi, ii, field) in &self.uses {
            let mut i = f.blocks.inst_mut(bi, ii);
            // Derived addresses now have no users. Remove their references
            // to the old parameter before feeding the body back to DCE.
            *i = match (field, &*i) {
                (None, Inst::Mov(d, _) | Inst::IBinI(_, _, d, ..)) => Inst::Iconst(*d, 0),
                (Some(j), Inst::Load(_, d, ..)) => Inst::Mov(*d, regs[j]),
                (Some(j), Inst::Store(Mem::Int(n, signed), _, _, v)) if *n < 8 =>
                    Inst::Conv(Conv::IntToInt(IntTy { bits: 8 * *n, signed: *signed }), regs[j], *v),
                (Some(j), Inst::Store(_, _, _, v)) => Inst::Mov(regs[j], *v),
                _ => unreachable!(),
            };
        }
        if self.output {
            f.set_sret(None);
            f.set_rets(self.cells.iter().map(|c| c.cls()).collect::<Vec<_>>());
            for bi in 0..f.blocks.len() {
                let mut b = f.blocks.at_mut(bi);
                if matches!(b.term, any_ret!()) { b.term = f.ops.ret(&regs); }
            }
            if self.partial {
                let rets = f.rets().to_vec();
                let mut b = f.blocks.at_mut(0);
                b.splice(..0, regs.iter().zip(rets).map(|(&r, c)| match c {
                    Cls::I => Inst::Iconst(r, 0),
                    _ => Inst::Fconst(r, 0, c == Cls::F64),
                }), 0);
            }
        } else {
            f.params.splice(self.index..self.index, regs.iter().map(|&r| Param::from(r)));
            for (&r, c) in regs.iter().zip(&self.cells) {
                if let Mem::Int(n, signed) = c.mem { f.set_param_int(r, n, signed); }
            }
        }
    }
}

fn rewrite_calls(f: &mut Func, plans: &HashMap<u32, Vec<Plan>>) -> bool {
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        if !f.blocks.insts(bi).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(id), .. }) if plans.contains_key(&id))) {
            continue;
        }
        changed = true;
        let (old, pos) = f.blocks.at_mut(bi).take();
        for (mut i, at) in old.into_iter().zip(pos) {
            let mut stores = Vec::new();
            if let Some(CallRef { callee: Callee::Fn(id), flags, args, rets }) = f.ops.as_call(&i) {
                if let Some(changes) = plans.get(&id) {
                    let (mut args, mut results) = (args.to_vec(), rets.to_vec());
                    for plan in changes.iter().rev() {
                        let p = args.remove(plan.index);
                        let regs: Vec<_> = plan.cells.iter().map(|c| f.vreg(c.cls())).collect();
                        if plan.output {
                            for (c, &r) in plan.cells.iter().zip(&regs) {
                                stores.push(Inst::Store(c.mem, p, c.off, r));
                            }
                            results = regs;
                        } else {
                            for (c, &r) in plan.cells.iter().zip(&regs) {
                                f.blocks.at_mut(bi).push(Inst::Load(c.mem, r, p, c.off), at);
                            }
                            args.splice(plan.index..plan.index, regs);
                        }
                    }
                    let flags = if changes[0].output { flags & !CALL_SRET } else { flags };
                    i = f.ops.call_with(Callee::Fn(id), flags, &args, &results);
                }
            }
            let mut b = f.blocks.at_mut(bi);
            b.push(i, at);
            b.extend(stores, at);
        }
    }
    if changed {
        if let Some(aux) = f.aux_if() {
            aux.sret_callees.retain(|id| !plans.get(id).is_some_and(|p| p[0].output));
            aux.nocapture.retain(|(c, ..)| !matches!(c, Callee::Fn(id) if plans.contains_key(id)));
            aux.call_summaries.retain(|(id, _)| !plans.contains_key(id));
        }
    }
    changed
}

// Analyze the whole module before mutating it. Any incompatible call
// vetoes the change at every other site, including recursion.
pub(super) fn promote(funcs: &mut BTreeMap<u32, Box<Func>>, keep: &HashSet<u32>, max_results: usize,
                      max_args: usize, optimize: impl Fn(&mut Func) + Sync) {
    let workers = relax_backend::wasm::jobs();
    for round in 1..=3 {
        let mut candidates: Vec<_> = funcs.iter().filter_map(|(&id, f)| {
            ((f.sret().is_some() || f.any_marked(OWNED)) && !keep.contains(&id) && !f.naked() && f.aux().cabi.is_none() && !f.blocks.is_empty())
                .then_some((id, f, Vec::new()))
        }).collect();
        // A round reads the candidates, then every caller, then rewrites every body.
        let analyzed = candidates.len();
        let ticker = super::static_aot::Ticker::new(format!("calls {round}"), analyzed + 2 * funcs.len());
        relax_backend::wasm::parallel_mut(&mut candidates, workers, |_, (_, f, changes)| {
            ticker.tick();
            for (j, &p) in f.params.iter().enumerate() {
                let output = j == 0 && f.sret() == Some(p.vreg) && f.rets().is_empty();
                let limit = if output { max_results } else if f.has(p.vreg, OWNED) { max_args } else { continue };
                if limit == 0 { continue; }
                if let Some(plan) = analyze(f, j, output, limit) { changes.push(plan); }
            }
        });
        let mut plans: HashMap<_, _> = candidates.into_iter().filter_map(|(id, _, changes)|
            (!changes.is_empty()).then_some((id, changes))).collect();
        if plans.is_empty() { break; }
        // Each caller can veto a parameter independently. Use the original
        // parameter index so the order of the vetoes cannot affect the ABI.
        let mut callers: Vec<_> = funcs.values().map(|f| (f, Vec::new())).collect();
        relax_backend::wasm::parallel_mut(&mut callers, workers, |_, (f, rejected)| {
            ticker.tick();
            let (mut scan, mut dom) = (None, None);
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    let Some(CallRef { callee: c, args, rets: results, .. }) = f.ops.as_call(i) else { continue };
                    let id = match c {
                        Callee::CFn(id, _) => { rejected.push((id, None)); continue; }
                        Callee::Fn(id) => id,
                        _ => continue,
                    };
                    let Some(changes) = plans.get(&id) else { continue };
                    if matches!(b.term, Term::Invoke(..)) && ii + 1 == b.insts.len() {
                        rejected.push((id, None));
                    } else {
                        for p in changes {
                            if !p.accepts(f, bi, ii, args, results, &mut scan, &mut dom) {
                                rejected.push((id, Some(p.index)));
                            }
                        }
                    }
                }
            }
        });
        for (_, rejected) in callers {
            for (id, index) in rejected {
                if let Some(changes) = plans.get_mut(&id) { changes.retain(|p| index.is_some_and(|j| j != p.index)); }
            }
        }
        plans.retain(|_, changes| !changes.is_empty());
        if plans.is_empty() { break; }
        let mut bodies: Vec<_> = funcs.iter_mut().collect();
        relax_backend::wasm::parallel_mut(&mut bodies, workers, |_, (id, f)| {
            ticker.tick();
            let changes = plans.get(*id);
            if let Some(changes) = changes {
                // In descending order, entry zeroes for a partial return go
                // in last and cannot shift the other fields' coordinates.
                for p in changes.iter().rev() { p.rewrite(f); }
            }
            if rewrite_calls(f, &plans) || changes.is_some() { optimize(f); }
        });
    }
}
