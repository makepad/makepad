//! Merging of functions that differ only in constants (size-first module export).
//!
//! Monomorphic copies of one generic body (`Vec<T>::try_reserve` for every `T`, a hash table's
//! rehash per entry type, a derive per field type) are usually the same RIR except for a few
//! constants: element sizes, alignments, the addresses of the data they name (vtables, type
//! info), the functions whose addresses they take. `merge_similar` groups such functions by their
//! shape (every instruction, with those constants masked; call targets exact), and replaces each
//! group by ONE body that takes the differing constants as extra trailing parameters. Direct
//! callers pass the constants (`Iconst`/`Fconst`/`Addr`/`FnAddr` right before the call), so the
//! callers of different members become alike in turn and merge in the next round (a fixpoint, as
//! identical-code folding). Members whose own signature must stay (address taken, exported)
//! become a thunk that forwards to the merged body.
//!
//! For a closed module, a parameter carries exactly the value the constant had. Immediate
//! operands (`IBinI`, `ICmpI`) become their register forms. Self-recursive calls of a member
//! call the merged body with its own extra parameters.

use crate::rir::{CALL_SRET, CallRef, Callee, Cls, Func, FuncAux, Inst, InstView, NOALIAS, NONNULL, OWNED, OpPool, Param, Slot, Sym, VReg};
use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};

/// A constant operand that differs between the members of a group.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    I(i64),
    F(u64, bool),
    Addr(Sym),
    Fn(u32),
}

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub rounds: usize,
    pub groups: usize,
    /// functions replaced by a merged body (callers redirected) or a thunk
    pub merged: usize,
    pub thunks: usize,
    /// extra parameters over all merged bodies
    pub params: usize,
}

/// Keep this exhaustive so new RIR facts need a merge policy.
fn contract(f: &Func) -> impl Hash + PartialEq + '_ {
    let Func {
        // Their classes and numbers; what else they say are facts (meet_facts).
        vregs, params,
        // Read through the accessors.
        rets: _, sret: _, flags: _,
        // Checked separately by shape and mergeable (the pools through what names them).
        blocks: _, ops, slots: _,
        // Accumulated dependencies (meet_facts).
        used_features: _,
        // The source stays with the representative. The synthesized body has no digest.
        name: _, file: _, digest: _,
        aux: _,
    } = f;
    let FuncAux {
        notes, nocapture, sret_callees, nounwind_inputs, call_summaries, hints,
        // Checked separately by mergeable.
        cabi: _, pending: _,
        // Common facts (meet_facts).
        ranged: _, extra_deref: _,
        // `Func::rets`
        extra_rets: _,
        // Inline provenance, layout and pairing hints stay with the representative. The
        // synthesized body has no cached lowering.
        dbg: _, inl: _, inl_slots: _, inl_digest: _, guard_size: _, halves: _, lowering: _,
    } = f.aux();
    let vregs: Vec<Cls> = vregs.iter().map(|v| v.cls()).collect();
    let params: Vec<VReg> = params.iter().map(|p| p.vreg).collect();
    let nocapture: Vec<_> = nocapture.iter().map(|(c, k, ret, extent)| (ops.callee(*c), k, ret, extent)).collect();
    ((vregs, params, f.rets(), f.sret()), (notes, nocapture, sret_callees, nounwind_inputs, call_summaries), f.baseline(), f.full(), hints)
}

fn slot_layout(s: &Slot) -> (u32, u32, bool, bool, bool) {
    (s.size, s.align(), s.arg(), s.born(), s.ret())
}

/// Only a bucket index. Recheck the full layout, terminators (including
/// Invoke and Resume) and instructions before accepting a group.
fn shape(id: u32, f: &Func) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    contract(f).hash(&mut h);
    for s in &f.slots {
        slot_layout(s).hash(&mut h);
    }
    for b in &f.blocks {
        b.insts.len().hash(&mut h);
        for i in b.insts {
            masked(id, &f.ops, i).hash(&mut h);
        }
        f.ops.term(&b.term).hash(&mut h);
    }
    h.finish()
}

