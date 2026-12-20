//! Loop transformations for hot code (run by O3 after the optimiser): unrolling of small
//! single-block counted loops.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use relax_base::range_domain::Congruence;
use relax_backend::analysis::{FuncAnalysis, PassMut};
use relax_backend::regalloc::{for_defs, for_uses};
use relax_backend::rir::*;
use crate::OptObjective;
// (vectorize.rs names loops by it too)
pub(crate) use relax_backend::remark::head_pos;

fn unroll_on(options: &relax_session::Options) -> bool {
    !options.no_unroll
}

/// A loop bound is a loop-invariant register or a constant.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Bound {
    Reg(VReg),
    Imm(i64),
}

fn writes_reg(inst: &Inst, v: VReg) -> bool {
    let mut writes = false;
    inst.defs(|d| writes |= d == v);
    writes
}

/// When rem = n % k, both n - rem (chunks_exact) and n on the rem == 0
/// edge are multiples of k. Neither operand may have been overwritten.
fn remainder_alignment(before: &[Inst], n: VReg, rem: VReg) -> Congruence {
    for (i, inst) in before.iter().enumerate().rev() {
        if writes_reg(inst, n) { break; }
        if !writes_reg(inst, rem) { continue; }
        let modulus = match *inst {
            Inst::IBinI(IOp::And, U64, _, x, mask) if x == n && mask >= 0 && (mask as u64 + 1).is_power_of_two() => mask as u64 + 1,
            Inst::IBinI(IOp::Rem, U64, _, x, k) if x == n && k > 0 => k as u64,
            Inst::IBin(IOp::Rem, U64, _, x, divisor) if x == n => {
                let Some(Inst::Iconst(_, k)) = before[..i].iter().rev().find(|j| writes_reg(j, divisor)) else { break };
                if *k == 0 { break; }
                *k as u64
            }
            _ => break,
        };
        return Congruence::new(modulus, 0);
    }
    Congruence::TOP
}

/// Recover low bits on this incoming edge. Follow copies in reverse
/// instruction order since registers can be overwritten.
fn entry_congruence(block: &Block, head: u32, mut v: VReg) -> Congruence {
    if let (Term::Branch(c, t, e), Some((Inst::ICmpI(cc, _, d, r, 0), before))) = (&block.term, block.insts.split_last()) {
        if c == d && *d != v && t != e && ((*cc == Cond::Eq && *t == head) || (*cc == Cond::Ne && *e == head)) {
            let aligned = remainder_alignment(before, v, *r);
            if aligned != Congruence::TOP { return aligned; }
        }
    }
    for (i, inst) in block.insts.iter().enumerate().rev() {
        if !writes_reg(inst, v) { continue; }
        match *inst {
            Inst::Mov(_, src) => v = src,
            Inst::Iconst(_, k) => return Congruence::new(0, k as u64),
            // Both a mask clearing low bits and a chunk count scaled back
            // to elements preserve these zero bits even on unsigned wrap.
            Inst::IBinI(IOp::And | IOp::Mul, _, _, _, k) =>
                return Congruence::new(1u64 << k.trailing_zeros().min(63), 0),
            Inst::IBinI(IOp::Shl, ty, _, _, k) if (0..i64::from(ty.bits.min(64))).contains(&k) =>
                return Congruence::new(1u64 << k, 0),
            Inst::IBin(IOp::Sub, U64, _, n, rem) =>
                return remainder_alignment(&block.insts[..i], n, rem),
            _ => break,
        }
    }
    Congruence::TOP
}

/// All external entries into this single-latch loop must agree that
/// (end - start) is a whole number of groups. Order is guarded separately.
pub(crate) fn whole_groups(f: &Func, head: u32, latch: u32, start: VReg, end: Bound, group: u64) -> bool {
    if head == 0 || !group.is_power_of_two() { return false; }
    let mut found = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        if bi as u32 == latch || !b.term.succs().any(|s| s == head) { continue; }
        let n = match end {
            Bound::Reg(v) => entry_congruence(b, head, v),
            Bound::Imm(k) => Congruence::new(0, k as u64),
        };
        if !n.implies(group, n.rem) || !entry_congruence(b, head, start).implies(group, n.rem) {
            return false;
        }
        found = true;
    }
    found
}

pub fn unroll_loops_with_objective(options: &relax_session::Options, f: &mut Func, objective: OptObjective) -> bool {
    objective == OptObjective::Speed && unroll_loops(options, f)
}

// The scalar remainder and the reduction vectorizer both require a
// conditional backedge to the same block, with a distinct exit.
fn loop_branch(bi: usize, term: &Term) -> Option<(VReg, bool, u32)> {
    match *term {
        Term::Branch(c, t, e) if t as usize == bi && e != t => Some((c, true, e)),
        Term::Branch(c, t, e) if e as usize == bi && t != e => Some((c, false, t)),
        _ => None,
    }
}

fn has_loop_branch(f: &Func) -> bool {
    f.blocks.iter().enumerate().skip(1).any(|(i, b)| loop_branch(i, &b.term).is_some())
}

/// A single-block loop `B: body; i += 1; c = i < n; branch c -> B, exit` (or `!=`), with nothing
/// else defining `i` or `n` in `B` and no calls, gets an unrolled copy in front of it:
///
/// ```text
/// H:  if i < n { H2 } else { B }      (entry: B runs the do-while's first iteration)
/// H2: if n - i >= K { U } else { B }  (unsigned; i < n, so no wrap)
/// U:  t_j = i + j; the body K times reading i as t_0..t_(K-1), no increments, no compares;
///     i += K; if i <= n - K { U } else { HL }
/// HL: if i < n { B } else { exit }
/// B:  the original loop, now running fewer than K iterations
/// ```
///
/// Every iteration U runs is one the original would have run: from H, `i < n` with `n - i >= K`
/// means the K - 1 compares U leaves out would all have continued. K = 4 for bodies of up to 12
/// instructions, 2 up to 32 non-trivial instructions (44 total). Returns whether anything changed.
pub fn unroll_loops(options: &relax_session::Options, f: &mut Func) -> bool {
    if !unroll_on(options) {
        return false;
    }
    if let Some(w) = &options.unroll_only {
        if !f.name.contains(w.as_str()) {
            return false;
        }
    }
    let nb0 = f.blocks.len();
    let changed = has_loop_branch(f) && unroll_single_block_loops(f, nb0);
    // Larger pairs paid for the duplicated conditional body on AArch64.
    let body_limit = if options.target.starts_with("aarch64-") { 48 } else { 28 };
    changed | unroll_conditional_loops(f, nb0, body_limit, options.target.starts_with("x86_64-"))
}

fn unroll_single_block_loops(f: &mut Func, nb0: usize) -> bool {
    let mut ndef = vec![0u32; f.vregs.len()];
    let mut nuse = vec![0u32; f.vregs.len()];
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            for_uses(i, |u| nuse[u.0 as usize] += 1);
        }
        if let Term::Branch(c, _, _) = &b.term {
            nuse[c.0 as usize] += 1;
        }
        if let Term::Ret(vs) = &b.term {
            for v in vs {
                nuse[v.0 as usize] += 1;
            }
        }
    }
    let mut changed = false;
    for bi in 1..nb0 {
        let Some((c, cont_on_true, exit)) = loop_branch(bi, &f.blocks[bi].term) else { continue };
        // entered through an unwind edge: a landing pad, leave it
        if f.blocks.iter().any(|x| matches!(x.term, Term::Invoke(_, w) if w as usize == bi)) {
            continue;
        }
        let b = &f.blocks[bi];
        let n = b.insts.len();
        if !(2..=44).contains(&n) || nuse[c.0 as usize] != 1 || b.insts.iter().any(|i| matches!(i, Inst::Call(..)))
            || (n > 32 && b.insts.iter().filter(|i| !matches!(i, Inst::Mov(..) | Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..))).count() > 32) {
            continue;
        }
        // the compare: the last instruction, on the counter
        let (cond, signed, iv, bound) = match b.insts[n - 1] {
            Inst::ICmpI(cc, s, d, i, k) if d == c => (cc, s, i, Bound::Imm(k)),
            Inst::ICmp(cc, s, d, i, m) if d == c => (cc, s, i, Bound::Reg(m)),
            _ => continue,
        };
        let test = match (cond, cont_on_true) {
            (Cond::Lt, true) | (Cond::Ge, false) => Cond::Lt,
            (Cond::Le, true) | (Cond::Gt, false) if !signed => Cond::Le,
            (Cond::Ne, true) | (Cond::Eq, false) => Cond::Ne,
            _ => continue,
        };
        // n is not defined in the loop (loop invariant); i has one def here: i = i + 1, or
        // t = i + 1; i = t
        if let Bound::Reg(m) = bound {
            if m == iv || b.insts.iter().any(|i| {
                let mut d = false;
                for_defs(i, |x| d |= x == m);
                d
            }) {
                continue;
            }
        }
        let mut idefs = Vec::new();
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(i, |x| {
                if x == iv {
                    idefs.push(k);
                }
            });
        }
        if idefs.len() != 1 {
            continue;
        }
        // the increment's instructions (skipped in the unrolled copies)
        let mut inc: Vec<usize> = vec![idefs[0]];
        let (it, step) = match b.insts[idefs[0]] {
            Inst::IBinI(IOp::Add, it, _, a, step @ 1..=16) if a == iv => (it, step),
            // Rotated lookahead test: old = next; next = old + step. Keep the copy in
            // each body since loads before it use the preceding iteration's old value.
            Inst::IBinI(IOp::Add, it, _, old, step @ 1..=16) if idefs[0] > 0
                && matches!(b.insts[idefs[0] - 1], Inst::Mov(d, s) if d == old && s == iv) => (it, step),
            Inst::Mov(_, t) => {
                match b.insts[..idefs[0]].iter().enumerate().rev().find(|(_, i)| {
                    let mut defines = false;
                    for_defs(i, |x| defines |= x == t);
                    defines
                }) {
                    Some((ti, Inst::IBinI(IOp::Add, it, _, a, step @ 1..=16))) if *a == iv && ndef[t.0 as usize] == 1 && nuse[t.0 as usize] == 1 => {
                        inc.push(ti);
                        (*it, *step)
                    }
                    _ => continue,
                }
            }
            _ => continue,
        };
        // An inequality sentinel is only guaranteed reachable at unit stride. For
        // unsigned 64-bit ordered loops the entry guard proves iv + K*step <= bound,
        // so no skipped increment can wrap. Keep the original loop for the tail.
        if (test == Cond::Ne && (step != 1 || it.bits != 64))
            || ((step != 1 || test == Cond::Le) && (it.bits != 64 || signed)) {
            continue;
        }
        // a single-def value read before its def in the block carries over from the previous
        // iteration: the renamed copies would break that, leave the loop
        {
            let mut defined: Vec<u32> = Vec::new();
            let mut carried = false;
            for i in &b.insts {
                for_uses(i, |u2| {
                    if ndef[u2.0 as usize] == 1 && u2 != iv && !defined.contains(&u2.0) && b.insts.iter().any(|j| {
                        let mut d2 = false;
                        for_defs(j, |x| d2 |= x == u2);
                        d2
                    }) {
                        carried = true;
                    }
                });
                for_defs(i, |d| defined.push(d.0));
            }
            if carried {
                continue;
            }
        }
        let k: i64 = if n <= 12 { 4 } else { 2 };
        let span = k * step;
        // After H, a positive multiple of span remains. Each group reaches
        // at most the bound, so neither the H2 guard nor HL is needed.
        let exact = test == Cond::Lt && !signed && it.bits == 64
            && whole_groups(f, bi as u32, bi as u32, iv, bound, span as u64);
        let h = f.blocks.len() as u32;
        let pos = f.blocks[bi].term_pos;
        let body: Vec<_> = b.insts[..n - 1].iter().enumerate().map(|(j, i)| (i.clone(), b.pos.get(j).copied().unwrap_or(pos))).collect();
        let bvreg = match bound {
            Bound::Reg(m) => m,
            Bound::Imm(_) => f.vreg(Cls::I),
        };
        // H: i < n (or !=): from outside, i >= n still runs the do-while's one iteration (B)
        let g1 = f.vreg(Cls::I);
        let mut hi: Vec<Inst> = Vec::new();
        if let Bound::Imm(kc) = bound {
            hi.push(Inst::Iconst(bvreg, kc));
        }
        hi.push(Inst::ICmp(test, signed, g1, iv, bvreg));
        let hb = Block { insts: hi.clone(), pos: vec![pos; hi.len()], term: Term::Branch(g1, h + 1, bi as u32), term_pos: pos, count: -1.0 };
        // H2: n - i >= K (unsigned; i < n, so no wrap)
        let (guard, limit) = if exact {
            (None, bvreg)
        } else {
            let (rem, g2, lim) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let insts = vec![Inst::IBin(IOp::Sub, U64_TY, rem, bvreg, iv), Inst::IBinI(IOp::Sub, U64_TY, lim, bvreg, span), Inst::ICmpI(Cond::Ge, false, g2, rem, span)];
            let h2 = Block { pos: vec![pos; insts.len()], insts, term: Term::Branch(g2, h + 2, bi as u32), term_pos: pos, count: -1.0 };
            (Some(h2), lim)
        };
        // U: t_j = i + j up front; copy c of the body reads i as t_(c + increments so far);
        // the increments go; i += K; loop while n - i >= K
        let tv: Vec<VReg> = (0..=k).map(|j| if j == 0 { iv } else { f.vreg(Cls::I) }).collect();
        let mut ui: Vec<Inst> = Vec::new();
        let mut up: Vec<u64> = Vec::new();
        for j in 1..=k {
            ui.push(Inst::IBinI(IOp::Add, U64_TY, tv[j as usize], iv, j * step));
            up.push(pos);
        }
        // single-def temporaries get fresh names in every copy, so single-def passes (address
        // modes) still see them as such; ones read after the loop get their original back at the end
        let mut cur: FxHashMap<u32, VReg> = FxHashMap::default();
        for copy in 0..k {
            let mut off = copy;
            let _ = copy;
            for (ii, (i, p)) in body.iter().enumerate() {
                if inc.contains(&ii) {
                    if ii == idefs[0] {
                        off += 1;
                    }
                    continue;
                }
                let mut i2 = i.clone();
                let t = tv[off as usize];
                let mut defs: Vec<VReg> = Vec::new();
                for_defs(&i2, |d| defs.push(d));
                let mut newdef: FxHashMap<u32, VReg> = FxHashMap::default();
                for d in &defs {
                    if ndef[d.0 as usize] == 1 && *d != iv {
                        let nd = f.vreg(f.vregs[d.0 as usize]);
                        newdef.insert(d.0, nd);
                    }
                }
                // a single-def vreg is never read by the instruction defining it: an occurrence of
                // one in newdef is its def; other occurrences read the current names
                i2.vregs_mut(|r| {
                    let v = r.0;
                    if v == iv.0 {
                        *r = t;
                    } else if let Some(nd) = newdef.get(&v) {
                        *r = *nd;
                    } else if let Some(m) = cur.get(&v) {
                        *r = *m;
                    }
                });
                for (v, nd) in newdef {
                    cur.insert(v, nd);
                }
                ui.push(i2);
                up.push(*p);
            }
        }
        // temporaries read after the loop: their originals take the last copy's values
        for (v, nv2) in cur.iter() {
            let used_outside = f.blocks.iter().enumerate().any(|(bj, bl)| {
                bj != bi && (bl.insts.iter().any(|i| {
                    let mut u3 = false;
                    for_uses(i, |x| u3 |= x.0 == *v);
                    u3
                }) || matches!(&bl.term, Term::Branch(cc, _, _) if cc.0 == *v) || matches!(&bl.term, Term::Ret(vs) if vs.iter().any(|x| x.0 == *v)))
            });
            if used_outside {
                ui.push(Inst::Mov(VReg(*v), *nv2));
                up.push(pos);
            }
        }
        // offsets no copy reads (i + K when the last copy reads no i after its increment) go;
        // addr_modes drops the ones it folds into displacements
        {
            let mut used = vec![false; k as usize + 1];
            for i in &ui[k as usize..] {
                for_uses(i, |u| {
                    if let Some(j) = tv.iter().position(|t| *t == u) {
                        used[j] = true;
                    }
                });
            }
            let defs: Vec<(Inst, u64)> = ui.drain(..k as usize).zip(up.drain(..k as usize)).collect();
            for (j, (i, p)) in defs.into_iter().enumerate().rev() {
                if used[j + 1] {
                    ui.insert(0, i);
                    up.insert(0, p);
                }
            }
        }
        let g4 = f.vreg(Cls::I);
        ui.push(Inst::IBinI(IOp::Add, it, iv, iv, span));
        ui.push(Inst::ICmp(if exact { Cond::Lt } else { Cond::Le }, signed, g4, iv, limit));
        up.extend([pos, pos]);
        let term = if exact { Term::Branch(g4, h + 1, exit) } else { Term::Branch(g4, h + 2, h + 3) };
        let ub = Block { insts: ui, pos: up, term, term_pos: pos, count: -1.0 };
        // outside entries into B now enter H
        for pb in 0..nb0 {
            if pb != bi {
                f.blocks[pb].term.map_succs(|s| if s as usize == bi { h } else { s });
            }
        }
        f.blocks.push(hb);
        f.blocks.extend(guard);
        f.blocks.push(ub);
        if !exact {
            // HL: the rest (< K iterations) in B, or none
            let g3 = f.vreg(Cls::I);
            let hl = vec![Inst::ICmp(test, signed, g3, iv, bvreg)];
            f.blocks.push(Block { insts: hl, pos: vec![pos], term: Term::Branch(g3, bi as u32, exit), term_pos: pos, count: -1.0 });
        }
        changed = true;
    }
    changed
}

/// Arithmetic that can run whether or not its result is wanted: no memory, no trap, no call.
fn speculable(i: &Inst) -> bool {
    use IOp::*;
    match i {
        Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Mov(..) | Inst::INeg(..) | Inst::INot(..) | Inst::FCmp(..) | Inst::ICmp(..)
        | Inst::ICmpI(..) | Inst::Sel(..) | Inst::SelCmp(..) | Inst::FUnary(FUn::Neg | FUn::Abs, ..) => true,
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => matches!(op, Add | Sub | Mul | And | Or | Xor | Shl | Shr),
        Inst::FBin(op, ..) => !matches!(op, FOp::Div),
        Inst::Conv(c, ..) => matches!(c, Conv::IntToInt(_) | Conv::IntToF(..) | Conv::F32ToF64 | Conv::F64ToF32 | Conv::FToBits(_) | Conv::BitsToF(_)),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddrRoot { Slot(u32), Param(VReg), Base(VReg) }
type AddrKey = (AddrRoot, Option<VReg>, i64);

/// A key identifies a byte address. Require its one reachable definition to dominate
/// the instructions using it, so a saved address cannot hold a previous iteration's index.
fn cond_store_addr_keys(f: &Func, reach: &[bool], ndef: &[u32], sites: &[Option<(u32, usize)>]) -> Vec<Option<AddrKey>> {
    let mut keys: Vec<Option<AddrKey>> = vec![None; ndef.len()];
    let dom = relax_backend::dom::Dom::new(f);
    let depth = relax_backend::regalloc::loop_depths(f, reach);
    let mut single: Vec<bool> = ndef.iter().map(|&n| n == 1).collect();
    for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, _)| reach[*bi]) {
        for (k, i) in b.insts.iter().enumerate() {
            for_uses(i, |u| {
                let v = u.0 as usize;
                if single[v] && sites[v].is_some_and(|at| !dom.before(at, (bi as u32, k))) { single[v] = false; }
            });
        }
    }
    let base_key = |v: VReg| (f.vregs[v.0 as usize] == Cls::I).then_some((AddrRoot::Base(v), None, 0));
    for &p in &f.params {
        if single[p.0 as usize] { keys[p.0 as usize] = base_key(p); }
    }
    for &p in &f.noalias {
        if single[p.0 as usize] { keys[p.0 as usize] = Some((AddrRoot::Param(p), None, 0)); }
    }
    for bi in relax_backend::frame::block_rpo(f) {
        if !reach[bi as usize] { continue; }
        for i in &f.blocks[bi as usize].insts {
            let (d, key) = match *i {
                Inst::SlotAddr(d, s) => (d, Some((AddrRoot::Slot(s), None, 0))),
                Inst::Call(_, _, ref rets) => {
                    for &d in rets {
                        if single[d.0 as usize] { keys[d.0 as usize] = base_key(d); }
                    }
                    continue;
                }
                Inst::Load(Mem::Int(8, _), d, ..) | Inst::Addr(d, _) | Inst::Sel(d, ..) => (d, base_key(d)),
                Inst::Mov(d, x) => (d, keys[x.0 as usize]),
                Inst::IBinI(IOp::Add, ty, d, p, k) if ty.bits == 64 =>
                    (d, keys[p.0 as usize].and_then(|(r, x, off)| off.checked_add(k).map(|offset| (r, x, offset)))),
                Inst::IBin(IOp::Add, ty, d, a, b) if ty.bits == 64 => {
                    let key = [(a, b), (b, a)].into_iter().filter_map(|(p, x)| {
                        let (r, None, off) = keys[p.0 as usize]? else { return None };
                        // Prefer a known root, then the more loop-invariant base, in either operand order.
                        let rank = match r {
                            AddrRoot::Slot(_) | AddrRoot::Param(_) => (0, 0, p.0),
                            AddrRoot::Base(_) => (1, sites[p.0 as usize].map_or(0, |(bi, _)| depth[bi as usize]), p.0),
                        };
                        single[x.0 as usize].then_some((rank, (r, Some(x), off)))
                    }).min_by_key(|&(rank, _)| rank).map(|(_, key)| key);
                    (d, key)
                }
                _ => continue,
            };
            if single[d.0 as usize] { keys[d.0 as usize] = key; }
        }
    }
    keys
}

/// A byte offset (reg << shift) + displacement, projected back through an
/// instruction. Work modulo the pointer width. Reject narrow arithmetic.
#[derive(Clone, Copy, PartialEq, Eq)]
struct IndexExpr(VReg, u8, i64);

impl IndexExpr {
    fn before(self, i: &Inst) -> Option<Self> {
        let Self(x, s, k) = self;
        match *i {
            Inst::Mov(d, a) if d == x => Some(Self(a, s, k)),
            Inst::IBinI(IOp::Add, t, d, a, n) if d == x && t.bits == 64 =>
                Some(Self(a, s, k.wrapping_add(n.wrapping_shl(s.into())))),
            Inst::IBinI(IOp::Shl, t, d, a, n) if d == x && t.bits == 64 && (0..64 - i64::from(s)).contains(&n) =>
                Some(Self(a, s + n as u8, k)),
            _ => {
                let mut same = true;
                for_defs(i, |d| same &= d != x);
                same.then_some(self)
            }
        }
    }
}

/// In a single-path loop, replace a reload with the value stored one iteration
/// earlier. Side exits (including bounds failures) stay in place. Prove the
/// first read from an existing seed store, without speculating any access.
pub fn forward_loop_store(f: &mut Func) -> bool {
    let is_pure = |i: &Inst| relax_backend::passes::is_pure(i) && !matches!(i, Inst::StorageDead(..));
    use relax_backend::regalloc::{preds_of, reachable};
    let mut preds = None;
    let mut path = Vec::new();
    let mut changed = false;
    for latch in 1..f.blocks.len() {
        let b = &f.blocks[latch];
        let Some((sk, &Inst::StoreX(mem @ Mem::Int(8, _), base, idx, shift, off, value))) =
            b.insts.iter().enumerate().rfind(|(_, i)| !is_pure(i)) else { continue };
        let Some((lk, &Inst::LoadX(_, dst, _, x, s, k))) = b.insts[..sk].iter().enumerate().rev()
            .find(|(_, i)| matches!(i, Inst::LoadX(m, _, p, ..) if *m == mem && *p == base)) else { continue };
        let (reach, edges) = preds.get_or_insert_with(|| {
            let reach = reachable(f);
            let edges = preds_of(f, &reach);
            (reach, edges)
        });
        if !reach[latch] { continue; }
        path.clear();
        let mut h = latch;
        while h != 0 {
            path.push(h);
            let [p] = edges[h].as_slice() else { break };
            h = *p as usize;
        }
        if h == 0 { continue; }
        let [a, b] = *edges[h].as_slice() else { continue };
        let mut pre = if a as usize == latch { b } else if b as usize == latch { a } else { continue } as usize;
        let unchanged = |i: &Inst| {
            let mut ok = true;
            for_defs(i, |d| ok &= d != base);
            ok
        };
        let project = |mut addr: IndexExpr, mut end: usize| {
            for &bi in &path {
                let block = &f.blocks[bi].insts;
                for i in block[..end.min(block.len())].iter().rev() {
                    addr = addr.before(i)?;
                }
                end = usize::MAX;
            }
            Some(addr)
        };
        if !path.iter().all(|&bi| f.blocks[bi].insts.iter().enumerate().all(|(j, i)|
            (bi == latch && j == sk) || (is_pure(i) && unchanged(i)))) { continue; }
        // Compare both addresses at the loop header, including any IV update
        // after the store. A different step or a truncated index cannot match.
        let Some(load) = project(IndexExpr(x, s, k.into()), lk) else { continue };
        let Some(next) = project(load, usize::MAX) else { continue };
        if project(IndexExpr(idx, shift, off.into()), sk) != Some(next) { continue; }
        // Rotation can leave a zero-trip test between the seed and header.
        // Cross only pure, single-entry guards preserving the address.
        while pre != 0 {
            let [p] = edges[pre].as_slice() else { break };
            if !f.blocks[pre].insts.iter().all(|i| is_pure(i) && unchanged(i) && load.before(i) == Some(load)) { break; }
            pre = *p as usize;
        }
        if path.contains(&pre) { continue; }
        let ins = &f.blocks[pre].insts;
        let Some((seed, &Inst::Store(m, p, initial, first))) = ins.iter().enumerate().rfind(|(_, i)| !is_pure(i)) else { continue };
        if m != mem || p != base || !ins[seed + 1..].iter().all(unchanged) { continue; }
        let mut at = load;
        let seeded = ins.iter().rev().find_map(|i| {
            if let Inst::Iconst(d, n) = *i {
                if d == at.0 { return Some(n.wrapping_shl(at.1.into()).wrapping_add(at.2) == i64::from(initial)); }
            }
            at = match at.before(i) { Some(a) => a, None => return Some(false) };
            None
        });
        if seeded != Some(true) { continue; }
        let carry = f.vreg(Cls::I);
        f.blocks[latch].insts[lk] = Inst::Mov(dst, carry);
        for (bi, pos, src) in [(pre, seed, first), (latch, sk, value)] {
            let b = &mut f.blocks[bi];
            if b.pos.len() == b.insts.len() { b.pos.insert(pos + 1, b.pos[pos]); }
            b.insts.insert(pos + 1, Inst::Mov(carry, src));
        }
        changed = true;
    }
    changed
}

