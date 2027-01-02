//! Loop versioning (O3): one mechanism, several clients. A loop gets a clone that runs under
//! assumptions a guard in front of the loop has checked; when the guard fails the original loop
//! runs, unchanged. Clients: bounds checks a counted loop's range implies (`version_bounds_loops`,
//! C2 loop predication / .NET loop cloning); later loop-invariant branches (unswitching) and
//! hoisted dyn-call guards.
//!
//! RIR is not SSA, so the clone keeps the names of every vreg that is read outside the loop: the
//! values leaving the loop come out of whichever copy ran, under the same names, and nothing is
//! merged at the exits. Single-def vregs that only the loop reads get fresh names in the clone, so
//! single-def patterns (unroll_loops' increment, address modes) still match both copies.
//!
//! The original loop is the fallback: a check the clone drops is one the guard proved, and when
//! the guard does not hold, the original runs every check at the iteration it always did, with the
//! same panic message and payload. Nothing is speculated about panics.
use relax_base::fxhash::HashMap as FxHashMap;
use relax_backend::analysis::{DomTree, FuncAnalysis, PassMut, PredGraph};
use relax_backend::regalloc::{for_defs, for_uses, term_uses};
use relax_backend::remark::{self, BceReason, BceRemark};
use relax_backend::rir::*;

const U64_TY: IntTy = IntTy { bits: 64, signed: false };

/// Only loops that lose at least three checks may use the larger clone budget.
const MAX_INSTS: usize = 96;
const MAX_BLOCKS: usize = 10;
const MAX_INSTS_MULTI: usize = 192;
const MAX_BLOCKS_MULTI: usize = 16;
/// Versioned loops per function.
const MAX_LOOPS: usize = 12;
/// prev_iv_copies' rewrites per function (one per round).
const MAX_PREV_IV: usize = 8;

fn version_on(options: &relax_session::Options) -> bool {
    !relax_backend::stats::opt_off(options, "-version")
}

fn trace() -> bool {
    static E: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *E.get_or_init(|| std::env::var("RELAX_VERSION_TRACE").is_ok())
}

/// The one definition of `v` inside the loop when it runs before `at` on every path (so `at` reads
/// the value of this iteration's definition), else None.
fn local_def(f: &Func, l: &Loop, dom: &DomTree, v: VReg, at: (u32, usize)) -> Option<(u32, usize)> {
    let d = defs_in(f, l, v);
    (d.len() == 1 && dom.before(d[0], at)).then(|| d[0])
}

/// A natural loop: its header, member flags and member list.
pub struct Loop {
    pub header: u32,
    pub member: Vec<bool>,
    pub blocks: Vec<u32>,
}

/// What a clone may assume: the branch ending `block` always goes to `to`.
#[derive(Clone, Copy, Debug)]
pub struct Taken {
    pub block: u32,
    pub to: u32,
}

/// Clones loop `l`: a new guard block takes every entry into the loop's header and runs `guard`
/// (instructions defining `g`), then `Branch(g, clone header, original header)`. In the clone,
/// every `Taken` branch of `facts` becomes a jump; in the original, those of `orig_facts` (what
/// the guard's failure implies, e.g. the other side of an unswitched branch). Returns the map
/// original block -> clone block.
pub fn version_loop(f: &mut Func, l: &Loop, guard: Vec<Inst>, g: VReg, facts: &[Taken], orig_facts: &[Taken]) -> Vec<(u32, u32)> {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut used_outside = vec![false; nv];
    let mut defined_inside = vec![false; nv];
    let inside_of = |bi: usize| l.member.get(bi).copied().unwrap_or(false);
    // the outside blocks the clone can reach: through its exits, not through the edges its facts
    // remove (an original check's panic block keeps reading the original's names)
    let mut reach_out = vec![false; f.blocks.len()];
    {
        let mut work: Vec<u32> = Vec::new();
        for &b in &l.blocks {
            match facts.iter().find(|t| t.block == b) {
                Some(t) => work.push(t.to),
                None => work.extend(f.blocks[b as usize].term.succs(&f.ops)),
            }
        }
        while let Some(b) = work.pop() {
            if inside_of(b as usize) || reach_out[b as usize] {
                continue;
            }
            reach_out[b as usize] = true;
            work.extend(f.blocks[b as usize].term.succs(&f.ops));
        }
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        let inside = inside_of(bi);
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                if inside {
                    defined_inside[d.0 as usize] = true;
                }
            });
            if !inside && reach_out[bi] {
                for_uses(&f.ops, i, |u| used_outside[u.0 as usize] = true);
            }
        }
        if !inside && reach_out[bi] {
            let mut tu = Vec::new();
            term_uses(&f.ops, &b.term, &mut tu);
            for u in tu {
                used_outside[u.0 as usize] = true;
            }
        }
    }
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    // fresh names: vregs defined once in the loop, read only in the loop (and in blocks the clone
    // cannot reach) and only after that definition within the iteration; definitions outside the
    // loop do not matter then (a storage-dead zero after the loop)
    let dom = DomTree::build(f);
    let mut inside_uses: Vec<Vec<(u32, usize)>> = vec![Vec::new(); nv];
    for &b in &l.blocks {
        let bl = f.blocks.at(b as usize);
        for (k, i) in bl.insts.iter().enumerate() {
            for_uses(&f.ops, i, |u| inside_uses[u.0 as usize].push((b, k)));
        }
        let mut tu = Vec::new();
        term_uses(&f.ops, &bl.term, &mut tu);
        for u in tu {
            inside_uses[u.0 as usize].push((b, usize::MAX));
        }
    }
    let _ = ndef;
    let mut rename: FxHashMap<u32, VReg> = FxHashMap::default();
    for v in 0..nv {
        if !defined_inside[v] || used_outside[v] || f.is_param(VReg(v as u32)) {
            continue;
        }
        let d = defs_in(f, l, VReg(v as u32));
        if d.len() != 1 || !inside_uses[v].iter().all(|&u| dom.before(d[0], u)) {
            continue;
        }
        let nvr = f.vreg(f.vregs[v].cls());
        rename.insert(v as u32, nvr);
    }
    let base = f.blocks.len() as u32;
    let map: Vec<(u32, u32)> = l.blocks.iter().enumerate().map(|(k, &b)| (b, base + k as u32)).collect();
    let to_clone = |b: u32| -> u32 { map.iter().find(|(o, _)| *o == b).map(|(_, c)| *c).unwrap_or(b) };
    for &(orig, _) in &map {
        let mut nb = f.blocks.at(orig as usize).to_buf();
        for i in nb.insts.iter_mut() {
            i.vregs_mut(&mut f.ops, |r| {
                if let Some(n) = rename.get(&r.0) {
                    *r = *n;
                }
            });
        }
        if let Some(t) = facts.iter().find(|t| t.block == orig) {
            nb.term = Term::Jump(t.to);
        }
        match &mut nb.term {
            Term::Branch(c, _, _) | Term::Switch(c, _) => {
                if let Some(n) = rename.get(&c.0) {
                    *c = *n;
                }
            }
            any_ret!() => nb.term.vregs_mut(&mut f.ops, |v| {
                if let Some(n) = rename.get(&v.0) {
                    *v = *n;
                }
            }),
            _ => {}
        }
        nb.term.map_succs(&mut f.ops, |s| to_clone(s));
        f.blocks.push(nb);
    }
    // the guard block takes the outside entries into the header
    let gb = f.blocks.len() as u32;
    let hc = to_clone(l.header);
    let pos = f.blocks.term_pos(l.header as usize);
    let n = guard.len();
    f.blocks.push(BlockBuf { insts: guard, pos: vec![pos; n], term: Term::Branch(g, hc, l.header), term_pos: pos, count: -1.0 });
    for bi in 0..base as usize {
        if !l.member.get(bi).copied().unwrap_or(false) {
            f.blocks[bi].term.map_succs(&mut f.ops, |s| if s == l.header { gb } else { s });
        }
    }
    for t in orig_facts {
        f.blocks[t.block as usize].term = Term::Jump(t.to);
    }
    map
}