fn same_layout(a: &Func, b: &Func) -> bool {
    contract(a) == contract(b)
        && a.slots.iter().map(slot_layout).eq(b.slots.iter().map(slot_layout))
        && a.blocks.len() == b.blocks.len()
        && a.blocks.iter().zip(&b.blocks).all(|(x, y)| x.insts.len() == y.insts.len() && a.ops.term(&x.term) == b.ops.term(&y.term))
}

#[derive(PartialEq, Hash)]
enum Masked<'a> {
    Constant(Inst),
    Recursive(&'a [VReg], &'a [VReg]),
    Exact(InstView<'a>),
}

/// The instruction with its constant operand masked (and a self call's callee marked).
fn masked<'a>(id: u32, ops: &'a OpPool, i: &'a Inst) -> Masked<'a> {
    Masked::Constant(match i {
        Inst::Iconst(d, _) => Inst::Iconst(*d, 0),
        Inst::Fconst(d, _, w) => Inst::Fconst(*d, 0, *w),
        Inst::IBinI(o, t, d, a, _) => Inst::IBinI(*o, *t, *d, *a, 0),
        Inst::ICmpI(c, s, d, a, _) => Inst::ICmpI(*c, *s, *d, *a, 0),
        Inst::Addr(d, _) => Inst::Addr(*d, Sym { id: 0, off: 0 }),
        Inst::FnAddr(d, _) => Inst::FnAddr(*d, 0),
        // (a call that passes the result buffer keeps its callee: `CALL_SRET` is of that slot)
        _ if let Some(c @ CallRef { callee: Callee::Fn(t), args: a, rets: r, .. }) = ops.as_call(i) && t == id && !c.sret() => return Masked::Recursive(a, r),
        i => return Masked::Exact(ops.inst(i)),
    })
}

/// The constant operand of a maskable instruction.
fn operand(i: &Inst) -> Option<Op> {
    Some(match i {
        Inst::Iconst(_, v) | Inst::IBinI(_, _, _, _, v) | Inst::ICmpI(_, _, _, _, v) => Op::I(*v),
        Inst::Fconst(_, v, w) => Op::F(*v, *w),
        Inst::Addr(_, s) => Op::Addr(*s),
        Inst::FnAddr(_, t) => Op::Fn(*t),
        _ => return None,
    })
}

/// Instructions that materialise `op` into a new vreg of `f` (the caller side of a parameter).
fn materialise(f: &mut Func, op: Op) -> (VReg, Inst) {
    match op {
        Op::I(v) => {
            let r = f.vreg(Cls::I);
            (r, Inst::Iconst(r, v))
        }
        Op::F(v, w) => {
            let r = f.vreg(if w { Cls::F64 } else { Cls::F32 });
            (r, Inst::Fconst(r, v, w))
        }
        Op::Addr(s) => {
            let r = f.vreg(Cls::I);
            (r, Inst::Addr(r, s))
        }
        Op::Fn(t) => {
            let r = f.vreg(Cls::I);
            (r, Inst::FnAddr(r, t))
        }
    }
}

fn mergeable(f: &Func) -> bool {
    // Only complete Relax bodies with no frame or private part protocol.
    f.aux().cabi.is_none() && !f.naked() && !f.keep_frames() && !f.plain_calls() && !f.blocks.is_empty()
        && f.aux().pending.is_empty()
        && !f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Part(_) | Callee::Asm(_), .. })))
}