fn forwarded_load(m: Mem, dst: VReg, src: VReg) -> Inst {
    match m {
        Mem::Int(w, signed) if w < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: w * 8, signed }), dst, src),
        _ => Inst::Mov(dst, src),
    }
}

/// A one-sided arm that only overwrites what its head just stored becomes selects:
///
/// ```text
/// head: ..; store [a] = x; ..; branch c -> arm, next        head: ..; y = ..; m = c ? y : x
/// arm:  y = ..; store [a] = y; jump next              =>          store [a] = m; (next's code)
/// ```
///
/// (`if p.y < 0.0 { p.y = -p.y; v.y = -v.y * 0.9 }` after both were updated: a bounce, a clamp.)
/// The arm (at most 12 instructions, 1 to 4 stores) holds arithmetic that cannot trap, stores
/// to places the head stored to, and loads of places already accessed by the head.
/// None of its values is used after it. Each head store that moves down to its
/// select passes only arithmetic and loads and stores of other bytes: the same base register at
/// other offsets, or bases the function's pointer roots keep apart (two noalias parameters, two
/// stack slots, one of each -- local_cse's rule), and its address is computed in the head (an
/// element per iteration, not one place carried round a loop). When `next` has no other way in it joins the
/// head, reading the selected values instead of loading them back: a loop that was head, arm
/// and latch is one block, which unroll_loops and the vectorisers take. If the accesses may
/// alias, keep the head stores, read the current value at each conditional store, and keep
/// all arm and latch accesses in program order.
/// RELAX_OPT=-condstore: off. Returns whether anything changed.
pub(crate) fn fold_overwriting_arm_stores(options: &relax_session::Options, f: &mut Func) -> bool {
    if relax_backend::stats::opt_off(options, "-condstore") {
        return false;
    }
    let shape = |f: &Func, head: usize| -> Option<(VReg, u32, u32, bool)> {
        let Term::Branch(c, t, e) = f.blocks[head].term else { return None };
        if t == e { return None; }
        [(t, e, true), (e, t, false)].into_iter().find_map(|(arm, next, on_true)| {
            let a = f.blocks.get(arm as usize)?;
            (arm as usize != head && next as usize != head && matches!(a.term, Term::Jump(n) if n == next)
                && (1..=12).contains(&a.insts.len())
                && (1..=4).contains(&a.insts.iter().filter(|i| matches!(i, Inst::Store(..))).count())
                && a.insts.iter().all(|i| speculable(i) || matches!(i, Inst::Load(..) | Inst::Store(..))))
            .then_some((c, arm, next, on_true))
        })
    };
    let mut changed = false;
    let mut from = 0;
    // (the tables below are built only for a function with a candidate, again after each fold)
    while let Some(first) = (from..f.blocks.len()).find(|&h| shape(f, h).is_some()) {
        let reach = relax_backend::regalloc::reachable(f);
        let preds = relax_backend::regalloc::preds_of(f, &reach);
        let nv = f.vregs.len();
        let (mut ndef_reach, mut nuse_reach) = (vec![0u32; nv], vec![0u32; nv]);
        for p in &f.params { ndef_reach[p.0 as usize] += 1; }
        let mut ndef_all = ndef_reach.clone();
        let mut sites = vec![None; nv];
        let mut tu = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            for (k, i) in b.insts.iter().enumerate() {
                for_defs(i, |d| {
                    ndef_all[d.0 as usize] += 1;
                    if reach[bi] {
                        ndef_reach[d.0 as usize] += 1;
                        sites[d.0 as usize] = Some((bi as u32, k));
                    }
                });
                if reach[bi] { for_uses(i, |u| nuse_reach[u.0 as usize] += 1); }
            }
            if !reach[bi] { continue; }
            relax_backend::regalloc::term_uses(&b.term, &mut tu);
            for v in &tu { nuse_reach[v.0 as usize] += 1; }
        }
        let (root, captured, _) = relax_backend::passes::noalias_roots(f, &ndef_all);
        let private = (!f.slots.is_empty()).then(|| crate::vectorize::private_slots(f)).flatten();
        let keys = cond_store_addr_keys(f, &reach, &ndef_reach, &sites);
        let address = |base: VReg, off: i32| {
            let (r, x, delta) = keys[base.0 as usize]?;
            Some((r, x, delta.checked_add(i64::from(off))?))
        };
        let same = |a, ao, b, bo| a == b && ao == bo || address(a, ao).is_some_and(|key| Some(key) == address(b, bo));
        let components = |base: VReg| {
            let key = keys[base.0 as usize];
            let root = key.and_then(|(r, _, _)| match r { AddrRoot::Param(p) | AddrRoot::Base(p) => Some(p), AddrRoot::Slot(_) => None });
            [Some(base), root, key.and_then(|(_, x, _)| x)].into_iter().flatten()
        };
        let no_noalias = relax_backend::passes::no_noalias(options);
        let loaded = relax_backend::passes::LOADED_ROOT;
        // [a + ao, +an) and [b + bo, +bn) share no byte
        let apart = |a: VReg, ao: i32, an: i32, b: VReg, bo: i32, bn: i32| -> bool {
            if a == b {
                return i64::from(ao) + i64::from(an) <= i64::from(bo) || i64::from(bo) + i64::from(bn) <= i64::from(ao);
            }
            if let (Some((ra, xa, da)), Some((rb, xb, db))) = (address(a, ao), address(b, bo)) {
                if (ra, xa) == (rb, xb) {
                    return da.checked_add(i64::from(an)).zip(db.checked_add(i64::from(bn)))
                        .is_some_and(|(ae, be)| ae <= db || be <= da);
                }
            }
            let (ra, rb) = (root[a.0 as usize], root[b.0 as usize]);
            let private_vs_other = |r: u64, other: VReg| r != 0 && r >> 40 == 0 && private.as_ref().is_some_and(|(der, slots)| {
                let s = (r - 1) as u32;
                slots.get(s as usize) == Some(&true) && der[other.0 as usize] != s
            });
            if private_vs_other(ra, b) || private_vs_other(rb, a) { return true; }
            let na_vs_loaded = |x: u64, y: u64| x >> 40 == 1 && y == loaded && !captured.contains(&((x & 0xffff_ffff) as u32));
            if (na_vs_loaded(ra, rb) || na_vs_loaded(rb, ra)) && !no_noalias {
                return true;
            }
            let param = |r: u64| r >> 40 == 1;
            ra != 0 && rb != 0 && ra != loaded && rb != loaded && ra != rb && !(no_noalias && (param(ra) || param(rb)))
        };
        let mut folded = false;
        for head in first..f.blocks.len() {
            let Some((cond, arm, next, on_true)) = shape(f, head) else { continue };
            if !reach[head] || preds[arm as usize] != [head as u32] { continue; }
            let (hb, ab) = (&f.blocks[head], &f.blocks[arm as usize]);
            // the head's last store to a place and what has to hold after it; `moves`: the store
            // itself goes down past the rest of the head (else only its value is read)
            let settled = |hb: &Block, m: Mem, base: VReg, off: i32, moves: bool| {
                let at = hb.insts.iter().rposition(|i| matches!(*i, Inst::Store(m2, b2, o2, _) if m2 == m && same(base, off, b2, o2)))?;
                let Inst::Store(_, head_base, head_off, val) = hb.insts[at] else { return None };
                let n = relax_backend::passes::mem_size(m);
                hb.insts[at + 1..].iter().all(|i| {
                    let mut kept = true;
                    for_defs(i, |d| kept &= d != val && !components(head_base).any(|v| d == v));
                    kept && match *i {
                        Inst::Load(m2, _, b2, o2) => !moves || apart(head_base, head_off, n, b2, o2, relax_backend::passes::mem_size(m2)),
                        Inst::Store(m2, b2, o2, _) => apart(head_base, head_off, n, b2, o2, relax_backend::passes::mem_size(m2)),
                        ref other => speculable(other),
                    }
                }).then_some((at, head_base, head_off, val))
            };
            // the arm's stores (place, head store, old value, new value) and its other code
            let mut over: Vec<(Mem, VReg, i32, usize, VReg, VReg)> = Vec::new();
            let mut moved: Vec<(Inst, u64)> = Vec::new();
            let mut ok = true;
            // Both paths require every arm definition to be private to the arm.
            for i in &ab.insts {
                for_defs(i, |d| {
                    let mut n = 0;
                    for j in &ab.insts { for_uses(j, |u| n += u32::from(u == d)); }
                    ok &= ndef_reach[d.0 as usize] == 1 && nuse_reach[d.0 as usize] == n;
                });
            }
            if !ok { continue; }
            for (k, i) in ab.insts.iter().enumerate() {
                let pos = ab.pos.get(k).copied().unwrap_or(ab.term_pos);
                match *i {
                    Inst::Store(m, base, off, new) => {
                        let n = relax_backend::passes::mem_size(m);
                        let Some((at, base, off, old)) = settled(hb, m, base, off, true) else { ok = false; break };
                        // The place moves with the head (its address is computed there: an
                        // element per iteration). One fixed place written every time round is a
                        // recurrence through memory (`phase += step; if phase >= 1.0 { phase -=
                        // 1.0 }`): the select would sit on its path where a predicted branch does
                        // not (measured on AArch64: an oscillator loop 13% slower).
                        let mut local = false;
                        for j in &hb.insts[..at] { for_defs(j, |d| local |= d == base); }
                        if !local { ok = false; break; }
                        // one store per place, the places apart from each other, values of one class
                        if over.iter().any(|&(m2, b2, o2, ..)| !apart(base, off, n, b2, o2, relax_backend::passes::mem_size(m2)))
                            || f.vregs[old.0 as usize] != f.vregs[new.0 as usize] {
                            ok = false;
                            break;
                        }
                        over.push((m, base, off, at, old, new));
                    }
                    Inst::Load(m, d, base, off) => {
                        // the value the arm stored there itself, else the head's
                        let val = match over.iter().find(|x| x.0 == m && same(x.1, x.2, base, off)) {
                            Some(x) => x.5,
                            None => {
                                let n = relax_backend::passes::mem_size(m);
                                let Some((_, _, _, val)) = settled(hb, m, base, off, false) else { ok = false; break };
                                if over.iter().any(|&(m2, b2, o2, ..)| !apart(base, off, n, b2, o2, relax_backend::passes::mem_size(m2))) {
                                    ok = false;
                                    break;
                                }
                                val
                            }
                        };
                        if f.vregs[d.0 as usize] != f.vregs[val.0 as usize] { ok = false; break; }
                        moved.push((forwarded_load(m, d, val), pos));
                    }
                    _ => moved.push((i.clone(), pos)),
                }
            }
            let in_place = !ok;
            if in_place {
                // In-place stores need a preceding write; a speculative load needs a preceding
                // access of the same type. A call or other barrier invalidates earlier witnesses.
                let mut last_def = FxHashMap::default();
                let mut start = 0;
                for (k, i) in hb.insts.iter().enumerate() {
                    for_defs(i, |d| { last_def.insert(d, k); });
                    if !(speculable(i) || matches!(i, Inst::Load(..) | Inst::Store(..))) { start = k + 1; }
                }
                let witnessed = |m, base, off, write: bool| {
                    hb.insts[start..].iter().enumerate().rev().any(|(k, i)| {
                        let (m2, b2, o2) = match *i {
                            Inst::Store(m2, b2, o2, _) => (m2, b2, o2),
                            Inst::Load(m2, _, b2, o2) if !write => (m2, b2, o2),
                            _ => return false,
                        };
                        let at = start + k;
                        m == m2 && same(base, off, b2, o2)
                            && (!write || last_def.contains_key(&b2))
                            // Include the witness: a load may itself overwrite its address.
                            && components(b2).all(|v| last_def.get(&v).is_none_or(|&def| def < at))
                    })
                };
                if !ab.insts.iter().all(|i| match *i {
                    Inst::Store(m, base, off, new) => {
                        let cls = match m { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
                        f.vregs[new.0 as usize] == cls && witnessed(m, base, off, true)
                    }
                    Inst::Load(m, _, base, off) => witnessed(m, base, off, false),
                    _ => true,
                }) { continue; }
                over.clear();
                moved.clear();
            }
            let join = next as usize != 0 && preds[next as usize].len() == 2 && preds[next as usize].iter().all(|&p| p as usize == head || p == arm);
            let term_pos = hb.term_pos;
            let had_pos = hb.pos.len() == hb.insts.len() && !hb.pos.is_empty();
            let dead = Block { insts: Vec::new(), pos: Vec::new(), term: Term::Unreachable, term_pos, count: -1.0 };
            let ab = std::mem::replace(&mut f.blocks[arm as usize], dead.clone());
            if in_place {
                for (k, i) in ab.insts.into_iter().enumerate() {
                    let pos = ab.pos.get(k).copied().unwrap_or(ab.term_pos);
                    if let Inst::Store(m, base, off, new) = i {
                        let cls = f.vregs[new.0 as usize];
                        let cur = f.vreg(cls);
                        let sel = f.vreg(cls);
                        let (t, e) = if on_true { (new, cur) } else { (cur, new) };
                        moved.extend([(Inst::Load(m, cur, base, off), pos), (Inst::Sel(sel, cond, t, e), pos), (Inst::Store(m, base, off, sel), pos)]);
                    } else {
                        moved.push((i, pos));
                    }
                }
            }
            let merged: Vec<VReg> = over.iter().map(|x| f.vreg(f.vregs[x.4.0 as usize])).collect();
            let tail = join.then(|| {
                let mut tail = std::mem::replace(&mut f.blocks[next as usize], dead);
                if tail.pos.len() != tail.insts.len() { tail.pos = vec![tail.term_pos; tail.insts.len()]; }
                if in_place { return tail; }
                let mut defined = FxHashSet::default();
                for i in &mut tail.insts {
                    if let Inst::Load(m, d, base, off) = *i {
                        let source = if let Some(k) = over.iter().position(|x| x.0 == m && same(x.1, x.2, base, off)) {
                            Some((over[k].1, merged[k]))
                        } else {
                            // A settled head store survives the arm if every selected store writes other bytes.
                            settled(&f.blocks[head], m, base, off, false).and_then(|(_, p, o, val)| {
                                over.iter().all(|&(m2, b2, o2, ..)| apart(p, o, relax_backend::passes::mem_size(m), b2, o2, relax_backend::passes::mem_size(m2)))
                                    .then_some((p, val))
                            })
                        };
                        if let Some((p, val)) = source {
                            if !defined.contains(&val) && !components(p).any(|v| defined.contains(&v))
                                && f.vregs[d.0 as usize] == f.vregs[val.0 as usize] {
                                *i = forwarded_load(m, d, val);
                            }
                        }
                    } else if !speculable(i) {
                        break;
                    }
                    for_defs(i, |d| { defined.insert(d); });
                }
                tail
            });
            let b = &mut f.blocks[head];
            if !had_pos { b.pos = vec![term_pos; b.insts.len()]; }
            let mut gone: Vec<usize> = over.iter().map(|x| x.3).collect();
            gone.sort_unstable_by(|x, y| y.cmp(x));
            for at in gone {
                b.insts.remove(at);
                b.pos.remove(at);
            }
            for (i, pos) in moved {
                b.insts.push(i);
                b.pos.push(pos);
            }
            for (&(m, base, off, _, old, new), &d) in over.iter().zip(&merged) {
                let (t, e) = if on_true { (new, old) } else { (old, new) };
                b.insts.extend([Inst::Sel(d, cond, t, e), Inst::Store(m, base, off, d)]);
                b.pos.extend([term_pos; 2]);
            }
            b.term = Term::Jump(next);
            if let Some(mut tail) = tail {
                b.insts.append(&mut tail.insts);
                b.pos.append(&mut tail.pos);
                b.term = tail.term;
                b.term_pos = tail.term_pos;
            }
            if !had_pos { f.blocks[head].pos.clear(); }
            changed = true;
            folded = true;
            from = head;
            break;
        }
        if !folded { break; }
    }
    changed
}

/// A rotated counted loop with one optional arm. Keep the arm and all its effects
/// in each copy. Only omit a latch comparison when two unit steps fit below
/// the exclusive bound. The original do-while handles short entries and the tail.
fn unroll_conditional_loops(f: &mut Func, original: usize, body_limit: usize, x64: bool) -> bool {
    // Both supported shapes require a head and latch branching to each other.
    if !(1..original).any(|head| {
        let Term::Branch(_, a, b) = f.blocks[head].term else { return false };
        a != b && [a, b].into_iter().any(|n| (n as usize) < original && n as usize != head
            && matches!(f.blocks[n as usize].term, Term::Branch(_, y, z) if y == head as u32 || z == head as u32))
    }) { return false; }
    let mut changed = false;
    let reach = relax_backend::regalloc::reachable(f);
    let preds = relax_backend::regalloc::preds_of(f, &reach);
    let mut touched = vec![false; f.blocks.len()];
    for head in 1..original {
        let Term::Branch(_, a, b) = f.blocks[head].term else { continue };
        if !reach[head] || a == b { continue; }
        let shape = [(a, b), (b, a)].into_iter().find(|&(arm, latch)| {
            arm as usize != head && latch as usize != head && (arm as usize) < original
                && (latch as usize) < original && preds[arm as usize] == [head as u32]
                && matches!(f.blocks[arm as usize].term, Term::Jump(n) if n == latch)
                && preds[latch as usize].len() == 2
                && matches!(f.blocks[latch as usize].term, Term::Branch(_, yes, no) if yes == head as u32 || no == head as u32)
        });
        let (members, latch) = if let Some((arm, latch)) = shape {
            (vec![head as u32, arm, latch], latch)
        } else {
            // A two-block body can leave through a break in the head. Preserve
            // that edge in every copy, even the first of a complete pair.
            let latch = [a, b].into_iter().find(|&n| (n as usize) < original && n as usize != head
                && preds[n as usize] == [head as u32]
                && matches!(f.blocks[n as usize].term, Term::Branch(_, y, z) if y == head as u32 || z == head as u32));
            let Some(latch) = latch else { continue };
            if a as usize == head || b as usize == head { continue; }
            (vec![head as u32, latch], latch)
        };
        let outside: Vec<_> = preds[head].iter().copied().filter(|p| *p != latch).collect();
        if members.iter().chain(&outside).any(|&b| touched[b as usize]) { continue; }
        if outside.is_empty() || outside.iter().any(|p| !matches!(f.blocks[*p as usize].term, Term::Jump(_) | Term::Branch(..))) { continue; }
        let blocks = || members.iter().map(|&b| &f.blocks[b as usize]);
        if blocks().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(..))) { continue; }
        let size = blocks().map(|b| b.insts.len()).sum::<usize>();
        if size > body_limit {
            // Forwarded fields add copies to an optional arm and its join.
            // Charge the x64 pair for the work left after copy coalescing and
            // constant rematerialisation. Keep the existing larger-body ceiling.
            if !x64 || size > 48 || blocks().flat_map(|b| &b.insts)
                .filter(|i| !matches!(i, Inst::Mov(..) | Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::ICmpI(..)))
                .count() > body_limit { continue; }
        }
        let lb = &f.blocks[latch as usize];
        let Term::Branch(c, yes, no) = lb.term else { continue };
        let exit = if yes == head as u32 { no } else { yes };
        if members.contains(&exit) { continue; }
        let expected = if yes == head as u32 { Cond::Lt } else { Cond::Ge };
        let (iv, bound) = match lb.insts.last() {
            Some(Inst::ICmpI(cc, false, d, iv, k)) if *d == c && *cc == expected && *k as u64 >= 2 => (*iv, Err(*k)),
            Some(Inst::ICmp(cc, false, d, iv, n)) if *d == c && *cc == expected => (*iv, Ok(*n)),
            _ => continue,
        };
        // The increment must execute on both paths. Nothing else, including a
        // multi-result instruction, may change either operand of the latch test.
        let mut steps = 0;
        let mut valid = true;
        for &b in &members {
            let insts = &f.blocks[b as usize].insts;
            for (k, i) in insts.iter().enumerate() {
                for_defs(i, |d| {
                    if bound == Ok(d) { valid = false; }
                    if d == iv {
                        let unit = |i: &Inst, result| matches!(i, Inst::IBinI(IOp::Add, ty, d, v, 1) if *ty == U64_TY && *d == result && *v == iv);
                        let copied = matches!(i, Inst::Mov(_, tmp) if k > 0 && unit(&insts[k - 1], *tmp));
                        if (b == latch || b == head as u32) && (unit(i, iv) || copied) {
                            steps += 1;
                        } else { valid = false; }
                    }
                });
            }
        }
        if !valid || steps != 1 { continue; }
        // The skipped compare's result can be live on a later iteration or at
        // exit. Define it to its proven value on the first back edge and compute
        // the original compare at the dedicated tail test.
        let pos = lb.term_pos;
        let entry = f.blocks.len() as u32;
        let first = entry + 1;
        let second = first + members.len() as u32;
        let tail = second + members.len() as u32;
        let (limit, enough) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let mut init = Vec::new();
        match bound {
            Err(k) => init.push(Inst::Iconst(limit, k.wrapping_sub(1))),
            Ok(n) => {
                let (sub, nonzero) = (f.vreg(Cls::I), f.vreg(Cls::I));
                init.push(Inst::IBinI(IOp::Sub, U64_TY, sub, n, 1));
                init.push(Inst::ICmpI(Cond::Ne, false, nonzero, n, 0));
                init.push(Inst::Sel(limit, nonzero, sub, n));
            }
        }
        init.push(Inst::ICmp(Cond::Lt, false, enough, iv, limit));
        let cmp = f.blocks[latch as usize].insts.last().unwrap().clone();
        f.blocks.push(Block { pos: vec![pos; init.len()], insts: init, term: Term::Branch(enough, first, head as u32), term_pos: pos, count: -1.0 });
        for start in [first, second] {
            for &b in &members {
                let mut copy = f.blocks[b as usize].clone();
                if b == latch {
                    let last = copy.insts.last_mut().unwrap();
                    *last = Inst::Iconst(c, i64::from(yes == head as u32));
                    copy.term = if start == first { Term::Jump(second) } else {
                        copy.insts.push(Inst::ICmp(Cond::Lt, false, enough, iv, limit));
                        copy.pos.push(pos);
                        Term::Branch(enough, first, tail)
                    };
                } else {
                    copy.term.map_succs(|s| members.iter().position(|&b| b == s).map_or(s, |k| start + k as u32));
                }
                f.blocks.push(copy);
            }
        }
        f.blocks.push(Block { insts: vec![cmp], pos: vec![pos], term: Term::Branch(c, yes, no), term_pos: pos, count: -1.0 });
        for &b in members.iter().chain(&outside) { touched[b as usize] = true; }
        for p in outside { f.blocks[p as usize].term.map_succs(|s| if s == head as u32 { entry } else { s }); }
        changed = true;
    }
    changed
}

pub(crate) const U64_TY: IntTy = IntTy { bits: 64, signed: false };

fn vectorize_on(options: &relax_session::Options) -> bool {
    !options.no_vectorize && options.target != "x86_64-unknown-none"
}