/// Natural loops of `f` (innermost first) that version_loop can clone: header not the entry
/// block, not entered through an unwind edge, no member that is another loop's header (innermost).
fn candidate_loops(f: &Func, a: &mut FuncAnalysis) -> Vec<Loop> {
    let loops = a.natural_loops(f);
    let mut out = Vec::new();
    for &(h, ref m) in loops {
        if h == 0 {
            continue;
        }
        let blocks: Vec<u32> = (0..f.blocks.len() as u32).filter(|&b| m[b as usize]).collect();
        if loops.iter().any(|&(h2, _)| h2 != h && m[h2 as usize]) {
            continue;
        }
        out.push(Loop { header: h, member: m.clone(), blocks });
    }
    out
}

/// The counted-loop facts of `l`: (iv, bound n, step s, increment (block, index)) when the header
/// ends in `c = i < n; Branch(c, in, out)` (or `i >= n` exiting on true), n is defined outside the
/// loop and i's only definition inside is the increment `i = i + s` / `t = i + s; i = t` (s >= 1).
struct Counted {
    iv: VReg,
    n: VReg,
    step: i64,
    inc: (u32, usize),
}

fn defs_in(f: &Func, l: &Loop, v: VReg) -> Vec<(u32, usize)> {
    let mut out = Vec::new();
    for &b in &l.blocks {
        for (k, i) in f.blocks.insts(b as usize).iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                if d == v {
                    out.push((b, k));
                }
            });
        }
    }
    out
}