/// Every member can reach the same parameter and load vregs. In particular
/// Wasm uses any surviving width, signedness or pointer fact to narrow its ABI.
fn meet_facts(f: &mut Func, other: &Func) {
    f.used_features |= other.used_features;
    for p in &mut f.params {
        // (a parameter the merge added is none of the other's)
        let q = other.params.iter().find(|q| q.vreg == p.vreg);
        p.set_int(p.int().filter(|t| q.and_then(|q| q.int()).as_ref() == Some(t)));
        p.flags &= q.map_or(0, |q| q.flags);
    }
    for (k, i) in f.vregs.iter_mut().enumerate() {
        for fact in [NOALIAS, OWNED, NONNULL] {
            if !other.vregs.get(k).is_some_and(|o| o.has(fact)) {
                i.clear(fact);
            }
        }
    }
    f.retain_ranges(|p| other.aux().ranged.contains(p));
    let derefs: Vec<(VReg, u32)> = f.derefs().collect();
    for (p, n) in derefs {
        let m = if (p.0 as usize) < other.vregs.len() { other.deref_of(p).unwrap_or(0) } else { 0 };
        match n.min(m) {
            0 => f.clear_deref(p),
            n => f.set_deref(p, n),
        }
    }
}

/// The Relax prologue on arm64 uses independent x0..x7 and v0..v7 banks.
fn fits_arm64(f: &Func) -> bool {
    let (mut integer, mut float) = (0, 0);
    for p in &f.params {
        match f.cls(p.vreg) {
            Cls::I => integer += 1,
            Cls::F32 | Cls::F64 => float += 1,
            Cls::V128 | Cls::V256 | Cls::V512 => return false,
        }
    }
    integer <= 8 && float <= 8
}

/// Rough wasm bytes of a body (the profit test only).
fn est_bytes(f: &Func) -> usize {
    f.blocks.iter().map(|b| b.insts.len() * 3 + 2).sum::<usize>() + 4
}

/// Merges the functions of `funcs` that differ only in constants. `keep`: functions whose id and
/// signature must stay (their address is taken, they are exported): they become thunks.
/// `next_id`: the first free function id (merged bodies get new ids).
pub fn merge_similar(funcs: &mut BTreeMap<u32, Func>, keep: &HashSet<u32>, next_id: &mut u32, max_params: usize) -> Stats {
    merge(funcs, keep, next_id, max_params, false, |_| true)
}

/// Like `merge_similar`, but only add parameters that can pass in arm64 registers.
pub fn merge_similar_arm64(funcs: &mut BTreeMap<u32, Func>, keep: &HashSet<u32>, next_id: &mut u32, max_params: usize) -> Stats {
    merge(funcs, keep, next_id, max_params, false, fits_arm64)
}

/// Brotli shares similar bodies already. Extra arguments at every call
/// site have to pay for themselves even after compression.
pub fn merge_compressed(funcs: &mut BTreeMap<u32, Func>, keep: &HashSet<u32>, next_id: &mut u32, max_params: usize) -> Stats {
    merge(funcs, keep, next_id, max_params, true, |_| true)
}

fn merge(funcs: &mut BTreeMap<u32, Func>, keep: &HashSet<u32>, next_id: &mut u32, max_params: usize, compressed: bool,
    fits: impl Fn(&Func) -> bool) -> Stats {
    // every round walks all bodies: one block, sorted by id, holds them meanwhile
    let mut list: Vec<(u32, Func)> = std::mem::take(funcs).into_iter().collect();
    let st = merge_rounds(&mut list, keep, next_id, max_params, compressed, fits);
    *funcs = list.into_iter().collect();
    st
}