/// Size builds can still fold straight-line expressions without introducing
/// a vector loop, runtime checks, or a scalar remainder.
pub fn vectorize_reductions_with_objective(options: &relax_session::Options, f: &mut Func, objective: OptObjective) -> bool {
    if objective == OptObjective::Speed {
        return vectorize_reductions(options, f);
    }
    crate::vectorize::compact_expressions(options, f, vectorize_on(options))
}

/// Integer sum reductions over a contiguous array, vectorised: a single-block counted loop
/// `x = load u32/u64 [base + i * size]; acc = acc + x (or + x * k, k invariant); i += 1; i < n`
/// with nothing else in it gets, in front of it (as unroll_loops):
///
/// ```text
/// H:  if i < n { H2 } else { B }
/// H2: v0 = v1 = 0; if n - i >= K { V } else { B }
/// V:  p = base + i * size; v0 += widen-pairs(load p) + widen-pairs(load p + 32);
///     v1 += widen-pairs(load p + 16) + widen-pairs(load p + 48); i += K; if i <= n - K { V } else { VE }
/// VE: acc += sum-across(v0 + v1) (* k); if i < n { B } else { exit }
/// B:  the original loop for the rest
/// ```
///
/// Exact: the sums are wrapping 64-bit adds, which reassociate, and k * sum(x) = sum(k * x) in
/// wrapping arithmetic. K = 16 (u32) or 8 (u64) elements per round. Returns whether anything changed.
pub fn vectorize_reductions(options: &relax_session::Options, f: &mut Func) -> bool {
    vectorize_reductions_with_analysis(options, f, &mut FuncAnalysis::new())
}

pub fn vectorize_reductions_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let fast = crate::opt::simd_fast(f);
    // first: a loop whose only branch this folds is one block for everything below and for unroll_loops
    let mut changed = fold_overwriting_arm_stores(options, f);
    changed |= fast && crate::opt::fast_float_folds(f);
    if fast { changed |= crate::opt::fast_minmax_selects(f); }
    a.apply_if(changed, PassMut::Cfg);
    if vectorize_on(options) {
        changed |= crate::vectorize::vectorize_stream_maps_with_analysis(options, f, a);
        changed |= crate::vectorize::vectorize_lane_accumulators_with_analysis(options, f, a);
    }
    if fast { changed |= a.apply_if(crate::opt::contract_fast_products(options, f), PassMut::InstsOnly); }
    if !vectorize_on(options) || !has_loop_branch(f) { return changed; }
    let nb0 = f.blocks.len();
    let mut ndef = vec![0u32; f.vregs.len()];
    let mut nuse = vec![0u32; f.vregs.len()];
    // uses in blocks nothing reaches (a bounds check's panic call once the check folded) count
    // for nothing
    let reach = a.reachable(f);
    for (bk, b) in f.blocks.iter().enumerate() {
        if !reach[bk] {
            continue;
        }
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            for_uses(i, |u| nuse[u.0 as usize] += 1);
        }
        match &b.term {
            Term::Branch(c, _, _) => nuse[c.0 as usize] += 1,
            Term::Ret(vs) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    for bi in 1..nb0 {
        let Some((c, cont_on_true, exit)) = loop_branch(bi, &f.blocks[bi].term) else { continue };
        relax_backend::remark::loop_try("reduction", head_pos(f, bi));
        if f.blocks.iter().any(|x| matches!(x.term, Term::Invoke(_, w) if w as usize == bi)) {
            continue;
        }
        let b = &f.blocks[bi];
        let n = b.insts.len();
        if n < 4 || n > 16 || nuse[c.0 as usize] != 1 {
            continue;
        }
        let (cond, signed, iv, bound) = match b.insts[n - 1] {
            Inst::ICmpI(cc, s, d, i, k) if d == c => (cc, s, i, Err(k)),
            Inst::ICmp(cc, s, d, i, m) if d == c => (cc, s, i, Ok(m)),
            _ => continue,
        };
        let lt = match (cond, cont_on_true) {
            (Cond::Lt, true) | (Cond::Ge, false) => true,
            (Cond::Ne, true) | (Cond::Eq, false) => false,
            _ => continue,
        };
        relax_backend::remark::loop_stage(1);
        let defined_in = |v: VReg| b.insts.iter().any(|i| {
            let mut d = false;
            for_defs(i, |x| d |= x == v);
            d
        });
        if let Ok(m) = bound {
            if m == iv || defined_in(m) {
                continue;
            }
        }
        // the increment (i = i + 1, or t = i + 1; i = t)
        let idefs: Vec<usize> = (0..n).filter(|k| {
            let mut d = false;
            for_defs(&b.insts[*k], |x| d |= x == iv);
            d
        }).collect();
        if idefs.len() != 1 {
            continue;
        }
        let iv_at = idefs[0];
        // the counter carried in two registers (a rotated iterator loop whose copy survived:
        // `t = w + 1; i = t; ..; w = i`): `w` is refreshed from the counter once, after the step,
        // and every way into the loop leaves w == i, so each round starts with w == i and w's reads
        // before its refresh are the counter's value before the step. Its refresh's index.
        let loop_copy = |w: VReg| -> Option<usize> {
            if w == iv || f.vregs[w.0 as usize] != Cls::I {
                return None;
            }
            let wdefs: Vec<usize> = (0..n).filter(|k| {
                let mut d = false;
                for_defs(&b.insts[*k], |x| d |= x == w);
                d
            }).collect();
            let at = match wdefs[..] {
                [at] if at > iv_at && matches!(b.insts[at], Inst::Mov(d2, s2) if d2 == w && s2 == iv) => at,
                _ => return None,
            };
            // on entry: each other predecessor's last write of w or i is `w = i`
            // Blocks appended for an earlier reduction can feed this loop.
            let entry_ok = f.blocks.iter().enumerate().filter(|(pb, p)| *pb != bi && reach.get(*pb) != Some(&false) && p.term.succs().any(|s2| s2 as usize == bi)).all(|(_, p)| {
                p.insts.iter().rev().find(|i| {
                    let mut d = false;
                    for_defs(i, |x| d |= x == w || x == iv);
                    d
                }).is_some_and(|i| matches!(*i, Inst::Mov(d2, s2) if d2 == w && s2 == iv))
            });
            entry_ok.then_some(at)
        };
        let mut used: Vec<bool> = vec![false; n];
        used[n - 1] = true;
        used[iv_at] = true;
        let mut inc_at = iv_at;
        let mut copy: Option<(VReg, usize)> = None;
        let it = match b.insts[iv_at] {
            Inst::IBinI(IOp::Add, it, d, a, 1) if d == iv && a == iv => it,
            Inst::Mov(d, t) if d == iv => match b.insts[..iv_at].iter().enumerate().rev().find(|(_, i)| {
                let mut d2 = false;
                for_defs(i, |x| d2 |= x == t);
                d2
            }) {
                Some((ti, &Inst::IBinI(IOp::Add, it, _, a, 1))) if ndef[t.0 as usize] == 1 && nuse[t.0 as usize] == 1 => {
                    if a != iv {
                        match loop_copy(a) {
                            Some(at) => {
                                used[at] = true;
                                copy = Some((a, at));
                            }
                            None => continue,
                        }
                    }
                    used[ti] = true;
                    inc_at = ti;
                    it
                }
                _ => continue,
            },
            _ => continue,
        };
        if !lt && it.bits != 64 {
            continue;
        }
        // the load: [base + i * size] (Shl/Mul + Add temporaries, or LoadX)
        let def_at = |v: VReg| (0..n).find(|k| {
            let mut d = false;
            for_defs(&b.insts[*k], |x| d |= x == v);
            d
        });
        // the counter's value before the step, read at `at`: the counter itself before its
        // definition, or the loop-carried copy before its refresh (`Some(None)`), or a copy of it
        // taken before the step (`j = i; i = i + 1; load [j]`, an iterator's next inlined: the
        // Mov to mark used)
        let counter_copy = |ix: VReg, at: usize| -> Option<Option<usize>> {
            if ix == iv {
                return (at < iv_at).then_some(None);
            }
            if let Some((w, refresh)) = copy {
                if ix == w {
                    return (at < refresh).then_some(None);
                }
            }
            if ndef[ix.0 as usize] != 1 || nuse[ix.0 as usize] != 1 {
                return None;
            }
            match def_at(ix) {
                Some(mk) if mk < inc_at && matches!(b.insts[mk], Inst::Mov(d2, s2) if d2 == ix && s2 == iv) => Some(Some(mk)),
                _ => None,
            }
        };
        let mut load: Option<(usize, VReg, VReg, u8)> = None; // (index, x, base, size bytes)
        for (k, i) in b.insts.iter().enumerate() {
            match *i {
                Inst::LoadX(Mem::Int(sz @ (4 | 8), sg), x, base, ix, sh, 0) if (1u32 << sh) == sz as u32 && !(sz == 4 && sg) && !defined_in(base) => {
                    let Some(read) = counter_copy(ix, k) else { continue };
                    if load.is_some() {
                        load = None;
                        break;
                    }
                    if let Some(mk) = read {
                        used[mk] = true;
                    }
                    load = Some((k, x, base, sz));
                    used[k] = true;
                }
                Inst::Load(Mem::Int(sz @ (4 | 8), sg), x, p, 0) if !(sz == 4 && sg) => {
                    if load.is_some() {
                        load = None;
                        break;
                    }
                    let sh = if sz == 4 { 2 } else { 3 };
                    // p = base + s, s = i << sh (or i * size), both single-def temporaries used once
                    let pk = match def_at(p) {
                        Some(pk) if ndef[p.0 as usize] == 1 && nuse[p.0 as usize] == 1 => pk,
                        _ => continue,
                    };
                    let (base, s) = match b.insts[pk] {
                        Inst::IBin(IOp::Add, it2, _, a2, b2) if it2.bits == 64 => {
                            if !defined_in(a2) {
                                (a2, b2)
                            } else if !defined_in(b2) {
                                (b2, a2)
                            } else {
                                continue;
                            }
                        }
                        _ => continue,
                    };
                    let sk = match def_at(s) {
                        Some(sk) if ndef[s.0 as usize] == 1 && nuse[s.0 as usize] == 1 => sk,
                        _ => continue,
                    };
                    let idx = match b.insts[sk] {
                        Inst::IBinI(IOp::Shl, it2, _, a2, k2) if k2 == sh && it2.bits == 64 => counter_copy(a2, sk),
                        Inst::IBinI(IOp::Mul, it2, _, a2, k2) if k2 == sz as i64 && it2.bits == 64 => counter_copy(a2, sk),
                        _ => None,
                    };
                    let Some(idx) = idx else { continue };
                    if let Some(mk) = idx {
                        used[mk] = true;
                    }
                    load = Some((k, x, base, sz));
                    used[k] = true;
                    used[pk] = true;
                    used[sk] = true;
                }
                _ => {}
            }
        }
        let (lk, x, base, sz) = match load {
            Some(l) => l,
            None => continue,
        };
        if nuse[x.0 as usize] != 1 || ndef[x.0 as usize] != 1 {
            continue;
        }
        // y = x or x * k (k invariant, the product used once)
        let mut y = x;
        let mut kmul: Option<VReg> = None;
        for (k, i) in b.insts.iter().enumerate() {
            if let Inst::IBin(IOp::Mul, it2, d, a2, b2) = *i {
                if it2.bits == 64 && (a2 == x || b2 == x) {
                    let other = if a2 == x { b2 } else { a2 };
                    if other == x || defined_in(other) || nuse[d.0 as usize] != 1 || ndef[d.0 as usize] != 1 {
                        continue;
                    }
                    y = d;
                    kmul = Some(other);
                    used[k] = true;
                }
            }
        }
        // acc = acc + y (the add's result is acc itself, or a temporary copied into it)
        let mut acc: Option<VReg> = None;
        for (k, i) in b.insts.iter().enumerate() {
            if let Inst::IBin(IOp::Add, it2, d, a2, b2) = *i {
                if it2.bits == 64 && (a2 == y || b2 == y) && a2 != b2 {
                    let a = if a2 == y { b2 } else { a2 };
                    if d == a {
                        acc = Some(a);
                        used[k] = true;
                    } else if ndef[d.0 as usize] == 1 && nuse[d.0 as usize] == 1 {
                        // the Mov(a, d) after it
                        if let Some(mk) = (k + 1..n).find(|m| matches!(b.insts[*m], Inst::Mov(dd, ss) if dd == a && ss == d)) {
                            acc = Some(a);
                            used[k] = true;
                            used[mk] = true;
                        }
                    }
                }
            }
        }
        let acc = match acc {
            Some(a) => a,
            None => continue,
        };
        // acc has no other def in the loop; nothing else in the loop
        let acc_defs = b.insts.iter().filter(|i| {
            let mut d = false;
            for_defs(i, |v| d |= v == acc);
            d
        }).count();
        if acc_defs != 1 || acc == iv || used.iter().any(|u| !*u) || f.vregs[acc.0 as usize] != Cls::I {
            continue;
        }
        let _ = lk;
        // ---- build
        let lanes: i64 = if sz == 4 { 4 } else { 2 };
        // four vectors per round (two accumulators)
        let kk = 4 * lanes;
        let sh: i64 = if sz == 4 { 2 } else { 3 };
        let h = f.blocks.len() as u32;
        let pos = f.blocks[bi].term_pos;
        let bvreg = match bound {
            Ok(m) => m,
            Err(_) => f.vreg(Cls::I),
        };
        // H
        let g1 = f.vreg(Cls::I);
        let mut hi: Vec<Inst> = Vec::new();
        if let Err(kc) = bound {
            hi.push(Inst::Iconst(bvreg, kc));
        }
        hi.push(Inst::ICmp(if lt { Cond::Lt } else { Cond::Ne }, signed, g1, iv, bvreg));
        let hb = Block { insts: hi.clone(), pos: vec![pos; hi.len()], term: Term::Branch(g1, h + 1, bi as u32), term_pos: pos, count: -1.0 };
        // H2
        let (rem, g2, va, vb, lim) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128), f.vreg(Cls::V128), f.vreg(Cls::I));
        // lim = n - K: the vector loop runs while i <= lim (n - i >= K here, so no wrap)
        let h2i = vec![Inst::VConst(va, 0), Inst::VConst(vb, 0), Inst::IBin(IOp::Sub, U64_TY, rem, bvreg, iv), Inst::IBinI(IOp::Sub, U64_TY, lim, bvreg, kk), Inst::ICmpI(Cond::Ge, false, g2, rem, kk)];
        let h2 = Block { insts: h2i.clone(), pos: vec![pos; h2i.len()], term: Term::Branch(g2, h + 2, bi as u32), term_pos: pos, count: -1.0 };
        // V
        let (s1, p, g3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let mut vi = vec![Inst::IBinI(IOp::Shl, U64_TY, s1, iv, sh), Inst::IBin(IOp::Add, U64_TY, p, base, s1)];
        for j in 0..4 {
            let l = f.vreg(Cls::V128);
            vi.push(Inst::VLoad(l, p, 16 * j));
            let acc = if j % 2 == 0 { va } else { vb };
            if sz == 4 {
                let w = f.vreg(Cls::V128);
                vi.push(Inst::VX(VX::PairAddLongU(VW::S), w, l, l));
                vi.push(Inst::VX(VX::Add(VW::D), acc, acc, w));
            } else {
                vi.push(Inst::VX(VX::Add(VW::D), acc, acc, l));
            }
        }
        vi.push(Inst::IBinI(IOp::Add, it, iv, iv, kk));
        // the loop's own signedness (n - i >= K here: n - K does not overflow either way)
        vi.push(Inst::ICmp(Cond::Le, signed, g3, iv, lim));
        let vb_ = Block { insts: vi.clone(), pos: vec![pos; vi.len()], term: Term::Branch(g3, h + 2, h + 3), term_pos: pos, count: -1.0 };
        // VE
        let (vs, s, g4) = (f.vreg(Cls::V128), f.vreg(Cls::I), f.vreg(Cls::I));
        let mut ve = vec![Inst::VX(VX::Add(VW::D), vs, va, vb), Inst::VX(VX::AddAcross(VW::D), s, vs, vs)];
        let s_fin = if let Some(k) = kmul {
            let m = f.vreg(Cls::I);
            ve.push(Inst::IBin(IOp::Mul, U64_TY, m, s, k));
            m
        } else {
            s
        };
        ve.push(Inst::IBin(IOp::Add, U64_TY, acc, acc, s_fin));
        // the loop-carried copy follows the counter (the scalar rest reads it, and so may the exit)
        if let Some((w, _)) = copy {
            ve.push(Inst::Mov(w, iv));
        }
        ve.push(Inst::ICmp(if lt { Cond::Lt } else { Cond::Ne }, signed, g4, iv, bvreg));
        let veb = Block { insts: ve.clone(), pos: vec![pos; ve.len()], term: Term::Branch(g4, bi as u32, exit), term_pos: pos, count: -1.0 };
        for pb in 0..nb0 {
            if pb != bi {
                f.blocks[pb].term.map_succs(|s2| if s2 as usize == bi { h } else { s2 });
            }
        }
        f.blocks.push(hb);
        f.blocks.push(h2);
        f.blocks.push(vb_);
        f.blocks.push(veb);
        f.used_features |= IrFeature::SlpVectorize.bit();
        relax_backend::remark::loop_done();
        changed = true;
    }
    a.apply_if(f.blocks.len() != nb0, PassMut::Cfg);
    changed
}

/// Chains of constant steps flattened: in a block, `t1 = x + a; t2 = t1 + b` (single-definition
/// temporaries, 64-bit) becomes `t2 = x + (a + b)` while `x` is not redefined in between, so the
/// steps of an unrolled copy (`s += 8` repeated, each address read from the one before) all hang off
/// the first value and address modes fold their offsets as displacements instead of every copy
/// waiting for the previous one's add. Returns whether anything changed.
pub fn flatten_step_chains(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut changed = false;
    // (temporary, root, offset from the root) for the block being read
    let mut known: Vec<(VReg, VReg, i64)> = Vec::new();
    for b in f.blocks.iter_mut() {
        known.clear();
        for i in b.insts.iter_mut() {
            if let Inst::IBinI(op @ (IOp::Add | IOp::Sub), it, d, x, k) = *i {
                if it.bits == 64 && ndef[d.0 as usize] == 1 && d != x {
                    let k = if op == IOp::Add { Some(k) } else { k.checked_neg() };
                    if let Some(k) = k {
                        let (root, base) = match known.iter().find(|e| e.0 == x) {
                            Some(e) => (e.1, e.2),
                            None => (x, 0),
                        };
                        if let Some(off) = base.checked_add(k) {
                            if off != k && off.abs() < 1 << 30 && root != d {
                                *i = if off >= 0 { Inst::IBinI(IOp::Add, it, d, root, off) } else { Inst::IBinI(IOp::Sub, it, d, root, -off) };
                                changed = true;
                            }
                            if off.abs() < 1 << 30 && root != d {
                                // d changes now; every entry resting on d is stale
                                known.retain(|e| e.0 != d && e.1 != d);
                                known.push((d, root, off));
                                continue;
                            }
                        }
                    }
                }
            }
            // anything else that defines a vreg ends the entries resting on it
            let mut ds: Vec<VReg> = Vec::new();
            for_defs(i, |d| ds.push(d));
            for d in ds {
                known.retain(|e| e.0 != d && e.1 != d);
            }
        }
    }
    changed
}

// Kept as the entry point used by the loop pipeline and its callers.
pub use crate::vectorize::{vectorize_lane_accumulators, vectorize_lane_accumulators_with_objective};

/// Four consecutive f32 stores to the lanes of one 16 bytes, `[p + o + 4j] = v_j` (j = 0..3, no
/// other instruction between them), become one vector store of the four values (splat v0, insert
/// v1..v3): core::arch `_mm_setr_ps` and lane setters write a vector a lane at a time, and the
/// 16-byte load that reads it back cannot forward from four 4-byte stores (a store-forwarding
/// stall per vector; LLVM's DAG combiner merges such stores the same way). Returns whether
/// anything changed.
pub fn merge_lane_stores(options: &relax_session::Options, f: &mut Func) -> bool {
    if !merge_stores_on(options) {
        return false;
    }
    let mut changed = false;
    // use / def counts: a lane value loaded right before the stores, used only there, is loaded
    // next to its insert instead (x64 folds the load into vinsertps)
    let nv = f.vregs.len();
    let mut nuse = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    for b in &f.blocks {
        for i in &b.insts {
            for_uses(i, |u| nuse[u.0 as usize] += 1);
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
        let mut tu = Vec::new();
        relax_backend::regalloc::term_uses(&b.term, &mut tu);
        tu.iter().for_each(|v| nuse[v.0 as usize] += 1);
    }
    for bi in 0..f.blocks.len() {
        if f.blocks[bi].insts.iter().filter(|i| matches!(i, Inst::Store(Mem::F32, ..))).count() < 4 {
            continue;
        }
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let old_pos = std::mem::take(&mut f.blocks[bi].pos);
        let mut out = Vec::with_capacity(old.len());
        let mut pos = Vec::with_capacity(old.len());
        let mut k = 0;
        while k < old.len() {
            let lanes = (k + 4 <= old.len()).then(|| {
                let Inst::Store(Mem::F32, base, o, _) = old[k] else { return None };
                let mut vs = [VReg(0); 4];
                for j in 0..4 {
                    match old[k + j] {
                        Inst::Store(Mem::F32, b2, o2, v) if b2 == base && o2 as i64 == o as i64 + 4 * j as i64 => vs[j] = v,
                        _ => return None,
                    }
                }
                Some((base, o, vs))
            }).flatten();
            let p = old_pos.get(k).copied().unwrap_or(0);
            // only when it saves instructions (LLVM SLP's build-vector cost): 4 stores (+ the m
            // single-use lane loads right before) against splat + inserts + 1 store, the m loads
            // folded into their inserts and lanes equal to lane 0 needing none. Lanes computed in
            // registers gain nothing and cost twice: the store waits for the whole insert chain,
            // and scalar reloads of its lanes forward from a 128-bit store slowly (sdfer esdt1d
            // pushes a CriticalMinimum whose four f32 the next iteration rereads as scalars:
            // sdf_glyphs 1.27x slower on x64 at equal instruction counts)
            let lanes = lanes.filter(|(base, _, vs)| {
                let mut back = out.len();
                while back > 0 && matches!(out[back - 1], Inst::Load(..)) {
                    back -= 1;
                }
                let folded = (1..4)
                    .filter(|&j| {
                        vs[j] == vs[0]
                            || (vs[1..j].iter().all(|v| *v != vs[j])
                                && out[back..].iter().any(|i| matches!(i, Inst::Load(Mem::F32, d, ..) if *d == vs[j] && nuse[d.0 as usize] == 1 && ndef[d.0 as usize] == 1 && base != d)))
                    })
                    .count();
                folded >= 2
            });
            if let Some((base, o, vs)) = lanes {
                // the loads of v1..v3 among the instructions right before (only loads there):
                // each goes next to its insert
                let mut moved: [Option<(Inst, u64)>; 4] = [None, None, None, None];
                let mut back = out.len();
                while back > 0 && matches!(out[back - 1], Inst::Load(..)) {
                    back -= 1;
                }
                let mut keep = Vec::new();
                for (q, i) in out.drain(back..).enumerate() {
                    let pq = pos[back + q];
                    match i {
                        Inst::Load(Mem::F32, d, ..) if vs[1..].contains(&d) && nuse[d.0 as usize] == 1 && ndef[d.0 as usize] == 1 && base != d => {
                            let j = vs.iter().position(|v| *v == d).unwrap();
                            moved[j] = Some((i, pq));
                        }
                        i => keep.push((i, pq)),
                    }
                }
                pos.truncate(back);
                for (i, pq) in keep {
                    out.push(i);
                    pos.push(pq);
                }
                let mut t = f.vreg(Cls::V128);
                out.push(Inst::VSplat(t, vs[0]));
                pos.push(p);
                for j in 1..4 {
                    if let Some((l, pq)) = moved[j].take() {
                        out.push(l);
                        pos.push(pq);
                    }
                    // the splat already holds lane 0's value in every lane (a zeroed vector)
                    if vs[j] == vs[0] {
                        continue;
                    }
                    let t2 = f.vreg(Cls::V128);
                    out.push(Inst::VInsert(t2, t, j as u8, vs[j]));
                    pos.push(p);
                    t = t2;
                }
                f.used_features |= IrFeature::SlpVectorize.bit();
                out.push(Inst::VStore(base, o, t));
                pos.push(p);
                changed = true;
                k += 4;
                continue;
            }
            out.push(old[k].clone());
            pos.push(p);
            k += 1;
        }
        f.blocks[bi].insts = out;
        f.blocks[bi].pos = pos;
    }
    changed
}

fn merge_stores_on(options: &relax_session::Options) -> bool {
    !options.no_store_merge
}

fn merge_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_MERGE_TRACE").is_ok())
}

