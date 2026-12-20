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

use crate::rir::{Block, Callee, Cls, Func, Inst, Slot, Sym, Term, VReg};
use std::collections::{BTreeMap, HashMap, HashSet};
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
        vregs, params, rets, sret, sret_callees, notes, nocapture, nounwind_inputs, call_summaries,
        baseline, full, hints,
        // Checked separately by shape and mergeable.
        blocks: _, slots: _, cabi: _, naked: _, keep_frames: _, plain_calls: _, pending: _,
        patch_flag: _, guard_calls: _, unguarded_flags: _, copy_ver: _, patched_path: _,
        // Common facts and accumulated dependencies (meet_facts).
        noalias: _, withheld_noalias: _, deref: _, owned: _, nonnull: _, param_ints: _, ranged: _, used_features: _,
        // Source and inline provenance, layout and pairing hints stay with the
        // representative. The synthesized body has no cached lowering or digest.
        name: _, file: _, dbg: _, inl: _, inl_slots: _, inl_digest: _, inl_waits: _,
        guard_size: _, halves: _, lowering: _, digest: _,
    } = f;
    ((vregs, params, rets, sret), (sret_callees, notes, nocapture, nounwind_inputs, call_summaries), baseline, full, hints)
}

fn slot_layout(s: &Slot) -> (u32, u32, bool, bool, bool) {
    let Slot { size, align, arg, born, ret } = *s;
    (size, align, arg, born, ret)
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
        for i in &b.insts {
            masked(id, i).hash(&mut h);
        }
        b.term.hash(&mut h);
    }
    h.finish()
}

fn same_layout(a: &Func, b: &Func) -> bool {
    contract(a) == contract(b)
        && a.slots.iter().map(slot_layout).eq(b.slots.iter().map(slot_layout))
        && a.blocks.len() == b.blocks.len()
        && a.blocks.iter().zip(&b.blocks).all(|(x, y)| x.insts.len() == y.insts.len() && x.term == y.term)
}

#[derive(PartialEq, Hash)]
enum Masked<'a> {
    Constant(Inst),
    Recursive(&'a [VReg], &'a [VReg]),
    Exact(&'a Inst),
}

/// The instruction with its constant operand masked (and a self call's callee marked).
fn masked(id: u32, i: &Inst) -> Masked<'_> {
    Masked::Constant(match i {
        Inst::Iconst(d, _) => Inst::Iconst(*d, 0),
        Inst::Fconst(d, _, w) => Inst::Fconst(*d, 0, *w),
        Inst::IBinI(o, t, d, a, _) => Inst::IBinI(*o, *t, *d, *a, 0),
        Inst::ICmpI(c, s, d, a, _) => Inst::ICmpI(*c, *s, *d, *a, 0),
        Inst::Addr(d, _) => Inst::Addr(*d, Sym { id: 0, off: 0 }),
        Inst::FnAddr(d, _) => Inst::FnAddr(*d, 0),
        Inst::Call(Callee::Fn(t), a, r) if *t == id => return Masked::Recursive(a, r),
        i => return Masked::Exact(i),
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
    // Only complete Relax bodies with no live patch, frame or private part protocol.
    f.cabi.is_none() && !f.naked && !f.keep_frames && !f.plain_calls && !f.blocks.is_empty()
        && f.pending.is_empty() && f.patch_flag.is_none() && f.guard_calls.is_empty()
        && f.unguarded_flags.is_empty() && f.copy_ver.is_none() && !f.patched_path
        && !f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(Callee::Part(_) | Callee::Asm(_), ..)))
}

/// Every member can reach the same parameter and load vregs. In particular
/// Wasm uses any surviving width, signedness or pointer fact to narrow its ABI.
fn meet_facts(f: &mut Func, other: &Func) {
    f.used_features |= other.used_features;
    f.param_ints.retain(|p| other.param_ints.contains(p));
    f.noalias.retain(|p| other.noalias.contains(p));
    f.withheld_noalias.retain(|p| other.withheld_noalias.contains(p));
    f.owned.retain(|p| other.owned.contains(p));
    f.nonnull.retain(|p| other.nonnull.contains(p));
    f.ranged.retain(|p| other.ranged.contains(p));
    f.deref.retain_mut(|(p, n)| {
        let Some((_, m)) = other.deref.iter().find(|(q, _)| *p == *q) else { return false };
        *n = (*n).min(*m);
        *n != 0
    });
}