fn merge_rounds(funcs: &mut Vec<(u32, Func)>, keep: &HashSet<u32>, next_id: &mut u32, max_params: usize, compressed: bool,
    fits: impl Fn(&Func) -> bool) -> Stats {
    let mut st = Stats::default();
    // The embedder supplies exports and addresses held outside these bodies
    // (data, tables, symbols). A materialized FnAddr retains its original id.
    let mut keep: FxHashSet<u32> = keep.iter().copied().collect();
    for (_, f) in funcs.iter() {
        for inst in f.blocks.iter().flat_map(|b| b.insts) {
            match f.as_call(inst) {
                None if let Inst::FnAddr(_, id) = inst => keep.insert(*id),
                Some(CallRef { callee: Callee::CFn(id, _), .. }) => keep.insert(id),
                _ => continue,
            };
        }
    }
    // thunks forward to a merged body: never members again (identical thunks of kept functions
    // would otherwise merge into new thunks forever)
    let mut thunks: FxHashSet<u32> = FxHashSet::default();
    // thunks and merged bodies are not merged again as members of a new group in the round that
    // made them; they take part from the next round on
    loop {
        st.rounds += 1;
        // direct call sites per callee (the cost of extra arguments)
        let mut sites: FxHashMap<u32, usize> = FxHashMap::default();
        for (_, f) in funcs.iter() {
            for b in &f.blocks {
                for i in b.insts {
                    if let Some(CallRef { callee: Callee::Fn(t), .. }) = f.ops.as_call(i) {
                        *sites.entry(t).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut groups: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
        for (id, f) in funcs.iter() {
            if mergeable(f) && !thunks.contains(id) {
                groups.entry(shape(*id, f)).or_default().push(*id);
            }
        }
        let mut groups: Vec<Vec<u32>> = groups.into_values().filter(|g| g.len() >= 2).collect();
        groups.sort();
        // redirect: member -> (merged id, the member's constants)
        let mut redirect: FxHashMap<u32, (u32, Vec<Op>)> = FxHashMap::default();
        let mut made: Vec<(u32, Func)> = Vec::new();
        for g in groups {
            let members: Vec<&Func> = g.iter().map(|m| &funcs[funcs.binary_search_by_key(m, |f| f.0).expect("a grouped function")].1).collect();
            let rep = members[0];
            if !members[1..].iter().all(|f| same_layout(rep, f)) {
                continue;
            }
            // the differing constant positions (block, inst), checked structurally
            let mut pos: Vec<(usize, usize)> = Vec::new();
            let mut same = true;
            'shape: for (bi, b) in rep.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    let mi = masked(g[0], &rep.ops, i);
                    let op0 = operand(i);
                    let mut differs = false;
                    for (m, f) in g.iter().zip(&members).skip(1) {
                        let j = &f.blocks.insts(bi)[ii];
                        if masked(*m, &f.ops, j) != mi {
                            same = false;
                            break 'shape;
                        }
                        if operand(j) != op0 {
                            differs = true;
                        }
                    }
                    if differs {
                        pos.push((bi, ii));
                    }
                }
            }
            if !same || pos.len() > max_params {
                continue;
            }
            let n_sites: usize = g.iter().map(|m| sites.get(m).copied().unwrap_or(0)).sum();
            let n_thunks = g.iter().filter(|m| keep.contains(m)).count();
            let saved = est_bytes(rep) * (g.len() - 1);
            let cost = n_sites * pos.len() * 3 + n_thunks * (rep.params.len() * 2 + pos.len() * 3 + 6) + if pos.is_empty() { 0 } else { est_bytes(rep) / 8 };
            if compressed && pos.len() > 2 && g.len() < 3 { continue; }
            let penalty = if compressed { 6 * pos.len() * (n_sites + n_thunks) } else { 0 };
            if saved <= cost + penalty {
                continue;
            }
            // the merged body: the representative with each differing constant read from a new
            // trailing parameter; self calls pass the parameters on
            let mut mf = rep.clone();
            let extra: Vec<VReg> = pos
                .iter()
                .map(|&(bi, ii)| {
                    let c = match &rep.blocks.insts(bi)[ii] {
                        Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) => rep.cls(*d),
                        _ => Cls::I,
                    };
                    mf.vreg(c)
                })
                .collect();
            mf.params.extend(extra.iter().map(|v| Param::from(*v)));
            if !extra.is_empty() {
                if !fits(&mf) { continue; }
                // Item hints such as escape_free do not cover the new arguments.
                if let Some(a) = mf.aux_if() {
                    a.hints = Default::default();
                }
            }
            let mid = *next_id;
            let Some(next) = mid.checked_add(1) else { break };
            *next_id = next;
            mf.name = Some(format!("{} [merged {}]", rep.name(), g.len()).into());
            if let Some(a) = mf.aux_if() { a.lowering = None; }
            mf.digest = None;
            for f in &members[1..] {
                meet_facts(&mut mf, f);
            }
            for (k, &(bi, ii)) in pos.iter().enumerate() {
                let p = extra[k];
                let i = &mut *mf.blocks.inst_mut(bi, ii);
                *i = match i.clone() {
                    Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) => Inst::Mov(d, p),
                    Inst::IBinI(o, t, d, a, _) => Inst::IBin(o, t, d, a, p),
                    Inst::ICmpI(c, s, d, a, _) => Inst::ICmp(c, s, d, a, p),
                    _ => unreachable!(),
                };
            }
            for bi in 0..mf.blocks.len() {
                let mut b = mf.blocks.at_mut(bi);
                for i in b.insts_mut().iter_mut() {
                    // (a self call that passes a result buffer was compared exactly: every member calls g[0],
                    // with g[0]'s constants, as `rewrite_calls` makes it)
                    if let Some(c @ CallRef { callee: Callee::Fn(t), .. }) = mf.ops.as_call(i) {
                        if t == g[0] && !c.sret() {
                            mf.ops.edit_call(i, |c, a, _| {
                                *c = Callee::Fn(mid);
                                a.extend(extra.iter().copied());
                            });
                            mf.ops.set_call_flags(i, 0);
                        }
                    }
                }
            }
            st.groups += 1;
            st.params += pos.len();
            for (m, f) in g.iter().zip(&members) {
                let ops: Vec<Op> = pos.iter().map(|&(bi, ii)| operand(&f.blocks.insts(bi)[ii]).unwrap()).collect();
                redirect.insert(*m, (mid, ops));
            }
            made.push((mid, mf));
        }
        if redirect.is_empty() {
            break;
        }
        // callers pass the constants; members that must keep their id become thunks
        funcs.retain_mut(|(id, f)| {
            let Some((mid, ops)) = redirect.get(id) else {
                rewrite_calls(f, &redirect);
                return true;
            };
            st.merged += 1;
            if !keep.contains(id) { return false; }
            *f = thunk(f, *mid, ops);
            thunks.insert(*id);
            st.thunks += 1;
            true
        });
        for (_, f) in made.iter_mut() {
            rewrite_calls(f, &redirect);
        }
        funcs.append(&mut made);
        funcs.sort_by_key(|f| f.0);
    }
    st
}