/// Consecutive narrow stores of one value's bytes become one wide store: in a block, byte stores
/// `[p + off + j] = x >> 8j` (j = 0.., the shift optionally under a truncating Conv), with no other
/// memory access between them, become `[p + off] = x` as 8, 4 or 2 bytes (little-endian: byte j
/// of the wide store is bits 8j.. of x). Frontends split `[u8; N]` copies and byte-wise writes
/// this way (inflate's match copy: 8 byte stores of one u64 load, whose byte temporaries also
/// spilled). Byte stores of constants (an unrolled `[0u8; 8]` fill) become 8-, 4- and 2-byte
/// stores of the combined constant (LLVM: memset formation / MergeConsecutiveStores): a slot
/// filled byte-wise and read as a word is then one cell for sroa. Shifts and truncations left
/// without uses go. Returns whether anything changed.
pub fn merge_stores(options: &relax_session::Options, f: &mut Func) -> bool {
    if !merge_stores_on(options) {
        return false;
    }
    let nv = f.vregs.len();
    let mut nuse = vec![0u32; nv];
    let mut ndef = vec![0u32; nv];
    for b in &f.blocks {
        for i in &b.insts {
            for_uses(i, |u| nuse[u.0 as usize] += 1);
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
        match &b.term {
            Term::Branch(c, _, _) => nuse[c.0 as usize] += 1,
            Term::Ret(vs) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    // single-definition integer constants (stored bytes of a fill)
    let mut kconst: Vec<Option<i64>> = vec![None; nv];
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::Iconst(d, k) = *i {
                if ndef[d.0 as usize] == 1 {
                    kconst[d.0 as usize] = Some(k);
                }
            }
        }
    }
    // merged constants: one definition each, at the top of the entry block
    let mut consts: FxHashMap<i64, VReg> = FxHashMap::default();
    let mut new_consts: Vec<(VReg, i64)> = Vec::new();
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let n = f.blocks[bi].insts.len();
        if n < 2 || !f.blocks[bi].insts.iter().any(|i| matches!(i, Inst::Store(Mem::Int(1, _), ..)) || matches!(*i, Inst::Store(Mem::Int(2 | 4, _), _, _, v) if kconst[v.0 as usize].is_some())) {
            continue;
        }
        // single-def values defined in this block: index of their def
        let mut def_at: FxHashMap<u32, usize> = FxHashMap::default();
        for (k, i) in f.blocks[bi].insts.iter().enumerate() {
            for_defs(i, |d| {
                if ndef[d.0 as usize] == 1 {
                    def_at.insert(d.0, k);
                }
            });
        }
        let insts = &f.blocks[bi].insts;
        // (x, shift) a stored byte value comes from
        let source = |v: VReg| -> (VReg, i64) {
            let mut v = v;
            let mut sh = 0i64;
            for _ in 0..2 {
                match def_at.get(&v.0).map(|k| &insts[*k]) {
                    Some(Inst::Conv(Conv::IntToInt(it), _, w)) if it.bits == 8 && !it.signed => v = *w,
                    Some(Inst::IBinI(IOp::Shr, it, _, w, s)) if it.bits == 64 && sh == 0 && (0..64).contains(s) => {
                        v = *w;
                        sh = *s;
                    }
                    _ => break,
                }
            }
            (v, sh)
        };
        // groups: (store indices, base, start offset, x)
        let mut groups: Vec<(Vec<usize>, VReg, i32, VReg)> = Vec::new();
        let mut cur: Option<(Vec<usize>, VReg, i32, VReg)> = None;
        // runs of constant byte stores: (store indices, base, start offset, bytes)
        let mut cgroups: Vec<(Vec<usize>, VReg, i32, Vec<u8>)> = Vec::new();
        let mut ccur: Option<(Vec<usize>, VReg, i32, Vec<u8>)> = None;
        for (k, i) in insts.iter().enumerate() {
            let touches = matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VGather(..) | Inst::VTbl(..)) || crate::opt::is_mem_effect_pub(i);
            // 2- and 4-byte stores of constants join a run of constant stores too (two zeroed
            // u32 fields are one 8-byte store of 0: LLVM MergeConsecutiveStores)
            if let Inst::Store(Mem::Int(w @ (2 | 4), _), p, off, v) = *i {
                if let Some(c) = kconst[v.0 as usize].filter(|_| !relax_backend::stats::opt_off(options, "-cstores")) {
                    if let Some(g) = cur.take() {
                        groups.push(g);
                    }
                    let cont = matches!(&ccur, Some((ks, bp, st, _)) if *bp == p && off == st + ks.len() as i32);
                    if !cont {
                        if let Some(g) = ccur.take() {
                            cgroups.push(g);
                        }
                        ccur = Some((Vec::new(), p, off, Vec::new()));
                    }
                    let g = ccur.as_mut().unwrap();
                    for b in 0..w as usize {
                        g.0.push(k);
                        g.3.push((c as u64 >> (8 * b)) as u8);
                    }
                    continue;
                }
            }
            if let Inst::Store(Mem::Int(1, _), p, off, v) = *i {
                if let Some(c) = kconst[v.0 as usize].filter(|_| !relax_backend::stats::opt_off(options, "-cstores")) {
                    if let Some(g) = cur.take() {
                        groups.push(g);
                    }
                    let cont = matches!(&ccur, Some((ks, bp, st, _)) if *bp == p && off == st + ks.len() as i32);
                    if cont {
                        let g = ccur.as_mut().unwrap();
                        g.0.push(k);
                        g.3.push(c as u8);
                    } else {
                        if let Some(g) = ccur.take() {
                            cgroups.push(g);
                        }
                        ccur = Some((vec![k], p, off, vec![c as u8]));
                    }
                    continue;
                }
                if let Some(g) = ccur.take() {
                    cgroups.push(g);
                }
                let (x, sh) = source(v);
                let cont = match &cur {
                    Some((ks, bp, st, cx)) => *bp == p && *cx == x && off == st + ks.len() as i32 && sh == 8 * ks.len() as i64,
                    None => false,
                };
                if cont {
                    cur.as_mut().unwrap().0.push(k);
                    continue;
                }
                if let Some(g) = cur.take() {
                    groups.push(g);
                }
                // a store that defines its own base / value as something else ends nothing more
                if sh == 0 {
                    cur = Some((vec![k], p, off, x));
                }
                continue;
            }
            if touches {
                if let Some(g) = cur.take() {
                    groups.push(g);
                }
                if let Some(g) = ccur.take() {
                    cgroups.push(g);
                }
            } else {
                // the base or x redefined in between: the group ends
                let mut redef = false;
                if let Some((_, bp, _, cx)) = &cur {
                    for_defs(i, |d| redef |= d == *bp || d == *cx);
                }
                if redef {
                    groups.push(cur.take().unwrap());
                }
                let mut redef = false;
                if let Some((_, bp, _, _)) = &ccur {
                    for_defs(i, |d| redef |= d == *bp);
                }
                if redef {
                    cgroups.push(ccur.take().unwrap());
                }
            }
        }
        if let Some(g) = cur.take() {
            groups.push(g);
        }
        if let Some(g) = ccur.take() {
            cgroups.push(g);
        }
        let mut remove: Vec<usize> = Vec::new();
        let mut replace: Vec<(usize, Inst)> = Vec::new();
        for (ks, p, st, x) in groups {
            let w = if ks.len() >= 8 { 8 } else if ks.len() >= 4 { 4 } else if ks.len() >= 2 { 2 } else { continue };
            let last = ks[w - 1];
            replace.push((last, Inst::Store(Mem::Int(w as u8, false), p, st, x)));
            remove.extend_from_slice(&ks[..w - 1]);
        }
        for (ks, p, st, bytes) in cgroups {
            // ks: per byte, the store that writes it; a wide store covers whole stores only
            let boundary = |q: usize| q == 0 || q == ks.len() || ks[q] != ks[q - 1];
            let mut j = 0;
            while ks.len() - j >= 2 {
                let Some(w) = [8usize, 4, 2].into_iter().find(|&w| ks.len() - j >= w && boundary(j + w) && ks[j] != ks[j + w - 1]) else {
                    // no wider store starts here: step over this store's bytes
                    let mut e = j + 1;
                    while !boundary(e) {
                        e += 1;
                    }
                    j = e;
                    continue;
                };
                let mut val = 0u64;
                for (b, &x) in bytes[j..j + w].iter().enumerate() {
                    val |= (x as u64) << (8 * b);
                }
                // sign-extended to the register: the store writes the low w bytes
                let val = ((val << (64 - 8 * w)) as i64) >> (64 - 8 * w);
                let kv = match consts.get(&val) {
                    Some(v) => *v,
                    None => {
                        let v = f.vreg(Cls::I);
                        nuse.push(0);
                        ndef.push(1);
                        new_consts.push((v, val));
                        consts.insert(val, v);
                        v
                    }
                };
                replace.push((ks[j + w - 1], Inst::Store(Mem::Int(w as u8, false), p, st + j as i32, kv)));
                let mut gone: Vec<usize> = ks[j..j + w - 1].iter().copied().filter(|&x| x != ks[j + w - 1]).collect();
                gone.dedup();
                remove.extend_from_slice(&gone);
                j += w;
            }
        }
        if replace.is_empty() {
            continue;
        }
        if merge_trace() {
            for (_, i) in &replace {
                eprintln!("merge_stores {}: b{} {:?}", f.name, bi, i);
            }
        }
        changed = true;
        let blk = &mut f.blocks[bi];
        for (k, i) in &replace {
            // uses of the old value go away
            for_uses(&blk.insts[*k], |u| nuse[u.0 as usize] -= 1);
            for_uses(i, |u| nuse[u.0 as usize] += 1);
            blk.insts[*k] = i.clone();
        }
        let mut dead = vec![false; blk.insts.len()];
        for k in remove {
            for_uses(&blk.insts[k], |u| nuse[u.0 as usize] -= 1);
            dead[k] = true;
        }
        // shifts / truncations nobody reads any more (back to front: chains)
        for k in (0..blk.insts.len()).rev() {
            if dead[k] {
                continue;
            }
            let d = match blk.insts[k] {
                Inst::IBinI(IOp::Shr, _, d, _, _) | Inst::Conv(Conv::IntToInt(_), d, _) => d,
                _ => continue,
            };
            if nuse[d.0 as usize] == 0 && ndef[d.0 as usize] == 1 {
                for_uses(&blk.insts[k], |u| nuse[u.0 as usize] -= 1);
                dead[k] = true;
            }
        }
        let mut k = 0;
        blk.insts.retain(|_| {
            k += 1;
            !dead[k - 1]
        });
        let mut k2 = 0;
        blk.pos.retain(|_| {
            k2 += 1;
            !dead[k2 - 1]
        });
    }
    if !new_consts.is_empty() {
        let b0 = &mut f.blocks[0];
        let has_pos = b0.pos.len() == b0.insts.len();
        let p0 = b0.pos.first().copied().unwrap_or(b0.term_pos);
        for (k, (v, val)) in new_consts.into_iter().enumerate() {
            b0.insts.insert(k, Inst::Iconst(v, val));
            if has_pos {
                b0.pos.insert(k, p0);
            }
        }
    }
    changed
}

/// Post-unroll counterpart to `merge_stores`: combines contiguous narrow loads
/// (`1/2/4` bytes) assembled via shifts/ORs into single `2/4/8`-byte wide loads.
/// Gated by `!options.no_store_merge && !relax_backend::stats::opt_off(options, "-loadmerge")`.
pub fn merge_loads(options: &relax_session::Options, f: &mut Func) -> bool {
    if options.no_store_merge || relax_backend::stats::opt_off(options, "-loadmerge") {
        return false;
    }
    let mut nd = vec![0u32; f.vregs.len()];
    for p in &f.params {
        nd[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| nd[d.0 as usize] += 1);
        }
    }
    if relax_backend::passes::combine_loads(f, &nd) {
        relax_backend::passes::dce(f);
        return true;
    }
    false
}

fn full_unroll_on(options: &relax_session::Options) -> bool {
    !options.no_full_unroll
}

/// The loop count `cond(v)` decides for `ICmpI(cond, signed, _, x, k)` at value v of x.
fn cmp_holds(cond: Cond, signed: bool, v: i64, k: i64) -> bool {
    let (a, b) = (v, k);
    if signed {
        match cond {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    } else {
        let (a, b) = (a as u64, b as u64);
        match cond {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    }
}

fn retarget(t: &mut Term, mut m: impl FnMut(u32) -> u32) {
    match t {
        Term::Jump(a) => *a = m(*a),
        Term::Branch(_, a, b) => {
            *a = m(*a);
            *b = m(*b);
        }
        Term::Invoke(a, b) => {
            *a = m(*a);
            *b = m(*b);
        }
        _ => {}
    }
}

fn unroll_trace() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| {
        let _k = relax_session::phase::kept();
        std::env::var("RELAX_UNROLL_TRACE").ok()
    }).as_deref()
}

/// Full unrolling of loops with a small constant trip count (`for _ in 0..3`, deflate's hash-chain
/// probes): an innermost loop with one latch whose counter `c` is set once outside the loop by a
/// constant and stepped once in the latch by `c = c + s` (c read nowhere outside the loop; calls
/// in the body are copied with it) and whose latch decides "again" by `c' cmp k` with constants, runs T <= 4
/// times; it gets T copies in front of it, copy j reading c as the constant c0 + j*s (a fresh
/// vreg each, so constant folding sees single definitions). Copy j's back edge enters copy j+1;
/// the last copy's back edge enters the original loop with c restored (never taken: its compare
/// folds to the exit). Exits from inside the body stay as they are. Run `simplify` after it.
/// Every way into the loop sets c (an enclosing loop's next entry would otherwise resume it).
/// RELAX_NO_FULL_UNROLL=1 off. Returns whether anything changed.
pub fn unroll_const_loops(options: &relax_session::Options, f: &mut Func) -> bool {
    unroll_const_loops_with_objective(options, f, OptObjective::Speed)
}

pub fn unroll_const_loops_with_objective(options: &relax_session::Options, f: &mut Func, objective: OptObjective) -> bool {
    unroll_const_loops_with_analysis(options, f, objective, &mut FuncAnalysis::new())
}

pub fn unroll_const_loops_with_analysis(options: &relax_session::Options, f: &mut Func, objective: OptObjective, a: &mut FuncAnalysis) -> bool {
    let changed = unroll_const_loops_in(options, f, objective, a);
    a.apply_if(changed, PassMut::Cfg)
}