fn counted(f: &Func, l: &Loop) -> Option<Counted> {
    let hb = f.blocks.at(l.header as usize);
    let (c, t, e) = match hb.term {
        Term::Branch(c, t, e) => (c, t, e),
        _ => return None,
    };
    let last = hb.insts.last()?;
    let (cond, signed, iv, n) = match *last {
        Inst::ICmp(cc, s, d, a, b) if d == c => (cc, s, a, b),
        _ => return None,
    };
    if signed {
        return None;
    }
    // stay in the loop while i < n
    let ok = match cond {
        Cond::Lt => l.member[t as usize] && !l.member[e as usize],
        Cond::Ge => l.member[e as usize] && !l.member[t as usize],
        _ => false,
    };
    if !ok || iv == n || !defs_in(f, l, n).is_empty() {
        return None;
    }
    let d = defs_in(f, l, iv);
    if d.len() != 1 {
        return None;
    }
    let (b, k) = d[0];
    let insts = f.blocks.insts(b as usize);
    let step = match insts[k] {
        Inst::IBinI(IOp::Add, it, dd, a, s) if dd == iv && a == iv && s >= 1 && it.bits == 64 => s,
        Inst::Mov(dd, tmp) if dd == iv => {
            // t = i + s just before, t defined once in the loop
            let td = defs_in(f, l, tmp);
            if td.len() != 1 || td[0].0 != b || td[0].1 >= k {
                return None;
            }
            match insts[td[0].1] {
                Inst::IBinI(IOp::Add, it, _, a, s) if a == iv && s >= 1 && it.bits == 64 => {
                    // i not redefined between t's def and the Mov (it is not: one def)
                    s
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    // the compare is the header's last instruction and the increment is not in the header
    // before it ... an increment in the header would make the tested value the new one, which is
    // fine for the upper bound, but keep the canonical shape only
    if b == l.header {
        return None;
    }
    Some(Counted { iv, n, step, inc: (b, k) })
}

/// Blocks of the loop reachable from just after the increment without passing the header (the
/// rest of the iteration that runs after i changed): reads of i there are not "fresh".
fn after_increment(f: &Func, l: &Loop, inc: (u32, usize)) -> Option<Vec<bool>> {
    let nb = f.blocks.len();
    let mut seen = vec![false; nb];
    let mut work: Vec<u32> = f.blocks[inc.0 as usize].term.succs(&f.ops).filter(|&s| l.member[s as usize] && s != l.header).collect();
    while let Some(b) = work.pop() {
        if seen[b as usize] {
            continue;
        }
        seen[b as usize] = true;
        for s in f.blocks[b as usize].term.succs(&f.ops) {
            if l.member[s as usize] && s != l.header {
                work.push(s);
            }
        }
    }
    // the increment's block reached again without the header: an inner cycle, give up
    if seen[inc.0 as usize] {
        return None;
    }
    Some(seen)
}

/// A term of an index's offset from the counter: a constant, or plus / minus a loop-invariant vreg.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Off {
    K(i64),
    Add(VReg),
    Sub(VReg),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundLen {
    Reg(VReg),
    Const(i64),
}

impl BoundLen {
    fn cmp_le(self, dst: VReg, end: VReg) -> Inst {
        match self {
            Self::Reg(len) => Inst::ICmp(Cond::Le, false, dst, end, len),
            Self::Const(len) => Inst::ICmpI(Cond::Le, false, dst, end, len),
        }
    }
}

/// `x` (read at `at`) as `t + offset` (wrapping, as the loop computes it) where every value t takes
/// was just tested `< n`: t = i read at a fresh point (`fresh_at`; x itself is read past the
/// header's test); each value of the chain defined once in the loop, before its read;
/// the vregs of the offset loop-invariant.
fn fresh_offset(f: &Func, l: &Loop, dom: &DomTree, cnt: &Counted, stale: &[bool], x: VReg, at: (u32, usize), depth: u32) -> Option<Vec<Off>> {
    if depth > 8 {
        return None;
    }
    if x == cnt.iv {
        return fresh_at(cnt, stale, at.0, at.1).then(Vec::new);
    }
    let (b, k) = local_def(f, l, dom, x, at)?;
    let chain = |src: VReg| fresh_offset(f, l, dom, cnt, stale, src, (b, k), depth + 1);
    let inv = |v: VReg| f.cls(v) == Cls::I && defs_in(f, l, v).is_empty();
    let with = |mut o: Vec<Off>, t: Off| {
        o.push(t);
        Some(o)
    };
    match f.blocks.insts(b as usize)[k] {
        Inst::Mov(_, src) => chain(src),
        Inst::IBinI(IOp::Add, it, _, src, c) if it.bits == 64 => with(chain(src)?, Off::K(c)),
        Inst::IBinI(IOp::Sub, it, _, src, c) if it.bits == 64 && c != i64::MIN => with(chain(src)?, Off::K(-c)),
        Inst::IBin(IOp::Add, it, _, a, c) if it.bits == 64 => {
            if inv(c) && a != c {
                with(chain(a)?, Off::Add(c))
            } else if inv(a) {
                with(chain(c)?, Off::Add(a))
            } else {
                None
            }
        }
        Inst::IBin(IOp::Sub, it, _, a, c) if it.bits == 64 && inv(c) && a != c => with(chain(a)?, Off::Sub(c)),
        _ => None,
    }
}

/// A read of the counter at instruction k of block b sees the value this iteration's test sees:
/// not after the increment. The header reads that value too (`counted`: no increment there), as
/// `for k in 0..n` does, whose body indexes by a copy made in the header.
fn fresh_at(cnt: &Counted, stale: &[bool], b: u32, k: usize) -> bool {
    !(stale[b as usize] || (b == cnt.inc.0 && k > cnt.inc.1))
}

/// Bounds-check versioning: in each innermost counted loop, the bounds checks
/// `Branch(x < len, ok, cold)` (cold ends in `Unreachable`; `len` loop-invariant; x = i + k with i
/// the counter read fresh) are proved for the whole loop by one guard in front of it,
/// `len >= k && n <= len - k` per check (k < 0: `n <= len && i >= -k` with step 1), and the clone
/// runs without them. Returns whether anything changed.
pub fn version_bounds_loops(options: &relax_session::Options, f: &mut Func) -> bool {
    version_bounds_loops_with_analysis(options, f, &mut FuncAnalysis::new())
}

pub fn version_bounds_loops_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if !version_on(options) || f.blocks.len() < 3 {
        return false;
    }
    let mut changed = 0;
    // makepad inspect `remarks` (a build that collects them): what became of each bounds check
    let rk = remark::on();
    // one loop at a time: block numbers stay valid for the loops found before (clones append)
    let loops = candidate_loops(f, a);
    for mut l in loops {
        if changed >= MAX_LOOPS {
            if !rk {
                break;
            }
            bce_refused(f, &l, BceReason::MaxLoopsCap);
            continue;
        }
        // blocks an earlier versioning added (clones, guards: a later loop's exit may now go to
        // one) are members of no other loop
        l.member.resize(f.blocks.len(), false);
        if l.blocks.len() > MAX_BLOCKS_MULTI {
            bce_refused(f, &l, BceReason::LoopTooLarge);
            continue;
        }
        let size: usize = l.blocks.iter().map(|&b| f.blocks.insts(b as usize).len()).sum();
        if size > MAX_INSTS_MULTI {
            bce_refused(f, &l, BceReason::LoopTooLarge);
            continue;
        }
        // calls in the loop: not a kernel; Invoke edges, switches: leave
        if l.blocks.iter().any(|&b| {
            let bl = f.blocks.at(b as usize);
            bl.insts.iter().any(|i| matches!(i, any_call!())) || matches!(bl.term, Term::Invoke(..) | Term::Switch(..) | Term::Resume)
        }) {
            bce_refused(f, &l, BceReason::CallOrInvokeInLoop);
            continue;
        }
        let Some(cnt) = counted(f, &l) else {
            bce_refused(f, &l, BceReason::NotCountedLoop);
            continue;
        };
        let Some(stale) = after_increment(f, &l, cnt.inc) else {
            bce_refused(f, &l, BceReason::NotCountedLoop);
            continue;
        };
        let lpos = if rk { remark::head_pos(f, l.header as usize) } else { 0 };
        // (the versioned checks' positions)
        let mut versioned: Vec<u64> = Vec::new();
        // the cached tree until a versioning changes the blocks
        let fresh;
        let dom = if changed == 0 { a.dom(f) } else { fresh = DomTree::build(f); &fresh };
        // the checks
        let mut facts: Vec<Taken> = Vec::new();
        let mut conds: Vec<(BoundLen, Vec<Off>)> = Vec::new(); // (len, offset)
        for &b in &l.blocks {
            let bl = f.blocks.at(b as usize);
            let Term::Branch(c, t, e) = bl.term else { continue };
            if b == l.header {
                continue;
            }
            let cold = |x: u32| matches!(f.blocks[x as usize].term, Term::Unreachable) && !l.member[x as usize];
            // Only the last definition of the branch condition reaches the branch.
            let Some((at, inst)) = bl.insts.iter().enumerate().rev().find(|(_, i)| {
                let mut dd = false;
                for_defs(&f.ops, i, |v| dd |= v == c);
                dd
            }) else { continue };
            let (cc, x, len) = match *inst {
                Inst::ICmp(cc, false, _, x, len) => (cc, x, BoundLen::Reg(len)),
                Inst::ICmpI(cc, false, _, x, len) if len >= 0 => (cc, x, BoundLen::Const(len)),
                _ => continue,
            };
            let ok_to = match cc {
                Cond::Lt if cold(e) && !cold(t) => t,
                Cond::Ge if cold(t) && !cold(e) => e,
                _ => continue,
            };
            let check = |why: BceReason| {
                if rk {
                    remark::note_bce(BceRemark { pos: bl.pos().get(at).unwrap_or(0), loop_pos: lpos, reason: why });
                }
            };
            if matches!(len, BoundLen::Reg(v) if v == x || !defs_in(f, &l, v).is_empty()) {
                check(BceReason::VariantBound);
                continue;
            }
            let Some(mut off) = fresh_offset(f, &l, &dom, &cnt, &stale, x, (b, at), 0) else {
                check(BceReason::NonLinearIndex);
                continue;
            };
            // constants summed (wrapping, as the loop's arithmetic), symbols kept in order
            let ksum = off.iter().fold(0i64, |a, t| if let Off::K(c) = t { a.wrapping_add(*c) } else { a });
            off.retain(|t| !matches!(t, Off::K(_)));
            // A constant limit below k cannot supply the guard n <= len - k.
            // Leave this check in both copies, even if other checks can go.
            if off.is_empty() && (0..=1 << 32).contains(&ksum) && matches!(len, BoundLen::Const(n) if n < ksum) {
                continue;
            }
            if ksum != 0 {
                off.push(Off::K(ksum));
            }
            facts.push(Taken { block: b, to: ok_to });
            if rk {
                versioned.push(bl.pos().get(at).unwrap_or(0));
            }
            if !conds.iter().any(|(bound, o)| *bound == len && *o == off) {
                conds.push((len, off));
            }
        }
        if (l.blocks.len() > MAX_BLOCKS || size > MAX_INSTS) && facts.len() < 3 {
            bce_refused(f, &l, BceReason::LoopTooLarge);
            continue;
        }
        if facts.is_empty() {
            continue;
        }
        // the guard: every condition, and-ed
        let mut guard: Vec<Inst> = Vec::new();
        let mut acc: Option<VReg> = None;
        fn and_in(guard: &mut Vec<Inst>, f: &mut Func, acc: &mut Option<VReg>, v: VReg) {
            *acc = Some(match *acc {
                None => v,
                Some(a) => {
                    let r = f.vreg(Cls::I);
                    guard.push(Inst::IBin(IOp::And, U64_TY, r, a, v));
                    r
                }
            });
        }
        // symbolic offsets bounded so far: (offset, its end n + o)
        let mut ends: Vec<(Vec<Off>, VReg)> = Vec::new();
        let mut stepped = false;
        for (len, off) in &conds {
            let len = *len;
            let k = match off.as_slice() {
                [] => Some(0),
                [Off::K(k)] => Some(*k),
                _ => None,
            };
            if let Some(k) = k.filter(|k| (0..=1 << 32).contains(k)) {
                // len >= k && n <= len - k
                let g2 = f.vreg(Cls::I);
                let limit = match len {
                    BoundLen::Const(n) => BoundLen::Const(n - k),
                    BoundLen::Reg(v) if k != 0 => {
                        let g1 = f.vreg(Cls::I);
                        let lim = f.vreg(Cls::I);
                        guard.push(Inst::ICmpI(Cond::Ge, false, g1, v, k));
                        guard.push(Inst::IBinI(IOp::Sub, U64_TY, lim, v, k));
                        and_in(&mut guard, f, &mut acc, g1);
                        BoundLen::Reg(lim)
                    }
                    _ => len,
                };
                guard.push(limit.cmp_le(g2, cnt.n));
                and_in(&mut guard, f, &mut acc, g2);
            } else if let Some(k) = k.filter(|k| cnt.step == 1 && (-(1i64 << 32)..0).contains(k)) {
                // n <= len && i >= -k (the counter's entry value; step 1, so no wrap)
                let g1 = f.vreg(Cls::I);
                let g2 = f.vreg(Cls::I);
                guard.push(len.cmp_le(g1, cnt.n));
                guard.push(Inst::ICmpI(Cond::Ge, false, g2, cnt.iv, -k));
                and_in(&mut guard, f, &mut acc, g1);
                and_in(&mut guard, f, &mut acc, g2);
            } else if let Some(&(_, e)) = ends.iter().find(|x| x.0 == *off) {
                // an offset already bounded for another length: only e <= len
                let a2 = f.vreg(Cls::I);
                guard.push(len.cmp_le(a2, e));
                and_in(&mut guard, f, &mut acc, a2);
            } else {
                // o = the offset's value (wrapping, as in the loop: x == t + o mod 2^64). Every
                // tested t is in [i0, n) (i0 the counter's entry value), so x = first + (t - i0)
                // with first = i0 + o and t - i0 < d = n - i0; with end = n + o = first + d (mod
                // 2^64), first <= end (unsigned) means first + d does not wrap, so x < end; and
                // end <= len bounds every x. Signs of o and of the terms do not matter. A step
                // above 1 may carry t past 2^64 back below i0: n <= MAX - step rules that out.
                let o = f.vreg(Cls::I);
                guard.push(Inst::Iconst(o, 0));
                for t in off {
                    let o2 = f.vreg(Cls::I);
                    guard.push(match *t {
                        Off::K(c) => Inst::IBinI(IOp::Add, U64_TY, o2, o, c),
                        Off::Add(v) => Inst::IBin(IOp::Add, U64_TY, o2, o, v),
                        Off::Sub(v) => Inst::IBin(IOp::Sub, U64_TY, o2, o, v),
                    });
                    guard.push(Inst::Mov(o, o2));
                }
                let (first, e, a1, a2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                guard.push(Inst::IBin(IOp::Add, U64_TY, first, cnt.iv, o));
                guard.push(Inst::IBin(IOp::Add, U64_TY, e, cnt.n, o));
                guard.push(Inst::ICmp(Cond::Le, false, a1, first, e));
                guard.push(len.cmp_le(a2, e));
                and_in(&mut guard, f, &mut acc, a1);
                and_in(&mut guard, f, &mut acc, a2);
                if cnt.step > 1 && !stepped {
                    let a3 = f.vreg(Cls::I);
                    guard.push(Inst::ICmpI(Cond::Le, false, a3, cnt.n, -1 - cnt.step));
                    and_in(&mut guard, f, &mut acc, a3);
                    stepped = true;
                }
                ends.push((off.clone(), e));
            }
        }
        let g = acc.unwrap();
        if trace() {
            eprintln!("version: {} loop b{} ({} blocks, {} insts): {} checks, {} guard conds", f.name(), l.header, l.blocks.len(), size, facts.len(), conds.len());
        }
        version_loop(f, &l, guard, g, &facts, &[]);
        changed += 1;
        for pos in versioned {
            remark::note_bce(BceRemark { pos, loop_pos: lpos, reason: BceReason::VersionedFastLoop });
        }
    }
    a.apply_if(changed > 0, PassMut::Cfg)
}

/// makepad inspect `remarks`: loop `l` keeps every bounds check it has (`why`); a loop without
/// one is no remark.
fn bce_refused(f: &Func, l: &Loop, why: BceReason) {
    if !remark::on() {
        return;
    }
    let cold = |x: u32| matches!(f.blocks[x as usize].term, Term::Unreachable) && !l.member.get(x as usize).copied().unwrap_or(false);
    if l.blocks.iter().any(|&b| matches!(f.blocks[b as usize].term, Term::Branch(_, t, e) if cold(t) != cold(e))) {
        let at = remark::head_pos(f, l.header as usize);
        remark::note_bce(BceRemark { pos: at, loop_pos: at, reason: why });
    }
}

/// Largest loop unswitched (blocks), the most instructions unswitching one may add, and that limit
/// for a loop above `UNSWITCH_SMALL` instructions, whose branch is a smaller part of its work.
const UNSWITCH_BLOCKS: usize = 24;
const UNSWITCH_SMALL: usize = 48;
const UNSWITCH_ADDED: usize = 48;
const UNSWITCH_ADDED_LARGE: usize = 16;
/// Largest loop unswitched (instructions).
const UNSWITCH_INSTS: usize = 128;

/// Instructions of loop `l` its header still reaches when the branches of `taken` are decided.
fn decided_size(f: &Func, l: &Loop, taken: &[Taken]) -> usize {
    let mut seen = vec![false; f.blocks.len()];
    let mut work = vec![l.header];
    let mut n = 0;
    while let Some(b) = work.pop() {
        if !l.member[b as usize] || std::mem::replace(&mut seen[b as usize], true) {
            continue;
        }
        n += f.blocks.insts(b as usize).len() + 1;
        match taken.iter().find(|t| t.block == b) {
            Some(t) => work.push(t.to),
            None => work.extend(f.blocks[b as usize].term.succs(&f.ops)),
        }
    }
    n
}

/// Loop unswitching: an innermost loop with a branch on a loop-invariant condition (defined
/// before the loop, both targets in the loop) becomes two loops, one per outcome, chosen once in
/// front: `c` true runs the clone, false the original, and every branch on `c` in them is a jump.
/// Each loop loses the other's side, so what counts against the budget is the code both keep: of
/// a loop's conditions the one that duplicates least is taken. Returns whether anything changed.
pub fn unswitch_loops(options: &relax_session::Options, f: &mut Func) -> bool {
    unswitch_loops_with_analysis(options, f, &mut FuncAnalysis::new())
}

pub fn unswitch_loops_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if relax_backend::stats::opt_off(options, "-unswitch") || f.blocks.len() < 3 {
        return false;
    }
    let mut changed = 0;
    for mut l in candidate_loops(f, a) {
        if changed >= 2 || l.blocks.len() > UNSWITCH_BLOCKS {
            continue;
        }
        l.member.resize(f.blocks.len(), false);
        let size: usize = l.blocks.iter().map(|&b| f.blocks.insts(b as usize).len()).sum();
        if size > UNSWITCH_INSTS || l.blocks.iter().any(|&b| matches!(f.blocks[b as usize].term, Term::Invoke(..) | Term::Switch(..) | Term::Resume)) {
            continue;
        }
        let whole = decided_size(f, &l, &[]);
        let limit = if size <= UNSWITCH_SMALL { UNSWITCH_ADDED } else { UNSWITCH_ADDED_LARGE };
        // the conditions seen; (added code, condition, its branches' true and false sides)
        let mut seen: Vec<VReg> = Vec::new();
        let mut pick: Option<(usize, VReg, Vec<Taken>, Vec<Taken>)> = None;
        for &b in &l.blocks {
            let Term::Branch(c, t, e) = f.blocks[b as usize].term else { continue };
            if t == e || !l.member[t as usize] || !l.member[e as usize] || seen.contains(&c) || f.cls(c) != Cls::I || !defs_in(f, &l, c).is_empty() {
                continue;
            }
            seen.push(c);
            let (mut on, mut off) = (Vec::new(), Vec::new());
            for &block in &l.blocks {
                match f.blocks[block as usize].term {
                    Term::Branch(d, t, e) if d == c && t != e => {
                        on.push(Taken { block, to: t });
                        off.push(Taken { block, to: e });
                    }
                    _ => {}
                }
            }
            let added = (decided_size(f, &l, &on) + decided_size(f, &l, &off)).saturating_sub(whole);
            if added <= limit && pick.as_ref().is_none_or(|p| added < p.0) {
                pick = Some((added, c, on, off));
            }
        }
        let Some((added, c, on, off)) = pick else { continue };
        if trace() {
            eprintln!("unswitch: {} loop b{} ({} blocks, {} insts, {} added) on {:?}", f.name(), l.header, l.blocks.len(), size, added, c);
        }
        let g = f.vreg(Cls::I);
        version_loop(f, &l, vec![Inst::Mov(g, c)], g, &on, &off);
        changed += 1;
    }
    a.apply_if(changed > 0, PassMut::Cfg)
}

/// Copies of an induction variable's previous value: in a loop where `r` steps by constants
/// (`r = r + s`, every definition of it in the loop in one block B) and `g` is assigned values
/// `r + c` in B too (`gap = right; right = right.add(1)`, twice per iteration when unrolled in the
/// source: lomuto's cyclic partition; insertion sort's hole), `g - r` is the same constant `d` at
/// the end of B on every iteration; when g and r enter the loop as `b + k_g` / `b + k_r` with
/// k_g - k_r = d, then `g == r + d` everywhere in the loop outside B (SCEV's add-recurrence
/// equality), and inside B at each point `g == r + (its offset there)`. Reads of g become reads of
/// `r + offset`, so accesses through both share one base: a store through the old pointer no
/// longer hides a load through the new one from forwarding (lomuto's reload of `*right` after
/// `*gap = *left`). Exits leave B only at its end, so the equality holds on every entry too.
/// Returns whether anything changed.
pub fn prev_iv_copies(options: &relax_session::Options, f: &mut Func) -> bool {
    prev_iv_copies_with_analysis(options, f, &mut FuncAnalysis::new())
}

/// The rewrites add instructions only: the blocks' analyses stay.
pub fn prev_iv_copies_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if relax_backend::stats::opt_off(options, "-previv") || f.blocks.len() < 2 {
        return false;
    }
    let mut changed = false;
    // one rewrite per round (tables are rebuilt); a rewritten loop's reads no longer name g
    for _ in 0..MAX_PREV_IV {
        let Some((g, r, sites)) = prev_iv_find(f, a) else { break };
        for &(lb, k, delta) in sites.iter().rev() {
            let t = f.vreg(Cls::I);
            let pos = f.blocks.pos(lb as usize).at(k);
            let mut i = f.blocks.insts(lb as usize)[k].clone();
            i.vregs_mut(&mut f.ops, |x| {
                if *x == g {
                    *x = t;
                }
            });
            f.blocks.at_mut(lb as usize).set(k, i);
            f.blocks.at_mut(lb as usize).insert(k, Inst::IBinI(IOp::Add, U64_TY, t, r, delta), pos);
        }
        a.apply(PassMut::InstsOnly);
        changed = true;
    }
    changed
}

/// The offset from r's header value R that each vreg holds after instruction k of `insts`
/// (`sym` updated in place): copies and constant adds of known offsets; anything else unknown.
fn sym_step(ops: &OpPool, i: &Inst, sym: &mut FxHashMap<u32, i64>) {
    let v = match *i {
        Inst::Mov(_, y) => sym.get(&y.0).copied(),
        Inst::IBinI(IOp::Add, it, _, y, c) if it.bits == 64 => sym.get(&y.0).map(|o| o.wrapping_add(c)),
        Inst::IBinI(IOp::Sub, it, _, y, c) if it.bits == 64 => sym.get(&y.0).map(|o| o.wrapping_sub(c)),
        _ => None,
    };
    for_defs(ops, i, |d| match v {
        Some(o) => {
            sym.insert(d.0, o);
        }
        None => {
            sym.remove(&d.0);
        }
    });
}

/// prev_iv_copies' analysis: (g, r, the reads of g with the offset `g - r` at each) of one loop.
fn prev_iv_find(f: &Func, a: &mut FuncAnalysis) -> Option<(VReg, VReg, Vec<(u32, usize, i64)>)> {
    let loops = candidate_loops(f, a);
    if loops.is_empty() {
        return None;
    }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut def_at: Vec<(u32, usize)> = vec![(u32::MAX, 0); nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k);
            });
        }
    }
    let dom = a.dom(f);
    let offset_source = |(b, i): (u32, usize)| match f.blocks.insts(b as usize)[i] {
        Inst::Mov(_, y) => Some((y, 0)),
        Inst::IBinI(IOp::Add, it, _, y, c) if it.bits == 64 => Some((y, c)),
        Inst::IBinI(IOp::Sub, it, _, y, c) if it.bits == 64 => Some((y, c.wrapping_neg())),
        _ => None,
    };
    // A single definition can run repeatedly. It must dominate its own read
    // at each link, including the base where we stop tracing.
    let base_off = |mut v: VReg, mut at: (u32, usize)| -> Option<(VReg, i64)> {
        let mut k = 0i64;
        for depth in 0..=16 {
            if ndef[v.0 as usize] != 1 {
                return None;
            }
            let def = def_at[v.0 as usize];
            if def.0 == u32::MAX {
                return f.is_param(v).then_some((v, k));
            }
            if !dom.before(def, at) {
                return None;
            }
            if depth == 16 {
                break;
            }
            let Some((y, c)) = offset_source(def) else { break };
            at = def;
            v = y;
            k = k.wrapping_add(c);
        }
        Some((v, k))
    };
    let val = |at| -> Option<(VReg, i64)> {
        let (y, c) = offset_source(at)?;
        let (base, k) = base_off(y, at)?;
        Some((base, k.wrapping_add(c)))
    };
    // (the unreachable blocks' edges included)
    let preds = PredGraph::new(f, &vec![true; f.blocks.len()]);
    for l in loops {
        // blocks from which the header can be reached (backwards from it, outside the loop)
        let mut to_header = vec![false; f.blocks.len()];
        {
            let mut work = vec![l.header];
            while let Some(x) = work.pop() {
                for &p in &preds[x as usize] {
                    if !to_header[p as usize] && !l.member[p as usize] {
                        to_header[p as usize] = true;
                        work.push(p);
                    }
                }
            }
        }
        // the outside definition of v that enters the loop: one block that reaches the header
        // has definitions (its last one counts); definitions after the loop (a remainder step)
        // never reach it
        let outside = |v: VReg| -> Option<(u32, usize)> {
            let mut out: Option<(u32, usize)> = None;
            for (bi, bl) in f.blocks.iter().enumerate() {
                if l.member[bi] || !to_header[bi] {
                    continue;
                }
                for (k, i) in bl.insts.iter().enumerate() {
                    let mut hit = false;
                    for_defs(&f.ops, i, |dd| hit |= dd == v);
                    if hit {
                        if out.is_some_and(|o| o.0 != bi as u32) {
                            return None;
                        }
                        out = Some((bi as u32, k));
                    }
                }
            }
            out
        };
        for &b in &l.blocks {
            let insts = f.blocks.insts(b as usize);
            // r: a multi-def value every loop definition of which is in b, each `r + s`
            let mut rs: Vec<VReg> = Vec::new();
            for i in insts.iter() {
                for_defs(&f.ops, i, |d| {
                    if ndef[d.0 as usize] >= 2 && f.cls(d) == Cls::I && !rs.contains(&d) {
                        rs.push(d)
                    }
                });
            }
            for r in rs {
                let rd = defs_in(f, &l, r);
                if rd.iter().any(|d| d.0 != b) {
                    continue;
                }
                // the values in b as offsets from r's value at b's start
                let mut sym: FxHashMap<u32, i64> = FxHashMap::default();
                sym.insert(r.0, 0);
                let mut r_ok = true;
                for (k, i) in insts.iter().enumerate() {
                    sym_step(&f.ops, i, &mut sym);
                    if rd.iter().any(|d| d.1 == k) && !sym.contains_key(&r.0) {
                        r_ok = false;
                    }
                }
                let Some(&s_end) = sym.get(&r.0).filter(|_| r_ok) else { continue };
                // g candidates: defined in b at a known offset, every loop definition in b
                let mut cands: Vec<u32> = sym.keys().copied().filter(|&v| v != r.0 && ndef[v as usize] >= 2 && f.vregs[v as usize].cls() == Cls::I).collect();
                cands.sort_unstable();
                for gv in cands {
                    let g = VReg(gv);
                    let gd = defs_in(f, &l, g);
                    if gd.is_empty() || gd.iter().any(|d| d.0 != b) {
                        continue;
                    }
                    let delta = sym[&gv].wrapping_sub(s_end);
                    // second walk: g starts at r + delta; its offset at every read in b
                    let mut sym2: FxHashMap<u32, i64> = FxHashMap::default();
                    sym2.insert(r.0, 0);
                    sym2.insert(gv, delta);
                    let mut sites: Vec<(u32, usize, i64)> = Vec::new();
                    let mut ok = true;
                    for (k, i) in insts.iter().enumerate() {
                        let (mut reads, mut writes) = (false, false);
                        for_uses(&f.ops, i, |u| reads |= u == g);
                        for_defs(&f.ops, i, |u| writes |= u == g);
                        if reads && !writes {
                            match (sym2.get(&gv), sym2.get(&r.0)) {
                                (Some(go), Some(ro)) => sites.push((b, k, go.wrapping_sub(*ro))),
                                _ => {}
                            }
                        }
                        sym_step(&f.ops, i, &mut sym2);
                        if writes && !sym2.contains_key(&gv) {
                            ok = false;
                        }
                    }
                    if !ok || sym2.get(&gv).map(|go| go.wrapping_sub(sym2[&r.0])) != Some(delta) {
                        continue;
                    }
                    // the entry: both assigned once outside, in one block dominating the header,
                    // from one base with the same difference
                    let (Some(go), Some(ro)) = (outside(g), outside(r)) else { continue };
                    if go.0 != ro.0 || !dom.before((go.0, usize::MAX), (l.header, 0)) {
                        continue;
                    }
                    let (Some((gb, gk0)), Some((rb, rk0))) = (val(go), val(ro)) else { continue };
                    if gb != rb || gk0.wrapping_sub(rk0) != delta {
                        continue;
                    }
                    // reads in the loop's other blocks: g == r + delta there
                    for &lb in &l.blocks {
                        if lb == b {
                            continue;
                        }
                        for (k, i) in f.blocks.insts(lb as usize).iter().enumerate() {
                            let (mut reads, mut writes) = (false, false);
                            for_uses(&f.ops, i, |u| reads |= u == g);
                            for_defs(&f.ops, i, |u| writes |= u == g);
                            if reads && !writes {
                                sites.push((lb, k, delta));
                            }
                        }
                    }
                    if sites.is_empty() {
                        continue;
                    }
                    sites.sort_unstable();
                    if trace() {
                        eprintln!("previv: {} loop b{}: {:?} = {:?} {:+} ({} reads)", f.name(), l.header, g, r, delta, sites.len());
                    }
                    return Some((g, r, sites));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        f.blocks.at_mut(b as usize).set_insts(insts, 1);
        f.blocks[b as usize].term = term;
    }

    /// Six counted loops in a row, `for i in 0..n { y[i] += 1 }` each (its bounds check `i < len`
    /// in the shape fold_ranges leaves): every one gets its check-free clone, as each of
    /// `SparseLu::solve`'s five loops should (a cap of four left the fifth checked).
    #[derive(Clone, Copy, PartialEq)]
    enum Check {
        /// `i < len`, len a parameter
        Counter,
        /// `i < len`, len loaded in the loop
        VariantLen,
        /// `y[0] < len`, the index loaded in the loop
        LoadedIndex,
    }

    /// Counted loops in a row, `for i in 0..n { y[x] += 1 }` each with one bounds check `x < len`
    /// of the kind `checks` names. Loop k's head is at position 0x200 + k, its check at 0x100 + k.
    fn checked_loops(checks: &[Check]) -> Func {
        let mut f = Func::new("checked_loops".into(), 0);
        let [y, len, n] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([y, len, n]);
        let mut pre = f.block();
        for (k, &check) in checks.iter().enumerate() {
            let [i, c, t, i2, cy, off, a, v, v2, sym, own] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [h, body, ok, cold, next] = std::array::from_fn(|_| f.block());
            put(&mut f, pre, vec![Inst::Iconst(i, 0)], Term::Jump(h));
            put(&mut f, h, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, body, next));
            f.blocks.at_mut(h as usize).set_all_pos(vec![0x200 + k as u64]);
            let mut insts = vec![Inst::Mov(t, i), Inst::IBinI(IOp::Add, U64_TY, i2, i, 1), Inst::Mov(i, i2)];
            let (x, bound) = match check {
                Check::Counter => (t, len),
                Check::VariantLen => {
                    insts.push(Inst::Load(Mem::Int(8, false), own, y, 0));
                    (t, own)
                }
                Check::LoadedIndex => {
                    insts.push(Inst::Load(Mem::Int(8, false), own, y, 0));
                    (own, len)
                }
            };
            insts.push(Inst::ICmp(Cond::Lt, false, cy, x, bound));
            put(&mut f, body, insts, Term::Branch(cy, ok, cold));
            let last = f.blocks.insts(body as usize).len() - 1;
            f.blocks.at_mut(body as usize).set_pos(last, 0x100 + k as u64);
            put(
                &mut f,
                ok,
                vec![Inst::IBinI(IOp::Shl, U64_TY, off, x, 2), Inst::IBin(IOp::Add, U64_TY, a, y, off), Inst::Load(Mem::Int(4, false), v, a, 0), Inst::IBinI(IOp::Add, U64_TY, v2, v, 1), Inst::Store(Mem::Int(4, false), a, 0, v2)],
                Term::Jump(h),
            );
            let call = f.ops.call(Callee::Host(Sym { id: 5, off: 0 }), [x, bound, sym], []);
            put(&mut f, cold, vec![Inst::Iconst(sym, 0), call], Term::Unreachable);
            pre = next;
        }
        put(&mut f, pre, vec![], Term::Ret0);
        f.verify().unwrap();
        f
    }

    /// The bounds-check remarks of one versioning: (check or loop position, loop position, reason),
    /// sorted.
    fn bce_remarks(checks: &[Check]) -> Vec<(u64, u64, BceReason)> {
        let mut f = checked_loops(checks);
        let c = remark::begin();
        version_bounds_loops(&relax_session::Options::default(), &mut f);
        f.verify().unwrap();
        let mut v: Vec<_> = remark::take(c).bce.iter().map(|r| (r.pos, r.loop_pos, r.reason)).collect();
        v.sort_by_key(|r| (r.0, r.1));
        v
    }

    /// makepad inspect `remarks`: each check a versioning drops, each it keeps and why, and the
    /// loops past the per-fn cap.
    #[test]
    fn version_remarks_name_each_check_and_the_capped_loop() {
        use BceReason as R;
        assert_eq!(bce_remarks(&[Check::VariantLen, Check::LoadedIndex, Check::Counter]), [(0x100, 0x200, R::VariantBound), (0x101, 0x201, R::NonLinearIndex), (0x102, 0x202, R::VersionedFastLoop)]);
        let got = bce_remarks(&[Check::Counter; MAX_LOOPS + 1]);
        let versioned: Vec<u64> = got.iter().filter(|r| r.2 == R::VersionedFastLoop && r.1 == r.0 + 0x100).map(|r| r.0 - 0x100).collect();
        let capped: Vec<u64> = got.iter().filter(|r| r.2 == R::MaxLoopsCap && r.0 == r.1).map(|r| r.0 - 0x200).collect();
        assert_eq!((versioned.len(), capped.len(), got.len()), (MAX_LOOPS, 1, MAX_LOOPS + 1), "{got:x?}");
        assert!(!versioned.contains(&capped[0]), "{got:x?}");
    }

    #[test]
    fn versions_every_counted_loop_of_a_long_function() {
        let mut f = Func::new("six_loops".into(), 0);
        let [y, len, n] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([y, len, n]);
        let mut headers = Vec::new();
        let mut pre = f.block();
        for _ in 0..6 {
            let [i, c, t, i2, cy, off, a, v, v2, sym] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [h, body, ok, cold, next] = std::array::from_fn(|_| f.block());
            put(&mut f, pre, vec![Inst::Iconst(i, 0)], Term::Jump(h));
            put(&mut f, h, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, body, next));
            put(&mut f, body, vec![Inst::Mov(t, i), Inst::IBinI(IOp::Add, U64_TY, i2, i, 1), Inst::Mov(i, i2), Inst::ICmp(Cond::Lt, false, cy, t, len)], Term::Branch(cy, ok, cold));
            put(
                &mut f,
                ok,
                vec![Inst::IBinI(IOp::Shl, U64_TY, off, t, 2), Inst::IBin(IOp::Add, U64_TY, a, y, off), Inst::Load(Mem::Int(4, false), v, a, 0), Inst::IBinI(IOp::Add, U64_TY, v2, v, 1), Inst::Store(Mem::Int(4, false), a, 0, v2)],
                Term::Jump(h),
            );
            let call = f.ops.call(Callee::Host(Sym { id: 5, off: 0 }), [t, len, sym], []);
            put(&mut f, cold, vec![Inst::Iconst(sym, 0), call], Term::Unreachable);
            headers.push(h);
            pre = next;
        }
        put(&mut f, pre, vec![], Term::Ret0);
        f.verify().unwrap();
        assert!(version_bounds_loops(&relax_session::Options::default(), &mut f));
        f.verify().unwrap();
        for h in headers {
            // the guard in front of it runs the original loop when it fails
            assert!(f.blocks.iter().any(|b| matches!(b.term, Term::Branch(_, _, e) if e == h)), "the loop at b{h} has no check-free clone\n{}", f.dump());
        }
    }
}