/// Direct calls of redirected functions call the merged body with the constants appended.
fn rewrite_calls(f: &mut Func, redirect: &FxHashMap<u32, (u32, Vec<Op>)>) {
    // A summary of a single member need not hold for its shared replacement.
    // This also covers self calls already forwarded during body construction.
    if let Some(a) = f.aux_if() {
        a.call_summaries.retain(|(id, _)| !redirect.contains_key(id));
        a.sret_callees.retain(|id| !redirect.contains_key(id));
        a.nounwind_inputs.retain(|(id, _)| !redirect.contains_key(id));
        a.nocapture.retain(|(c, ..)| !matches!(c, Callee::Fn(id) if redirect.contains_key(id)));
    }
    for bi in 0..f.blocks.len() {
        let mut ii = 0;
        while ii < f.blocks.insts(bi).len() {
            let to = match f.as_call(&f.blocks.insts(bi)[ii]) {
                Some(CallRef { callee: Callee::Fn(t), .. }) => redirect.get(&t),
                _ => None,
            };
            let Some((mid, ops)) = to else {
                ii += 1;
                continue;
            };
            // (`CALL_SRET` was a fact of the replaced callee)
            f.ops.set_call_flags(&mut *f.blocks.inst_mut(bi, ii), 0);
            if let Some(a) = f.aux_if() { a.lowering = None; }
            f.digest = None;
            let mut new_args = Vec::with_capacity(ops.len());
            let mut pre = Vec::with_capacity(ops.len());
            for op in ops {
                let (r, i) = materialise(f, *op);
                new_args.push(r);
                pre.push(i);
            }
            let pos = f.blocks.pos(bi).get(ii).unwrap_or(0);
            let mut b = f.blocks.at_mut(bi);
            f.ops.edit_call(&mut *b.inst_mut(ii), |c, a, _| {
                *c = Callee::Fn(*mid);
                a.extend(new_args);
            });
            let n = pre.len();
            b.splice(ii..ii, pre, pos);
            ii += n + 1;
        }
    }
}