fn unroll_const_loops_in(options: &relax_session::Options, f: &mut Func, objective: OptObjective, a: &mut FuncAnalysis) -> bool {
    if !full_unroll_on(options) || f.blocks.len() < 2 {
        return false;
    }
    let tr = unroll_trace().is_some_and(|w| f.name.ends_with(w));
    let (_, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() {
        return false;
    }
    let nv = f.vregs.len();
    // defs and uses per vreg: (count, block of the last def)
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // the single definitions (block, instruction): base-relative counters below
    let mut def1: FxHashMap<u32, (u32, Inst)> = FxHashMap::default();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            for_defs(i, |d| {
                if ndef[d.0 as usize] == 1 {
                    def1.insert(d.0, (bi as u32, i.clone()));
                }
            });
        }
    }
    let mut changed = false;
    let mut budget = 800usize;
    // innermost first (natural_loops sorts by size); loops nested in a changed one are skipped
    let mut touched = vec![false; f.blocks.len()];
    'next: for (h, m0) in loops {
        let h = *h;
        let core: Vec<u32> = (0..m0.len() as u32).filter(|b| m0[*b as usize]).collect();
        if core.iter().any(|b| touched[*b as usize]) {
            if tr {
                eprintln!("full-unroll {}: loop b{}: overlaps a changed loop", f.name, h);
            }
            continue;
        }
        // innermost: no other loop's header inside
        if loops.iter().any(|(h2, _)| *h2 != h && m0[*h2 as usize]) {
            if tr {
                eprintln!("full-unroll {}: loop b{} ({} blocks): not innermost (headers {:?})", f.name, h, core.len(), loops.iter().filter(|(h2, _)| *h2 != h && m0[*h2 as usize]).map(|x| x.0).collect::<Vec<_>>());
            }
            continue;
        }
        // The loop's panic exits (a bounds check's failing edge: a small block that calls the panic
        // routine and never returns, entered only from the loop) travel with its copies: each copy
        // has its own, reading its own counter, and once the copy's checks fold (constant index
        // against a known length) they are dead. They are not early exits.
        let mut mm = m0.clone();
        let mut tails: Vec<u32> = Vec::new();
        for &b in &core {
            for sc in f.blocks[b as usize].term.succs() {
                let sb = &f.blocks[sc as usize];
                let panic_tail = match sb.term {
                    Term::Unreachable => true,
                    Term::Invoke(normal, _) => matches!(f.blocks[normal as usize].term, Term::Unreachable),
                    _ => false,
                };
                if !mm[sc as usize] && panic_tail && sb.insts.len() <= 8 && !sb.insts.is_empty()
                    && preds[sc as usize].len() == 1
                    && m0[preds[sc as usize][0] as usize]
                    && !loops.iter().any(|(h2, _)| *h2 == sc)
                {
                    mm[sc as usize] = true;
                    tails.push(sc);
                }
            }
        }
        let m = &mm;
        let mut members = core.clone();
        members.extend(tails.iter().copied());
        members.sort_unstable();
        // The size that runs: a counted build's blocks the counts never saw run (the rare arms of
        // a loop body, inlined) are copied but cost no time; the copies' code is O3 tier growth,
        // capped by `all` (an app's reconcile loop over two borrowed shape fields: 330 insts with
        // its never-taken create/destroy arms, about 100 that run; GAPB)
        let all: usize = members.iter().map(|b| f.blocks[*b as usize].insts.len() + 1).sum();
        let run_only = !relax_backend::stats::opt_off(options, "-unrollrun");
        let size: usize = members.iter().filter(|b| !run_only || f.blocks[**b as usize].count != 0.0).map(|b| f.blocks[*b as usize].insts.len() + 1).sum();
        if tr {
            eprintln!("full-unroll {}: loop b{} {} blocks {} insts ({} run)", f.name, h, members.len(), all, size);
        }
        // (the function's budget below bounds the total growth)
        if size > 160 || all > 640 {
            if tr {
                eprintln!("  too large");
            }
            continue;
        }
        // Calls in the body are copied with it, as LLVM's full unroll does (a call is part of the
        // body's cost, not a bar): reconcile's `for (shape, applied, wanted, solid) in [(&mut
        // entry.a, ..), (..)]` holds the shape calls of the rare changed case, and only unrolled
        // do the array's borrows become constant-offset stores that forward, so `entry` stops
        // escaping and its copies join (GAPB). An invoke's unwind edge leaves for the shared
        // cleanup: each copy keeps it, it is no early exit.
        // RELAX_OPT=-unrollcalls: loops with calls stay rolled
        if relax_backend::stats::opt_off(options, "-unrollcalls") && core.iter().any(|b| f.blocks[*b as usize].insts.iter().any(|i| matches!(i, Inst::Call(..))) || matches!(f.blocks[*b as usize].term, Term::Invoke(..) | Term::Resume)) {
            continue;
        }
        let latches: Vec<u32> = members.iter().copied().filter(|b| f.blocks[*b as usize].term.succs().any(|s| s == h)).collect();
        // only loops that leave from the header or the latch: a body with early exits (a search
        // loop returning from inside) grows by every copy of its exit paths for little gain
        // (deflate's probe loop measured slower unrolled on x64)
        // An edge to the block the header leaves for is no early exit: it is the loop's own end,
        // tested in two steps (a `for` over an array: the header's `start == end`, then the
        // loaded Option's tag in the next block, which only the copies' constant loads fold).
        let h_exit: Vec<u32> = f.blocks[h as usize].term.succs().filter(|s| !m.get(*s as usize).copied().unwrap_or(false)).collect();
        let split_ok = !relax_backend::stats::opt_off(options, "-unrollmulti");
        let early_exit = core.iter().any(|b| *b != h && !latches.contains(b) && {
            let t = &f.blocks[*b as usize].term;
            let unwind = if let Term::Invoke(_, u) = *t { Some(u) } else { None };
            t.succs().any(|s| Some(s) != unwind && !(split_ok && h_exit.contains(&s)) && !m.get(s as usize).copied().unwrap_or(false))
        });
        let split_used = !early_exit && members.iter().any(|b| *b != h && !latches.contains(b) && f.blocks[*b as usize].term.succs().any(|s| h_exit.contains(&s)));
        // Early exits are worth their copies where the counter indexes a local array that the
        // copies turn into plain values: camera_path_limit's `for a in 0..3` over `[o.x, o.y,
        // o.z]`-style arrays with a `continue 'entities` from two tests stayed a loop of indexed
        // stack loads and six stores per entity; unrolled, every access has a constant offset and
        // the slots go to registers (rustc: no arrays left, the axis tests hoisted out of the
        // entity loop). Only short trips (checked with the trip count below).
        let early_ok = early_exit && !relax_backend::stats::opt_off(options, "-unrollearly");
        let early_exit = early_exit && !early_ok;
        if early_exit {
            if tr {
                eprintln!("  early exits from the body (header b{}, latches {:?})", h, latches);
                for &b in &members {
                    eprintln!("    b{}: {:?} -> {:?}", b, f.blocks[b as usize].insts, f.blocks[b as usize].term);
                }
            }
            continue;
        }
        // Several latches (a `continue` in the body) are fine when the header decides and the
        // counter's step dominates every latch: each back edge enters the next copy.
        if latches.is_empty() || (latches.len() > 1 && relax_backend::stats::opt_off(options, "-unrollmulti")) {
            continue;
        }
        let l = latches[0];
        let multi = latches.len() > 1;
        // (the entries of the pass start: a copy of an earlier loop that leaves into this one keeps
        // entering the original. Taking the current entries instead made the race's draw +11..30%
        // instructions: the newly live copies of consecutive loops; GAPB2 racebisect)
        let outside: Vec<u32> = preds[h as usize].iter().copied().filter(|p| !m[*p as usize]).collect();
        if outside.is_empty() {
            continue;
        }
        // the counter step c = c + s: in the latch, or (with the test in the header) in a block
        // that dominates the latch -- an iterator's `start += 1` right after its test
        let lb = &f.blocks[l as usize];
        // (block, k, type, counter, step, the step's value made at k is a constant in each copy)
        let mut cands = Vec::new();
        let mut first = None;
        for &sb in std::iter::once(&l).filter(|_| !multi).chain(members.iter().filter(|b| multi || **b != l)) {
            for (k, i) in f.blocks[sb as usize].insts.iter().enumerate() {
                if let Inst::IBinI(IOp::Add, it, d, a, s) = *i {
                    if d == a && ndef[d.0 as usize] == 2 {
                        cands.push((sb, k, it, d, s, false));
                    }
                }
                // a narrow counter steps through a normalizing chain: `c = conv(conv(c) + s)`
                // (an i32 `for i in 0..8`), or a copy of `c + s` (a register-promoted field),
                // the last link a move into c
                if let Inst::Mov(d, x) = *i {
                    if ndef[d.0 as usize] == 2 {
                        if let Some((it, s)) = narrow_step(&f.blocks[sb as usize], k, d, x, &ndef) {
                            cands.push((sb, k, it, d, s, true));
                        }
                    }
                }
            }
            if first.is_none() && !cands.is_empty() {
                first = cands.last().copied();
            }
        }
        // the counter the header's or the latch's test reads (an enumerated cursor steps two:
        // `enumerate()`'s index and the slice cursor whose end decides), else the last step of
        // the first block with one
        let decides = |d: VReg| -> bool {
            [h, l].iter().any(|&b| {
                let blk = &f.blocks[b as usize];
                let Term::Branch(cv, _, _) = blk.term else { return false };
                blk.insts.iter().any(|i| match *i {
                    Inst::ICmpI(_, _, x, a, _) => x == cv && a == d,
                    Inst::ICmp(_, _, x, a, e) => x == cv && (a == d || e == d),
                    _ => false,
                })
            })
        };
        let found = cands.iter().copied().find(|x| decides(x.3)).or(first);
        let Some((sb, ak, it, c, step, step_const)) = found else {
            if tr {
                eprintln!("  no counter step c = c + s in latch b{}", l);
            }
            continue;
        };
        // a step outside the latch: it must dominate the latch, and blocks it dominates read the
        // stepped counter in the copies. A step in one of several latches must dominate the
        // others (`iter().filter(..).count()`: the kept arm counts and jumps back too)
        let step_in_latches = multi && latches.contains(&sb);
        if step_in_latches && relax_backend::stats::opt_off(options, "-unrollsteplatch") {
            if tr {
                eprintln!("  {} latches and the step in latch b{}", latches.len(), sb);
            }
            continue;
        }
        let doms = sb != l || step_in_latches;
        let dom = relax_backend::passes::DomTree::build(f);
        // (an unreachable block has no number: it neither dominates nor is dominated)
        let dom_by = |a: u32, b: u32| dom.pre[a as usize] != u32::MAX && dom.pre[b as usize] != u32::MAX
            && dom.pre[a as usize] <= dom.pre[b as usize]
            && dom.post[b as usize] <= dom.post[a as usize];
        if doms && (sb == h || !latches.iter().all(|&x| dom_by(sb, x))) {
            if tr {
                eprintln!("  step in b{} does not dominate the latches {:?}", sb, latches);
            }
            continue;
        }
        if !f.vregs.get(c.0 as usize).map_or(false, |x| *x == Cls::I) {
            continue;
        }
        // where the counter starts: a constant, or (an iterator's cursor) an address plus a
        // constant -- a slot's, a parameter's or one made in front of the loop -- with its end
        // the same address plus a constant (`[T; N].iter()`: the trip count is N)
        // Find all outside definitions and uses once. A secondary IV must meet the
        // same unique-init and live-out requirements as the deciding counter.
        let mut initial = FxHashMap::default();
        let mut used_outside = vec![false; f.vregs.len()];
        let mut term_reads = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            if m.get(bi) == Some(&true) { continue; }
            for i in &b.insts {
                i.for_uses(|v| used_outside[v.0 as usize] = true);
                i.for_defs(|v| {
                    if ndef.get(v.0 as usize) == Some(&2) {
                        initial.entry(v).and_modify(|site| *site = None).or_insert(Some((bi as u32, i)));
                    }
                });
            }
            term_reads.clear();
            relax_backend::regalloc::term_uses(&b.term, &mut term_reads);
            for v in &term_reads { used_outside[v.0 as usize] = true; }
        }
        // The copies start a counter at its initial value on every entry. Inside an enclosing loop
        // an entry need not pass the block that sets it: `while c < 4 { c += 1; .. break }` (or a
        // `(0..4).filter(..)` cursor) set in front of the outer loop resumes from where the last
        // entry left it. Whether some outside block entering h is reachable from the step without
        // passing `init_blk`, on the current blocks (an earlier loop's copies of this pass too).
        let reenters_without_init = |init_blk: u32, step_blk: u32| -> bool {
            if !changed && outside.iter().all(|&x| x == init_blk) {
                return false;
            }
            let mut seen = vec![false; f.blocks.len()];
            seen[init_blk as usize] = true;
            seen[step_blk as usize] = true;
            let mut stack = vec![step_blk];
            while let Some(b) = stack.pop() {
                for s in f.blocks[b as usize].term.succs() {
                    if s == h && m.get(b as usize) != Some(&true) {
                        return true;
                    }
                    if !seen[s as usize] {
                        seen[s as usize] = true;
                        stack.push(s);
                    }
                }
            }
            false
        };
        let start_of = |v: VReg, step_blk: u32, ty: IntTy| -> Option<(Base, i64)> {
            let (init_blk, inst) = initial.get(&v).copied().flatten()?;
            if !dom_by(init_blk, h) || used_outside[v.0 as usize] { return None; }
            let (base, offset) = match *inst {
                Inst::Iconst(_, k) => (Base::Const, k),
                Inst::Mov(_, x) => affine(&def1, &ndef, x)?,
                Inst::IBinI(IOp::Add, t, _, x, k) => {
                    let (base, off) = affine(&def1, &ndef, x)?;
                    if base != Base::Const && t.bits != 64 { return None; }
                    (base, extend_const(off.wrapping_add(k), t))
                }
                _ => return None,
            };
            if base != Base::Const && ty.bits != 64 { return None; }
            if let Base::Reg(x) = base {
                if !f.params.contains(&x) && !def1.get(&x.0).is_some_and(|(b, _)|
                    m.get(*b as usize) != Some(&true) && dom_by(*b, h)) { return None; }
            }
            if reenters_without_init(init_blk, step_blk) { return None; }
            Some((base, offset))
        };
        let Some((cbase, c0)) = start_of(c, sb, it) else { continue };
        let slot_cursor = matches!(cbase, Base::Slot(_)) && !relax_backend::stats::opt_off(options, "-unrollcursor");
        let lockstep_on = !relax_backend::stats::opt_off(options, "-unrolllockstep");
        let mut counters = vec![UnrollIv { reg: c, block: sb, at: ak, ty: it, step,
            step_const, base: cbase, value: c0 }];
        if lockstep_on {
            for &(block, at, ty, reg, step, step_const) in &cands {
                if reg == c || block == h || f.vregs[reg.0 as usize] != Cls::I ||
                    !latches.iter().all(|&l| dom_by(block, l)) { continue; }
                // A move of the direct add still represents one fixed step. A
                // truncation before the add can change the delta between copies.
                if step_const {
                    let Inst::Mov(_, tmp) = f.blocks[block as usize].insts[at] else { continue };
                    if !matches!(def1.get(&tmp.0), Some((b, Inst::IBinI(IOp::Add, t, _, src, k)))
                        if *b == block && *src == reg && *k == step && *t == ty) { continue; }
                }
                if let Some((base, value)) = start_of(reg, block, ty) {
                    counters.push(UnrollIv { reg, block, at, ty, step, step_const, base, value });
                    if counters.len() == 5 { break; }
                }
            }
        }
        let general = multi || split_used;
        let indexes_local = (general || early_ok) && counters.iter().any(|iv|
            counter_indexes_local_values(f, &members, iv.reg, tr));
        // The two generalisations (several latches, an exit split over two blocks) pay only where
        // the copies remove an escape: reconcile's `[(&mut entry.a, ..), (..)]` array read by its
        // IntoIter (`data + start * stride`) becomes constant-offset loads that forward the
        // borrows, and `entry` stops escaping (LLVM's full-unroll analysis grants the same bonus
        // for allocas SROA can then split). box3d's scatter_bodies (`for lane in 0..4` with a
        // `continue`, reading `simd_body.v.x.get(lane)` from a slot of floats, inlined twice in
        // solve_contacts_convex) only saves an index add per access: unrolled, it cost +277
        // static insts and +1.8..11% instructions on box3d_physics (GAPB2). The copies of such
        // loops also stay within a tighter budget.
        if early_ok && !indexes_local {
            if tr {
                eprintln!("  early exits from the body and no local array indexed by the counter (header b{})", h);
            }
            continue;
        }
        // a loop whose latches leave too (`continue 'outer` from the test that ends an iteration):
        // its copies pay where the counter indexes a local array of plain values (camera_path_limit's
        // slab test over `[f32; 3]`s), as for early exits; short trips only (checked below)
        let mut local_gain = early_ok;
        if general {
            let gain = counter_indexes_fixed_memory(f, &members, c);
            local_gain = local_gain || slot_cursor || (!gain && !relax_backend::stats::opt_off(options, "-unrollearly") && indexes_local);
            if tr {
                eprintln!("  several latches {} / split exit {}: fixed-address gain {} local-values gain {}", multi, split_used, gain, local_gain);
            }
            if !gain && !local_gain {
                continue;
            }
        }
        // the decision: in the latch after the step (`Branch(c' cmp k, h, exit)`: iteration j
        // runs again iff cmp(c0 + (j+1)s)), or in the header before anything redefines c
        // (`Branch(c cmp k, body, exit)`: the header's test of iteration j sees c0 + j*s)
        // the end of a base-relative counter: the same base plus a constant, made outside the
        // loop; only (in)equality (exact however the addresses wrap)
        let end_of = |e: VReg| -> Option<i64> {
            let (eb, ek) = affine(&def1, &ndef, e)?;
            let outside_def = f.params.contains(&e) || def1.get(&e.0).is_some_and(|(db, _)| !m.get(*db as usize).copied().unwrap_or(false));
            (eb == cbase && outside_def).then_some(ek)
        };
        let find_cmp = |b: &Block, from: usize| -> Option<(Cond, bool, i64, VReg, usize)> {
            let Term::Branch(cv, _, _) = b.term else { return None };
            let mut cmp = None;
            for (k0, i) in b.insts[from..].iter().enumerate() {
                if let Inst::ICmpI(cond, signed, d, x, k) = *i {
                    if d == cv && x == c && cbase == Base::Const {
                        cmp = Some((cond, signed, k, cv, from + k0));
                        continue;
                    }
                }
                if let Inst::ICmp(cond, signed, d, x, e) = *i {
                    let swapped = match cond {
                        Cond::Lt => Cond::Gt,
                        Cond::Gt => Cond::Lt,
                        Cond::Le => Cond::Ge,
                        Cond::Ge => Cond::Le,
                        q => q,
                    };
                    let hit = if x == c && e != c { end_of(e).map(|k| (cond, k)) } else if e == c && x != c { end_of(x).map(|k| (swapped, k)) } else { None };
                    if let Some((q, k)) = hit.filter(|(q, _)| cbase == Base::Const || matches!(q, Cond::Eq | Cond::Ne)) {
                        if d == cv {
                            cmp = Some((q, signed, k, cv, from + k0));
                            continue;
                        }
                    }
                }
                let mut redef = false;
                for_defs(i, |d| redef |= d == cv || d == c);
                if redef {
                    cmp = None;
                }
            }
            cmp
        };
        let latch_cmp = if !multi && sb == l && matches!(lb.term, Term::Branch(_, a, b) if a == h || b == h) { find_cmp(lb, ak + 1) } else { None };
        let header_cmp = if latch_cmp.is_none() && !latches.contains(&h) {
            let hb = &f.blocks[h as usize];
            if hb.insts.iter().any(|i| { let mut r = false; for_defs(i, |d| r |= d == c); r }) { None } else { find_cmp(hb, 0) }
        } else {
            None
        };
        let (cond, signed, k, in_latch, cmp_at) = match (latch_cmp, header_cmp) {
            (Some((a, b, k, _, at)), _) => (a, b, k, true, at),
            (None, Some((a, b, k, _, at))) => (a, b, k, false, at),
            _ => {
                if tr {
                    eprintln!("  no compare of the counter deciding the loop (latch b{}, header b{})", l, h);
                }
                continue;
            }
        };
        let (bt, be) = match if in_latch { &f.blocks[l as usize].term } else { &f.blocks[h as usize].term } {
            Term::Branch(_, a, b) => (*a, *b),
            _ => continue,
        };
        // trip count (copies): a latch test runs iteration j again iff cmp(c0 + (j+1)s) holds the
        // way back to the header; a header test enters the body of iteration j iff cmp(c0 + j*s)
        // holds toward the loop (one more copy: the header that exits)
        let stay_on_true = if in_latch { bt == h } else { m.get(bt as usize).copied().unwrap_or(false) };
        if in_latch && !(bt == h || be == h) {
            continue;
        }
        if !in_latch && m.get(bt as usize).copied().unwrap_or(false) == m.get(be as usize).copied().unwrap_or(false) {
            continue;
        }
        let mut t = 1usize;
        let mut v = if in_latch { extend_const(c0.wrapping_add(step), it) } else { c0 };
        loop {
            if cmp_holds(cond, signed, v, k) != stay_on_true {
                break;
            }
            v = extend_const(v.wrapping_add(step), it);
            t += 1;
            // up to 4 trips; a small body (the copies fold: `i & 1` selects, `for i in 0..8` over
            // a matrix's corners) up to 8
            let trips = if in_latch { t } else { t - 1 };
            if t > if size <= 64 { 9 } else { 5 } && !(trips <= 12 && trips * (all - members.len()) <= 160) {
                if tr {
                    eprintln!("  trip count too large for a body of {} insts", size);
                }
                continue 'next;
            }
        }
        let trips = if in_latch { t } else { t - 1 };
        if objective != OptObjective::Speed {
            // Use the trip proof without making any copies. A latch that
            // never repeats (or a header that never enters) just exits.
            if trips > 1 || core.iter().any(|&b| !dom_by(h, b)) { continue; }
            let exit = if stay_on_true { be } else { bt };
            if in_latch || trips == 0 {
                let test = if in_latch { l } else { h };
                f.blocks[test as usize].term = Term::Jump(exit);
            } else {
                // A one-trip pre-test normally executes the header twice.
                // Bypass the final visit only if it does nothing but compute
                // a comparison whose result is dead outside the loop.
                let header = &f.blocks[h as usize];
                let Term::Branch(cv, _, _) = header.term else { unreachable!() };
                if header.insts.len() != 1 || used_outside[cv.0 as usize] { continue; }
                f.blocks[h as usize].term = Term::Jump(if stay_on_true { bt } else { be });
                for &b in &latches {
                    retarget(&mut f.blocks[b as usize].term, |s| if s == h { exit } else { s });
                }
            }
            for &b in &members { touched[b as usize] = true; }
            changed = true;
            continue;
        }
        if local_gain && trips > 4 && !(lockstep_on && indexes_local && trips <= 8 && size * t <= 320) {
            if tr {
                eprintln!("  early exits: {} copies, over 4", t);
            }
            continue;
        }
        if size * t > budget || all * t > 2400 || ((general || early_ok) && size * t > 400) {
            if tr {
                eprintln!("  {} copies of {} insts over the budget {}", t, size, budget);
            }
            continue;
        }
        budget -= size * t;
        if tr {
            eprintln!("  unrolled {}: {} copies", f.name, t);
        }
        // iteration-local values: single-definition vregs defined in the loop whose every use is
        // in the loop, in a block the definition's block dominates (after it, in its own block).
        // Each copy gets its own: as clones of one definition they would be defined T+1 times,
        // and constant folding (the copy's counter is a constant) follows single definitions only
        let local = iteration_locals(f, &members, m, &ndef, c, &dom_by);
        // T copies
        let base = f.blocks.len() as u32;
        let idx: Vec<u32> = members.clone();
        let pos_of = |b: u32| -> usize { idx.iter().position(|x| *x == b).unwrap() };
        let n = idx.len() as u32;
        let cmp_blk = if in_latch { l } else { h };
        for j in 0..t as u32 {
            let copies: Vec<_> = counters.iter().map(|iv| {
                let current = f.vreg(Cls::I);
                let next = f.vreg(Cls::I);
                let base = match iv.base {
                    Base::Slot(_) => f.vreg(Cls::I),
                    Base::Reg(x) => x,
                    Base::Const => current,
                };
                (current, next, base)
            }).collect();
            let mut fresh: FxHashMap<u32, VReg> = FxHashMap::default();
            for &lv in &local {
                let cls = f.vregs[lv as usize];
                fresh.insert(lv, f.vreg(cls));
            }
            for (q, &b) in idx.iter().enumerate() {
                let mut blk = f.blocks[b as usize].clone();
                let latch = latches.contains(&b);
                // the block holding the step: after it, the copy's next counter; blocks the step
                // dominates: the next counter throughout
                let rename = |r: &mut VReg, ii: usize| {
                    if let Some((iv, &(current, next, _))) = counters.iter().zip(&copies).find(|(iv, _)| iv.reg == *r) {
                        let after = if b == iv.block { ii > iv.at } else { dom_by(iv.block, b) };
                        *r = if after { next } else { current };
                    } else if let Some(x) = fresh.get(&r.0) { *r = *x; }
                };
                for (ii, ins) in blk.insts.iter_mut().enumerate() {
                    if let Some((iv, &(current, next, base))) = counters.iter().zip(&copies)
                        .find(|(iv, _)| (b, ii) == (iv.block, iv.at)) {
                        *ins = if !iv.step_const {
                            Inst::IBinI(IOp::Add, iv.ty, next, current, iv.step)
                        } else if iv.base == Base::Const {
                            Inst::Iconst(next, iv.next())
                        } else {
                            Inst::IBinI(IOp::Add, iv.ty, next, base, iv.next())
                        };
                        continue;
                    }
                    if cbase != Base::Const && b == cmp_blk && ii == cmp_at {
                        if let Inst::ICmp(_, _, d, ..) = *ins {
                            let cv = fresh.get(&d.0).copied().unwrap_or(d);
                            let at = if in_latch { counters[0].next() } else { counters[0].value };
                            *ins = Inst::Iconst(cv, cmp_holds(cond, signed, at, k) as i64);
                            continue;
                        }
                    }
                    ins.vregs_mut(|r| rename(r, ii));
                }
                relax_backend::regalloc::term_vregs_mut(&mut blk.term, |r| rename(r, usize::MAX));
                let last = j + 1 == t as u32;
                retarget(&mut blk.term, |s| {
                    if latch && s == h {
                        if last { h } else { base + (j + 1) * n + pos_of(h) as u32 }
                    } else if m.get(s as usize).copied().unwrap_or(false) {
                        base + j * n + pos_of(s) as u32
                    } else {
                        s
                    }
                });
                if latch && last {
                    // the original loop continues from the counter this copy reached (in front of
                    // an invoke's call, which ends its block; nothing in the copy reads c)
                    let p = blk.term_pos;
                    let at = blk.insts.len() - usize::from(matches!(blk.term, Term::Invoke(..)) && !blk.insts.is_empty());
                    for (iv, &(_, next, _)) in counters.iter().zip(&copies) {
                        blk.insts.insert(at, Inst::Mov(iv.reg, next));
                        if blk.pos.len() >= at { blk.pos.insert(at, p); }
                    }
                }
                if b == h {
                    let p = blk.pos.first().copied().unwrap_or(blk.term_pos);
                    for (iv, &(current, _, base)) in counters.iter().zip(&copies) {
                        let init = if iv.base == Base::Const { Inst::Iconst(current, iv.value) }
                            else { Inst::IBinI(IOp::Add, iv.ty, current, base, iv.value) };
                        blk.insts.insert(0, init);
                        blk.pos.insert(0, p);
                        if let Base::Slot(sl) = iv.base {
                            blk.insts.insert(0, Inst::SlotAddr(base, sl));
                            blk.pos.insert(0, p);
                        }
                    }
                }
                debug_assert_eq!(f.blocks.len() as u32, base + j * n + q as u32);
                f.blocks.push(blk);
            }
            for iv in &mut counters { iv.value = iv.next(); }
        }
        // the loop's entries enter the first copy
        let first_h = base + pos_of(h) as u32;
        for &p in &outside {
            retarget(&mut f.blocks[p as usize].term, |s| if s == h { first_h } else { s });
        }
        for &b in &idx {
            touched[b as usize] = true;
        }
        changed = true;
    }
    changed
}

struct UnrollIv {
    reg: VReg,
    block: u32,
    at: usize,
    ty: IntTy,
    step: i64,
    step_const: bool,
    base: Base,
    value: i64,
}

impl UnrollIv {
    fn next(&self) -> i64 { extend_const(self.value.wrapping_add(self.step), self.ty) }
}

/// What a counter's start and end are relative to: nothing (constants), a stack slot's address, or
/// a register (a parameter or a definition in front of the loop).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Base {
    Const,
    Slot(u32),
    Reg(VReg),
}

/// `v` as a base plus a constant, through single definitions (constants, slot addresses, moves,
/// adds and subtracts of constants); any other single definition or parameter is its own base.
fn affine(def1: &FxHashMap<u32, (u32, Inst)>, ndef: &[u32], v: VReg) -> Option<(Base, i64)> {
    let (mut v, mut off) = (v, 0i64);
    for _ in 0..32 {
        if ndef.get(v.0 as usize).copied() != Some(1) {
            return None;
        }
        match def1.get(&v.0).map(|x| &x.1) {
            Some(Inst::Iconst(_, k)) => return Some((Base::Const, off.wrapping_add(*k))),
            Some(Inst::SlotAddr(_, sl)) => return Some((Base::Slot(*sl), off)),
            Some(Inst::Mov(_, a)) => v = *a,
            Some(Inst::IBinI(IOp::Add, it, _, a, k)) if it.bits == 64 => {
                off = off.wrapping_add(*k);
                v = *a;
            }
            Some(Inst::IBinI(IOp::Sub, it, _, a, k)) if it.bits == 64 => {
                off = off.wrapping_sub(*k);
                v = *a;
            }
            _ => return Some((Base::Reg(v), off)),
        }
    }
    None
}