/// The Relax prologue on arm64 uses independent x0..x7 and v0..v7 banks.
fn fits_arm64(f: &Func) -> bool {
    let (mut integer, mut float) = (0, 0);
    for p in &f.params {
        match f.vregs[p.0 as usize] {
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
    let mut st = Stats::default();
    // The embedder supplies exports and addresses held outside these bodies
    // (data, tables, symbols). A materialized FnAddr retains its original id.
    let mut keep = keep.clone();
    keep.extend(funcs.values().flat_map(|f| f.guard_calls.iter().map(|&(_, id)| id)));
    for inst in funcs.values().flat_map(|f| &f.blocks).flat_map(|b| &b.insts) {
        if let Inst::FnAddr(_, id) | Inst::Call(Callee::CFn(id, _), ..) = inst {
            keep.insert(*id);
        }
    }
    // thunks forward to a merged body: never members again (identical thunks of kept functions
    // would otherwise merge into new thunks forever)
    let mut thunks: HashSet<u32> = HashSet::new();
    // thunks and merged bodies are not merged again as members of a new group in the round that
    // made them; they take part from the next round on
    loop {
        st.rounds += 1;
        // direct call sites per callee (the cost of extra arguments)
        let mut sites: HashMap<u32, usize> = HashMap::new();
        for f in funcs.values() {
            for b in &f.blocks {
                for i in &b.insts {
                    if let Inst::Call(Callee::Fn(t), _, _) = i {
                        *sites.entry(*t).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut groups: HashMap<u64, Vec<u32>> = HashMap::new();
        for (id, f) in funcs.iter() {
            if mergeable(f) && !thunks.contains(id) {
                groups.entry(shape(*id, f)).or_default().push(*id);
            }
        }
        let mut groups: Vec<Vec<u32>> = groups.into_values().filter(|g| g.len() >= 2).collect();
        groups.sort();
        // redirect: member -> (merged id, the member's constants)
        let mut redirect: HashMap<u32, (u32, Vec<Op>)> = HashMap::new();
        let mut made: Vec<(u32, Func)> = Vec::new();
        for g in groups {
            let rep = &funcs[&g[0]];
            if !g[1..].iter().all(|m| same_layout(rep, &funcs[m])) {
                continue;
            }
            // the differing constant positions (block, inst), checked structurally
            let mut pos: Vec<(usize, usize)> = Vec::new();
            let mut same = true;
            'shape: for (bi, b) in rep.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    let mi = masked(g[0], i);
                    let op0 = operand(i);
                    let mut differs = false;
                    for m in &g[1..] {
                        let j = &funcs[m].blocks[bi].insts[ii];
                        if masked(*m, j) != mi {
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
                    let c = match &rep.blocks[bi].insts[ii] {
                        Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) => rep.vregs[d.0 as usize],
                        _ => Cls::I,
                    };
                    mf.vreg(c)
                })
                .collect();
            mf.params.extend(extra.iter().copied());
            if !extra.is_empty() {
                if !fits(&mf) { continue; }
                // Item hints such as escape_free do not cover the new arguments.
                mf.hints = Default::default();
            }
            let mid = *next_id;
            let Some(next) = mid.checked_add(1) else { break };
            *next_id = next;
            mf.name = format!("{} [merged {}]", rep.name, g.len());
            mf.lowering = None;
            mf.digest = None;
            for m in &g[1..] {
                meet_facts(&mut mf, &funcs[m]);
            }
            for (k, &(bi, ii)) in pos.iter().enumerate() {
                let p = extra[k];
                let i = &mut mf.blocks[bi].insts[ii];
                *i = match i.clone() {
                    Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::Addr(d, _) | Inst::FnAddr(d, _) => Inst::Mov(d, p),
                    Inst::IBinI(o, t, d, a, _) => Inst::IBin(o, t, d, a, p),
                    Inst::ICmpI(c, s, d, a, _) => Inst::ICmp(c, s, d, a, p),
                    _ => unreachable!(),
                };
            }
            for b in mf.blocks.iter_mut() {
                for i in b.insts.iter_mut() {
                    if let Inst::Call(Callee::Fn(t), a, _) = i {
                        if *t == g[0] {
                            *t = mid;
                            a.extend(extra.iter().copied());
                        }
                    }
                }
            }
            st.groups += 1;
            st.params += pos.len();
            for m in &g {
                let f = &funcs[m];
                let ops: Vec<Op> = pos.iter().map(|&(bi, ii)| operand(&f.blocks[bi].insts[ii]).unwrap()).collect();
                redirect.insert(*m, (mid, ops));
            }
            made.push((mid, mf));
        }
        if redirect.is_empty() {
            break;
        }
        // callers pass the constants; members that must keep their id become thunks
        for (id, f) in funcs.iter_mut() {
            if redirect.contains_key(id) {
                continue;
            }
            rewrite_calls(f, &redirect);
        }
        for (_, f) in made.iter_mut() {
            rewrite_calls(f, &redirect);
        }
        let ids: Vec<u32> = redirect.keys().copied().collect();
        for id in ids {
            st.merged += 1;
            if keep.contains(&id) {
                let (mid, ops) = redirect[&id].clone();
                let f = funcs.get_mut(&id).unwrap();
                *f = thunk(f, mid, &ops);
                thunks.insert(id);
                st.thunks += 1;
            } else {
                funcs.remove(&id);
            }
        }
        for (mid, mf) in made {
            funcs.insert(mid, mf);
        }
    }
    st
}

/// Direct calls of redirected functions call the merged body with the constants appended.
fn rewrite_calls(f: &mut Func, redirect: &HashMap<u32, (u32, Vec<Op>)>) {
    // A summary of a single member need not hold for its shared replacement.
    // This also covers self calls already forwarded during body construction.
    f.call_summaries.retain(|(id, _)| !redirect.contains_key(id));
    f.nounwind_inputs.retain(|(id, _)| !redirect.contains_key(id));
    f.nocapture.retain(|(c, ..)| !matches!(c, Callee::Fn(id) if redirect.contains_key(id)));
    f.sret_callees.retain(|id| !redirect.contains_key(id));
    for bi in 0..f.blocks.len() {
        let mut ii = 0;
        while ii < f.blocks[bi].insts.len() {
            let t = match &f.blocks[bi].insts[ii] {
                Inst::Call(Callee::Fn(t), _, _) if !f.guard_call(bi, ii) => *t,
                _ => {
                    ii += 1;
                    continue;
                }
            };
            let Some((mid, ops)) = redirect.get(&t) else {
                ii += 1;
                continue;
            };
            f.lowering = None;
            f.digest = None;
            let mut new_args = Vec::with_capacity(ops.len());
            let mut pre = Vec::with_capacity(ops.len());
            for op in ops {
                let (r, i) = materialise(f, *op);
                new_args.push(r);
                pre.push(i);
            }
            let pos = f.blocks[bi].pos.get(ii).copied().unwrap_or(0);
            let b: &mut Block = &mut f.blocks[bi];
            if let Inst::Call(Callee::Fn(t), a, _) = &mut b.insts[ii] {
                *t = *mid;
                a.extend(new_args);
            }
            let n = pre.len();
            b.insts.splice(ii..ii, pre);
            if b.pos.len() + n == b.insts.len() {
                b.pos.splice(ii..ii, std::iter::repeat(pos).take(n));
            }
            ii += n + 1;
        }
    }
}

/// A body with `f`'s signature that calls the merged body `mid` with `ops` appended.
fn thunk(f: &Func, mid: u32, ops: &[Op]) -> Func {
    let mut t = Func::new(f.name.clone(), f.file);
    t.used_features = f.used_features;
    t.baseline = f.baseline;
    t.full = f.full;
    t.vregs = f.params.iter().map(|p| f.vregs[p.0 as usize]).collect();
    t.params = (0..f.params.len() as u32).map(VReg).collect();
    t.rets = f.rets.clone();
    t.sret = f.sret.and_then(|s| f.params.iter().position(|p| *p == s)).map(|k| VReg(k as u32));
    if t.sret.is_some() {
        t.sret_callees.push(mid);
    }
    let b = t.block();
    let mut args = t.params.clone();
    let mut insts = Vec::new();
    for op in ops {
        let (r, i) = materialise(&mut t, *op);
        args.push(r);
        insts.push(i);
    }
    let rets: Vec<VReg> = f.rets.clone().into_iter().map(|c| t.vreg(c)).collect();
    insts.push(Inst::Call(Callee::Fn(mid), args, rets.clone()));
    let blk = &mut t.blocks[b as usize];
    blk.pos = vec![0; insts.len()];
    blk.insts = insts;
    blk.term = Term::Ret(rets);
    t
}

#[cfg(test)]
#[path = "../tests/wasm_rt/mod.rs"]
mod wasm_rt;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rir::{CArg, CConv, CSig, Cond, IOp, Mem, U64}, wasm};

    fn add(k: i64) -> Func {
        let mut f = Func::new("add".into(), 0);
        let (p, r) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts.push(Inst::IBinI(IOp::Add, U64, r, p, k));
        f.blocks[0].pos.push(0);
        f.blocks[0].term = Term::Ret(vec![r]);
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
        let x = a.params[0];
        let y = a.vreg(Cls::I);
        a.params.push(y);
        a.param_ints = vec![(x, 1, false), (y, 4, false)];
        a.noalias = vec![x, y];
        a.owned = vec![x];
        a.nonnull = vec![x, y];
        a.deref = vec![(x, 8), (y, 16)];
        let mut b = a.clone();
        b.param_ints[0] = (x, 1, true);
        b.deref[1].1 = 4;
        let mut c = a.clone();
        c.param_ints[0] = (x, 8, false);
        c.noalias.remove(0);
        c.nonnull.remove(0);
        c.deref.remove(0);
        c.owned.clear();
        let mut funcs = BTreeMap::from([(0, a), (1, b), (2, c)]);
        let stats = merge_similar(&mut funcs, &HashSet::new(), &mut 3, 0);
        assert_eq!(stats.merged, 3);
        let f = &funcs[&3];
        assert_eq!(f.param_ints, [(y, 4, false)]);
        assert_eq!(f.noalias, [y]);
        assert!(f.owned.is_empty());
        assert_eq!(f.nonnull, [y]);
        assert_eq!(f.deref, [(y, 4)]);
    }

    #[test]
    fn merge_preserves_wide_values_and_differing_constants_in_wasm() {
        let mut root = Func::new("root".into(), 0);
        let (x, y, a, b) = (root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I));
        root.params.push(y);
        root.rets = vec![Cls::I, Cls::I];
        root.block();
        root.blocks[0].insts = vec![
            Inst::Iconst(x, 123),
            Inst::Call(Callee::Fn(1), vec![x], vec![a]),
            Inst::Call(Callee::Fn(2), vec![y], vec![b]),
        ];
        root.blocks[0].pos = vec![0; 3];
        root.blocks[0].term = Term::Ret(vec![a, b]);
        let wide = 0x1_8000_0000;
        for (width, k) in [(1, 7), (8, 23)] {
            let (mut first, mut second) = (add(7), add(k));
            first.param_ints.push((VReg(0), width, false));
            second.param_ints.push((VReg(0), 8, false));
            let mut funcs = BTreeMap::from([(0, root.clone()), (1, first), (2, second)]);
            let expected = run(&funcs, &[wide]);
            assert_eq!(expected, [130, wide + k as u64]);
            let stats = merge_similar(&mut funcs, &HashSet::from([0]), &mut 3, 1);
            assert_eq!((stats.merged, stats.params), (2, usize::from(k != 7)));
            assert_eq!(run(&funcs, &[wide]), expected);
        }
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
        b.slots[0].align = 16;
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.cabi = Some(Box::new(CSig {
            conv: CConv::Darwin64, args: vec![CArg::Scalar(Mem::Int(8, false))],
            ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false,
        }));
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.sret = Some(VReg(0));
        refuses(a.clone(), b);
        a.blocks[0].insts.push(Inst::Call(Callee::Fn(7), vec![], vec![]));
        a.blocks[0].pos.push(0);
        let (normal, unwind) = (a.block(), a.block());
        a.blocks[0].term = Term::Invoke(normal, unwind);
        a.blocks[1].term = Term::Ret(vec![VReg(1)]);
        a.blocks[2].term = Term::Resume;
        let mut b = a.clone();
        b.blocks[0].term = Term::Jump(normal);
        refuses(a.clone(), b);
        let mut b = a.clone();
        b.nounwind_inputs.push((7, false));
        refuses(a, b);
    }

    #[test]
    fn merge_keeps_distinct_function_addresses() {
        let mut root = Func::new("root".into(), 0);
        let (a, b, r) = (root.vreg(Cls::I), root.vreg(Cls::I), root.vreg(Cls::I));
        root.rets.push(Cls::I);
        root.block();
        root.blocks[0].insts = vec![Inst::FnAddr(a, 1), Inst::FnAddr(b, 2), Inst::ICmp(Cond::Ne, false, r, a, b)];
        root.blocks[0].pos = vec![0; 3];
        root.blocks[0].term = Term::Ret(vec![r]);
        let mut f = add(1);
        for k in 2..6 {
            f.blocks[0].insts.push(Inst::IBinI(IOp::Mul, U64, VReg(1), VReg(1), k));
            f.blocks[0].pos.push(0);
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
                f.params = (0..8).map(|_| f.vreg(existing)).collect();
                f.rets.push(extra);
                let r = f.vreg(extra);
                f.block();
                f.blocks[0].insts.push(if extra == Cls::I { Inst::Iconst(r, k) } else { Inst::Fconst(r, k as u64, true) });
                f.blocks[0].pos.push(0);
                f.blocks[0].term = Term::Ret(vec![r]);
                f
            };
            let mut funcs = BTreeMap::from([(0, body(1)), (1, body(2))]);
            assert_eq!(merge_similar_arm64(&mut funcs, &HashSet::new(), &mut 2, 1).merged, merged);
        }
    }
}