/// A body with `f`'s signature that calls the merged body `mid` with `ops` appended.
fn thunk(f: &Func, mid: u32, ops: &[Op]) -> Func {
    let mut t = Func::new(f.name().to_string(), f.file);
    t.used_features = f.used_features;
    t.set_baseline(f.baseline());
    t.set_full(f.full());
    t.vregs = f.params.iter().map(|p| f.cls(p.vreg).into()).collect();
    t.params = (0..f.params.len() as u32).map(|k| VReg(k).into()).collect();
    t.set_rets(f.rets());
    t.set_sret(f.sret().and_then(|s| f.param_vregs().position(|p| p == s)).map(|k| VReg(k as u32)));
    let b = t.block();
    let mut args: Vec<VReg> = t.param_vregs().collect();
    let mut insts = Vec::new();
    for op in ops {
        let (r, i) = materialise(&mut t, *op);
        args.push(r);
        insts.push(i);
    }
    let rets: Vec<VReg> = f.rets().iter().map(|c| t.vreg(*c)).collect();
    let flags = if t.sret().is_some() { CALL_SRET } else { 0 };
    insts.push(t.ops.call_with(Callee::Fn(mid), flags, &args, &rets));
    let mut blk = t.blocks.at_mut(b as usize);
    blk.set_insts(insts, 0);
    blk.term = t.ops.ret(rets);
    t
}