/// Whether the loop indexes, with its counter `c`, a stack slot that every other access reaches at
/// a constant offset: a local array (`let d = [dir.x, dir.y, dir.z]; .. d[a] ..`) whose address
/// goes nowhere but load and store bases (directly, plus constants) and the counter-indexed
/// addresses of the loop, which in turn are only load and store bases. In the copies the index is
/// a constant, every access has a fixed offset, and the slot's values forward to registers.
fn counter_indexes_local_values(f: &Func, members: &[u32], c: VReg, tr: bool) -> bool {
    const NONE: u32 = u32::MAX;
    let nv = f.vregs.len();
    // definitions counted now (the pass's counts predate copies made earlier in this pass)
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let inloop = |b: usize| members.contains(&(b as u32));
    // values computed from the counter inside the loop (not through memory)
    let mut ctr = vec![false; nv];
    ctr[c.0 as usize] = true;
    loop {
        let mut grew = false;
        for &b in members {
            for i in &f.blocks[b as usize].insts {
                let d = match *i {
                    Inst::Mov(d, a) | Inst::IBinI(_, _, d, a, _) | Inst::Conv(Conv::IntToInt(_), d, a) if ctr[a.0 as usize] => d,
                    _ => continue,
                };
                if !ctr[d.0 as usize] && d != c {
                    ctr[d.0 as usize] = true;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // the slot a single-definition vreg points into at a constant offset (SlotAddr, moves, + k)
    let mut root = vec![NONE; nv];
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, r) = match *i {
                    Inst::SlotAddr(d, sl) => (d, sl),
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) if root[a.0 as usize] != NONE => (d, root[a.0 as usize]),
                    _ => continue,
                };
                if ndef[d.0 as usize] == 1 && root[d.0 as usize] == NONE {
                    root[d.0 as usize] = r;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // addresses `slot + counter value` made in the loop (single definitions)
    let mut indexed = vec![NONE; nv];
    for &b in members {
        for i in &f.blocks[b as usize].insts {
            if let Inst::IBin(IOp::Add, _, d, a, x) = *i {
                let r = if root[a.0 as usize] != NONE && ctr[x.0 as usize] {
                    root[a.0 as usize]
                } else if root[x.0 as usize] != NONE && ctr[a.0 as usize] {
                    root[x.0 as usize]
                } else {
                    continue;
                };
                if ndef[d.0 as usize] == 1 {
                    indexed[d.0 as usize] = r;
                }
            }
        }
    }
    if indexed.iter().all(|r| *r == NONE) {
        if tr {
            eprintln!("  local-values: counter {:?}: no slot + counter address", c);
        }
        return false;
    }
    // each slot's address may only be a load / store base, the source of a fixed-offset address,
    // or (in the loop) the base of an indexed address that is itself only a load / store base
    let ns = f.slots.len();
    let mut bad = vec![false; ns];
    let mut uses = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            let mut check = |u: VReg, ok: bool| {
                let r = if root[u.0 as usize] != NONE { root[u.0 as usize] } else { indexed[u.0 as usize] };
                if r != NONE && !ok {
                    if tr && !bad[r as usize] {
                        eprintln!("  local-values: slot {} escapes at b{}: {:?}", r, bi, i);
                    }
                    bad[r as usize] = true;
                }
            };
            match *i {
                Inst::Load(_, _, base, _) => check(base, true),
                Inst::Store(_, base, _, src) => {
                    check(base, true);
                    check(src, false);
                }
                Inst::Mov(_, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, _, a, _) => check(a, indexed[a.0 as usize] == NONE),
                Inst::IBin(IOp::Add, _, d, a, x) if indexed[d.0 as usize] != NONE && inloop(bi) => {
                    check(a, true);
                    check(x, true);
                }
                _ => for_uses(i, |u| check(u, false)),
            }
        }
        uses.clear();
        relax_backend::regalloc::term_uses(&b.term, &mut uses);
        for u in &uses {
            let r = if root[u.0 as usize] != NONE { root[u.0 as usize] } else { indexed[u.0 as usize] };
            if r != NONE {
                bad[r as usize] = true;
            }
        }
    }
    indexed.iter().any(|r| *r != NONE && !bad[*r as usize])
}

/// Whether the loop reads, at `slot + (value of the counter c)`, a stack slot that holds addresses of
/// other slots (stored there, or copied in from such a slot): an array of borrows (`[(&mut e.a, ..),
/// (..)]`) walked by its IntoIter. The copies make those reads fixed-offset loads that forward the
/// stored addresses, so the borrowed slots stop escaping and their copies can join (SROA's bonus in
/// LLVM's full-unroll analysis). A counter indexing memory behind a pointer, or a slot of plain
/// values (box3d scatter_bodies' `simd_body.v.x.get(lane)`), gains only an index add per access.
fn counter_indexes_fixed_memory(f: &Func, members: &[u32], c: VReg) -> bool {
    const NONE: u32 = u32::MAX;
    let nv = f.vregs.len();
    // definitions counted now: the pass's own counts predate the copies of loops it already
    // unrolled in this function (their fresh vregs: an out-of-range index that panicked the O3
    // build and dropped it -- piano_render's render_chunk stayed below O3, +7.6%)
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // the slot a single-definition vreg points into (its address plus constant offsets)
    let mut root = vec![NONE; nv];
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, r) = match *i {
                    Inst::SlotAddr(d, s) => (d, s),
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) if root[a.0 as usize] != NONE => (d, root[a.0 as usize]),
                    _ => continue,
                };
                if ndef[d.0 as usize] == 1 && root[d.0 as usize] == NONE {
                    root[d.0 as usize] = r;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // slots holding slot addresses
    let mut holds = vec![false; f.slots.len()];
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (to, yes) = match *i {
                    Inst::Store(_, base, _, src) => (root[base.0 as usize], root[src.0 as usize] != NONE),
                    Inst::Copy(dst, src, _) => (root[dst.0 as usize], root[src.0 as usize] != NONE && holds[root[src.0 as usize] as usize]),
                    _ => continue,
                };
                if yes && to != NONE && !holds[to as usize] {
                    holds[to as usize] = true;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    // values computed from the counter inside the loop (not through memory)
    let mut ctr = vec![false; nv];
    ctr[c.0 as usize] = true;
    loop {
        let mut grew = false;
        for &b in members {
            for i in &f.blocks[b as usize].insts {
                let d = match *i {
                    Inst::Mov(d, a) | Inst::IBinI(_, _, d, a, _) | Inst::Conv(Conv::IntToInt(_), d, a) | Inst::INeg(_, d, a) if ctr[a.0 as usize] => d,
                    Inst::IBin(_, _, d, a, x) if ctr[a.0 as usize] || ctr[x.0 as usize] => d,
                    _ => continue,
                };
                if !ctr[d.0 as usize] {
                    ctr[d.0 as usize] = true;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    let held = |v: VReg| root[v.0 as usize] != NONE && holds[root[v.0 as usize] as usize];
    members.iter().any(|&b| {
        f.blocks[b as usize].insts.iter().any(|i| match *i {
            Inst::IBin(IOp::Add, _, _, a, x) => (held(a) && ctr[x.0 as usize]) || (ctr[a.0 as usize] && held(x)),
            _ => false,
        })
    })
}

/// `c = conv(conv(c) + s)` ending in `Mov(c, x)` at `k` of block `b`: the counter step of a
/// narrow integer as lowering writes it (each link single-defined in `b` before `k`). Returns the
/// final conversion's type (the counter's representation) and the step.
fn narrow_step(b: &Block, k: usize, c: VReg, x: VReg, ndef: &[u32]) -> Option<(IntTy, i64)> {
    let def_of = |v: VReg| -> Option<&Inst> {
        if ndef[v.0 as usize] != 1 {
            return None;
        }
        b.insts[..k].iter().rev().find(|i| {
            let mut d = false;
            for_defs(i, |r| d |= r == v);
            d
        })
    };
    // optional final normalisation, then the add
    let (it, y) = match def_of(x) {
        Some(&Inst::Conv(Conv::IntToInt(it), _, y)) => (Some(it), y),
        _ => (None, x),
    };
    let Some(&Inst::IBinI(IOp::Add, add_ty, _, z, s)) = def_of(y) else { return None };
    // the add reads the counter: directly, through a copy, or through a conversion
    let src = if z == c {
        z
    } else {
        match def_of(z) {
            Some(&Inst::Conv(Conv::IntToInt(_), _, w)) | Some(&Inst::Mov(_, w)) if w == c => w,
            _ => return None,
        }
    };
    let it = it.unwrap_or(add_ty);
    (src == c && (it.bits <= 32 || it.bits == 64)).then_some((it, s))
}

/// Vregs defined once (`ndef`), inside the loop (`m`), whose every use is inside the loop and
/// dominated by the definition (a later instruction of its block, or a block it dominates): the
/// value of one iteration, never read by another or after the loop. The counter `c` is excluded.
fn iteration_locals(f: &Func, members: &[u32], m: &[bool], ndef: &[u32], c: VReg,
                    dominates: &impl Fn(u32, u32) -> bool) -> Vec<u32> {
    let nv = f.vregs.len();
    const NONE: u32 = u32::MAX;
    // definition site in the loop: (block, inst)
    let mut def_at = vec![(NONE, 0u32); nv];
    for &b in members {
        for (k, i) in f.blocks[b as usize].insts.iter().enumerate() {
            for_defs(i, |d| {
                if ndef[d.0 as usize] == 1 && d != c {
                    def_at[d.0 as usize] = (b, k as u32);
                }
            });
        }
    }
    let mut ok: Vec<bool> = def_at.iter().map(|d| d.0 != NONE).collect();
    for (bi, b) in f.blocks.iter().enumerate() {
        let inside = m.get(bi).copied().unwrap_or(false);
        let mut check = |u: VReg, at: u32| {
            let (db, dk) = def_at[u.0 as usize];
            if db == NONE {
                return;
            }
            let fine = inside && if db == bi as u32 { dk < at } else { dominates(db, bi as u32) };
            if !fine {
                ok[u.0 as usize] = false;
            }
        };
        for (k, i) in b.insts.iter().enumerate() {
            for_uses(i, |u| check(u, k as u32));
        }
        let mut tu = Vec::new();
        relax_backend::regalloc::term_uses(&b.term, &mut tu);
        for u in tu {
            check(u, u32::MAX);
        }
    }
    (0..nv as u32).filter(|v| ok[*v as usize]).collect()
}

/// Empties the blocks the entry no longer reaches (a fully unrolled loop's original body, which
/// only its last copy's folded back edge entered): passes that scan every block (slot
/// promotion, SROA) would otherwise still see their accesses. Returns whether any block emptied.
pub fn clear_unreachable(f: &mut Func) -> bool {
    let reach = relax_backend::regalloc::reachable(f);
    let mut any = false;
    for (bi, b) in f.blocks.iter_mut().enumerate() {
        if !reach[bi] && (!b.insts.is_empty() || !matches!(b.term, Term::Unreachable)) {
            b.insts.clear();
            b.pos.clear();
            b.term = Term::Unreachable;
            any = true;
        }
    }
    any
}

static MEMSET: std::sync::OnceLock<Sym> = std::sync::OnceLock::new();

/// The host memset (the runtime registers it once): zero_fill_loops calls it.
pub fn set_memset(memset: Sym) {
    let _ = MEMSET.set(memset);
}

fn zerofill_trace() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| {
        let _k = relax_session::phase::kept();
        std::env::var("RELAX_ZEROFILL_TRACE").ok()
    }).as_deref()
}

fn zerofill_dump_dir() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| {
        let _k = relax_session::phase::kept();
        std::env::var("RELAX_DUMP_DIR").ok()
    }).as_deref()
}

/// Counted loops that only store zeros over each element of an array become one memset (LLVM
/// LoopIdiomRecognize): a header `c = i < N; branch c -> B, X` (N a constant) and one body block
/// `B: off = i * S; p = a + off; stores of zero at p + k...; i += 1; jump H` whose stores cover
/// bytes 0..S of every element (a loop-invariant base `a`, `i` set to 0 outside the loop and read
/// nowhere else, nothing else in the body but constants it reads) is `memset(a, 0, N * S)` in the
/// header, which then jumps to X. `[T::default(); 64]` of an all-zero T (box3d's mover plane
/// buffer, 1792 bytes per collide_mover call) ran 64 iterations of 7 instructions. Fills under 128
/// bytes stay loops (unrolling and store merging make them a few wide stores). RELAX_OPT=-zerofill
/// off. Returns whether anything changed; the body is left unreachable (clear_unreachable).
pub fn zero_fill_loops(options: &relax_session::Options, f: &mut Func) -> bool {
    zero_fill_loops_with_analysis(options, f, &mut FuncAnalysis::new())
}

pub fn zero_fill_loops_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let changed = zero_fill_loops_in(options, f, a);
    a.apply_if(changed, PassMut::Cfg)
}

fn zero_fill_loops_in(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let Some(ms) = MEMSET.get().copied() else { return false };
    if relax_backend::stats::opt_off(options, "-zerofill") || f.blocks.len() < 3 {
        return false;
    }
    // a cheap screen: a zero vector / float / int constant stored in some loop body
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Store(..) | Inst::VStore(..))) && matches!(b.term, Term::Jump(_))) {
        return false;
    }
    // RELAX_ZEROFILL_TRACE=<fn name part>: the loops looked at, appended to
    // $RELAX_DUMP_DIR/zerofill.txt (stderr of compile threads is not kept)
    let tr = zerofill_trace().is_some_and(|w| f.name.contains(w));
    let mut log = String::new();
    let (_, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    // the block of each definition (the last one seen)
    let mut def_blk = vec![u32::MAX; nv];
    let mut kconst: Vec<Option<i64>> = vec![None; nv];
    let mut zero = vec![false; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            for_defs(i, |d| {
                ndef[d.0 as usize] += 1;
                def_blk[d.0 as usize] = bi as u32;
            });
            for_uses(i, |u| nuse[u.0 as usize] += 1);
            match *i {
                Inst::Iconst(d, k) => {
                    kconst[d.0 as usize] = Some(k);
                    zero[d.0 as usize] = k == 0;
                }
                Inst::Fconst(d, 0, _) | Inst::VConst(d, 0) => zero[d.0 as usize] = true,
                _ => {}
            }
        }
        match &b.term {
            Term::Branch(c, _, _) | Term::Switch(c, _) => nuse[c.0 as usize] += 1,
            Term::Ret(vs) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    let single_k = |v: VReg| if ndef[v.0 as usize] == 1 { kconst[v.0 as usize] } else { None };
    let mut changed = false;
    'next: for (h, m) in loops {
        let h = *h as usize;
        let members: Vec<usize> = (0..m.len()).filter(|b| m[*b]).collect();
        if tr {
            log.push_str(&format!("zero-fill {}: loop b{} blocks {:?}\n", f.name, h, members));
            for &bb in &members {
                log.push_str(&format!("  b{}: {:?} -> {:?}\n", bb, f.blocks[bb].insts, f.blocks[bb].term));
            }
        }
        if members.len() != 2 {
            continue;
        }
        let body = if members[0] == h { members[1] } else { members[0] };
        let Term::Branch(c, t, x) = f.blocks[h].term else { continue };
        if t as usize != body || m[x as usize] || nuse[c.0 as usize] != 1 || !matches!(f.blocks[body].term, Term::Jump(j) if j as usize == h) {
            continue;
        }
        let (iv, n) = match f.blocks[h].insts.as_slice() {
            [Inst::ICmp(Cond::Lt, false, d, i, n)] if *d == c => match single_k(*n) {
                Some(n) => (*i, n),
                None => continue,
            },
            [Inst::ICmpI(Cond::Lt, false, d, i, n)] if *d == c => (*i, *n),
            _ => continue,
        };
        // the counter: 0 outside the loop, + 1 in the body, read only by the loop
        if ndef[iv.0 as usize] != 2 || n <= 0 {
            continue;
        }
        let outside: Vec<u32> = preds[h].iter().copied().filter(|p| !m[*p as usize]).collect();
        let [pre] = outside.as_slice() else { continue };
        if !f.blocks[*pre as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(d, 0) if d == iv)) {
            continue;
        }
        let mut iv_uses = 0u32;
        let mut step = false;
        let (mut off, mut addr, mut base, mut stride): (Option<VReg>, Option<VReg>, Option<VReg>, Option<i64>) = (None, None, None, None);
        // a slot's address made in the body (Alloc remat leaves it there): (vreg, slot)
        let mut slot_base: Option<(VReg, u32)> = None;
        let mut spans: Vec<(i64, i64)> = Vec::new();
        let in_body = |v: VReg| def_blk[v.0 as usize] == body as u32 && ndef[v.0 as usize] == 1;
        for i in &f.blocks[body].insts {
            match *i {
                Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::VConst(d, _) if ndef[d.0 as usize] == 1 => {}
                Inst::SlotAddr(d, sl) if slot_base.is_none() && in_body(d) && nuse[d.0 as usize] == 1 => slot_base = Some((d, sl)),
                Inst::IBinI(IOp::Add, it, d, a, 1) if d == iv && a == iv && it.bits == 64 && !step => {
                    step = true;
                    iv_uses += 1;
                }
                Inst::IBin(IOp::Add, it, d, a, one) if d == iv && a == iv && it.bits == 64 && single_k(one) == Some(1) && !step => {
                    step = true;
                    iv_uses += 1;
                }
                Inst::IBin(IOp::Mul, it, d, a, s) if a == iv && off.is_none() && it.bits == 64 && in_body(d) => match single_k(s) {
                    Some(s) => {
                        off = Some(d);
                        stride = Some(s);
                        iv_uses += 1;
                    }
                    None => continue 'next,
                },
                Inst::IBinI(IOp::Mul, it, d, a, s) if a == iv && off.is_none() && it.bits == 64 && in_body(d) => {
                    off = Some(d);
                    stride = Some(s);
                    iv_uses += 1;
                }
                Inst::IBin(IOp::Add, it, d, a, b) if addr.is_none() && it.bits == 64 && in_body(d) && off.is_some() && (b == off.unwrap() || a == off.unwrap()) => {
                    let a = if b == off.unwrap() { a } else { b };
                    // the base: defined outside the loop, or the body's slot address
                    if a == iv || (def_blk[a.0 as usize] != u32::MAX && m[def_blk[a.0 as usize] as usize] && slot_base.map(|s| s.0) != Some(a)) {
                        continue 'next;
                    }
                    addr = Some(d);
                    base = Some(a);
                }
                Inst::Store(mm, p, k, z) if Some(p) == addr && zero[z.0 as usize] && ndef[z.0 as usize] == 1 => {
                    let size = match mm {
                        Mem::Int(b, _) => b as i64,
                        Mem::F32 => 4,
                        Mem::F64 => 8,
                    };
                    spans.push((k as i64, k as i64 + size));
                }
                Inst::VStore(p, k, z) if Some(p) == addr && zero[z.0 as usize] && ndef[z.0 as usize] == 1 => {
                    spans.push((k as i64, k as i64 + relax_backend::passes::vec_bytes(&f.vregs, z)));
                }
                _ => continue 'next,
            }
        }
        let (Some(off), Some(addr), Some(base), Some(stride)) = (off, addr, base, stride) else { continue };
        if !step || stride <= 0 || nuse[iv.0 as usize] != iv_uses + 1 {
            continue;
        }
        // the body's temporaries are read only in the body: off by addr, addr by the stores
        if nuse[off.0 as usize] != 1 || nuse[addr.0 as usize] as usize != spans.len() {
            continue;
        }
        let consts_local = f.blocks[body].insts.iter().all(|i| match *i {
            Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::VConst(d, _) => {
                let mut inner = 0u32;
                for j in &f.blocks[body].insts {
                    for_uses(j, |u| inner += (u == d) as u32);
                }
                inner == nuse[d.0 as usize]
            }
            _ => true,
        });
        if !consts_local {
            continue;
        }
        // the stores cover each element's bytes 0..stride exactly
        spans.sort();
        let mut covered = 0i64;
        for (lo, hi) in &spans {
            if *lo > covered || *hi > stride {
                continue 'next;
            }
            covered = covered.max(*hi);
        }
        if covered != stride {
            continue;
        }
        let Some(len) = n.checked_mul(stride) else { continue };
        if len < 128 {
            continue;
        }
        let tp = f.blocks[h].term_pos;
        let zr = f.vreg(Cls::I);
        let ln = f.vreg(Cls::I);
        let mut ins = Vec::new();
        let base = match slot_base {
            Some((sv, sl)) if sv == base => {
                let p = f.vreg(Cls::I);
                ins.push(Inst::SlotAddr(p, sl));
                p
            }
            _ => base,
        };
        ins.extend([Inst::Iconst(zr, 0), Inst::Iconst(ln, len), Inst::Call(Callee::Host(ms), vec![base, zr, ln], Vec::new())]);
        let hb = &mut f.blocks[h];
        hb.pos = vec![tp; ins.len()];
        hb.insts = ins;
        hb.term = Term::Jump(x);
        changed = true;
        if tr {
            log.push_str(&format!("  -> memset {} bytes\n", len));
        }
    }
    if tr {
        if let Some(d) = zerofill_dump_dir() {
            use std::io::Write;
            if let Ok(mut o) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{}/zerofill.txt", d)) {
                let _ = o.write_all(format!("zero-fill {}: {} loops\n{}", f.name, loops.len(), log).as_bytes());
            }
        }
    }
    changed
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&MEMSET, std::sync::OnceLock::new());
}

#[cfg(test)]
mod cond_store_tests {
    use super::*;
    use relax_backend::rir_eval::{self, Arg, EvalInput};
    use relax_session::Options;

    #[test]
    fn chunks_endpoint_and_remainder_guard_need_the_same_length() {
        let [n, k, rem, end, c] = [0, 1, 2, 3, 4].map(VReg);
        for remainder in [Inst::IBin(IOp::Rem, U64, rem, n, k), Inst::IBinI(IOp::And, U64, rem, n, 3)] {
            let mut b = Block {
                insts: vec![Inst::Iconst(k, 4), remainder, Inst::IBin(IOp::Sub, U64, end, n, rem),
                    Inst::ICmpI(Cond::Eq, false, c, rem, 0)],
                pos: vec![0; 4], term: Term::Branch(c, 1, 2), term_pos: 0, count: -1.0,
            };
            assert!(entry_congruence(&b, 1, n).implies(4, 0));
            assert!(!entry_congruence(&b, 2, n).implies(4, 0));
            assert!(entry_congruence(&b, 2, end).implies(4, 0));
            b.insts.insert(2, Inst::IBinI(IOp::Add, U64, n, n, 1));
            b.pos.insert(2, 0);
            assert!(!entry_congruence(&b, 1, n).implies(4, 0));
            assert!(!entry_congruence(&b, 2, end).implies(4, 0));
        }
    }

    #[test]
    fn unroll_requires_whole_groups_on_every_entry() {
        let mut scalar = Func::new("masked_trip".into(), 0);
        let [n, flag, i, again, sum] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        scalar.params = vec![n, flag];
        scalar.rets = vec![Cls::I];
        for _ in 0..5 { scalar.block(); }
        scalar.blocks[0].insts = vec![Inst::Iconst(sum, 0)];
        scalar.blocks[0].term = Term::Branch(flag, 1, 2);
        scalar.blocks[1].insts = vec![Inst::Iconst(i, 0), Inst::IBinI(IOp::And, U64, n, n, -4)];
        scalar.blocks[1].term = Term::Jump(3);
        scalar.blocks[2].term = Term::Jump(3);
        scalar.blocks[3].insts = vec![
            Inst::IBin(IOp::Add, U64, sum, sum, i),
            Inst::IBinI(IOp::Add, U64, i, i, 1),
            Inst::ICmp(Cond::Lt, false, again, i, n),
        ];
        scalar.blocks[3].term = Term::Branch(again, 3, 4);
        scalar.blocks[4].term = Term::Ret(vec![sum]);
        for start in [0, 1, 4] {
            scalar.blocks[2].insts = vec![
                Inst::Iconst(i, start), Inst::IBinI(IOp::Shr, U64, n, n, 2),
                Inst::IBinI(IOp::Shl, U64, n, n, 2),
            ];
            for b in &mut scalar.blocks { b.pos.resize(b.insts.len(), 0); }
            scalar.verify().unwrap();
            let mut f = scalar.clone();
            assert!(unroll_loops(&Options::default(), &mut f));
            f.verify().unwrap();
            // Only a misaligned second entry needs the remaining-count guard and tail.
            assert_eq!(f.blocks.len(), if start == 1 { 9 } else { 7 }, "{}", f.dump());
            for flag in 0..2 {
                for len in 0..20 {
                    let input = EvalInput { args: vec![Arg::I(len), Arg::I(flag)], bufs: vec![], ro: vec![] };
                    assert_eq!(rir_eval::eval(&f, &input), rir_eval::eval(&scalar, &input));
                }
            }
        }
    }