#[cfg(test)]
#[path = "../tests/wasm_rt/mod.rs"]
mod wasm_rt;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rir::{CArg, CConv, CSig, Cond, IOp, Mem, Term, U64}, wasm};

    fn add(k: i64) -> Func {
        let mut f = Func::new("add".into(), 0);
        let (p, r) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).push(Inst::IBinI(IOp::Add, U64, r, p, k), 0);
        f.blocks[0].term = Term::Ret1(r);
        f
    }

    fn run(funcs: &BTreeMap<u32, Func>, args: &[u64]) -> Vec<u64> {
        struct NoSymbols;
        impl wasm::Link for NoSymbols {
            fn sym(&self, _: u32) -> u64 { unreachable!() }
            fn host(&self, _: u32) -> wasm::HostBind { unreachable!() }
        }
        let mut module = wasm::Module::new(wasm::Options { stack_size: 1024, heap_pages: 1, ..Default::default() });
        for (&id, f) in funcs {
            f.verify().unwrap();
            module.add_func(id, f);
        }
        module.export_func(0, "root");
        let image = module.finish(&relax_session::Options::default(), &NoSymbols);
        assert!(image.stats.failed.is_empty(), "{:?}", image.stats.failed);
        wasm_rt::Instance::new(&image.bytes).unwrap().call_export("root", args).unwrap()
    }

    #[test]
    fn merge_intersects_facts_across_the_whole_group() {
        let mut a = add(1);
        let x = a.params[0].vreg;
        let y = a.vreg(Cls::I);
        a.params.push(y.into());
        a.set_param_int(x, 1, false);
        a.set_param_int(y, 4, false);
        a.mark(x, NOALIAS | NONNULL | OWNED);
        a.mark(y, NOALIAS | NONNULL);
        a.set_deref(x, 8);
        a.set_deref(y, 16);
        let mut b = a.clone();
        b.set_param_int(x, 1, true);
        b.set_deref(y, 4);
        let mut c = a.clone();
        c.set_param_int(x, 8, false);
        c.clear_deref(x);
        c.unmark(x, NOALIAS | NONNULL | OWNED);
        let mut funcs = BTreeMap::from([(0, a), (1, b), (2, c)]);
        let stats = merge_similar(&mut funcs, &HashSet::new(), &mut 3, 0);
        assert_eq!(stats.merged, 3);
        let f = &funcs[&3];
        assert_eq!((f.param_int(x), f.param_int(y)), (None, Some((4, false))));
        assert!(f.has(y, NOALIAS) && !f.has(x, NOALIAS));
        assert!(!f.any_marked(OWNED));
        assert!(f.has(y, NONNULL) && !f.has(x, NONNULL));
        assert_eq!(f.derefs().collect::<Vec<_>>(), [(y, 4)]);
    }

    #[test]
    fn merge_preserves_wide_values_and_differing_constants_in_wasm() {
        let mut root = Func::new("root".into(), 0);
        let (x, y, a, b) = (root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I));
        root.params.push(y.into());
        root.set_rets([Cls::I, Cls::I]);
        root.block();
        let call = root.ops.call(Callee::Fn(2), [y], [b]);
        root.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(x, 123),
            root.ops.call(Callee::Fn(1), [x], [a]),
            call,
        ], 0);
        root.blocks[0].term = Term::Ret2([a, b]);
        let wide = 0x1_8000_0000;
        for (width, k) in [(1, 7), (8, 23)] {
            let (mut first, mut second) = (add(7), add(k));
            first.set_param_int(VReg(0), width, false);
            second.set_param_int(VReg(0), 8, false);
            let mut funcs = BTreeMap::from([(0, root.clone()), (1, first), (2, second)]);
            let expected = run(&funcs, &[wide]);
            assert_eq!(expected, [130, wide + k as u64]);
            let stats = merge_similar(&mut funcs, &HashSet::from([0]), &mut 3, 1);
            assert_eq!((stats.merged, stats.params), (2, usize::from(k != 7)));
            assert_eq!(run(&funcs, &[wide]), expected);
        }
    }

    #[test]
    fn merge_keeps_the_constant_of_a_result_buffer_self_call() {
        // *out = *out * 10 + k; if n != 0 { f1(out, n - 1) }
        let body = |k| {
            let mut f = Func::new("digits".into(), 0);
            let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
            f.set_params(vec![v[0], v[1]]);
            f.set_sret(Some(v[0]));
            let (_, more, done) = (f.block(), f.block(), f.block());
            f.blocks.at_mut(0).set_insts(vec![
                Inst::Load(Mem::Int(8, false), v[2], v[0], 0),
                Inst::IBinI(IOp::Mul, U64, v[3], v[2], 10),
                Inst::IBinI(IOp::Add, U64, v[4], v[3], k),
                Inst::Store(Mem::Int(8, false), v[0], 0, v[4]),
            ], 0);
            f.blocks[0].term = Term::Branch(v[1], more, done);
            let call = f.ops.call_with(Callee::Fn(1), CALL_SRET, &[v[0], v[5]], &[]);
            f.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Sub, U64, v[5], v[1], 1), call], 0);
            f.blocks[1].term = Term::Jump(done);
            f.blocks[2].term = Term::Ret0;
            f
        };
        let mut root = Func::new("root".into(), 0);
        let (n, out, zero, r) = (root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I));
        root.params.push(n.into());
        root.push_ret(Cls::I);
        let slot = root.slot(8, 8);
        root.block();
        let call = root.ops.call_with(Callee::Fn(2), CALL_SRET, &[out, n], &[]);
        root.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(out, slot), Inst::Iconst(zero, 0), Inst::Store(Mem::Int(8, false), out, 0, zero), call, Inst::Load(Mem::Int(8, false), r, out, 0)], 0);
        root.blocks[0].term = Term::Ret1(r);
        let mut funcs = BTreeMap::from([(0, root), (1, body(1)), (2, body(2))]);
        assert_eq!(run(&funcs, &[2]), [211]);
        let stats = merge_similar(&mut funcs, &HashSet::from([0]), &mut 3, 1);
        assert_eq!((stats.merged, stats.params), (2, 1));
        assert_eq!(run(&funcs, &[2]), [211]);
    }

    #[test]
    fn merge_requires_matching_abi_frame_and_unwind() {
        let refuses = |a: Func, b: Func| {
            a.verify().unwrap();
            b.verify().unwrap();
            let mut funcs = BTreeMap::from([(0, a), (1, b)]);
            assert_eq!(merge_similar(&mut funcs, &HashSet::new(), &mut 10, 1).merged, 0);
        };
        let mut a = add(1);
        a.slot(16, 8);
        let mut b = a.clone();
        b.slots[0].set_align(16);
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.aux_mut().cabi = Some(Box::new(CSig {
            conv: CConv::Darwin64, args: vec![CArg::Scalar(Mem::Int(8, false))],
            ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false,
        }));
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.set_sret(Some(VReg(0)));
        refuses(a.clone(), b);
        let call = a.ops.call(Callee::Fn(7), [], []);
        a.blocks.at_mut(0).push(call, 0);
        let (normal, unwind) = (a.block(), a.block());
        a.blocks[0].term = Term::Invoke(normal, unwind);
        a.blocks[1].term = Term::Ret1(VReg(1));
        a.blocks[2].term = Term::Resume;
        let mut b = a.clone();
        b.blocks[0].term = Term::Jump(normal);
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.aux_mut().nounwind_inputs.push((7, false));
        refuses(a, b);
    }

    #[test]
    fn merge_keeps_distinct_function_addresses() {
        let mut root = Func::new("root".into(), 0);
        let (a, b, r) = (root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I));
        root.push_ret(Cls::I);
        root.block();
        root.blocks.at_mut(0).set_insts(vec![Inst::FnAddr(a, 1), Inst::FnAddr(b, 2), Inst::ICmp(Cond::Ne, false, r, a, b)], 0);
        root.blocks[0].term = Term::Ret1(r);
        let mut f = add(1);
        for k in 2..6 {
            f.blocks.at_mut(0).push(Inst::IBinI(IOp::Mul, U64, VReg(1), VReg(1), k), 0);
        }
        let mut funcs = BTreeMap::from([(0, root), (1, f.clone()), (2, f)]);
        let stats = merge_similar(&mut funcs, &HashSet::from([0]), &mut 3, 1);
        assert_eq!(stats.thunks, 2);
        assert_eq!(run(&funcs, &[]), [1]);
    }

    #[test]
    fn merge_arm64_limits_extra_arguments_by_register_bank() {
        for (existing, extra, merged) in [(Cls::I, Cls::I, 0), (Cls::I, Cls::F64, 2), (Cls::F32, Cls::F64, 0), (Cls::F32, Cls::I, 2)] {
            let body = |k| {
                let mut f = Func::new("constant".into(), 0);
                let params: Vec<_> = (0..8).map(|_| f.vreg(existing)).collect();
                f.set_params(params);
                f.push_ret(extra);
                let r = f.vreg(extra);
                f.block();
                f.blocks.at_mut(0).push(if extra == Cls::I { Inst::Iconst(r, k) } else { Inst::Fconst(r, k as u64, true) }, 0);
                f.blocks[0].term = Term::Ret1(r);
                f
            };
            let mut funcs = BTreeMap::from([(0, body(1)), (1, body(2))]);
            assert_eq!(merge_similar_arm64(&mut funcs, &HashSet::new(), &mut 2, 1).merged, merged);
        }
    }
}