    #[test]
    fn carried_store_needs_the_seed_and_an_exact_backedge_address() {
        let mut f = Func::new("prefix".into(), 0);
        let [p, n, seed, iv, i, byte, next, old, val, test] = std::array::from_fn(|_| f.vreg(Cls::I));
        let word = Mem::Int(8, false);
        f.params.extend([p, n, seed]);
        for _ in 0..4 { f.block(); }
        f.blocks[0].insts = vec![Inst::Store(word, p, 0, seed), Inst::Iconst(iv, 0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![
            Inst::Mov(i, iv),
            Inst::IBinI(IOp::Shl, U64, byte, i, 3),
            Inst::IBinI(IOp::Add, U64, next, i, 1),
            Inst::Mov(iv, next),
            Inst::ICmp(Cond::Lt, false, test, i, n),
        ];
        f.blocks[1].term = Term::Branch(test, 2, 3);
        f.blocks[2].insts = vec![
            Inst::LoadX(word, old, p, byte, 0, 0),
            Inst::IBin(IOp::Add, U64, val, old, next),
            Inst::StoreX(word, p, next, 3, 0, val),
        ];
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret(Vec::new());
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        f.verify().unwrap();
        let mut folded = f.clone();
        assert!(forward_loop_store(&mut folded));
        folded.verify().unwrap();
        assert!(!folded.blocks[2].insts.iter().any(|i| matches!(i, Inst::LoadX(..))));
        assert!(!forward_loop_store(&mut folded));
        let mut rotated = f.clone();
        rotated.block();
        rotated.blocks[0].term = Term::Jump(4);
        rotated.blocks[4].term = Term::Branch(n, 1, 3);
        assert!(forward_loop_store(&mut rotated));
        rotated.verify().unwrap();
        for (bi, k, bad) in [
            (0, 0, Inst::Store(word, p, 8, seed)),
            (0, 1, Inst::Iconst(iv, 1)),
            (1, 1, Inst::IBinI(IOp::Shl, U32, byte, i, 3)),
            (1, 3, Inst::IBinI(IOp::Add, U64, iv, i, 2)),
            (2, 2, Inst::StoreX(word, p, next, 3, 8, val)),
        ] {
            let mut other = f.clone();
            other.blocks[bi].insts[k] = bad;
            assert!(!forward_loop_store(&mut other));
        }
        for clobber in [Inst::Store(word, p, 0, seed), Inst::Mov(p, n)] {
            let mut other = f.clone();
            other.blocks[1].insts.push(clobber);
            assert!(!forward_loop_store(&mut other));
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        for func in [&f, &folded, &rotated] {
            use relax_backend::standalone::{emit, Alloc};
            let code = emit(&Options::default(), func, Alloc::Thorough, &|_| None).unwrap();
            // SAFETY: the three word parameters match the generated function.
            let entry: relax_backend::host_fn_ptr!(fn(*mut u64, u64, u64)) = unsafe { std::mem::transmute(code.code.ptr()) };
            for n in 0..=8 {
                let mut row = [0; 9];
                // SAFETY: the loop accesses indices 0 through n and the code is live.
                unsafe { entry(row.as_mut_ptr(), n, 7) };
                assert_eq!(row, std::array::from_fn(|i| if i as u64 <= n { 7 + (i * (i + 1) / 2) as u64 } else { 0 }));
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Arm { Bounce, Divide, StrayLoad }

    /// `fn(p: *mut [f32; 2], v: *mut [f32; 2]) -> f32` over eight elements, as a particle step:
    /// `v.y += g; p.y += v.y; if p.y < 0.0 { p.y = -p.y; v.y = -v.y } e += v.y`, with the arm in
    /// its own block (b2) between the head (b1) and the latch (b3).
    fn bounce(noalias: bool, arm: Arm) -> Func {
        bounce_at(noalias, arm, false)
    }

    /// `fixed`: the two addresses are computed once in front of the loop (element 0 every time).
    fn bounce_at(noalias: bool, arm: Arm, fixed: bool) -> Func {
        let mut f = Func::new("bounce".into(), 0);
        let [p, v, i, off, pv, pp, c, more] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [zero, g, e, vy, vy2, py, py2, npy, l, nl, r, k] = std::array::from_fn(|_| f.vreg(Cls::F32));
        f.params.extend([p, v]);
        if noalias { f.noalias.extend([p, v]); }
        f.rets.push(Cls::F32);
        for _ in 0..5 { f.block(); }
        f.blocks[0].insts = vec![
            Inst::Iconst(i, 0),
            Inst::Fconst(zero, 0, false),
            Inst::Fconst(g, u64::from((-0.75f32).to_bits()), false),
            Inst::Fconst(e, 0, false),
            Inst::Fconst(k, u64::from(0.5f32.to_bits()), false),
        ];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![
            Inst::IBinI(IOp::Shl, U64_TY, off, i, 3),
            Inst::IBin(IOp::Add, U64_TY, pv, v, off),
            Inst::IBin(IOp::Add, U64_TY, pp, p, off),
            Inst::Load(Mem::F32, vy, pv, 4),
            Inst::FBin(FOp::Add, false, vy2, vy, g),
            Inst::Store(Mem::F32, pv, 4, vy2),
            Inst::Load(Mem::F32, py, pp, 4),
            Inst::FBin(FOp::Add, false, py2, py, vy2),
            Inst::Store(Mem::F32, pp, 4, py2),
            Inst::FCmp(Cond::Lt, false, c, py2, zero),
        ];
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks[2].insts = vec![
            Inst::FUnary(FUn::Neg, false, npy, py2),
            Inst::Store(Mem::F32, pp, 4, npy),
            match arm {
                Arm::StrayLoad => Inst::Load(Mem::F32, l, pv, 0), // the head stored nothing there
                _ => Inst::Load(Mem::F32, l, pv, 4),
            },
            match arm {
                Arm::Divide => Inst::FBin(FOp::Div, false, nl, l, k),
                _ => Inst::FUnary(FUn::Neg, false, nl, l),
            },
            Inst::Store(Mem::F32, pv, 4, nl),
        ];
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].insts = vec![
            Inst::Load(Mem::F32, r, pv, 4),
            Inst::FBin(FOp::Add, false, e, e, r),
            Inst::IBinI(IOp::Add, U64_TY, i, i, 1),
            Inst::ICmpI(Cond::Lt, false, more, i, 8),
        ];
        f.blocks[3].term = Term::Branch(more, 1, 4);
        f.blocks[4].term = Term::Ret(vec![e]);
        if fixed {
            let address: Vec<Inst> = f.blocks[1].insts.drain(..3).collect();
            f.blocks[0].insts.extend(address);
        }
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        f.verify().unwrap();
        f
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn fold_overwriting_arm_stores_collapses_bounce_diamond_into_single_block_loop() {
        use relax_backend::standalone::{emit, Alloc};
        let options = Options::default();
        let scalar = bounce(true, Arm::Bounce);
        let mut folded = scalar.clone();
        assert!(fold_overwriting_arm_stores(&options, &mut folded));
        folded.verify().unwrap();
        let head = &folded.blocks[1];
        assert!(matches!(head.term, Term::Branch(_, 1, 4)), "head, arm and latch are one self-loop:\n{}", folded.dump());
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Sel(..))).count(), 2, "one select per overwritten place");
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 2, "each place is stored once");
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 2, "the arm's and the latch's reloads read registers");
        assert!(folded.blocks[2].insts.is_empty() && folded.blocks[3].insts.is_empty());
        let blocks = folded.blocks.len();
        assert!(unroll_loops(&options, &mut folded), "the single block unrolls:\n{}", folded.dump());
        assert!(folded.blocks.len() > blocks);
        folded.verify().unwrap();
        let run = |f: &Func, p: &mut [f32; 16], v: &mut [f32; 16]| -> u32 {
            let code = emit(&options, f, Alloc::Thorough, &|_| None).unwrap();
            let entry: relax_backend::host_fn_ptr!(fn(*mut f32, *mut f32) -> f32) = unsafe { std::mem::transmute(code.code.ptr()) };
            unsafe { entry(p.as_mut_ptr(), v.as_mut_ptr()) }.to_bits()
        };
        // p.y after the step: positive, negative, both zeros, NaN, an infinity (y is every odd element)
        let ys = [3.0f32, 0.5, 0.75, -0.0, f32::NAN, f32::NEG_INFINITY, -7.25, 1.5];
        let vs = [0.0f32, 0.0, 0.75, 0.75, 1.0, 2.0, f32::NAN, -0.0];
        let fill = |ys: [f32; 8]| std::array::from_fn::<f32, 16, _>(|k| if k % 2 == 1 { ys[k / 2] } else { k as f32 });
        let (mut p0, mut v0, mut p1, mut v1) = (fill(ys), fill(vs), fill(ys), fill(vs));
        for round in 0..3 {
            let want = run(&scalar, &mut p0, &mut v0);
            let got = run(&folded, &mut p1, &mut v1);
            assert_eq!(got, want, "round {round}: the sum");
            assert_eq!(p1.map(f32::to_bits), p0.map(f32::to_bits), "round {round}: positions");
            assert_eq!(v1.map(f32::to_bits), v0.map(f32::to_bits), "round {round}: velocities");
        }
    }

    #[test]
    fn fold_overwriting_arm_stores_base_vreg_and_aliasing() {
        let mut options = Options::default();
        options.opt.push("+checkra".into());
        let mut scalar = bounce(false, Arm::Bounce);
        let Inst::IBin(_, _, pv, v, index) = scalar.blocks[1].insts[1] else { unreachable!() };
        let Inst::IBin(_, _, pp, p, _) = scalar.blocks[1].insts[2] else { unreachable!() };
        let [copy, arm_p, arm_v] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        let arm = &mut scalar.blocks[2].insts;
        // Recompute both addresses with the opposite operand order, including a copy of p.
        for i in arm.iter_mut() {
            if let Inst::Load(_, _, b, _) | Inst::Store(_, b, _, _) = i {
                *b = if *b == pp { arm_p } else { arm_v };
            }
        }
        arm.splice(0..0, [Inst::Mov(copy, p), Inst::IBin(IOp::Add, U64_TY, arm_p, index, copy),
            Inst::IBin(IOp::Add, U64_TY, arm_v, index, v)]);
        let py = scalar.vreg(Cls::F32);
        let tail = &mut scalar.blocks[3].insts;
        let Inst::FBin(_, _, sum, ..) = tail[1] else { unreachable!() };
        tail.splice(1..1, [Inst::Load(Mem::F32, py, pp, 4), Inst::FBin(FOp::Add, false, sum, sum, py)]);
        for (bi, b) in scalar.blocks.iter_mut().enumerate() {
            b.pos = (0..b.insts.len()).map(|k| (100 * bi + k) as u64).collect();
        }
        let mut folded = scalar.clone();
        assert!(fold_overwriting_arm_stores(&options, &mut folded));
        folded.verify().unwrap();
        let head = &folded.blocks[1];
        assert!(matches!(head.term, Term::Branch(_, 1, 4)), "head, arm and latch form one loop block");
        let n = scalar.blocks[1].insts.len();
        assert_eq!(head.insts[..n], scalar.blocks[1].insts, "potentially aliasing head stores stay in place");
        let tail_at = head.insts.len() - scalar.blocks[3].insts.len();
        assert_eq!(head.insts[tail_at..], scalar.blocks[3].insts, "both array loads survive the join");
        let expected_pos: Vec<_> = scalar.blocks[2].insts.iter().zip(&scalar.blocks[2].pos)
            .flat_map(|(i, &pos)| std::iter::repeat_n(pos, if matches!(i, Inst::Store(..)) { 3 } else { 1 })).collect();
        assert_eq!(head.pos[n..tail_at], expected_pos, "each conditional store expands at its original position");

        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            use relax_backend::standalone::{emit, Alloc};
            let run = |f: &Func, alias| {
                let code = emit(&options, f, Alloc::Thorough, &|_| None).unwrap();
                let step: relax_backend::host_fn_ptr!(fn(*mut f32, *mut f32) -> f32) = unsafe { std::mem::transmute(code.code.ptr()) };
                let mut pos: [f32; 16] = std::array::from_fn(|k| k as f32 - 7.0);
                let mut vel: [f32; 16] = std::array::from_fn(|k| k as f32 * 0.125);
                let p = pos.as_mut_ptr();
                let v = if alias { p } else { vel.as_mut_ptr() };
                let sum = unsafe { step(p, v) };
                (sum.to_bits(), pos.map(f32::to_bits), vel.map(f32::to_bits))
            };
            for alias in [false, true] {
                assert_eq!(run(&folded, alias), run(&scalar, alias), "array contents and both latch reads, alias={alias}");
            }
        }

        // vec_step has a private velocity array. Its stores can move past accesses to p.
        let mut private = scalar.clone();
        let input = private.vreg(Cls::I);
        private.params[1] = input;
        let slot = private.slot(64, 8);
        private.blocks[0].insts.extend([Inst::SlotAddr(v, slot), Inst::Copy(v, input, 64)]);
        private.blocks[0].pos.extend([0; 2]);
        assert!(fold_overwriting_arm_stores(&options, &mut private));
        private.verify().unwrap();
        let insts = &private.blocks[1].insts;
        let stores: Vec<_> = insts.iter().enumerate().filter(|(_, i)| matches!(i, Inst::Store(..))).collect();
        assert_eq!(stores.len(), 2);
        for (k, store) in stores {
            assert!(matches!((store, &insts[k - 1]), (Inst::Store(_, b, 4, val), Inst::Sel(d, ..))
                if (*b == pp || *b == pv) && val == d), "the head store moved to its select");
        }
        assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 2, "only the head's original loads remain");
        assert!(unroll_loops(&options, &mut private), "the private-slot loop unrolls");

        let mut disabled = bounce(true, Arm::Bounce);
        options.no_noalias = true;
        assert!(fold_overwriting_arm_stores(&options, &mut disabled));
        assert_eq!(disabled.blocks[1].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 4,
            "disabling noalias keeps both unconditional stores");
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn subword_arm_and_latch_forwarding_extends_dirty_i8_and_u8() {
        use relax_backend::standalone::{emit, Alloc};
        let options = Options::default();
        for signed in [false, true] {
            let byte = Mem::Int(1, signed);
            let word = Mem::Int(8, false);
            let mut f = Func::new("bytes".into(), 0);
            let [p, take, base, old, new, fixed, a, b, sum, x, y, z] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.extend([p, take]);
            f.rets.push(Cls::I);
            for _ in 0..3 { f.block(); }
            f.blocks[0].insts.extend([
                Inst::Mov(base, p), Inst::Iconst(old, 0x1234_5681), Inst::Iconst(new, 0x2345_6792),
                Inst::Iconst(fixed, 0x3456_78a3), Inst::Store(byte, base, 1, fixed),
                Inst::Store(byte, base, 0, old), Inst::Store(word, base, 8, take),
            ]);
            f.blocks[0].term = Term::Branch(take, 1, 2);
            f.blocks[1].insts.extend([
                Inst::Store(byte, base, 0, new), Inst::Load(byte, a, base, 0), Inst::Load(byte, b, base, 1),
                Inst::IBin(IOp::Add, U64_TY, sum, a, b), Inst::Store(word, base, 8, sum),
            ]);
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].insts.extend([
                Inst::Load(byte, x, base, 0), Inst::Load(byte, y, base, 1), Inst::Load(word, z, base, 8),
                Inst::IBin(IOp::Add, U64_TY, z, z, x), Inst::IBin(IOp::Add, U64_TY, z, z, y),
            ]);
            f.blocks[2].term = Term::Ret(vec![z]);
            for block in &mut f.blocks { block.pos.resize(block.insts.len(), 0); }
            let mut clobbered = f.clone();
            clobbered.blocks[2].insts.insert(0, Inst::Iconst(fixed, 0));
            clobbered.blocks[2].pos.insert(0, 0);
            assert!(fold_overwriting_arm_stores(&options, &mut clobbered));
            assert!(clobbered.blocks[0].insts.contains(&Inst::Load(byte, y, base, 1)), "the head's value was redefined");

            assert!(fold_overwriting_arm_stores(&options, &mut f));
            f.verify().unwrap();
            for dst in [a, b, x, y] {
                assert!(f.blocks[0].insts.iter().any(|i| matches!(i,
                    Inst::Conv(Conv::IntToInt(ty), d, _) if *d == dst && ty.bits == 8 && ty.signed == signed)));
            }
            let code = emit(&options, &f, Alloc::Thorough, &|_| None).unwrap();
            let run: relax_backend::host_fn_ptr!(fn(*mut i64, i64) -> i64) = unsafe { std::mem::transmute(code.code.ptr()) };
            let extend = |v: u8| if signed { i64::from(v as i8) } else { i64::from(v) };
            for take in [0, 1] {
                let mut words = [0i64; 2];
                let got = unsafe { run(words.as_mut_ptr(), take) };
                let bytes = extend(if take == 1 { 0x92 } else { 0x81 }) + extend(0xa3);
                assert_eq!(words[1], bytes * take, "arm reads, signed={signed}, take={take}");
                assert_eq!(got, bytes + words[1], "latch reads, signed={signed}, take={take}");
            }
        }
    }

    #[test]
    fn recomputed_indexed_slot_folds_against_loaded_root_and_unrolls() {
        let options = Options::default();
        let mut f = bounce(false, Arm::Bounce);
        let Inst::IBin(_, _, pv, v, index) = f.blocks[1].insts[1] else { unreachable!() };
        let Inst::IBin(_, _, pp, ..) = f.blocks[1].insts[2] else { unreachable!() };
        let Inst::Load(m, vy, _, _) = f.blocks[1].insts[3] else { unreachable!() };
        let [entry_slot, head_slot, arm_slot, arm_ptr, arm_y, tail_slot, tail_ptr, indirect] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F32);
        let [px, vx] = std::array::from_fn(|_| f.vreg(Cls::F32));
        let [slot_x, ptr_x] = std::array::from_fn(|_| f.vreg(Cls::I));
        let s = f.slot(64, 8);
        let p = std::mem::replace(&mut f.params[0], indirect);
        f.blocks[0].insts.extend([Inst::SlotAddr(entry_slot, s), Inst::Copy(entry_slot, v, 64), Inst::Load(Mem::Int(8, false), p, indirect, 0)]);
        f.blocks[1].insts[1] = Inst::IBin(IOp::Add, U64_TY, pv, head_slot, index);
        f.blocks[1].insts.insert(1, Inst::SlotAddr(head_slot, s));
        f.blocks[1].insts.insert(5, Inst::Store(m, pv, 0, vy)); // x survives both arms
        // Moving the y store past this read of x requires comparing byte ranges
        // on two independently computed pointers into the same slot.
        f.blocks[1].insts.extend([Inst::SlotAddr(slot_x, s), Inst::IBin(IOp::Add, U64_TY, ptr_x, slot_x, index),
            Inst::Load(m, vx, ptr_x, 0), Inst::Load(m, px, pp, 0), Inst::FBin(FOp::Add, false, px, px, vx), Inst::Store(m, pp, 0, px)]);
        let arm = &mut f.blocks[2].insts;
        for i in arm.iter_mut() {
            match i {
                Inst::Load(_, _, b, o) | Inst::Store(_, b, o, _) if *b == pv => { *b = arm_y; *o = 0; }
                _ => {}
            }
        }
        arm.splice(2..2, [Inst::SlotAddr(arm_slot, s), Inst::IBin(IOp::Add, U64_TY, arm_ptr, index, arm_slot),
            Inst::IBinI(IOp::Add, U64_TY, arm_y, arm_ptr, 4)]);
        let tail = &mut f.blocks[3].insts;
        let Inst::Load(_, r, _, _) = tail[0] else { unreachable!() };
        tail[0] = Inst::Load(m, r, tail_ptr, 4);
        tail.splice(0..0, [Inst::SlotAddr(tail_slot, s), Inst::IBin(IOp::Add, U64_TY, tail_ptr, tail_slot, index),
            Inst::Load(m, x, tail_ptr, 0)]);
        // Accumulate both components' squared length into the energy.
        let Inst::FBin(_, _, e, _, _) = tail[4] else { unreachable!() };
        tail.splice(4..5, [Inst::FBin(FOp::Mul, false, r, r, r), Inst::FBin(FOp::Mul, false, x, x, x),
            Inst::FBin(FOp::Add, false, e, e, r), Inst::FBin(FOp::Add, false, e, e, x)]);
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let original = f.clone();
        let mut escaped = f.clone();
        escaped.blocks[0].insts.push(Inst::Call(Callee::Fn(7), vec![entry_slot], vec![]));
        escaped.blocks[0].pos.push(0);
        assert!(fold_overwriting_arm_stores(&options, &mut escaped));
        assert_eq!(escaped.blocks[1].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 6,
            "a published slot may alias the loaded pointer, so all four head stores stay");
        assert!(fold_overwriting_arm_stores(&options, &mut f));
        f.verify().unwrap();
        let head = &f.blocks[1].insts;
        assert!(head.contains(&Inst::Mov(x, vy)), "the latch reads the surviving x store");
        assert_eq!(head.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 4, "arm and latch both reuse the head's addresses");
        assert!(head.iter().any(|i| matches!(i, Inst::Store(_, b, 4, _) if *b == pv)), "the merged store uses the head base");
        assert!((33..=44).contains(&head.len()), "folded size {}", head.len());
        assert!(unroll_loops(&options, &mut f));
        f.verify().unwrap();
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            use relax_backend::standalone::{emit, Alloc};
            let run = |func: &Func| {
                let code = emit(&options, func, Alloc::Thorough, &|_| None).unwrap();
                let step: relax_backend::host_fn_ptr!(fn(*const *mut f32, *const f32) -> f32) = unsafe { std::mem::transmute(code.code.ptr()) };
                let mut pos: [f32; 16] = std::array::from_fn(|i| i as f32 - 8.0);
                let vel: [f32; 16] = std::array::from_fn(|i| i as f32 * 0.125);
                let energy = unsafe { step(&pos.as_mut_ptr(), vel.as_ptr()) };
                (energy.to_bits(), pos.map(f32::to_bits))
            };
            assert_eq!(run(&f), run(&original), "unrolling preserves the energy and all position fields across both arms");
        }
    }

    #[test]
    fn unreachable_slotaddr_cannot_supply_a_root_or_disqualify_an_arm_temp() {
        let options = Options::default();
        for noalias in [false, true] {
            let mut f = bounce(noalias, Arm::Bounce);
            let Inst::IBin(_, _, pv, ..) = f.blocks[1].insts[1] else { unreachable!() };
            let Inst::FUnary(_, _, tmp, _) = f.blocks[2].insts[0] else { unreachable!() };
            let s = f.slot(64, 8);
            let dead = f.block() as usize;
            if noalias {
                f.blocks[dead].insts.push(Inst::Mov(tmp, tmp));
            } else {
                // pv is actually loaded-root + index; the two arrays can coincide.
                f.blocks[dead].insts.push(Inst::SlotAddr(pv, s));
            }
            assert!(fold_overwriting_arm_stores(&options, &mut f));
            assert_eq!(f.blocks[1].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), if noalias { 2 } else { 4 },
                "only reachable definitions determine whether the head stores can move");
        }
    }

    #[test]
    fn fold_overwriting_arm_stores_rejects_trapping_div_and_unknown_load_in_arm() {
        for arm in [Arm::Divide, Arm::StrayLoad] {
            let mut f = bounce(true, arm);
            let before = f.dump();
            assert!(!fold_overwriting_arm_stores(&Options::default(), &mut f));
            assert_eq!(f.dump(), before);
        }
        // A head read at the same address makes the arm read safe to speculate. It cannot
        // authorize a write, and neither a call nor a changed address preserves its proof.
        let options = Options::default();
        let mut read = bounce(false, Arm::StrayLoad);
        let Inst::Load(m, _, pv, _) = read.blocks[2].insts[2] else { unreachable!() };
        let witness = read.vreg(Cls::F32);
        read.blocks[1].insts.push(Inst::Load(m, witness, pv, 0));
        read.blocks[1].pos.push(0);
        for invalidate in [Inst::Call(Callee::Fn(7), vec![], vec![]), Inst::Mov(pv, read.params[0])] {
            let mut f = read.clone();
            f.blocks[1].insts.push(invalidate);
            f.blocks[1].pos.push(0);
            assert!(!fold_overwriting_arm_stores(&options, &mut f));
        }
        let mut no_write = read.clone();
        let Inst::Store(_, b, off, _) = no_write.blocks[1].insts[5] else { unreachable!() };
        let loaded = no_write.vreg(Cls::F32);
        no_write.blocks[1].insts[5] = Inst::Load(m, loaded, b, off);
        assert!(!fold_overwriting_arm_stores(&options, &mut no_write), "the arm write needs an unconditional write");
        assert!(fold_overwriting_arm_stores(&options, &mut read), "the unconditional read suffices for an arm read");
        // one fixed place updated every time round keeps its branch: a recurrence through memory
        let mut f = bounce_at(true, Arm::Bounce, true);
        let before = f.dump();
        assert!(!fold_overwriting_arm_stores(&Options::default(), &mut f));
        assert_eq!(f.dump(), before);
    }

    #[test]
    fn fold_overwriting_arm_stores_respects_toggle() {
        let mut options = Options::default();
        options.opt = vec!["-condstore".into()];
        let mut f = bounce(true, Arm::Bounce);
        let before = f.dump();
        assert!(!fold_overwriting_arm_stores(&options, &mut f));
        assert_eq!(f.dump(), before);
        // the pass runs from vectorize_reductions: there too only without the token
        let selects = |f: &Func| f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::Sel(..))).count();
        vectorize_reductions(&options, &mut f);
        assert_eq!((selects(&f), &f.blocks[1].term), (0, &Term::Branch(VReg(6), 2, 3)), "{}", f.dump());
        let mut on = bounce(true, Arm::Bounce);
        assert!(vectorize_reductions(&Options::default(), &mut on));
        assert_eq!(selects(&on), 2);
    }
}

/// Eliminate overwritten writes to private stack slots after address-mode selection.
pub fn dead_slot_init(options: &relax_session::Options, f: &mut Func) -> bool {
    if f.slots.is_empty() || relax_backend::stats::opt_off(options, "-deadinit") {
        return false;
    }
    slot_init::eliminate(f, MEMSET.get().copied())
}

mod slot_init {
    use super::*;
    use relax_backend::passes::{mem_size, slot_scan, vec_bytes, SlotScan};
    use relax_backend::regalloc::{natural_loops, preds_of, reachable, term_uses};

    fn fill_args(i: &Inst, memset: Option<Sym>) -> Option<(VReg, VReg)> {
        if let Inst::Call(Callee::Host(s), args, rets) = i {
            if Some(*s) == memset && rets.is_empty() {
                if let [p, _, len] = args[..] { return Some((p, len)); }
            }
        }
        None
    }

    /// May-alias follows all definitions, including mutable cursors. Conflicting
    /// roots disqualify both slots, so a single representative per vreg suffices.
    fn slot_taint(f: &Func, reach: &[bool], memset: Option<Sym>) -> (Vec<Option<u32>>, Vec<bool>) {
        let mut taint = vec![None; f.vregs.len()];
        let mut escaped: Vec<bool> = f.slots.iter().map(|s| s.arg).collect();
        let live = || f.blocks.iter().zip(reach).filter_map(|(b, r)| r.then_some(b));
        let mut derives = vec![Vec::new(); f.vregs.len()];
        let mut pending = Vec::new();
        for i in live().flat_map(|b| &b.insts) {
            match *i {
                Inst::SlotAddr(d, s) => pending.push((d, s)),
                Inst::Mov(d, a) => derives[a.0 as usize].push(d),
                Inst::IBinI(IOp::Add | IOp::Sub, t, d, a, _) |
                Inst::IBin(IOp::Sub, t, d, a, _) if t.bits == 64 => derives[a.0 as usize].push(d),
                Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, d, a, b) | Inst::Sel(d, _, a, b) => {
                    derives[a.0 as usize].push(d);
                    derives[b.0 as usize].push(d);
                }
                _ => {}
            }
        }
        // Each vreg forwards its first root once, including around a cursor cycle.
        while let Some((v, s)) = pending.pop() {
            let at = v.0 as usize;
            if let Some(old) = taint[at] {
                if old != s {
                    escaped[old as usize] = true;
                    escaped[s as usize] = true;
                }
            } else {
                taint[at] = Some(s);
                pending.extend(derives[at].iter().map(|&d| (d, s)));
            }
        }
        let mut escape = |v: VReg| {
            if let Some(s) = taint[v.0 as usize] { escaped[s as usize] = true; }
        };
        let mut uses = Vec::new();
        for b in live() {
            for i in &b.insts {
                match *i {
                    Inst::Load(..) | Inst::VLoad(..) | Inst::Copy(..) | Inst::Mov(..) |
                    Inst::ICmp(..) | Inst::ICmpI(..) => {}
                    Inst::Store(_, _, _, v) | Inst::VStore(_, _, v) |
                    Inst::LoadX(_, _, _, v, ..) | Inst::VLoadX(_, _, v, ..) |
                    Inst::VGather(_, _, v) | Inst::Sel(_, v, _, _) => escape(v),
                    Inst::StoreX(_, _, idx, _, _, v) | Inst::VStoreX(_, idx, _, _, v) => {
                        escape(idx);
                        escape(v);
                    }
                    Inst::IBinI(IOp::Add | IOp::Sub, t, ..) | Inst::IBin(IOp::Add, t, ..)
                        if t.bits == 64 => {}
                    Inst::IBin(IOp::Sub, t, _, _, sub) if t.bits == 64 => escape(sub),
                    Inst::Call(_, ref args, _) if fill_args(i, memset).is_some() => {
                        escape(args[1]);
                        escape(args[2]);
                    }
                    _ => i.for_uses(&mut escape),
                }
            }
            uses.clear();
            term_uses(&b.term, &mut uses);
            uses.iter().copied().for_each(&mut escape);
        }
        (taint, escaped)
    }

    type Span = (i64, i64);
    type Site = (usize, usize);

    struct Slots {
        exact: SlotScan,
        taint: Vec<Option<u32>>,
        escaped: Vec<bool>,
    }

    impl Slots {
        fn may(&self, v: VReg) -> Option<u32> { self.taint[v.0 as usize] }

        fn span(&self, base: VReg, offset: i32, bytes: i64) -> Option<(u32, Span)> {
            let (s, k) = self.exact.vs[base.0 as usize];
            if self.may(base) != Some(s) || self.escaped[s as usize] || bytes <= 0 { return None; }
            let lo = k.checked_add(i64::from(offset))?;
            (lo >= 0).then_some((s, (lo, lo.checked_add(bytes)?)))
        }
    }

    fn subtract(spans: &mut Vec<Span>, (lo, hi): Span) {
        let mut right = None;
        spans.retain_mut(|(a, b)| {
            if *b <= lo || *a >= hi { return true; }
            if *a < lo {
                if *b > hi { right = Some((hi, *b)); }
                *b = lo;
            } else {
                *a = hi;
            }
            *a < *b
        });
        if let Some(r) = right {
            let at = spans.partition_point(|p| p.0 < r.0);
            spans.insert(at, r);
        }
    }

    /// Union the write into the sorted disjoint intervals. Return whether all its
    /// bytes already had a later write with no intervening read.
    fn overwrite(spans: &mut Vec<Span>, (lo, hi): Span) -> bool {
        let at = spans.partition_point(|p| p.1 < lo);
        let end = at + spans[at..].partition_point(|p| p.0 <= hi);
        if at == end {
            spans.insert(at, (lo, hi));
        } else {
            if spans[at].0 <= lo && hi <= spans[at].1 { return true; }
            spans[at] = (lo.min(spans[at].0), hi.max(spans[end - 1].1));
            spans.drain(at + 1..end);
        }
        false
    }

    fn load(vregs: &[Cls], i: &Inst) -> Option<(VReg, i32, i64)> {
        match *i {
            Inst::Load(m, _, p, k) => Some((p, k, mem_size(m).into())),
            Inst::VLoad(d, p, k) => Some((p, k, vec_bytes(vregs, d))),
            _ => None,
        }
    }

    fn store(vregs: &[Cls], i: &Inst) -> Option<(VReg, i32, i64)> {
        match *i {
            Inst::Store(m, p, k, _) => Some((p, k, mem_size(m).into())),
            Inst::VStore(p, k, v) => Some((p, k, vec_bytes(vregs, v))),
            _ => None,
        }
    }

    fn indexed_read(i: &Inst) -> Option<VReg> {
        match *i {
            Inst::LoadX(_, _, p, ..) | Inst::VLoadX(_, p, ..) | Inst::VGather(_, p, _) | Inst::VMaskLoad(_, p, ..) => Some(p),
            _ => None,
        }
    }

    struct Defs {
        count: Vec<usize>,
        site: Vec<Option<Site>>,
        constant: Vec<Option<i64>>,
    }

    impl Defs {
        fn new(f: &Func, reach: &[bool]) -> Self {
            let n = f.vregs.len();
            let mut d = Self { count: vec![0; n], site: vec![None; n], constant: vec![None; n] };
            for p in &f.params { d.count[p.0 as usize] += 1; }
            for (bi, b) in f.blocks.iter().enumerate().filter(|(b, _)| reach[*b]) {
                for (ii, i) in b.insts.iter().enumerate() {
                    i.for_defs(|v| {
                        let j = v.0 as usize;
                        d.count[j] += 1;
                        d.site[j] = Some((bi, ii));
                        d.constant[j] = match *i {
                            Inst::Iconst(_, k) if d.count[j] == 1 => Some(k),
                            _ => None,
                        };
                    });
                }
            }
            d
        }

        fn value(&self, path: &FxHashMap<VReg, i64>, v: VReg) -> Option<i64> {
            path.get(&v).copied().or(self.constant[v.0 as usize])
        }

        fn transfer(&self, path: &mut FxHashMap<VReg, i64>, i: &Inst) {
            let val = |v| self.value(path, v);
            let fact = match *i {
                Inst::Iconst(d, k) => Some((d, k)),
                Inst::Mov(d, a) => val(a).map(|k| (d, k)),
                Inst::IBinI(op @ (IOp::Add | IOp::Sub), t, d, a, k) => val(a).map(|v| {
                    (d, extend_const(if op == IOp::Add { v.wrapping_add(k) } else { v.wrapping_sub(k) }, t))
                }),
                Inst::ICmpI(cc, sg, d, a, k) => val(a).map(|v| (d, cmp_holds(cc, sg, v, k) as i64)),
                Inst::ICmp(cc, sg, d, a, b) => val(a).zip(val(b)).map(|(x, y)| (d, cmp_holds(cc, sg, x, y) as i64)),
                _ => None,
            };
            i.for_defs(|v| { path.remove(&v); });
            if let Some((v, k)) = fact { path.insert(v, k); }
        }
    }

    /// First pass within a block. Record exact fill sizes at the call's position:
    /// a later assignment to a mutable length cannot change an earlier call.
    fn local_writes(vregs: &[Cls], b: &Block, slots: &Slots, defs: &Defs, memset: Option<Sym>,
                    mut dead: impl FnMut(usize), mut candidate: impl FnMut(usize, u32, i64)) {
        let mut fills = FxHashMap::default();
        if b.insts.iter().any(|i| fill_args(i, memset).is_some()) {
            let mut path = FxHashMap::default();
            for (ii, i) in b.insts.iter().enumerate() {
                if let Some((p, len)) = fill_args(i, memset) {
                    if let Some(span) = defs.value(&path, len).and_then(|n| slots.span(p, 0, n)) {
                        fills.insert(ii, span);
                    }
                }
                defs.transfer(&mut path, i);
            }
        }
        let mut killed: FxHashMap<u32, Vec<Span>> = FxHashMap::default();
        for (ii, i) in b.insts.iter().enumerate().rev() {
            if let Some(&(s, span)) = fills.get(&ii) {
                if overwrite(killed.entry(s).or_default(), span) { dead(ii); }
                else if span.0 == 0 { candidate(ii, s, span.1); }
            } else if let Some((p, k, n)) = store(vregs, i) {
                if let Some((s, span)) = slots.span(p, k, n) {
                    if overwrite(killed.entry(s).or_default(), span) { dead(ii); }
                }
            } else if let Some((p, k, n)) = load(vregs, i) {
                if let Some(spans) = slots.may(p).and_then(|s| killed.get_mut(&s)) {
                    if let Some((_, span)) = slots.span(p, k, n) { subtract(spans, span); }
                    else { spans.clear(); }
                }
            } else if let Some(p) = indexed_read(i) {
                if let Some(s) = slots.may(p) { killed.remove(&s); }
            } else if let Inst::Copy(dst, src, n) = *i {
                let read = slots.may(src);
                if let Some(s) = read { killed.remove(&s); }
                if let Some((s, span)) = slots.span(dst, 0, i64::from(n)) {
                    if Some(s) != read { overwrite(killed.entry(s).or_default(), span); }
                }
            } else if let Inst::Call(_, args, _) = i {
                for s in args.iter().filter_map(|v| slots.may(*v)) { killed.remove(&s); }
            }
        }
    }

    fn defines(i: &Inst, v: VReg) -> bool {
        let mut yes = false;
        i.for_defs(|d| yes |= d == v);
        yes
    }

    struct Iteration<'a> {
        f: &'a Func,
        member: &'a [bool],
        blocks: Vec<usize>,
        header: usize,
        latch: usize,
        exit: usize,
        test: usize,
        stay: bool,
        rotated: bool,
    }

    impl<'a> Iteration<'a> {
        fn new(f: &'a Func, member: &'a [bool], header: usize, slots: &Slots, s: u32) -> Option<Self> {
            let blocks: Vec<_> = (0..member.len()).filter(|&b| member[b]).collect();
            let mut latches = blocks.iter().copied().filter(|&b| f.blocks[b].term.succs().any(|t| t as usize == header));
            let latch = latches.next()?;
            if latches.next().is_some() { return None; }
            let rotated = !matches!(f.blocks[latch].term, Term::Jump(_));
            let test = if rotated { latch } else { header };
            let Term::Branch(_, t, e) = f.blocks[test].term else { return None };
            let stay = member[t as usize];
            let (inside, exit) = if stay { (t, e) } else { (e, t) };
            if !member[inside as usize] || member[exit as usize] || rotated && inside as usize != header {
                return None;
            }

            // Cutting the back edge must leave a DAG. An irreducible inner cycle
            // could otherwise execute a mandatory write or IV step more than once.
            let mut indegree = vec![0; member.len()];
            for &b in &blocks {
                let term = &f.blocks[b].term;
                if matches!(term, Term::Invoke(..) | Term::Switch(..) | Term::Resume) { return None; }
                for n in term.succs() {
                    if member[n as usize] {
                        if n as usize != header { indegree[n as usize] += 1; }
                    } else if b != test || n != exit {
                        let tail = &f.blocks[n as usize];
                        if !matches!(tail.term, Term::Unreachable) { return None; }
                        for i in &tail.insts {
                            let mut observes = false;
                            i.for_uses(|v| observes |= slots.may(v) == Some(s));
                            if observes { return None; }
                        }
                    }
                }
            }
            let mut ready = vec![header];
            let mut count = 0;
            while let Some(b) = ready.pop() {
                count += 1;
                for n in f.blocks[b].term.succs().map(|n| n as usize) {
                    if member[n] && n != header {
                        indegree[n] -= 1;
                        if indegree[n] == 0 { ready.push(n); }
                    }
                }
            }
            if count != blocks.len() { return None; }
            Some(Self { f, member, blocks, header, latch, test, exit: exit as usize, stay, rotated })
        }

        // Reachability within ONE iteration, optionally skipping one block.
        fn reaches(&self, from: usize, to: usize, skip: Option<usize>) -> bool {
            let mut seen = vec![false; self.member.len()];
            let mut stack = vec![from];
            while let Some(b) = stack.pop() {
                if Some(b) == skip || seen[b] { continue; }
                if b == to { return true; }
                seen[b] = true;
                stack.extend(self.f.blocks[b].term.succs().map(|t| t as usize)
                    .filter(|&n| n != self.header && self.member[n]));
            }
            false
        }

        fn must_exec(&self, b: usize) -> bool { !self.reaches(self.header, self.latch, Some(b)) }

        // a has executed at b, even if b lies on an arm which never returns.
        fn dominates_site(&self, a: Site, b: Site) -> bool {
            if a.0 == b.0 { a.1 < b.1 } else { !self.reaches(self.header, b.0, Some(a.0)) }
        }

        fn before_step(&self, use_at: Site, step: Site) -> bool {
            if use_at.0 == step.0 { use_at.1 < step.1 } else { !self.reaches(step.0, use_at.0, None) }
        }

        fn iv_step(&self, iv: VReg) -> Option<(Site, IntTy, i64)> {
            let mut found = None;
            for &b in &self.blocks {
                let insts = &self.f.blocks[b].insts;
                for (ii, i) in insts.iter().enumerate().filter(|(_, i)| defines(i, iv)) {
                    if found.is_some() || !self.must_exec(b) { return None; }
                    let op = match *i {
                        Inst::Mov(_, tmp) => insts[..ii].iter().rev().find(|i| defines(i, tmp))?,
                        _ => i,
                    };
                    let Inst::IBinI(kind @ (IOp::Add | IOp::Sub), ty, _, src, k) = *op else { return None };
                    if src != iv || ty.bits != 64 || k == 0 { return None; }
                    let step = if kind == IOp::Add { k } else { k.checked_neg()? };
                    found = Some(((b, ii), ty, step));
                }
            }
            found
        }

        fn trips(&self, defs: &Defs, path: &FxHashMap<VReg, i64>) -> Option<u64> {
            let block = &self.f.blocks[self.test];
            let Term::Branch(cond, _, _) = block.term else { return None };
            let (ii, cmp) = block.insts.iter().enumerate().rev().find(|(_, i)| defines(i, cond))?;
            let (cc, sg, iv, bound) = match *cmp {
                Inst::ICmpI(cc, sg, _, iv, k) => (cc, sg, iv, k),
                Inst::ICmp(cc, sg, _, iv, bv) => {
                    // A path constant at entry is only a loop bound if it stays constant.
                    if defs.constant[bv.0 as usize].is_none() && self.blocks.iter()
                        .any(|&b| self.f.blocks[b].insts.iter().any(|i| defines(i, bv))) { return None; }
                    (cc, sg, iv, defs.value(path, bv)?)
                }
                _ => return None,
            };
            let ((b, step_at), ty, delta) = self.iv_step(iv)?;
            if self.rotated && b == self.test && step_at >= ii || !self.rotated && b == self.header {
                return None;
            }
            let mut v = defs.value(path, iv)?;
            let mut n = 0;
            loop {
                if (n > 0 || !self.rotated) && cmp_holds(cc, sg, v, bound) != self.stay {
                    return (n != 0).then_some(n);
                }
                if n == 4096 { return None; }
                v = extend_const(v.wrapping_add(delta), ty);
                n += 1;
            }
        }

        fn prefix(&self, slots: &Slots, s: u32, hi: i64, defs: &Defs,
                  path: &FxHashMap<VReg, i64>) -> Option<i64> {
            let trips = self.trips(defs, path)? as i64;
            for &b in &self.blocks {
                for (ii, i) in self.f.blocks[b].insts.iter().enumerate() {
                    let Inst::StoreX(mem, p, idx, shift, 0, _) = *i else { continue };
                    let width = i64::from(mem_size(mem));
                    if slots.exact.vs[p.0 as usize] != (s, 0) || 1i64.checked_shl(shift.into()) != Some(width)
                        || !self.must_exec(b) { continue; }
                    let snapshot = defs.site[idx.0 as usize].filter(|&(sb, _)|
                        defs.count[idx.0 as usize] == 1 && self.member[sb])
                        .and_then(|at| match self.f.blocks[at.0].insts[at.1] {
                            Inst::Mov(_, v) => Some((at, v)), _ => None,
                        });
                    let iv = snapshot.map_or(idx, |(_, v)| v);
                    let Some((step, _, 1)) = self.iv_step(iv) else { continue };
                    let Some(start) = defs.value(path, iv).filter(|k| *k >= 0) else { continue };
                    let first = start.checked_mul(width)?;
                    if first > hi { continue; }
                    if let Some((snap, _)) = snapshot {
                        if !self.must_exec(snap.0) || !self.before_step(snap, step) { continue; }
                    }
                    let pre_index = |at| match snapshot {
                        Some((snap, _)) => self.dominates_site(snap, at),
                        None => self.before_step(at, step),
                    };
                    if !pre_index((b, ii)) { continue; }
                    let reads_safe = self.blocks.iter().all(|&lb| self.f.blocks[lb].insts.iter()
                        .enumerate().all(|(li, ins)| {
                            if let Inst::LoadX(m, _, base, index, sh, disp) = *ins {
                                if slots.may(base) == Some(s) {
                                    return slots.exact.vs[base.0 as usize] == (s, 0) && index == idx && sh == shift
                                        && disp < 0 && i64::from(disp) + i64::from(mem_size(m)) <= 0
                                        && first + i64::from(disp) >= 0 && pre_index((lb, li));
                                }
                            }
                            reads_prefix(&self.f.vregs, ins, slots, s, hi)
                        }));
                    if reads_safe { return Some(hi.max(start.checked_add(trips)?.checked_mul(width)?)); }
                }
            }
            None
        }
    }

    fn reads_prefix(vregs: &[Cls], i: &Inst, slots: &Slots, s: u32, hi: i64) -> bool {
        if let Some((p, k, n)) = load(vregs, i) {
            return slots.may(p) != Some(s) || slots.span(p, k, n).is_some_and(|(_, (_, end))| end <= hi);
        }
        if indexed_read(i).is_some_and(|p| slots.may(p) == Some(s)) { return false; }
        match i {
            Inst::Copy(_, src, _) => slots.may(*src) != Some(s),
            Inst::Call(_, args, _) => args.iter().all(|v| slots.may(*v) != Some(s)),
            _ => true,
        }
    }

    fn full_prefix(f: &Func, slots: &Slots, defs: &Defs, loops: &[(u32, Vec<bool>)],
                   (b0, i0): Site, s: u32, size: i64) -> Option<()> {
        let mut visited = vec![false; f.blocks.len()];
        let mut path = FxHashMap::default();
        for i in &f.blocks[b0].insts[..=i0] { defs.transfer(&mut path, i); }
        let (mut b, mut start, mut hi) = (b0, i0 + 1, 0);
        for _ in 0..16 {
            if visited[b] { return None; }
            visited[b] = true;
            if start == 0 {
                if let Some((h, m)) = loops.iter().find(|(h, _)| *h as usize == b) {
                    if m[b0] || loops.iter().any(|(h2, _)| h2 != h && m[*h2 as usize]) { return None; }
                    let iter = Iteration::new(f, m, b, slots, s)?;
                    hi = iter.prefix(slots, s, hi, defs, &path)?;
                    if hi >= size { return Some(()); }
                    for &lb in &iter.blocks {
                        for i in &f.blocks[lb].insts { i.for_defs(|d| { path.remove(&d); }); }
                    }
                    b = iter.exit;
                    continue;
                }
            }
            let block = &f.blocks[b];
            for i in &block.insts[start..] {
                if !reads_prefix(&f.vregs, i, slots, s, hi) { return None; }
                let write = match *i {
                    Inst::Copy(dst, _, bytes) => Some((dst, 0, i64::from(bytes))),
                    _ => store(&f.vregs, i),
                };
                if let Some((sl, (lo, end))) = write.and_then(|(p, k, n)| slots.span(p, k, n)) {
                    if sl == s && lo <= hi {
                        hi = hi.max(end);
                        if hi >= size { return Some(()); }
                    }
                }
                defs.transfer(&mut path, i);
            }
            b = match block.term {
                Term::Jump(n) => n,
                Term::Branch(c, t, e) => if defs.value(&path, c)? != 0 { t } else { e },
                _ => return None,
            } as usize;
            start = 0;
        }
        None
    }

    pub(super) fn eliminate(f: &mut Func, memset: Option<Sym>) -> bool {
        let reach = reachable(f);
        // A block needs two fixed writes for the backwards proof, or a fill
        // for the prefix proof. Most functions with a spill slot have neither.
        if !f.blocks.iter().zip(&reach).any(|(b, &r)| {
            let mut writes = 0;
            r && b.insts.iter().any(|i| {
                if fill_args(i, memset).is_some() { return true; }
                if matches!(i, Inst::Store(..) | Inst::VStore(..) | Inst::Copy(..)) { writes += 1; }
                writes >= 2
            })
        }) { return false; }
        let (taint, escaped) = slot_taint(f, &reach, memset);
        if escaped.iter().all(|e| *e) { return false; }
        let slots = Slots { exact: slot_scan(f), taint, escaped };
        let defs = Defs::new(f, &reach);
        let mut dead = vec![Vec::new(); f.blocks.len()];
        let mut candidates = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate().filter(|(b, _)| reach[*b]) {
            local_writes(&f.vregs, b, &slots, &defs, memset, |i| dead[bi].push(i), |ii, s, n| {
                if n == i64::from(f.slots[s as usize].size) && n <= 4096 {
                    candidates.push(((bi, ii), s, n));
                }
            });
        }
        if !candidates.is_empty() {
            let loops = natural_loops(f, &reach, &preds_of(f, &reach), false);
            for (at, s, n) in candidates {
                if full_prefix(f, &slots, &defs, &loops, at, s, n).is_some() { dead[at.0].push(at.1); }
            }
        }
        let mut changed = false;
        for (b, indices) in f.blocks.iter_mut().zip(dead).filter(|(_, idx)| !idx.is_empty()) {
            let mut keep = vec![true; b.insts.len()];
            for i in indices { keep[i] = false; }
            let mut bits = keep.iter();
            b.insts.retain(|_| *bits.next().unwrap());
            let mut bits = keep.iter();
            b.pos.retain(|_| *bits.next().unwrap());
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod slot_init_tests {
    use super::*;
    const WORD: Mem = Mem::Int(4, false);

    fn block(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
        let n = f.block();
        let b = &mut f.blocks[n as usize];
        b.pos = vec![n as u64; insts.len()];
        b.insts = insts;
        b.term = term;
        n
    }

    #[test]
    fn dead_slot_init_removes_zero_stores_before_full_copy() {
        let mut f = Func::new("zero_before_copy".into(), 0);
        let [src, p, cursor, z, value] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(src);
        f.rets.push(Cls::I);
        let s = f.slot(64, 8);
        let mut insts = vec![Inst::SlotAddr(p, s), Inst::Iconst(z, 0), Inst::Mov(cursor, p)];
        for k in 0..8 { insts.push(Inst::Store(Mem::Int(8, false), p, 8*k, z)); }
        insts.extend([Inst::Copy(p, src, 64), Inst::IBinI(IOp::Add, U64_TY, cursor, cursor, 8),
                      Inst::Load(Mem::Int(8, false), value, cursor, 0)]);
        block(&mut f, insts, Term::Ret(vec![value]));
        let original = f.clone();
        let options = relax_session::Options::default();
        assert!(dead_slot_init(&options, &mut f));
        f.verify().unwrap();
        assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Store(..))));
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        for body in [&original, &f] {
            use relax_backend::standalone::{emit, Alloc};
            let code = emit(&options, body, Alloc::Thorough, &|_| None).unwrap();
            let entry: relax_backend::host_fn_ptr!(fn(*const u64) -> u64) =
                unsafe { std::mem::transmute(code.code.ptr()) };
            let data = [1u64, 0xabcd12345678, 3, 4, 5, 6, 7, 8];
            assert_eq!(unsafe { entry(data.as_ptr()) }, data[1]);
        }
        // A read through that same multi-definition cursor before the copy
        // prevents any earlier store from using it as a definite overwrite.
        let mut read = original;
        read.blocks[0].insts.insert(11, Inst::Load(WORD, value, cursor, 0));
        read.blocks[0].pos.insert(11, 0);
        assert!(!dead_slot_init(&options, &mut read));
    }

    fn schedule(bytes: i64, disp: i32) -> Func {
        let mut f = Func::new("schedule".into(), 0);
        let [p, z, size, remaining, next_len, index, snap, next_index, small, ok,
             j, old_j, next_j, below, word] = std::array::from_fn(|_| f.vreg(Cls::I));
        let s = f.slot(256, 4);
        f.rets.push(Cls::I);
        block(&mut f, vec![Inst::SlotAddr(p, s), Inst::Iconst(z, 0), Inst::Iconst(size, 256),
            Inst::Call(Callee::Host(Sym::new(17)), vec![p, z, size], vec![]),
            Inst::Iconst(remaining, bytes), Inst::Iconst(index, 0)], Term::Jump(1));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, small, remaining, 4)], Term::Branch(small, 6, 2));
        block(&mut f, vec![Inst::IBinI(IOp::Sub, U64_TY, next_len, remaining, 4),
            Inst::Mov(remaining, next_len)], Term::Jump(3));
        block(&mut f, vec![Inst::Mov(snap, index), Inst::IBinI(IOp::Add, U64_TY, next_index, index, 1),
            Inst::Mov(index, next_index), Inst::ICmpI(Cond::Lt, false, ok, snap, 64)],
            Term::Branch(ok, 4, 10));
        block(&mut f, vec![Inst::StoreX(WORD, p, snap, 2, 0, index)], Term::Jump(5));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, small, remaining, 4)], Term::Branch(small, 6, 2));
        block(&mut f, vec![Inst::Iconst(j, 16)], Term::Jump(7));
        block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, below, j, 64)], Term::Branch(below, 8, 9));
        let mut body = vec![Inst::Mov(old_j, j), Inst::IBinI(IOp::Add, U64_TY, next_j, j, 1), Inst::Mov(j, next_j)];
        for k in [disp, -60, -28, -8] { body.push(Inst::LoadX(WORD, word, p, old_j, 2, k)); }
        body.extend([Inst::StoreX(WORD, p, old_j, 2, 0, word), Inst::ICmpI(Cond::Lt, false, below, j, 64)]);
        block(&mut f, body, Term::Branch(below, 8, 9));
        block(&mut f, vec![Inst::Load(WORD, word, p, 252)], Term::Ret(vec![word]));
        block(&mut f, vec![Inst::Call(Callee::Fn(1), vec![], vec![])], Term::Unreachable);
        f.verify().unwrap();
        f
    }

    fn removes_fill(f: &mut Func) -> bool {
        slot_init::eliminate(f, Some(Sym::new(17)));
        f.verify().unwrap();
        !f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Call(..)))
    }

    #[test]
    fn dead_slot_init_removes_memset_sha256_two_loop_shape() {
        assert!(removes_fill(&mut schedule(64, -64)));
    }

    #[test]
    fn dead_slot_init_removes_memset_before_monotone_prefix_loops() {
        let mut f = schedule(64, -64);
        // Unrotate both loops: test before entry and jump back after the write.
        f.blocks[5].term = Term::Jump(1);
        f.blocks[8].term = Term::Jump(7);
        assert!(removes_fill(&mut f));
    }

    #[test]
    fn dead_slot_init_negative_guards() {
        let mut early = schedule(64, -64);
        let bypass = early.vreg(Cls::I);
        early.params.push(bypass);
        early.blocks[3].term = Term::Branch(bypass, 4, 10);
        early.blocks[10].insts.clear();
        early.blocks[10].pos.clear();
        early.blocks[10].term = Term::Jump(6);
        assert!(!removes_fill(&mut early), "ordinary early exit");
        let mut conditional = schedule(64, -64);
        let bypass = conditional.vreg(Cls::I);
        conditional.params.push(bypass);
        conditional.blocks[3].term = Term::Branch(bypass, 4, 5);
        assert!(!removes_fill(&mut conditional), "store bypassed");
        assert!(!removes_fill(&mut schedule(60, -64)), "gap before word 16");
        for disp in [0, 4, -68] {
            assert!(!removes_fill(&mut schedule(64, disp)), "uninitialized read at displacement {disp}");
        }
    }
}
