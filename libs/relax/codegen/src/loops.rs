//! Loop transformations for hot code (run by O3 after the optimiser): unrolling of small
//! single-block counted loops.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use relax_base::range_domain::Congruence;
use relax_backend::analysis::{FuncAnalysis, PassMut, PredGraph};
use relax_backend::regalloc::{for_defs, for_uses};
use relax_backend::rir::*;
use crate::OptObjective;
// (vectorize.rs names loops by it too)
pub(crate) use relax_backend::remark::head_pos;
use scratch::{collected, filled, lease, Lease, RegMap};

/// The loop and vector passes' working buffers, kept per thread between functions: capacity only.
/// A pass leases the lists it needs and its leases hand them back, so a pass inside another (or a
/// retry of itself) leases others.
pub(crate) mod scratch {
    use crate::vectorize::{Cand, FieldNode, LNode, Lanes, LaneTuple, Reduction, SlpNode, SlpOp, Stream, Sv, WOp};
    use relax_backend::rir::{Inst, Mem, VReg};
    use relax_base::zone_alloc as z;
    use std::cell::RefCell;

    /// What a thread keeps between functions, in bytes: every buffer together.
    pub(super) const MAX_RETAIN_BYTES: usize = 4 << 20;
    /// The buffers of one element type a thread keeps.
    const MAX_POOLED: usize = 24;
    /// A new buffer's room.
    const FIRST: usize = 16;

    /// An element type of the kept buffers.
    pub(crate) trait Pooled: Copy + 'static {
        fn pool(s: &mut LoopsScratch) -> &mut Vec<Vec<Self>>;
    }

    macro_rules! loops_scratch {
        ($($field:ident: $ty:ty,)*) => {
            #[derive(Default)]
            pub(crate) struct LoopsScratch {
                /// of the buffers and the lists that hold them
                bytes: usize,
                $($field: Vec<Vec<$ty>>,)*
            }
            $(impl Pooled for $ty {
                #[inline]
                fn pool(s: &mut LoopsScratch) -> &mut Vec<Vec<$ty>> { &mut s.$field }
            })*
            const _: () = { $(assert!(size_of::<$ty>() <= 96 && !std::mem::needs_drop::<$ty>());)* };

            #[cfg(test)]
            impl LoopsScratch {
                /// Where each buffer is and its bytes, then the lists that hold them.
                pub(crate) fn storage(&self) -> Vec<(*const u8, usize)> {
                    let mut all = Vec::new();
                    $(all.extend(self.$field.iter().map(|v| (v.as_ptr().cast(), v.capacity() * size_of::<$ty>())));
                    all.push((self.$field.as_ptr().cast(), self.$field.capacity() * size_of::<Vec<$ty>>()));)*
                    all
                }
                pub(crate) fn bytes(&self) -> usize { self.bytes }
            }
        };
    }

    loops_scratch! {
        flags: bool,
        masks: u8,
        words: u32,
        longs: u64,
        sizes: usize,
        regs: VReg,
        insts: Inst,
        int_consts: Option<i64>,
        bit_consts: Option<u64>,
        addr_keys: Option<super::AddrKey>,
        sites: Option<(u32, usize)>,
        pairs: (u32, u32),
        reg_pairs: (VReg, VReg),
        edges: (u32, VReg),
        reg_sites: (u32, usize),
        placed: (Inst, u64),
        over: (Mem, VReg, i32, usize, VReg, VReg),
        chains: (VReg, VReg, i64),
        reg_sums: (VReg, VReg, VReg),
        scaled: (VReg, VReg, u8),
        loads: super::SharedLoad,
        runs: super::ByteRun,
        fields: super::FieldStore,
        field_runs: (VReg, usize, usize),
        splats: (usize, usize, u128),
        locals: (VReg, i64),
        replaced: (usize, Inst),
        steps: super::CounterStep,
        counters: super::UnrollIv,
        spans: (i64, i64),
        slot_rooms: (u32, super::slot_init::Room),
        slot_taints: (VReg, u32),
        slots: Option<u32>,
        def_sites: Option<(usize, usize)>,
        fills: ((usize, usize), u32, i64),
        stamped_longs: (u32, u64),
        stamped_lanes: (u32, (VReg, usize, usize)),
        double_slots: Option<(u32, u32)>,
        lane_ops: (SlpOp, VReg),
        slp_nodes: (LaneTuple, SlpNode),
        slp_seen: (LaneTuple, usize),
        quad_seeds: (LaneTuple, usize, Option<[usize; 3]>),
        quad_outs: ((SlpOp, Option<i64>), LaneTuple, usize),
        field_nodes: (Lanes, FieldNode),
        field_seen: (Lanes, usize),
        values: Sv,
        ops: WOp,
        streams: Stream,
        stream_ops: (Stream, usize),
        end_guards: (VReg, i64, VReg, i64),
        lt_guards: (VReg, i64, super::Bound, bool),
        reg_flags: (VReg, bool),
        narrowed: (VReg, relax_backend::rir::IntTy),
        extended: (usize, bool),
        sums: (VReg, Reduction),
        updates: (usize, usize),
        lane_nodes: LNode,
        lane_cands: Cand,
    }

    relax_session::memo_local! {
        static LOOPS_SCRATCH: RefCell<LoopsScratch>;
    }

    /// Whether an arena holds `p`: a block a thread must not keep, whichever phase it is in now.
    pub(super) fn arena_owns(p: *const u8) -> bool {
        z::compiler_owns(p) || z::burst_owns(p) || z::slots_owns(p) || z::domain_owns(p)
    }

    fn take<T: Pooled>() -> Vec<T> {
        LOOPS_SCRATCH.try_with(|s| {
            let mut s = s.borrow_mut();
            let v = T::pool(&mut s).pop()?;
            s.bytes -= v.capacity() * size_of::<T>();
            Some(v)
        }).ok().flatten().unwrap_or_default()
    }

    /// Keeps `v`'s room. An unwind, an arena's block or a buffer over the limit is freed; when the
    /// limit is reached the thread starts over with this one.
    fn give<T: Pooled>(mut v: Vec<T>) {
        let bytes = v.capacity() * size_of::<T>();
        if bytes == 0 || bytes > MAX_RETAIN_BYTES || std::thread::panicking() || arena_owns(v.as_ptr().cast()) { return; }
        v.clear();
        let _ = LOOPS_SCRATCH.try_with(|s| {
            let mut s = s.borrow_mut();
            if s.bytes + bytes > MAX_RETAIN_BYTES { *s = LoopsScratch::default(); }
            if T::pool(&mut s).capacity() == 0 {
                let list: Vec<Vec<T>> = z::kept_with(|| Vec::with_capacity(MAX_POOLED));
                let own = list.capacity() * size_of::<Vec<T>>();
                if arena_owns(list.as_ptr().cast()) || s.bytes + own + bytes > MAX_RETAIN_BYTES { return; }
                s.bytes += own;
                *T::pool(&mut s) = list;
            }
            let pool = T::pool(&mut s);
            // (the list never grows)
            if pool.len() == pool.capacity() { return; }
            pool.push(v);
            s.bytes += bytes;
        });
    }

    /// A list whose buffer goes back to the thread's scratch.
    pub(crate) struct Lease<T: Pooled>(Vec<T>);

    impl<T: Pooled> Drop for Lease<T> {
        #[inline]
        fn drop(&mut self) { give(std::mem::take(&mut self.0)); }
    }

    impl<T: Pooled> std::ops::Deref for Lease<T> {
        type Target = Vec<T>;
        #[inline]
        fn deref(&self) -> &Vec<T> { &self.0 }
    }

    impl<T: Pooled> std::ops::DerefMut for Lease<T> {
        #[inline]
        fn deref_mut(&mut self) -> &mut Vec<T> { &mut self.0 }
    }

    impl<'a, T: Pooled> IntoIterator for &'a Lease<T> {
        type Item = &'a T;
        type IntoIter = std::slice::Iter<'a, T>;
        #[inline]
        fn into_iter(self) -> Self::IntoIter { self.0.iter() }
    }

    /// An empty list. Its first allocation is the kept phase's, where growth then stays.
    #[inline]
    pub(crate) fn lease<T: Pooled>() -> Lease<T> { with_room(FIRST) }

    fn with_room<T: Pooled>(n: usize) -> Lease<T> {
        let mut v = take::<T>();
        if v.capacity() < n { z::kept_with(|| v.reserve_exact(n)); }
        Lease(v)
    }

    /// `n` times `x`.
    #[inline]
    pub(crate) fn filled<T: Pooled>(n: usize, x: T) -> Lease<T> {
        let mut v = with_room(n);
        v.resize(n, x);
        v
    }

    #[inline]
    pub(crate) fn collected<T: Pooled>(items: impl IntoIterator<Item = T>) -> Lease<T> {
        let mut v = lease();
        v.extend(items);
        v
    }

    /// Values by register. An entry counts under the current stamp only, so `clear` costs nothing.
    pub(crate) struct RegMap<T> where (u32, T): Pooled {
        at: Lease<(u32, T)>,
        /// never 0, the stamp of an entry that is not there
        now: u32,
    }

    impl<T: Copy> RegMap<T> where (u32, T): Pooled {
        pub(crate) fn new() -> Self { Self { at: lease(), now: 1 } }

        pub(crate) fn clear(&mut self) {
            self.now = self.now.checked_add(1).unwrap_or_else(|| {
                self.at.clear();
                1
            });
        }

        #[inline]
        pub(crate) fn get(&self, v: VReg) -> Option<&T> {
            self.at.get(v.0 as usize).filter(|e| e.0 == self.now).map(|e| &e.1)
        }

        #[inline]
        pub(crate) fn contains(&self, v: VReg) -> bool { self.get(v).is_some() }

        /// The entry of `v`, made from `new` when there is none.
        #[inline]
        pub(crate) fn or_insert(&mut self, v: VReg, new: T) -> &mut T {
            let k = v.0 as usize;
            if k >= self.at.len() {
                let n = (k + 1).max(2 * self.at.len()).max(64);
                self.at.resize(n, (0, new));
            }
            let e = &mut self.at[k];
            if e.0 != self.now { *e = (self.now, new); }
            &mut e.1
        }

        /// The value `v` had.
        #[inline]
        pub(crate) fn insert(&mut self, v: VReg, new: T) -> Option<T> {
            let old = self.get(v).copied();
            *self.or_insert(v, new) = new;
            old
        }

        #[inline]
        pub(crate) fn remove(&mut self, v: VReg) -> Option<T> {
            let old = self.get(v).copied();
            if old.is_some() { self.at[v.0 as usize].0 = 0; }
            old
        }
    }

    #[cfg(test)]
    pub(crate) fn with_kept<R>(f: impl FnOnce(&mut LoopsScratch) -> R) -> R {
        LOOPS_SCRATCH.with(|s| f(&mut s.borrow_mut()))
    }
}

/// The instructions of block `bi` and their positions.
pub(crate) fn copied(f: &Func, bi: usize) -> (Lease<Inst>, Lease<u64>) {
    (collected(f.blocks.insts(bi).iter().copied()), collected(f.blocks.pos(bi)))
}

/// The blocks the entry reaches.
fn reachable(f: &Func) -> Lease<bool> {
    let mut seen = filled(f.blocks.len(), false);
    let mut work = collected([0u32]);
    while let Some(b) = work.pop() {
        if std::mem::replace(&mut seen[b as usize], true) { continue; }
        f.blocks[b as usize].term.for_succs(&f.ops, |s| if !seen[s as usize] { work.push(s); });
    }
    seen
}

fn unroll_on(options: &relax_session::Options) -> bool {
    !options.no_unroll
}

/// A loop bound is a loop-invariant register or a constant.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Bound {
    Reg(VReg),
    Imm(i64),
}

fn writes_reg(ops: &OpPool, inst: &Inst, v: VReg) -> bool {
    let mut writes = false;
    inst.defs(ops, |d| writes |= d == v);
    writes
}

/// When rem = n % k, both n - rem (chunks_exact) and n on the rem == 0
/// edge are multiples of k. Neither operand may have been overwritten.
fn remainder_alignment(ops: &OpPool, before: &[Inst], n: VReg, rem: VReg) -> Congruence {
    for (i, inst) in before.iter().enumerate().rev() {
        if writes_reg(ops, inst, n) { break; }
        if !writes_reg(ops, inst, rem) { continue; }
        let modulus = match *inst {
            Inst::IBinI(IOp::And, U64, _, x, mask) if x == n && mask >= 0 && (mask as u64 + 1).is_power_of_two() => mask as u64 + 1,
            Inst::IBinI(IOp::Rem, U64, _, x, k) if x == n && k > 0 => k as u64,
            Inst::IBin(IOp::Rem, U64, _, x, divisor) if x == n => {
                let Some(Inst::Iconst(_, k)) = before[..i].iter().rev().find(|j| writes_reg(ops, j, divisor)) else { break };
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
fn entry_congruence(ops: &OpPool, block: BlockRef<'_>, head: u32, mut v: VReg) -> Congruence {
    if let (Term::Branch(c, t, e), Some((Inst::ICmpI(cc, _, d, r, 0), before))) = (&block.term, block.insts.split_last()) {
        if c == d && *d != v && t != e && ((*cc == Cond::Eq && *t == head) || (*cc == Cond::Ne && *e == head)) {
            let aligned = remainder_alignment(ops, before, v, *r);
            if aligned != Congruence::TOP { return aligned; }
        }
    }
    for (i, inst) in block.insts.iter().enumerate().rev() {
        if !writes_reg(ops, inst, v) { continue; }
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
                return remainder_alignment(ops, &block.insts[..i], n, rem),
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
        if bi as u32 == latch || !b.term.succs(&f.ops).any(|s| s == head) { continue; }
        let n = match end {
            Bound::Reg(v) => entry_congruence(&f.ops, b, head, v),
            Bound::Imm(k) => Congruence::new(0, k as u64),
        };
        if !n.implies(group, n.rem) || !entry_congruence(&f.ops, b, head, start).implies(group, n.rem) {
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

/// A cheap screen before any table of the whole body: a block that loops to itself, of `sizes`
/// instructions, the last of them the compare its branch reads.
fn has_counted_block(f: &Func, sizes: std::ops::RangeInclusive<usize>) -> bool {
    f.blocks.iter().enumerate().skip(1).any(|(i, b)| loop_branch(i, &b.term).is_some_and(|(c, ..)|
        sizes.contains(&b.insts.len()) && matches!(b.insts.last(), Some(Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..)) if *d == c)))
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
        if !f.name().contains(w.as_str()) {
            return false;
        }
    }
    let nb0 = f.blocks.len();
    let changed = has_counted_block(f, 2..=44) && unroll_single_block_loops(f, nb0);
    // Larger pairs paid for the duplicated conditional body on AArch64.
    let body_limit = if options.target.starts_with("aarch64-") { 48 } else { 28 };
    changed | unroll_conditional_loops(f, nb0, body_limit, options.target.starts_with("x86_64-"))
}

fn unroll_single_block_loops(f: &mut Func, nb0: usize) -> bool {
    let mut ndef = filled(f.vregs.len(), 0u32);
    let mut nuse = filled(f.vregs.len(), 0u32);
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        if let Term::Branch(c, _, _) = &b.term {
            nuse[c.0 as usize] += 1;
        }
        if let Some(vs) = f.ops.as_ret(&b.term) {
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
        let b = f.blocks.at(bi);
        let n = b.insts.len();
        if !(2..=44).contains(&n) || nuse[c.0 as usize] != 1 || b.insts.iter().any(|i| matches!(i, any_call!()))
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
                for_defs(&f.ops, i, |x| d |= x == m);
                d
            }) {
                continue;
            }
        }
        let mut idefs = lease::<usize>();
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |x| {
                if x == iv {
                    idefs.push(k);
                }
            });
        }
        if idefs.len() != 1 {
            continue;
        }
        // the increment's instructions (skipped in the unrolled copies)
        let mut inc = collected([idefs[0]]);
        let (it, step) = match b.insts[idefs[0]] {
            Inst::IBinI(IOp::Add, it, _, a, step @ 1..=16) if a == iv => (it, step),
            // Rotated lookahead test: old = next; next = old + step. Keep the copy in
            // each body since loads before it use the preceding iteration's old value.
            Inst::IBinI(IOp::Add, it, _, old, step @ 1..=16) if idefs[0] > 0
                && matches!(b.insts[idefs[0] - 1], Inst::Mov(d, s) if d == old && s == iv) => (it, step),
            Inst::Mov(_, t) => {
                match b.insts[..idefs[0]].iter().enumerate().rev().find(|(_, i)| {
                    let mut defines = false;
                    for_defs(&f.ops, i, |x| defines |= x == t);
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
            let mut defined = lease::<u32>();
            let mut carried = false;
            for i in b.insts {
                for_uses(&f.ops, i, |u2| {
                    if ndef[u2.0 as usize] == 1 && u2 != iv && !defined.contains(&u2.0) && b.insts.iter().any(|j| {
                        let mut d2 = false;
                        for_defs(&f.ops, j, |x| d2 |= x == u2);
                        d2
                    }) {
                        carried = true;
                    }
                });
                for_defs(&f.ops, i, |d| defined.push(d.0));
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
        let pos = f.blocks.term_pos(bi);
        let body: Vec<_> = b.insts[..n - 1].iter().enumerate().map(|(j, i)| (i.clone(), b.pos().get(j).unwrap_or(pos))).collect();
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
        let hb = BlockBuf { insts: hi.clone(), pos: vec![pos; hi.len()], term: Term::Branch(g1, h + 1, bi as u32), term_pos: pos, count: -1.0 };
        // H2: n - i >= K (unsigned; i < n, so no wrap)
        let (guard, limit) = if exact {
            (None, bvreg)
        } else {
            let (rem, g2, lim) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let insts = vec![Inst::IBin(IOp::Sub, U64_TY, rem, bvreg, iv), Inst::IBinI(IOp::Sub, U64_TY, lim, bvreg, span), Inst::ICmpI(Cond::Ge, false, g2, rem, span)];
            let h2 = BlockBuf { pos: vec![pos; insts.len()], insts, term: Term::Branch(g2, h + 2, bi as u32), term_pos: pos, count: -1.0 };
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
                for_defs(&f.ops, &i2, |d| defs.push(d));
                let mut newdef: FxHashMap<u32, VReg> = FxHashMap::default();
                for d in &defs {
                    if ndef[d.0 as usize] == 1 && *d != iv {
                        let nd = f.vreg(f.cls(*d));
                        newdef.insert(d.0, nd);
                    }
                }
                // a single-def vreg is never read by the instruction defining it: an occurrence of
                // one in newdef is its def; other occurrences read the current names
                i2.vregs_mut(&mut f.ops, |r| {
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
                    for_uses(&f.ops, i, |x| u3 |= x.0 == *v);
                    u3
                }) || matches!(&bl.term, Term::Branch(cc, _, _) if cc.0 == *v) || matches!(f.ops.as_ret(&bl.term), Some(vs) if vs.iter().any(|x| x.0 == *v)))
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
                for_uses(&f.ops, i, |u| {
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
        let ub = BlockBuf { insts: ui, pos: up, term, term_pos: pos, count: -1.0 };
        // outside entries into B now enter H
        for pb in 0..nb0 {
            if pb != bi {
                f.blocks[pb].term.map_succs(&mut f.ops, |s| if s as usize == bi { h } else { s });
            }
        }
        f.blocks.push(hb);
        f.blocks.extend(guard);
        f.blocks.push(ub);
        if !exact {
            // HL: the rest (< K iterations) in B, or none
            let g3 = f.vreg(Cls::I);
            let hl = vec![Inst::ICmp(test, signed, g3, iv, bvreg)];
            f.blocks.push(BlockBuf { insts: hl, pos: vec![pos], term: Term::Branch(g3, bi as u32, exit), term_pos: pos, count: -1.0 });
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
fn cond_store_addr_keys(f: &Func, reach: &[bool], ndef: &[u32], sites: &[Option<(u32, usize)>]) -> Lease<Option<AddrKey>> {
    let mut keys = filled(ndef.len(), None::<AddrKey>);
    let dom = relax_backend::dom::Dom::new(f);
    let depth = relax_backend::regalloc::loop_depths(f, reach);
    let mut single = collected(ndef.iter().map(|&n| n == 1));
    for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, _)| reach[*bi]) {
        for (k, i) in b.insts.iter().enumerate() {
            for_uses(&f.ops, i, |u| {
                let v = u.0 as usize;
                if single[v] && sites[v].is_some_and(|at| !dom.before(at, (bi as u32, k))) { single[v] = false; }
            });
        }
    }
    let base_key = |v: VReg| (f.cls(v) == Cls::I).then_some((AddrRoot::Base(v), None, 0));
    for &p in &f.params {
        if single[p.vreg.0 as usize] { keys[p.vreg.0 as usize] = base_key(p.vreg); }
    }
    for p in f.noalias() {
        if single[p.0 as usize] { keys[p.0 as usize] = Some((AddrRoot::Param(p), None, 0)); }
    }
    for bi in relax_backend::frame::block_rpo(f) {
        if !reach[bi as usize] { continue; }
        for i in f.blocks.insts(bi as usize) {
            let (d, key) = match *i {
                Inst::SlotAddr(d, s) => (d, Some((AddrRoot::Slot(s), None, 0))),
                _ if let Some(CallRef { rets, .. }) = f.ops.as_call(i) => {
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
    fn before(self, ops: &OpPool, i: &Inst) -> Option<Self> {
        let Self(x, s, k) = self;
        match *i {
            Inst::Mov(d, a) if d == x => Some(Self(a, s, k)),
            Inst::IBinI(IOp::Add, t, d, a, n) if d == x && t.bits == 64 =>
                Some(Self(a, s, k.wrapping_add(n.wrapping_shl(s.into())))),
            Inst::IBinI(IOp::Shl, t, d, a, n) if d == x && t.bits == 64 && (0..64 - i64::from(s)).contains(&n) =>
                Some(Self(a, s + n as u8, k)),
            _ => {
                let mut same = true;
                for_defs(ops, i, |d| same &= d != x);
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
    use relax_backend::regalloc::preds_of;
    let mut preds = None;
    let mut path = lease::<usize>();
    let mut changed = false;
    for latch in 1..f.blocks.len() {
        let b = f.blocks.at(latch);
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
            let [p] = &edges[h] else { break };
            h = *p as usize;
        }
        if h == 0 { continue; }
        let [a, b] = edges[h] else { continue };
        let mut pre = if a as usize == latch { b } else if b as usize == latch { a } else { continue } as usize;
        let unchanged = |i: &Inst| {
            let mut ok = true;
            for_defs(&f.ops, i, |d| ok &= d != base);
            ok
        };
        let project = |mut addr: IndexExpr, mut end: usize| {
            for &bi in path.iter() {
                let block = f.blocks.insts(bi);
                for i in block[..end.min(block.len())].iter().rev() {
                    addr = addr.before(&f.ops, i)?;
                }
                end = usize::MAX;
            }
            Some(addr)
        };
        if !path.iter().all(|&bi| f.blocks.insts(bi).iter().enumerate().all(|(j, i)|
            (bi == latch && j == sk) || (is_pure(i) && unchanged(i)))) { continue; }
        // Compare both addresses at the loop header, including any IV update
        // after the store. A different step or a truncated index cannot match.
        let Some(load) = project(IndexExpr(x, s, k.into()), lk) else { continue };
        let Some(next) = project(load, usize::MAX) else { continue };
        if project(IndexExpr(idx, shift, off.into()), sk) != Some(next) { continue; }
        // Rotation can leave a zero-trip test between the seed and header.
        // Cross only pure, single-entry guards preserving the address.
        while pre != 0 {
            let [p] = &edges[pre] else { break };
            if !f.blocks.insts(pre).iter().all(|i| is_pure(i) && unchanged(i) && load.before(&f.ops, i) == Some(load)) { break; }
            pre = *p as usize;
        }
        if path.contains(&pre) { continue; }
        let ins = f.blocks.insts(pre);
        let Some((seed, &Inst::Store(m, p, initial, first))) = ins.iter().enumerate().rfind(|(_, i)| !is_pure(i)) else { continue };
        if m != mem || p != base || !ins[seed + 1..].iter().all(unchanged) { continue; }
        let mut at = load;
        let seeded = ins.iter().rev().find_map(|i| {
            if let Inst::Iconst(d, n) = *i {
                if d == at.0 { return Some(n.wrapping_shl(at.1.into()).wrapping_add(at.2) == i64::from(initial)); }
            }
            at = match at.before(&f.ops, i) { Some(a) => a, None => return Some(false) };
            None
        });
        if seeded != Some(true) { continue; }
        let carry = f.vreg(Cls::I);
        f.blocks.at_mut(latch).set(lk, Inst::Mov(dst, carry));
        for (bi, pos, src) in [(pre, seed, first), (latch, sk, value)] {
            let mut b = f.blocks.at_mut(bi);
            b.insert(pos + 1, Inst::Mov(carry, src), b.pos().at(pos));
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
        let reach = reachable(f);
        let preds = relax_backend::regalloc::preds_of(f, &reach);
        let nv = f.vregs.len();
        let (mut ndef_reach, mut nuse_reach) = (filled(nv, 0u32), filled(nv, 0u32));
        for p in &f.params { ndef_reach[p.vreg.0 as usize] += 1; }
        let mut ndef_all = collected(ndef_reach.iter().copied());
        let mut sites = filled(nv, None::<(u32, usize)>);
        let mut tu = lease::<VReg>();
        for (bi, b) in f.blocks.iter().enumerate() {
            for (k, i) in b.insts.iter().enumerate() {
                for_defs(&f.ops, i, |d| {
                    ndef_all[d.0 as usize] += 1;
                    if reach[bi] {
                        ndef_reach[d.0 as usize] += 1;
                        sites[d.0 as usize] = Some((bi as u32, k));
                    }
                });
                if reach[bi] { for_uses(&f.ops, i, |u| nuse_reach[u.0 as usize] += 1); }
            }
            if !reach[bi] { continue; }
            relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut tu);
            for v in tu.iter() { nuse_reach[v.0 as usize] += 1; }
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
            let (hb, ab) = (f.blocks.at(head), f.blocks.at(arm as usize));
            // the head's last store to a place and what has to hold after it; `moves`: the store
            // itself goes down past the rest of the head (else only its value is read)
            let settled = |ops: &OpPool, hb: BlockRef<'_>, m: Mem, base: VReg, off: i32, moves: bool| {
                let at = hb.insts.iter().rposition(|i| matches!(*i, Inst::Store(m2, b2, o2, _) if m2 == m && same(base, off, b2, o2)))?;
                let Inst::Store(_, head_base, head_off, val) = hb.insts[at] else { return None };
                let n = relax_backend::passes::mem_size(m);
                hb.insts[at + 1..].iter().all(|i| {
                    let mut kept = true;
                    for_defs(ops, i, |d| kept &= d != val && !components(head_base).any(|v| d == v));
                    kept && match *i {
                        Inst::Load(m2, _, b2, o2) => !moves || apart(head_base, head_off, n, b2, o2, relax_backend::passes::mem_size(m2)),
                        Inst::Store(m2, b2, o2, _) => apart(head_base, head_off, n, b2, o2, relax_backend::passes::mem_size(m2)),
                        ref other => speculable(other),
                    }
                }).then_some((at, head_base, head_off, val))
            };
            // the arm's stores (place, head store, old value, new value) and its other code
            let mut over = lease::<(Mem, VReg, i32, usize, VReg, VReg)>();
            let mut moved = lease::<(Inst, u64)>();
            let mut ok = true;
            // Both paths require every arm definition to be private to the arm.
            for i in ab.insts {
                for_defs(&f.ops, i, |d| {
                    let mut n = 0;
                    for j in ab.insts { for_uses(&f.ops, j, |u| n += u32::from(u == d)); }
                    ok &= ndef_reach[d.0 as usize] == 1 && nuse_reach[d.0 as usize] == n;
                });
            }
            if !ok { continue; }
            for (k, i) in ab.insts.iter().enumerate() {
                let pos = ab.pos().at(k);
                match *i {
                    Inst::Store(m, base, off, new) => {
                        let n = relax_backend::passes::mem_size(m);
                        let Some((at, base, off, old)) = settled(&f.ops, hb, m, base, off, true) else { ok = false; break };
                        // The place moves with the head (its address is computed there: an
                        // element per iteration). One fixed place written every time round is a
                        // recurrence through memory (`phase += step; if phase >= 1.0 { phase -=
                        // 1.0 }`): the select would sit on its path where a predicted branch does
                        // not (measured on AArch64: an oscillator loop 13% slower).
                        let mut local = false;
                        for j in &hb.insts[..at] { for_defs(&f.ops, j, |d| local |= d == base); }
                        if !local { ok = false; break; }
                        // one store per place, the places apart from each other, values of one class
                        if over.iter().any(|&(m2, b2, o2, ..)| !apart(base, off, n, b2, o2, relax_backend::passes::mem_size(m2)))
                            || f.cls(old) != f.cls(new) {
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
                                let Some((_, _, _, val)) = settled(&f.ops, hb, m, base, off, false) else { ok = false; break };
                                if over.iter().any(|&(m2, b2, o2, ..)| !apart(base, off, n, b2, o2, relax_backend::passes::mem_size(m2))) {
                                    ok = false;
                                    break;
                                }
                                val
                            }
                        };
                        if f.cls(d) != f.cls(val) { ok = false; break; }
                        moved.push((forwarded_load(m, d, val), pos));
                    }
                    _ => moved.push((i.clone(), pos)),
                }
            }
            let in_place = !ok;
            if in_place {
                // In-place stores need a preceding write; a speculative load needs a preceding
                // access of the same type. A call or other barrier invalidates earlier witnesses.
                let mut last_def = RegMap::<usize>::new();
                let mut start = 0;
                for (k, i) in hb.insts.iter().enumerate() {
                    for_defs(&f.ops, i, |d| { last_def.insert(d, k); });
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
                            && (!write || last_def.contains(b2))
                            // Include the witness: a load may itself overwrite its address.
                            && components(b2).all(|v| last_def.get(v).is_none_or(|&def| def < at))
                    })
                };
                if !ab.insts.iter().all(|i| match *i {
                    Inst::Store(m, base, off, new) => {
                        let cls = match m { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
                        f.cls(new) == cls && witnessed(m, base, off, true)
                    }
                    Inst::Load(m, _, base, off) => witnessed(m, base, off, false),
                    _ => true,
                }) { continue; }
                over.clear();
                moved.clear();
            }
            let join = next as usize != 0 && preds[next as usize].len() == 2 && preds[next as usize].iter().all(|&p| p as usize == head || p == arm);
            let term_pos = hb.term_pos();
            // Block `b`'s contents, and nothing left in it.
            let empty = |f: &mut Func, b: usize| {
                let old = f.blocks.at(b).to_buf();
                let mut b = f.blocks.at_mut(b);
                b.clear();
                b.term = Term::Unreachable;
                b.set_term_pos(term_pos);
                b.set_count(-1.0);
                old
            };
            let ab = empty(f, arm as usize);
            if in_place {
                for (k, i) in ab.insts.into_iter().enumerate() {
                    let pos = ab.pos[k];
                    if let Inst::Store(m, base, off, new) = i {
                        let cls = f.cls(new);
                        let cur = f.vreg(cls);
                        let sel = f.vreg(cls);
                        let (t, e) = if on_true { (new, cur) } else { (cur, new) };
                        moved.extend([(Inst::Load(m, cur, base, off), pos), (Inst::Sel(sel, cond, t, e), pos), (Inst::Store(m, base, off, sel), pos)]);
                    } else {
                        moved.push((i, pos));
                    }
                }
            }
            let merged = collected(over.iter().map(|x| { let c = f.cls(x.4); f.vreg(c) }));
            let tail = join.then(|| {
                let mut tail = empty(f, next as usize);
                if in_place { return tail; }
                let mut defined = FxHashSet::default();
                for i in &mut tail.insts {
                    if let Inst::Load(m, d, base, off) = *i {
                        let source = if let Some(k) = over.iter().position(|x| x.0 == m && same(x.1, x.2, base, off)) {
                            Some((over[k].1, merged[k]))
                        } else {
                            // A settled head store survives the arm if every selected store writes other bytes.
                            settled(&f.ops, f.blocks.at(head), m, base, off, false).and_then(|(_, p, o, val)| {
                                over.iter().all(|&(m2, b2, o2, ..)| apart(p, o, relax_backend::passes::mem_size(m), b2, o2, relax_backend::passes::mem_size(m2)))
                                    .then_some((p, val))
                            })
                        };
                        if let Some((p, val)) = source {
                            if !defined.contains(&val) && !components(p).any(|v| defined.contains(&v))
                                && f.cls(d) == f.cls(val) {
                                *i = forwarded_load(m, d, val);
                            }
                        }
                    } else if !speculable(i) {
                        break;
                    }
                    for_defs(&f.ops, i, |d| { defined.insert(d); });
                }
                tail
            });
            let mut b = f.blocks.at_mut(head);
            let mut gone = collected(over.iter().map(|x| x.3));
            gone.sort_unstable_by(|x, y| y.cmp(x));
            for &at in gone.iter() {
                b.remove(at);
            }
            for &(i, pos) in moved.iter() {
                b.push(i, pos);
            }
            for (&(m, base, off, _, old, new), &d) in over.iter().zip(merged.iter()) {
                let (t, e) = if on_true { (new, old) } else { (old, new) };
                b.extend([Inst::Sel(d, cond, t, e), Inst::Store(m, base, off, d)], term_pos);
            }
            b.term = Term::Jump(next);
            if let Some(tail) = tail {
                b.extend_with(&tail.insts, &tail.pos);
                b.term = tail.term;
                b.set_term_pos(tail.term_pos);
            }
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
    let reach = reachable(f);
    let preds = relax_backend::regalloc::preds_of(f, &reach);
    let mut touched = filled(f.blocks.len(), false);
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
            (collected([head as u32, arm, latch]), latch)
        } else {
            // A two-block body can leave through a break in the head. Preserve
            // that edge in every copy, even the first of a complete pair.
            let latch = [a, b].into_iter().find(|&n| (n as usize) < original && n as usize != head
                && preds[n as usize] == [head as u32]
                && matches!(f.blocks[n as usize].term, Term::Branch(_, y, z) if y == head as u32 || z == head as u32));
            let Some(latch) = latch else { continue };
            if a as usize == head || b as usize == head { continue; }
            (collected([head as u32, latch]), latch)
        };
        let outside = collected(preds[head].iter().copied().filter(|p| *p != latch));
        if members.iter().chain(outside.iter()).any(|&b| touched[b as usize]) { continue; }
        if outside.is_empty() || outside.iter().any(|p| !matches!(f.blocks[*p as usize].term, Term::Jump(_) | Term::Branch(..))) { continue; }
        let blocks = || members.iter().map(|&b| f.blocks.at(b as usize));
        if blocks().flat_map(|b| b.insts).any(|i| matches!(i, any_call!())) { continue; }
        let size = blocks().map(|b| b.insts.len()).sum::<usize>();
        if size > body_limit {
            // Forwarded fields add copies to an optional arm and its join.
            // Charge the x64 pair for the work left after copy coalescing and
            // constant rematerialisation. Keep the existing larger-body ceiling.
            if !x64 || size > 48 || blocks().flat_map(|b| b.insts)
                .filter(|i| !matches!(i, Inst::Mov(..) | Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::ICmpI(..)))
                .count() > body_limit { continue; }
        }
        let lb = f.blocks.at(latch as usize);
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
        for &b in members.iter() {
            let insts = f.blocks.insts(b as usize);
            for (k, i) in insts.iter().enumerate() {
                for_defs(&f.ops, i, |d| {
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
        let pos = lb.term_pos();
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
        let cmp = f.blocks.insts(latch as usize).last().unwrap().clone();
        f.blocks.push(BlockBuf { pos: vec![pos; init.len()], insts: init, term: Term::Branch(enough, first, head as u32), term_pos: pos, count: -1.0 });
        for start in [first, second] {
            for &b in members.iter() {
                let mut copy = f.blocks.at(b as usize).to_buf();
                if b == latch {
                    let last = copy.insts.last_mut().unwrap();
                    *last = Inst::Iconst(c, i64::from(yes == head as u32));
                    copy.term = if start == first { Term::Jump(second) } else {
                        copy.insts.push(Inst::ICmp(Cond::Lt, false, enough, iv, limit));
                        copy.pos.push(pos);
                        Term::Branch(enough, first, tail)
                    };
                } else {
                    copy.term.map_succs(&mut f.ops, |s| members.iter().position(|&b| b == s).map_or(s, |k| start + k as u32));
                }
                f.blocks.push(copy);
            }
        }
        f.blocks.push(BlockBuf { insts: vec![cmp], pos: vec![pos], term: Term::Branch(c, yes, no), term_pos: pos, count: -1.0 });
        for &b in members.iter().chain(outside.iter()) { touched[b as usize] = true; }
        for &p in outside.iter() { f.blocks[p as usize].term.map_succs(&mut f.ops, |s| if s == head as u32 { entry } else { s }); }
        changed = true;
    }
    changed
}

pub(crate) const U64_TY: IntTy = IntTy { bits: 64, signed: false };

fn vectorize_on(options: &relax_session::Options) -> bool {
    !options.no_vectorize && options.target != "x86_64-unknown-none"
}

/// A read before the next write on any exit path, counting reentry as a read.
/// Search shared tails only once per register.
fn read_after_exit(f: &Func, mut work: Lease<u32>, head: u32, v: VReg) -> bool {
    if work.is_empty() { return false; }
    let mut seen = filled(f.blocks.len(), false);
    let mut uses = lease::<VReg>();
    while let Some(b) = work.pop() {
        if b == head { return true; }
        if std::mem::replace(&mut seen[b as usize], true) { continue; }
        let bl = f.blocks.at(b as usize);
        let mut written = false;
        for (k, i) in bl.insts.iter().enumerate() {
            let mut reads = false;
            for_uses(&f.ops, i, |u| reads |= u == v);
            if reads { return true; }
            // (an invoked call that unwinds has written nothing)
            if writes_reg(&f.ops, i, v) && !(k + 1 == bl.insts.len() && matches!(bl.term, Term::Invoke(..))) {
                written = true;
                break;
            }
        }
        if written { continue; }
        relax_backend::regalloc::term_uses(&f.ops, &bl.term, &mut uses);
        if uses.contains(&v) { return true; }
        work.extend(bl.term.succs(&f.ops));
    }
    false
}

/// `a` and `b` hold one value at the end of block `p`: both traced back through copies, along
/// single predecessors, to one register or one constant.
fn equal_at_end(f: &Func, preds: &PredGraph, mut p: u32, mut a: VReg, mut b: VReg) -> bool {
    // the constant a side was traced to (its register is then no longer followed)
    let (mut ka, mut kb) = (None, None);
    for _ in 0..8 {
        for i in f.blocks.insts(p as usize).iter().rev() {
            let (wa, wb) = (ka.is_none() && writes_reg(&f.ops, i, a), kb.is_none() && writes_reg(&f.ops, i, b));
            if !wa && !wb { continue; }
            match *i {
                Inst::Mov(_, s) => {
                    if wa { a = s; }
                    if wb { b = s; }
                }
                Inst::Iconst(_, k) => {
                    if wa { ka = Some(k); }
                    if wb { kb = Some(k); }
                }
                _ => return false,
            }
            match (ka, kb) {
                (Some(x), Some(y)) => return x == y,
                (None, None) if a == b => return true,
                _ => {}
            }
        }
        let [q] = preds[p as usize][..] else { return false };
        p = q;
    }
    false
}

/// The value of a counter one iteration back, kept in a second register: loop rotation copies a
/// header's `j = i` to every latch, below a body that advanced `i` first:
///
/// ```text
/// B: t = i + c; i = t; ..reads of j..; j = i; if i < n { B } else { exit }
/// ```
///
/// `j == i` at every entry of `B`, so the body reads `i` for `j` (and `t` for `i` where it had
/// already advanced), and the step moves to the latches in place of the copies: one induction
/// variable, the shape the vectorisers and unroll_loops take. Loops in which the step runs exactly
/// once per iteration. An exit between the step and a latch keeps the loop as it is when `i` is
/// read behind it. Returns whether anything changed.
fn merge_lagging_counters(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if relax_backend::stats::opt_off(options, "-lagiv") || relax_backend::passes::forward_only(f) { return false; }
    let (_, preds, loops) = a.loops_cfg(f);
    let mut changed = false;
    let mut copies = lease::<(VReg, VReg)>();
    for &(head, ref m) in loops {
        if head == 0 { continue; }
        let latches = collected(preds[head as usize].iter().copied().filter(|&p| m[p as usize]));
        // an iteration ends at its latch
        if latches.iter().any(|&l| f.blocks[l as usize].term.succs(&f.ops).any(|s| s != head && m[s as usize])) { continue; }
        copies.clear();
        copies.extend(f.blocks.insts(latches[0] as usize).iter().filter_map(|i| match *i {
            Inst::Mov(j, i) if j != i && f.cls(i) == Cls::I => Some((j, i)),
            _ => None,
        }));
        for &(j, i) in copies.iter() { changed |= merge_lagging_counter(f, preds, head, m, &latches, j, i); }
    }
    a.apply_if(changed, PassMut::InstsOnly)
}

/// The copies `j = i` at the latches of one loop (`merge_lagging_counters`).
fn merge_lagging_counter(f: &mut Func, preds: &PredGraph, head: u32, m: &[bool], latches: &[u32], j: VReg, i: VReg) -> bool {
    let defs = |f: &Func, v: VReg| {
        let mut at = lease::<(u32, usize)>();
        for b in (0..m.len()).filter(|&b| m[b]) {
            at.extend(f.blocks.insts(b).iter().enumerate().filter(|(_, x)| writes_reg(&f.ops, x, v)).map(|(k, _)| (b as u32, k)));
        }
        at
    };
    // j: written by one copy in every latch and nowhere else
    let copies = defs(f, j);
    if copies.len() != latches.len() || !latches.iter().all(|&l| copies.iter().any(|c| c.0 == l))
        || !copies.iter().all(|&(b, k)| matches!(f.blocks.insts(b as usize)[k], Inst::Mov(_, s) if s == i)) {
        return false;
    }
    let copy_at = |b: u32| copies.iter().find(|c| c.0 == b).map(|c| c.1);
    let [(bd, kd)] = defs(f, i)[..] else { return false };
    if copy_at(bd).is_some_and(|k| k < kd) { return false; }
    // the step: `i = i + c`, or `t = i + c; i = t` (t written nowhere else in the loop); its
    // operand may be j, the same value
    let step = |x: &Inst| match *x {
        Inst::IBinI(op @ (IOp::Add | IOp::Sub), it, _, s, c) if s == i || s == j => Some((op, it, c)),
        _ => None,
    };
    let insts = f.blocks.insts(bd as usize);
    let copied = match insts[kd] {
        Inst::Mov(_, t) => match defs(f, t)[..] {
            [(bt, kt)] if bt == bd && kt < kd => Some((t, kt)),
            _ => return false,
        },
        _ => None,
    };
    let kt = copied.map_or(kd, |t| t.1);
    let Some((op, it, c)) = step(&insts[kt]) else { return false };
    // the blocks an iteration runs before its step and after it: disjoint, the step on every path
    let reach = |mut work: Lease<u32>, stop: Option<u32>| {
        let mut seen = filled(m.len(), false);
        while let Some(b) = work.pop() {
            if std::mem::replace(&mut seen[b as usize], true) || stop == Some(b) { continue; }
            work.extend(f.blocks[b as usize].term.succs(&f.ops).filter(|&s| m[s as usize] && s != head));
        }
        seen
    };
    let before = reach(collected([head]), Some(bd));
    let after = reach(collected(f.blocks[bd as usize].term.succs(&f.ops).filter(|&s| m[s as usize] && s != head)), None);
    if after[bd as usize] || latches.iter().any(|&l| l != bd && before[l as usize]) { return false; }
    if before.iter().zip(after.iter()).enumerate().any(|(b, (x, y))| b as u32 != bd && *x && *y) { return false; }
    if preds[head as usize].iter().any(|&p| !m[p as usize] && !equal_at_end(f, preds, p, j, i)) { return false; }
    let mut exits = lease::<u32>();
    let mut stepped = lease::<u32>();
    for b in (0..m.len() as u32).filter(|&b| m[b as usize]) {
        for s in f.blocks[b as usize].term.succs(&f.ops).filter(|&s| !m[s as usize]) {
            if (b == bd || after[b as usize]) && !latches.contains(&b) { stepped.push(s); }
            exits.push(s);
        }
    }
    if read_after_exit(f, stepped, head, i) { return false; }
    let keep = read_after_exit(f, exits, head, j);

    let next = copied.map_or_else(|| f.vreg(Cls::I), |t| t.0);
    for b in (0..m.len() as u32).filter(|&b| m[b as usize]) {
        let kj = copy_at(b);
        let rename = |r: &mut VReg, k: usize| {
            let stepped = (after[b as usize] || b == bd && k > kd) && kj.is_none_or(|kj| k < kj);
            if *r == j { *r = i; } else if *r == i && stepped { *r = next; }
        };
        let mut bl = f.blocks.at_mut(b as usize);
        for (k, x) in bl.insts_mut().iter_mut().enumerate() {
            if (b, k) != (bd, kd) && kj != Some(k) { x.vregs_mut(&mut f.ops, |r| rename(r, k)); }
        }
        bl.term.vregs_mut(&mut f.ops, |r| rename(r, usize::MAX));
        if let Some(kj) = kj {
            bl.set(kj, Inst::IBinI(op, it, i, i, c));
            if keep {
                bl.insert(kj + 1, Inst::Mov(j, i), bl.pos().at(kj));
            }
        }
    }
    // what is left of the step in its old place: `next`, when something reads it
    let mut db = f.blocks.at_mut(bd as usize);
    if copied.is_some() {
        db.remove(kd);
    } else {
        db.set(kd, Inst::IBinI(op, it, next, i, c));
    }
    let mut read = false;
    let mut uses = lease::<VReg>();
    for b in &f.blocks {
        for x in b.insts { for_uses(&f.ops, x, |u| read |= u == next); }
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut uses);
        read |= uses.contains(&next);
    }
    if !read {
        let mut db = f.blocks.at_mut(bd as usize);
        db.remove(kt);
    }
    true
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
    let merged = merge_lagging_counters(options, f, a);
    // first: a loop whose only branch this folds is one block for everything below and for unroll_loops
    let mut changed = fold_overwriting_arm_stores(options, f);
    changed |= fast && crate::opt::fast_float_folds(f);
    if fast { changed |= crate::opt::fast_minmax_selects(f); }
    a.apply_if(changed, PassMut::Cfg);
    let shared = share_loads_around_calls(options, f, a);
    changed |= a.apply_if(shared, PassMut::Cfg);
    changed |= merged;
    if vectorize_on(options) {
        changed |= crate::vectorize::vectorize_stream_maps_with_analysis(options, f, a);
        changed |= crate::vectorize::vectorize_lane_accumulators_with_analysis(options, f, a);
    }
    // (after the packers: a constant field among computed ones is a lane of theirs)
    changed |= a.apply_if(merge_constant_fields(options, f), PassMut::InstsOnly);
    if fast { changed |= a.apply_if(crate::opt::contract_fast_products(options, f), PassMut::InstsOnly); }
    if !vectorize_on(options) { return changed; }
    let nb0 = f.blocks.len();
    if !has_counted_block(f, 4..=16) {
        // (`makepad inspect` names every loop looked at)
        if relax_backend::remark::on() {
            for bi in (1..nb0).filter(|&bi| loop_branch(bi, &f.blocks[bi].term).is_some()) {
                relax_backend::remark::loop_try("reduction", head_pos(f, bi));
            }
        }
        return changed;
    }
    let mut ndef = filled(f.vregs.len(), 0u32);
    let mut nuse = filled(f.vregs.len(), 0u32);
    // uses in blocks nothing reaches (a bounds check's panic call once the check folded) count
    // for nothing
    let reach = a.reachable(f);
    for (bk, b) in f.blocks.iter().enumerate() {
        if !reach[bk] {
            continue;
        }
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
        }
        match &b.term {
            Term::Branch(c, _, _) => nuse[c.0 as usize] += 1,
            _ if let Some(vs) = f.ops.as_ret(&b.term) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    for bi in 1..nb0 {
        let Some((c, cont_on_true, exit)) = loop_branch(bi, &f.blocks[bi].term) else { continue };
        relax_backend::remark::loop_try("reduction", head_pos(f, bi));
        if f.blocks.iter().any(|x| matches!(x.term, Term::Invoke(_, w) if w as usize == bi)) {
            continue;
        }
        let b = f.blocks.at(bi);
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
            for_defs(&f.ops, i, |x| d |= x == v);
            d
        });
        if let Ok(m) = bound {
            if m == iv || defined_in(m) {
                continue;
            }
        }
        // the increment (i = i + 1, or t = i + 1; i = t)
        let only_def = |v: VReg| {
            let mut defs = (0..n).filter(|&k| writes_reg(&f.ops, &b.insts[k], v));
            defs.next().filter(|_| defs.next().is_none())
        };
        let Some(iv_at) = only_def(iv) else { continue };
        // the counter carried in two registers (a rotated iterator loop whose copy survived:
        // `t = w + 1; i = t; ..; w = i`): `w` is refreshed from the counter once, after the step,
        // and every way into the loop leaves w == i, so each round starts with w == i and w's reads
        // before its refresh are the counter's value before the step. Its refresh's index.
        let loop_copy = |w: VReg| -> Option<usize> {
            if w == iv || f.cls(w) != Cls::I {
                return None;
            }
            let at = match only_def(w) {
                Some(at) if at > iv_at && matches!(b.insts[at], Inst::Mov(d2, s2) if d2 == w && s2 == iv) => at,
                _ => return None,
            };
            // on entry: each other predecessor's last write of w or i is `w = i`
            // Blocks appended for an earlier reduction can feed this loop.
            let entry_ok = f.blocks.iter().enumerate().filter(|(pb, p)| *pb != bi && reach.get(*pb) != Some(&false) && p.term.succs(&f.ops).any(|s2| s2 as usize == bi)).all(|(_, p)| {
                p.insts.iter().rev().find(|i| {
                    let mut d = false;
                    for_defs(&f.ops, i, |x| d |= x == w || x == iv);
                    d
                }).is_some_and(|i| matches!(*i, Inst::Mov(d2, s2) if d2 == w && s2 == iv))
            });
            entry_ok.then_some(at)
        };
        let mut used = [false; 16];
        used[n - 1] = true;
        used[iv_at] = true;
        let mut inc_at = iv_at;
        let mut copy: Option<(VReg, usize)> = None;
        let it = match b.insts[iv_at] {
            Inst::IBinI(IOp::Add, it, d, a, 1) if d == iv && a == iv => it,
            Inst::Mov(d, t) if d == iv => match b.insts[..iv_at].iter().enumerate().rev().find(|(_, i)| {
                let mut d2 = false;
                for_defs(&f.ops, i, |x| d2 |= x == t);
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
            for_defs(&f.ops, &b.insts[*k], |x| d |= x == v);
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
            for_defs(&f.ops, i, |v| d |= v == acc);
            d
        }).count();
        if acc_defs != 1 || acc == iv || used[..n].iter().any(|u| !*u) || f.cls(acc) != Cls::I {
            continue;
        }
        let _ = lk;
        // ---- build
        let lanes: i64 = if sz == 4 { 4 } else { 2 };
        // four vectors per round (two accumulators)
        let kk = 4 * lanes;
        let sh: i64 = if sz == 4 { 2 } else { 3 };
        let h = f.blocks.len() as u32;
        let pos = f.blocks.term_pos(bi);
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
        let hb = BlockBuf { insts: hi.clone(), pos: vec![pos; hi.len()], term: Term::Branch(g1, h + 1, bi as u32), term_pos: pos, count: -1.0 };
        // H2
        let (rem, g2, va, vb, lim) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128), f.vreg(Cls::V128), f.vreg(Cls::I));
        // lim = n - K: the vector loop runs while i <= lim (n - i >= K here, so no wrap)
        let h2i = vec![Inst::VConst(va, 0), Inst::VConst(vb, 0), Inst::IBin(IOp::Sub, U64_TY, rem, bvreg, iv), Inst::IBinI(IOp::Sub, U64_TY, lim, bvreg, kk), Inst::ICmpI(Cond::Ge, false, g2, rem, kk)];
        let h2 = BlockBuf { insts: h2i.clone(), pos: vec![pos; h2i.len()], term: Term::Branch(g2, h + 2, bi as u32), term_pos: pos, count: -1.0 };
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
        let vb_ = BlockBuf { insts: vi.clone(), pos: vec![pos; vi.len()], term: Term::Branch(g3, h + 2, h + 3), term_pos: pos, count: -1.0 };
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
        let veb = BlockBuf { insts: ve.clone(), pos: vec![pos; ve.len()], term: Term::Branch(g4, bi as u32, exit), term_pos: pos, count: -1.0 };
        for pb in 0..nb0 {
            if pb != bi {
                f.blocks[pb].term.map_succs(&mut f.ops, |s2| if s2 as usize == bi { h } else { s2 });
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
    let mut ndef = filled(nv, 0u32);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut changed = false;
    // (temporary, root, offset from the root) for the block being read
    let mut known = lease::<(VReg, VReg, i64)>();
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        known.clear();
        for i in b.insts_mut().iter_mut() {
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
            if !known.is_empty() {
                for_defs(&f.ops, i, |d| known.retain(|e| e.0 != d && e.1 != d));
            }
        }
    }
    changed
}

// Kept as the entry point used by the loop pipeline and its callers.
pub use crate::vectorize::{vectorize_lane_accumulators, vectorize_lane_accumulators_with_objective};

/// Where a reload reads: a slot's own bytes, or an offset from a register defined once.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Place {
    Slot(u32, i64),
    Reg(VReg, i32),
}

/// A load that may share a register with others of its place: block, instruction, result, address.
type SharedLoad = (u32, usize, VReg, VReg, i32, Place, Mem);

/// Puts the loads of one place next to each other.
fn place_order(l: &SharedLoad) -> (u64, i64, u8) {
    let (root, off) = match l.5 {
        Place::Slot(s, o) => (u64::from(s), o),
        Place::Reg(r, o) => (1 << 32 | u64::from(r.0), i64::from(o)),
    };
    (root, off, match l.6 { Mem::Int(n, signed) => 2 * n + u8::from(signed), Mem::F32 => 0, Mem::F64 => 1 })
}

/// A load in one arm's join that only a call in the other arm can have changed keeps the value
/// the short way already holds, and the call's side loads it again:
///
/// ```text
/// A: cap = load [v]; if len == cap { G } else { B }        A: c = load [v]; if len == c { G } else { B }
/// G: call grow(v); goto B                            =>    G: call grow(v); c = load [v]; goto B
/// B: store ..; cap2 = load [v]; if len2 == cap2 ..         B: store ..; if len2 == c ..
/// ```
///
/// A row of `Vec::push`es reads its capacity and data pointer once, not once per push. No way
/// through the function loads more than before: the block that joins loads whatever way led
/// there, so its load only moves up into the one entering edge that lost the value. The values
/// that share `c` are read in their own blocks only, before the next load of the place.
/// RELAX_OPT=-loadpre: off. Returns whether anything changed.
fn share_loads_around_calls(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    use relax_backend::passes;
    if relax_backend::stats::opt_off(options, "-loadpre") || f.blocks.len() < 3
        || !f.blocks.insts_with(op::CALL).any(|i| matches!(i, any_call!())) {
        return false;
    }
    // Only a load at a join can be removed. Rule out the common straight-line
    // case before building def/use and alias information for the whole body.
    let preds = a.preds(f);
    if !f.blocks.headers().iter().enumerate().skip(1).any(|(b, h)|
        h.may_have(op::LOAD) && preds[b].len() >= 2 && f.blocks.insts(b).iter().any(|i| matches!(i, Inst::Load(..)))) {
        return false;
    }
    let nv = f.vregs.len();
    let reach = collected(a.reachable(f).iter().copied());
    // (copies: the slot scan below is the cache's too)
    let (mut pred_end, mut pred) = (lease::<u32>(), lease::<u32>());
    for ps in a.preds(f).iter() {
        pred.extend_from_slice(ps);
        pred_end.push(pred.len() as u32);
    }
    let preds = |b: u32| &pred[if b == 0 { 0 } else { pred_end[b as usize - 1] as usize }..pred_end[b as usize] as usize];
    // one definition, counting blocks nothing reaches; read outside the defining block (or before
    // the definition in it): not local
    const NONE: u32 = u32::MAX;
    let mut ndef = filled(nv, 0u32);
    let mut home = filled(nv, NONE);
    let mut local = filled(nv, true);
    let mut last_use = filled(nv, 0usize);
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    let mut tu = lease::<VReg>();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_uses(&f.ops, i, |u| {
                local[u.0 as usize] &= home[u.0 as usize] == bi as u32;
                last_use[u.0 as usize] = k;
            });
            for_defs(&f.ops, i, |d| { ndef[d.0 as usize] += 1; home[d.0 as usize] = bi as u32; });
        }
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for u in tu.iter() {
            local[u.0 as usize] &= home[u.0 as usize] == bi as u32;
            last_use[u.0 as usize] = b.insts.len();
        }
    }
    let scan = a.slot_scan(f);
    let place = |base: VReg, off: i32| match scan.vs.get(base.0 as usize) {
        Some(&(s, o)) if (s as usize) < f.slots.len() => o.checked_add(i64::from(off)).map(|o| Place::Slot(s, o)),
        _ => (ndef[base.0 as usize] == 1).then_some(Place::Reg(base, off)),
    };
    // the loads that may share a register: per place, in block order
    let mut loads = lease::<SharedLoad>();
    for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, b)| reach[*bi] && b.may_have(op::LOAD)) {
        for (k, i) in b.insts.iter().enumerate() {
            let Inst::Load(m, d, base, off) = *i else { continue };
            if d == base || ndef[d.0 as usize] != 1 || !local[d.0 as usize] { continue; }
            if let Some(p) = place(base, off) { loads.push((bi as u32, k, d, base, off, p, m)); }
        }
    }
    loads.sort_unstable_by_key(|l| (place_order(l), l.0, l.1));
    // (each place's first and last load, and the places in the order of their first loads)
    let mut order = lease::<(usize, usize)>();
    let mut at = 0;
    for l in loads.chunk_by(|x, y| place_order(x) == place_order(y)) {
        if l.len() > 1 && l.iter().any(|&(b, ..)| b != 0 && preds(b).len() >= 2) { order.push((at, at + l.len())); }
        at += l.len();
    }
    if order.is_empty() { return false; }
    order.sort_unstable_by_key(|&(at, _)| (loads[at].0, loads[at].1));

    let (root, captured, _) = passes::noalias_roots(f, &ndef);
    // a slot no pointer from elsewhere reaches: its address goes into accesses, and into calls
    // that do not keep it
    let kept_in = collected(scan.call_args.iter().enumerate().map(|(s, args)| !scan.esc_other[s] && args.iter().all(|&(b, i, k)| {
        let Some(CallRef { callee: c, .. }) = f.ops.as_call(&f.blocks.insts(b)[i]) else { return false };
        passes::site_summary(f, b, i).arg_nocapture(k as usize)
            || f.nocapture_of(c, k as usize).any(|x| !x.2) || passes::sroa_nocapture(c, k as usize)
    })));
    let no_noalias = passes::no_noalias(options);
    // whether the write of `size` bytes at `base + off` (None: at an index) leaves the place
    let apart = |p: Place, n: i64, base: VReg, off: Option<(i32, i64)>| -> bool {
        if let Some((off, size)) = off {
            let (x, y) = match (p, place(base, off)) {
                (Place::Slot(s, x), Some(Place::Slot(t, y))) if s == t => (x, y),
                (Place::Reg(r, x), Some(Place::Reg(q, y))) if r == q => (i64::from(x), i64::from(y)),
                _ => (0, 0),
            };
            if x + n <= y || y + size <= x { return true; }
        }
        let r = match p { Place::Slot(s, _) => 1 + u64::from(s), Place::Reg(r, _) => root[r.0 as usize] };
        let w = root[base.0 as usize];
        let param = |x: u64| x >> 40 == 1;
        let own = |x: u64, y: u64| y == passes::LOADED_ROOT
            && (param(x) && !no_noalias && !captured.contains(&(x as u32)) || x != 0 && x >> 40 == 0 && kept_in[x as usize - 1]);
        own(r, w) || own(w, r)
            || r != 0 && w != 0 && r != w && r != passes::LOADED_ROOT && w != passes::LOADED_ROOT && !(no_noalias && (param(r) || param(w)))
    };
    // whether `i` may change the place or what its address is made of
    let changes = |p: Place, n: i64, i: &Inst| -> bool {
        if let Place::Reg(r, _) = p {
            let mut moved = false;
            for_defs(&f.ops, i, |d| moved |= d == r);
            if moved { return true; }
        }
        match *i {
            Inst::Store(m, base, off, _) => !apart(p, n, base, Some((off, i64::from(passes::mem_size(m))))),
            Inst::VStore(base, off, v) => !apart(p, n, base, Some((off, match f.cls(v) { Cls::V512 => 64, Cls::V256 => 32, _ => 16 }))),
            Inst::StoreX(_, base, ..) => !apart(p, n, base, None),
            ref i => !passes::is_pure(i),
        }
    };

    // the instructions to add at the end of an entering edge (block, successor), the loads that
    // go, and each register's new name
    let mut enter: Vec<((u32, u32), Inst)> = Vec::new();
    let mut gone: Vec<(u32, usize)> = Vec::new();
    let mut name: FxHashMap<VReg, VReg> = FxHashMap::default();
    let mut fresh: Vec<Cls> = Vec::new();
    for &(first, end) in order.iter() {
        let l = &loads[first..end];
        let (p, m) = (&l[0].5, &l[0].6);
        let n = i64::from(passes::mem_size(*m));
        // the values that lie in one block: each read for the last time before the next is loaded
        let split = |x: usize| l.get(x + 1).is_none_or(|y| y.0 != l[x].0 || last_use[l[x].2.0 as usize] <= y.1);
        // the load whose value still stands at the end of `b`, back through blocks with one way in
        let standing = |mut b: u32| -> Option<usize> {
            for _ in 0..8 {
                let insts = f.blocks.insts(b as usize);
                // Only the last load in this block can still stand at its end.
                let last = l.partition_point(|x| x.0 <= b).checked_sub(1).filter(|&x| l[x].0 == b);
                let start = last.map_or(0, |x| l[x].1 + 1);
                if insts[start..].iter().rev().any(|i| changes(*p, n, i)) { return None; }
                if last.is_some() { return last; }
                // (the entry block is entered from outside too)
                let [q] = preds(b)[..] else { return None };
                if b == 0 { return None; }
                b = q;
            }
            None
        };
        let mut shared = filled(l.len(), false);
        let mut lost = lease::<(u32, u32)>();
        let mut drop = lease::<usize>();
        for (x, &(b, k, ..)) in l.iter().enumerate() {
            if b == 0 || preds(b).len() < 2 || !split(x) || x > 0 && l[x - 1].0 == b
                || f.blocks.insts(b as usize)[..k].iter().any(|i| changes(*p, n, i)) { continue; }
            let mut from = collected([x]);
            let mut call = None;
            let mut calls = 0;
            for &q in preds(b) {
                match standing(q) {
                    Some(y) if split(y) => from.push(y),
                    _ => {
                        calls += 1;
                        let q_block = f.blocks.at(q as usize);
                        // (both edges of a branch, or a pad's, are no place for a load)
                        if matches!(q_block.term, Term::Jump(_)) && q_block.insts.iter().any(|i| matches!(i, any_call!()))
                            || matches!(q_block.term, Term::Invoke(n, u) if n == b && u != b) {
                            call = Some((q, b));
                        }
                    }
                }
            }
            if from.len() < 2 || calls > 1 || calls == 1 && call.is_none() { continue; }
            for &y in from.iter() { shared[y] = true; }
            lost.extend(call);
            drop.push(x);
        }
        if drop.is_empty() { continue; }
        let c = VReg((nv + fresh.len()) as u32);
        fresh.push(f.cls(l[0].2));
        for (x, &(b, k, d, ..)) in l.iter().enumerate() {
            if shared[x] { name.insert(d, c); }
            if drop.contains(&x) { gone.push((b, k)); }
        }
        for &edge in lost.iter() {
            match *p {
                Place::Reg(base, off) => enter.push((edge, Inst::Load(*m, c, base, off))),
                Place::Slot(s, off) => {
                    let Ok(off) = i32::try_from(off) else { unreachable!("an access's own offset") };
                    let base = VReg((nv + fresh.len()) as u32);
                    fresh.push(Cls::I);
                    enter.push((edge, Inst::SlotAddr(base, s)));
                    enter.push((edge, Inst::Load(*m, c, base, off)));
                }
            }
        }
    }
    if gone.is_empty() { return false; }
    for c in fresh { f.vreg(c); }
    gone.sort_unstable();
    for &(b, k) in gone.iter().rev() {
        let mut b = f.blocks.at_mut(b as usize);
        b.remove(k);
    }
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() { i.vregs_mut(&mut f.ops, |v| if let Some(&c) = name.get(v) { *v = c }); }
        match &mut b.term {
            Term::Branch(v, ..) => if let Some(&c) = name.get(v) { *v = c },
            any_ret!() => b.term.vregs_mut(&mut f.ops, |v| if let Some(&c) = name.get(v) { *v = c }),
            _ => {}
        }
    }
    // a call that may unwind ends its block: its normal edge gets a block of its own
    let mut edges: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    for ((q, b), i) in enter {
        let at = if let Term::Invoke(normal, _) = &mut f.blocks[q as usize].term {
            let next = *normal;
            if next == b && !edges.contains_key(&(q, b)) {
                let (pos, count) = (f.blocks.term_pos(q as usize), f.blocks.count(q as usize));
                let split = f.blocks.len() as u32;
                f.blocks.push(BlockBuf { insts: Vec::new(), pos: Vec::new(), term: Term::Jump(b), term_pos: pos, count });
                if let Term::Invoke(normal, _) = &mut f.blocks[q as usize].term { *normal = split; }
                edges.insert((q, b), split);
            }
            edges[&(q, b)]
        } else { q };
        let mut to = f.blocks.at_mut(at as usize);
        to.push(i, to.term_pos());
    }
    true
}

/// AArch64: a record's first field is stored through `base + index` like the others when that sum
/// is made anyway. `addr_modes` gives the access at offset 0 the two registers of the sum, but the
/// other fields' accesses keep it alive: nothing is saved, the first field misses its pair
/// (`stp`), and a multiplied index stays apart from the add (`madd`).
/// RELAX_OPT=-fieldbase: off. Returns whether anything changed.
pub(crate) fn field_accesses_share_base(options: &relax_session::Options, f: &mut Func) -> bool {
    if !options.target.starts_with("aarch64-") || relax_backend::stats::opt_off(options, "-fieldbase") { return false; }
    let mut changed = false;
    let (mut sums, mut scaled) = (lease::<(VReg, VReg, VReg)>(), lease::<(VReg, VReg, u8)>());
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        // the sums and scaled indices made so far, while what they were made of stands
        sums.clear();
        scaled.clear();
        for k in 0..b.insts().len() {
            let sum = |x: VReg, index: VReg, sh: u8| sums.iter().rev().find(|s| {
                let is = |i: VReg| sh == 0 && i == index || scaled.contains(&(i, index, sh));
                s.1 == x && is(s.2) || s.2 == x && is(s.1)
            }).map(|s| s.0);
            let through = |s: VReg, m: Mem, off: i32| b.insts().iter().any(|i|
                matches!(*i, Inst::Store(m2, p, o, _) if p == s && m2 == m && (o - off).abs() == relax_backend::passes::mem_size(m)));
            if let Inst::StoreX(m, x, index, sh, off, v) = b.insts()[k] {
                if let Some(s) = sum(x, index, sh).filter(|&s| through(s, m, off)) {
                    b.set(k, Inst::Store(m, s, off, v));
                    changed = true;
                }
            }
            for_defs(&f.ops, &b.insts()[k], |d| {
                sums.retain(|s| s.0 != d && s.1 != d && s.2 != d);
                scaled.retain(|s| s.0 != d && s.1 != d);
            });
            match b.insts()[k] {
                Inst::IBin(IOp::Add, it, d, x, y) if it.bits == 64 && d != x && d != y => sums.push((d, x, y)),
                Inst::IBinI(IOp::Shl, it, d, x, sh @ 1..=4) if it.bits == 64 && d != x => scaled.push((d, x, sh as u8)),
                _ => {}
            }
        }
    }
    changed
}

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
    let four = |f: &Func, bi: usize| f.blocks.insts(bi).iter().filter(|i| matches!(i, Inst::Store(Mem::F32, ..))).take(4).count() == 4;
    if !(0..f.blocks.len()).any(|bi| four(f, bi)) {
        return false;
    }
    let mut changed = false;
    // use / def counts: a lane value loaded right before the stores, used only there, is loaded
    // next to its insert instead (x64 folds the load into vinsertps)
    let nv = f.vregs.len();
    let mut nuse = filled(nv, 0u32);
    let mut ndef = filled(nv, 0u32);
    let mut tu = lease::<VReg>();
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        tu.iter().for_each(|v| nuse[v.0 as usize] += 1);
    }
    for bi in 0..f.blocks.len() {
        if !four(f, bi) {
            continue;
        }
        let (old, old_pos) = copied(f, bi);
        let mut out = lease::<Inst>();
        let mut pos = lease::<u64>();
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
                let mut keep = lease::<(Inst, u64)>();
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
                for &(i, pq) in keep.iter() {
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
        f.blocks.at_mut(bi).replace(&out, &pos);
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
    // (a wider store joins two at least)
    if !f.blocks.iter().any(|b| b.insts.iter().filter(|i| matches!(i, Inst::Store(Mem::Int(1 | 2 | 4, _), ..))).take(2).count() == 2) {
        return false;
    }
    let nv = f.vregs.len();
    let mut nuse = filled(nv, 0u32);
    let mut ndef = filled(nv, 0u32);
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
        match &b.term {
            Term::Branch(c, _, _) => nuse[c.0 as usize] += 1,
            _ if let Some(vs) = f.ops.as_ret(&b.term) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    // single-definition integer constants (stored bytes of a fill)
    let mut kconst = filled(nv, None::<i64>);
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::Iconst(d, k) = *i {
                if ndef[d.0 as usize] == 1 {
                    kconst[d.0 as usize] = Some(k);
                }
            }
        }
    }
    let mut merged = MergedConstants::default();
    let mut changed = false;
    // single-def values: (block, index) of their def
    let mut def_at = filled(nv, (u32::MAX, 0usize));
    // the stores of the runs of one value's bytes, and per byte of the runs of constants its store
    // and value: a run is a range of them
    let (mut ks_of, mut cks_of, mut bytes_of) = (lease::<usize>(), lease::<usize>(), lease::<u8>());
    let (mut groups, mut cgroups) = (lease::<ByteRun>(), lease::<ByteRun>());
    let (mut remove, mut local, mut replace) = (lease::<usize>(), lease::<(VReg, i64)>(), lease::<(usize, Inst)>());
    for bi in 0..f.blocks.len() {
        let n = f.blocks.insts(bi).len();
        if n < 2 || !f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::Store(Mem::Int(1, _), ..)) || matches!(*i, Inst::Store(Mem::Int(2 | 4, _), _, _, v) if kconst[v.0 as usize].is_some())) {
            continue;
        }
        for (k, i) in f.blocks.insts(bi).iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                if ndef[d.0 as usize] == 1 {
                    def_at[d.0 as usize] = (bi as u32, k);
                }
            });
        }
        let insts = f.blocks.insts(bi);
        // (x, shift) a stored byte value comes from
        let source = |v: VReg| -> (VReg, i64) {
            let mut v = v;
            let mut sh = 0i64;
            for _ in 0..2 {
                match Some(def_at[v.0 as usize]).filter(|d| d.0 == bi as u32).map(|d| &insts[d.1]) {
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
        for v in [&mut ks_of, &mut cks_of, &mut remove] { v.clear(); }
        bytes_of.clear();
        groups.clear();
        cgroups.clear();
        local.clear();
        replace.clear();
        let mut cur: Option<ByteRun> = None;
        // (of constants)
        let mut ccur: Option<ByteRun> = None;
        for (k, i) in insts.iter().enumerate() {
            let touches = matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VGather(..) | Inst::VTbl(..)) || crate::opt::is_mem_effect_pub(i);
            // 2- and 4-byte stores of constants join a run of constant stores too (two zeroed
            // u32 fields are one 8-byte store of 0: LLVM MergeConsecutiveStores)
            if let Inst::Store(Mem::Int(w @ (1 | 2 | 4), _), p, off, v) = *i {
                if let Some(c) = kconst[v.0 as usize].filter(|_| !relax_backend::stats::opt_off(options, "-cstores")) {
                    groups.extend(cur.take());
                    if !ccur.is_some_and(|g| g.base == p && off == g.next()) {
                        cgroups.extend(ccur.replace(ByteRun { start: cks_of.len(), len: 0, base: p, off, x: v }));
                    }
                    for b in 0..w as usize {
                        cks_of.push(k);
                        bytes_of.push((c as u64 >> (8 * b)) as u8);
                    }
                    ccur.as_mut().unwrap().len += w as usize;
                    continue;
                }
            }
            if let Inst::Store(Mem::Int(1, _), p, off, v) = *i {
                cgroups.extend(ccur.take());
                let (x, sh) = source(v);
                if let Some(g) = cur.as_mut().filter(|g| g.base == p && g.x == x && off == g.next() && sh == 8 * g.len as i64) {
                    ks_of.push(k);
                    g.len += 1;
                    continue;
                }
                groups.extend(cur.take());
                // a store that defines its own base / value as something else ends nothing more
                if sh == 0 {
                    cur = Some(ByteRun { start: ks_of.len(), len: 1, base: p, off, x });
                    ks_of.push(k);
                }
                continue;
            }
            if touches {
                groups.extend(cur.take());
                cgroups.extend(ccur.take());
            } else {
                // the base or x redefined in between: the group ends
                for_defs(&f.ops, i, |d| {
                    if cur.is_some_and(|g| d == g.base || d == g.x) { groups.extend(cur.take()); }
                    if ccur.is_some_and(|g| d == g.base) { cgroups.extend(ccur.take()); }
                });
            }
        }
        groups.extend(cur);
        cgroups.extend(ccur);
        for &ByteRun { start, len, base: p, off: st, x } in groups.iter() {
            let ks = &ks_of[start..start + len];
            let w = if ks.len() >= 8 { 8 } else if ks.len() >= 4 { 4 } else if ks.len() >= 2 { 2 } else { continue };
            let last = ks[w - 1];
            replace.push((last, Inst::Store(Mem::Int(w as u8, false), p, st, x)));
            remove.extend_from_slice(&ks[..w - 1]);
        }
        for &ByteRun { start, len, base: p, off: st, .. } in cgroups.iter() {
            let (ks, bytes) = (&cks_of[start..start + len], &bytes_of[start..start + len]);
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
                let (kv, here) = merged.get(f, bi, val);
                nuse.resize(f.vregs.len(), 0);
                ndef.resize(f.vregs.len(), 1);
                if here { local.push((kv, val)); }
                replace.push((ks[j + w - 1], Inst::Store(Mem::Int(w as u8, false), p, st + j as i32, kv)));
                // (a store's bytes are next to each other)
                for g in ks[j..j + w - 1].chunk_by(|a, b| a == b) {
                    if g[0] != ks[j + w - 1] { remove.push(g[0]); }
                }
                j += w;
            }
        }
        if replace.is_empty() {
            continue;
        }
        if merge_trace() {
            for (_, i) in replace.iter() {
                eprintln!("merge_stores {}: b{} {:?}", f.name(), bi, i);
            }
        }
        changed = true;
        let mut blk = f.blocks.at_mut(bi);
        for (k, i) in replace.iter() {
            // uses of the old value go away
            for_uses(&f.ops, &blk.insts()[*k], |u| nuse[u.0 as usize] -= 1);
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
            blk.set(*k, i.clone());
        }
        let mut dead = filled(blk.insts().len(), false);
        for &k in remove.iter() {
            for_uses(&f.ops, &blk.insts()[k], |u| nuse[u.0 as usize] -= 1);
            dead[k] = true;
        }
        // shifts / truncations nobody reads any more (back to front: chains)
        for k in (0..blk.insts().len()).rev() {
            if dead[k] {
                continue;
            }
            let d = match blk.insts()[k] {
                Inst::IBinI(IOp::Shr, _, d, _, _) | Inst::Conv(Conv::IntToInt(_), d, _) => d,
                _ => continue,
            };
            if nuse[d.0 as usize] == 0 && ndef[d.0 as usize] == 1 {
                for_uses(&f.ops, &blk.insts()[k], |u| nuse[u.0 as usize] -= 1);
                dead[k] = true;
            }
        }
        blk.retain(|k, _| !dead[k]);
        for &(v, val) in local.iter() {
            let at = blk.insts().iter().position(|i| matches!(i, Inst::Store(_, _, _, x) if *x == v)).unwrap();
            blk.insert(at, Inst::Iconst(v, val), blk.pos().at(at));
        }
    }
    merged.finish(f);
    changed
}

/// Stores to `len` bytes in a row from `base + off`: those of the value `x`, or constants.
#[derive(Clone, Copy)]
struct ByteRun {
    /// in the pass's list of the stores' places, one per byte
    start: usize,
    len: usize,
    base: VReg,
    off: i32,
    x: VReg,
}

impl ByteRun {
    /// the offset its next byte would have
    fn next(&self) -> i32 { self.off + self.len as i32 }
}

/// Constants made for merged stores: where a loop stores one, once at the function's entry; any other
/// beside its store, by the caller.
#[derive(Default)]
struct MergedConstants {
    depth: Option<Vec<u32>>,
    entry: FxHashMap<i64, VReg>,
    made: Vec<(VReg, i64)>,
}

impl MergedConstants {
    /// The register holding `val` in block `bi`, and whether the caller is to define it there.
    fn get(&mut self, f: &mut Func, bi: usize, val: i64) -> (VReg, bool) {
        if let Some(&v) = self.entry.get(&val) { return (v, false); }
        let v = f.vreg(Cls::I);
        let here = self.depth.get_or_insert_with(|| relax_backend::regalloc::loop_depths(f, &relax_backend::regalloc::reachable(f)))[bi] == 0;
        if !here {
            self.made.push((v, val));
            self.entry.insert(val, v);
        }
        (v, here)
    }

    fn finish(self, f: &mut Func) {
        let mut b0 = f.blocks.at_mut(0);
        let p0 = b0.pos().first().unwrap_or(b0.term_pos());
        b0.splice(..0, self.made.into_iter().map(|(v, val)| Inst::Iconst(v, val)), p0);
    }
}

/// A store around one base: offset, bytes, position, constant, whether an f32.
type FieldStore = (i64, i64, usize, Option<u64>, bool);

/// Constant stores to the fields around one base, in any order and with other fields' stores and
/// loads between them, become vector stores where 16 bytes repeat one 32-bit value (zeroed
/// limbs, a cleared struct), and on x64 8-byte stores where f32 constants are next to each other
/// (a vertex's texture coordinates). `merge_stores` joins the integers left. AArch64 stores a
/// pair of registers in one instruction already: vectors only from 64 bytes on.
/// RELAX_OPT=-fstoremerge: off. Returns whether anything changed.
pub fn merge_constant_fields(options: &relax_session::Options, f: &mut Func) -> bool {
    let x64 = options.target.starts_with("x86_64-");
    if !(x64 || options.target.starts_with("aarch64-")) || !merge_stores_on(options) || !vectorize_on(options)
        || options.no_simd || options.target == "aarch64-unknown-none"
        || relax_backend::stats::opt_off(options, "-fstoremerge") || relax_backend::stats::opt_off(options, "-cstores") {
        return false;
    }
    // the bits of the constants with one definition
    let mut bits = lease::<Option<u64>>();
    // the stores around one base no other access separates; each run is a range of them
    let (mut all, mut runs, mut stores) = (lease::<FieldStore>(), lease::<(VReg, usize, usize)>(), lease::<FieldStore>());
    let mut merged = MergedConstants::default();
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        if f.blocks.insts(bi).iter().filter(|i| matches!(i, Inst::Store(..))).take(2).count() < 2 { continue; }
        if bits.is_empty() {
            bits = filled(f.vregs.len(), None);
            let mut seen = filled(f.vregs.len(), false);
            for p in &f.params { seen[p.vreg.0 as usize] = true; }
            for i in f.blocks.iter().flat_map(|b| b.insts) {
                for_defs(&f.ops, i, |d| {
                    let again = std::mem::replace(&mut seen[d.0 as usize], true);
                    bits[d.0 as usize] = match *i {
                        Inst::Iconst(_, k) if !again => Some(k as u64),
                        Inst::Fconst(_, k, _) if !again => Some(k),
                        _ => None,
                    };
                });
            }
        }
        all.clear();
        runs.clear();
        // the run the next store may join: its base and where it starts
        let mut run: Option<(VReg, usize)> = None;
        for (k, i) in f.blocks.insts(bi).iter().enumerate() {
            let apart = |base: VReg, off: i64, size: i64|
                run.is_some_and(|(b, from)| b == base && all[from..].iter().all(|s| off + size <= s.0 || s.0 + s.1 <= off));
            let here = all.len();
            let ended = |run: Option<(VReg, usize)>| run.map(|(b, from)| (b, from, here));
            match *i {
                Inst::Store(m, base, off, v) => {
                    let (off, size) = (i64::from(off), i64::from(relax_backend::passes::mem_size(m)));
                    if !apart(base, off, size) {
                        runs.extend(ended(run.replace((base, here))));
                    }
                    all.push((off, size, k, bits.get(v.0 as usize).copied().flatten(), m == Mem::F32));
                }
                Inst::Load(m, d, base, off) if d != base && apart(base, i64::from(off), i64::from(relax_backend::passes::mem_size(m))) => {}
                Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::VMaskLoad(..) => runs.extend(ended(run.take())),
                _ if crate::opt::is_mem_effect_pub(i) => runs.extend(ended(run.take())),
                _ => {
                    let mut moved = false;
                    for_defs(&f.ops, i, |d| moved |= run.is_some_and(|r| r.0 == d));
                    if moved { runs.extend(ended(run.take())); }
                }
            }
        }
        runs.extend(run.map(|(b, from)| (b, from, all.len())));
        // per position: what replaces the store there (nothing: it went into another)
        let mut edits: FxHashMap<usize, Vec<Inst>> = FxHashMap::default();
        for &(base, from, to) in runs.iter() {
            stores.clear();
            stores.extend(all[from..to].iter().filter(|s| s.3.is_some()));
            stores.sort_unstable_by_key(|s| s.0);
            // whole stores from `at` on filling exactly `size` bytes: their count and bytes
            let window = |at: usize, size: i64| {
                let (start, mut end, mut val, mut n) = (stores.get(at)?.0, stores[at].0, 0u128, 0);
                while end < start + size {
                    let s = stores.get(at + n).filter(|s| s.0 == end)?;
                    val |= u128::from(s.3.unwrap() & u64::MAX >> (64 - 8 * s.1)) << (8 * (end - start));
                    end += s.1;
                    n += 1;
                }
                (end == start + size && n > 1).then_some((n, val))
            };
            let splat = |at: usize| window(at, 16).filter(|&(_, v)| v == u128::from(v as u32) * 0x1_0000_0001_0000_0001_0000_0001);
            let mut at = 0;
            while at < stores.len() {
                let (mut vectors, mut next) = (lease::<(usize, usize, u128)>(), at);
                while let Some((n, val)) = splat(next).filter(|s| vectors.first().is_none_or(|v: &(usize, usize, u128)| v.2 == s.1)) {
                    vectors.push((next, n, val));
                    next += n;
                }
                let last = |at: usize, n: usize| stores[at..at + n].iter().map(|s| s.2).max().unwrap();
                if vectors.len() >= if x64 { 1 } else { 4 } {
                    let v = f.vreg(Cls::V128);
                    for s in &stores[at..next] { edits.insert(s.2, Vec::new()); }
                    for &(j, n, _) in vectors.iter() { edits.get_mut(&last(j, n)).unwrap().push(Inst::VStore(base, stores[j].0 as i32, v)); }
                    // the value ahead of the first of them
                    let first = vectors.iter().map(|&(j, n, _)| last(j, n)).min().unwrap();
                    edits.get_mut(&first).unwrap().insert(0, Inst::VConst(v, vectors[0].2 as u32));
                    f.used_features |= IrFeature::SlpVectorize.bit();
                    at = next;
                    continue;
                }
                if let Some((n, val)) = window(at, 8).filter(|w| x64 && stores[at..at + w.0].iter().any(|s| s.4)) {
                    for s in &stores[at..at + n] { edits.insert(s.2, Vec::new()); }
                    let (v, here) = merged.get(f, bi, val as i64);
                    let out = edits.get_mut(&last(at, n)).unwrap();
                    if here { out.push(Inst::Iconst(v, val as i64)); }
                    out.push(Inst::Store(Mem::Int(8, false), base, stores[at].0 as i32, v));
                    at += n;
                    continue;
                }
                at += 1;
            }
        }
        if edits.is_empty() { continue; }
        changed = true;
        let mut b = f.blocks.at_mut(bi);
        let (old, pos) = b.take();
        for (k, (i, p)) in old.into_iter().zip(pos).enumerate() {
            match edits.remove(&k) {
                Some(new) => b.extend(new, p),
                None => b.push(i, p),
            }
        }
    }
    merged.finish(f);
    if changed { relax_backend::passes::live_dce(f); }
    changed
}

/// Post-unroll counterpart to `merge_stores`: combines contiguous narrow loads
/// (`1/2/4` bytes) assembled via shifts/ORs into single `2/4/8`-byte wide loads.
/// Gated by `!options.no_store_merge && !relax_backend::stats::opt_off(options, "-loadmerge")`.
pub fn merge_loads(options: &relax_session::Options, f: &mut Func) -> bool {
    if options.no_store_merge || relax_backend::stats::opt_off(options, "-loadmerge") {
        return false;
    }
    // (a wide load takes the place of an `Or` of narrow ones)
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::Or, ..)))) {
        return false;
    }
    let mut nd = filled(f.vregs.len(), 0u32);
    for p in &f.params {
        nd[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| nd[d.0 as usize] += 1);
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

pub(crate) fn retarget(t: &mut Term, mut m: impl FnMut(u32) -> u32) {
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

// A step has two definitions at pass entry. Index its current definitions
// and reads by register, including any copies an earlier unroll appended.
// The size objectives also ask whether a header comparison is live outside.
fn counter_sites(f: &Func, ndef: &[u32], objective: OptObjective) -> crate::opt::SiteLists<(u32, Option<u32>)> {
    let mut sites = crate::opt::SiteLists::new(ndef.len());
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut add = |v: VReg, at: Option<u32>| {
            let k = v.0 as usize;
            if k < ndef.len() && (ndef[k] == 2 || objective != OptObjective::Speed && at.is_none()) {
                sites.push(k, (bi as u32, at));
            }
        };
        for (ii, i) in b.insts.iter().enumerate() {
            i.for_uses(&f.ops, |v| add(v, None));
            i.for_defs(&f.ops, |v| add(v, Some(ii as u32)));
        }
        b.term.for_uses(&f.ops, |v| add(v, None));
    }
    sites
}

fn unroll_const_loops_in(options: &relax_session::Options, f: &mut Func, objective: OptObjective, a: &mut FuncAnalysis) -> bool {
    if !full_unroll_on(options) || f.blocks.len() < 2 || relax_backend::passes::forward_only(f) {
        return false;
    }
    let tr = unroll_trace().is_some_and(|w| f.name().ends_with(w));
    let (_, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() {
        return false;
    }
    let nv = f.vregs.len();
    // definitions per vreg, and where the last one is (block, instruction): base-relative
    // counters below. The copies go into new blocks, so the places hold throughout.
    // (made for the first loop whose shape and size allow a copy)
    let mut ndef = lease::<u32>();
    let mut def_at = lease::<(u32, u32)>();
    let mut dom = None;
    let mut sites = None;
    let run_only = !relax_backend::stats::opt_off(options, "-unrollrun");
    // the instructions of some blocks: (all, those that run)
    let sizes = |f: &Func, blocks: &[u32]| blocks.iter().fold((0usize, 0usize), |(all, run), &b| {
        let n = f.blocks.insts(b as usize).len() + 1;
        (all + n, if !run_only || f.blocks.count(b as usize) != 0.0 { run + n } else { run })
    });
    let too_large = |(all, run): (usize, usize)| run > 160 || all > 640;
    let mut changed = false;
    let mut budget = 800usize;
    // innermost first (natural_loops sorts by size); loops nested in a changed one are skipped
    let mut touched = filled(f.blocks.len(), false);
    'next: for (h, m0) in loops {
        let h = *h;
        // innermost: no other loop's header inside
        let nested = || loops.iter().any(|(h2, _)| *h2 != h && m0[*h2 as usize]);
        if !tr && nested() {
            continue;
        }
        let core = collected((0..m0.len() as u32).filter(|b| m0[*b as usize]));
        if core.iter().any(|b| touched[*b as usize]) {
            if tr {
                eprintln!("full-unroll {}: loop b{}: overlaps a changed loop", f.name(), h);
            }
            continue;
        }
        if tr && nested() {
            eprintln!("full-unroll {}: loop b{} ({} blocks): not innermost (headers {:?})", f.name(), h, core.len(), loops.iter().filter(|(h2, _)| *h2 != h && m0[*h2 as usize]).map(|x| x.0).collect::<Vec<_>>());
            continue;
        }
        // (the panic exits below only add to the size)
        if !tr && too_large(sizes(f, &core)) {
            continue;
        }
        // The loop's panic exits (a bounds check's failing edge: a small block that calls the panic
        // routine and never returns, entered only from the loop) travel with its copies: each copy
        // has its own, reading its own counter, and once the copy's checks fold (constant index
        // against a known length) they are dead. They are not early exits.
        let mut mm = collected(m0.iter().copied());
        let mut tails = lease::<u32>();
        for &b in core.iter() {
            for sc in f.blocks[b as usize].term.succs(&f.ops) {
                let sb = f.blocks.at(sc as usize);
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
        let mut members = collected(core.iter().copied());
        members.extend(tails.iter().copied());
        members.sort_unstable();
        // The size that runs: a counted build's blocks the counts never saw run (the rare arms of
        // a loop body, inlined) are copied but cost no time; the copies' code is O3 tier growth,
        // capped by `all` (an app's reconcile loop over two borrowed shape fields: 330 insts with
        // its never-taken create/destroy arms, about 100 that run; GAPB)
        let (all, size) = sizes(f, &members);
        if tr {
            eprintln!("full-unroll {}: loop b{} {} blocks {} insts ({} run)", f.name(), h, members.len(), all, size);
        }
        // (the function's budget below bounds the total growth)
        if too_large((all, size)) {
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
        if relax_backend::stats::opt_off(options, "-unrollcalls") && core.iter().any(|b| f.blocks.insts(*b as usize).iter().any(|i| matches!(i, any_call!())) || matches!(f.blocks[*b as usize].term, Term::Invoke(..) | Term::Resume)) {
            continue;
        }
        let latches = collected(members.iter().copied().filter(|b| f.blocks[*b as usize].term.succs(&f.ops).any(|s| s == h)));
        // only loops that leave from the header or the latch: a body with early exits (a search
        // loop returning from inside) grows by every copy of its exit paths for little gain
        // (deflate's probe loop measured slower unrolled on x64)
        // An edge to the block the header leaves for is no early exit: it is the loop's own end,
        // tested in two steps (a `for` over an array: the header's `start == end`, then the
        // loaded Option's tag in the next block, which only the copies' constant loads fold).
        let h_exit = collected(f.blocks[h as usize].term.succs(&f.ops).filter(|s| !m.get(*s as usize).copied().unwrap_or(false)));
        let split_ok = !relax_backend::stats::opt_off(options, "-unrollmulti");
        let early_exit = core.iter().any(|b| *b != h && !latches.contains(b) && {
            let t = &f.blocks[*b as usize].term;
            let unwind = if let Term::Invoke(_, u) = *t { Some(u) } else { None };
            t.succs(&f.ops).any(|s| Some(s) != unwind && !(split_ok && h_exit.contains(&s)) && !m.get(s as usize).copied().unwrap_or(false))
        });
        let split_used = !early_exit && members.iter().any(|b| *b != h && !latches.contains(b) && f.blocks[*b as usize].term.succs(&f.ops).any(|s| h_exit.contains(&s)));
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
                eprintln!("  early exits from the body (header b{}, latches {:?})", h, &latches[..]);
                for &b in members.iter() {
                    eprintln!("    b{}: {:?} -> {:?}", b, f.blocks.insts(b as usize), f.blocks[b as usize].term);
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
        let outside = collected(preds[h as usize].iter().copied().filter(|p| !m[*p as usize]));
        if outside.is_empty() {
            continue;
        }
        if ndef.is_empty() {
            ndef = filled(nv, 0u32);
            def_at = filled(nv, NO_DEF);
            for p in &f.params {
                ndef[p.vreg.0 as usize] += 1;
            }
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    for_defs(&f.ops, i, |d| {
                        ndef[d.0 as usize] += 1;
                        def_at[d.0 as usize] = (bi as u32, ii as u32);
                    });
                }
            }
        }
        // the counter step c = c + s: in the latch, or (with the test in the header) in a block
        // that dominates the latch -- an iterator's `start += 1` right after its test
        let lb = f.blocks.at(l as usize);
        // (block, k, type, counter, step, the step's value made at k is a constant in each copy)
        let mut cands = lease::<CounterStep>();
        let mut first = None;
        for &sb in std::iter::once(&l).filter(|_| !multi).chain(members.iter().filter(|b| multi || **b != l)) {
            for (k, i) in f.blocks.insts(sb as usize).iter().enumerate() {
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
                        if let Some((it, s)) = narrow_step(&f.ops, f.blocks.at(sb as usize), k, d, x, &ndef) {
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
                let blk = f.blocks.at(b as usize);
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
        let tree = dom.get_or_insert_with(|| relax_backend::analysis::DomTree::build(f));
        // (an unreachable block has no number: it neither dominates nor is dominated)
        let dom_by = |a: u32, b: u32| tree.reaches_and_dominates(a, b);
        if doms && (sb == h || !latches.iter().all(|&x| dom_by(sb, x))) {
            if tr {
                eprintln!("  step in b{} does not dominate the latches {:?}", sb, &latches[..]);
            }
            continue;
        }
        if !f.vregs.get(c.0 as usize).map_or(false, |x| x.cls() == Cls::I) {
            continue;
        }
        // where the counter starts: a constant, or (an iterator's cursor) an address plus a
        // constant -- a slot's, a parameter's or one made in front of the loop -- with its end
        // the same address plus a constant (`[T; N].iter()`: the trip count is N)
        let uses = sites.get_or_insert_with(|| counter_sites(f, &ndef, objective));
        let outside_sites = |v: VReg| uses.iter(v.0 as usize).filter(|&(b, _)| m.get(b as usize) != Some(&true));
        // The copies start a counter at its initial value on every entry. Inside an enclosing loop
        // an entry need not pass the block that sets it: `while c < 4 { c += 1; .. break }` (or a
        // `(0..4).filter(..)` cursor) set in front of the outer loop resumes from where the last
        // entry left it. Whether some outside block entering h is reachable from the step without
        // passing `init_blk`, on the current blocks (an earlier loop's copies of this pass too).
        let reenters_without_init = |init_blk: u32, step_blk: u32| -> bool {
            if !changed && outside.iter().all(|&x| x == init_blk) {
                return false;
            }
            let mut seen = filled(f.blocks.len(), false);
            seen[init_blk as usize] = true;
            seen[step_blk as usize] = true;
            let mut stack = collected([step_blk]);
            while let Some(b) = stack.pop() {
                for s in f.blocks[b as usize].term.succs(&f.ops) {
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
            // Exactly one outside definition, no outside reads.
            let mut outside = outside_sites(v);
            let (init_blk, Some(at)) = outside.next()? else { return None };
            if outside.next().is_some() || !dom_by(init_blk, h) { return None; }
            let inst = &f.blocks.insts(init_blk as usize)[at as usize];
            let (base, offset) = match *inst {
                Inst::Iconst(_, k) => (Base::Const, k),
                Inst::Mov(_, x) => affine(f, &def_at, &ndef, x)?,
                Inst::IBinI(IOp::Add, t, _, x, k) => {
                    let (base, off) = affine(f, &def_at, &ndef, x)?;
                    if base != Base::Const && t.bits != 64 { return None; }
                    (base, extend_const(off.wrapping_add(k), t))
                }
                _ => return None,
            };
            if base != Base::Const && ty.bits != 64 { return None; }
            if let Base::Reg(x) = base {
                if !f.is_param(x) && !def1(&def_at, &ndef, x).is_some_and(|(b, _)|
                    m.get(b as usize) != Some(&true) && dom_by(b, h)) { return None; }
            }
            if reenters_without_init(init_blk, step_blk) { return None; }
            Some((base, offset))
        };
        let Some((cbase, c0)) = start_of(c, sb, it) else { continue };
        let slot_cursor = matches!(cbase, Base::Slot(_)) && !relax_backend::stats::opt_off(options, "-unrollcursor");
        let lockstep_on = !relax_backend::stats::opt_off(options, "-unrolllockstep");
        let mut counters = collected([UnrollIv { reg: c, block: sb, at: ak, ty: it, step,
            step_const, base: cbase, value: c0 }]);
        if lockstep_on {
            for &(block, at, ty, reg, step, step_const) in cands.iter() {
                if reg == c || block == h || f.cls(reg) != Cls::I ||
                    !latches.iter().all(|&l| dom_by(block, l)) { continue; }
                // A move of the direct add still represents one fixed step. A
                // truncation before the add can change the delta between copies.
                if step_const {
                    let Inst::Mov(_, tmp) = f.blocks.insts(block as usize)[at] else { continue };
                    if !def1(&def_at, &ndef, tmp).is_some_and(|(b, k0)| b == block
                        && matches!(f.blocks.insts(b as usize)[k0], Inst::IBinI(IOp::Add, t, _, src, k) if src == reg && k == step && t == ty)) { continue; }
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
            let (eb, ek) = affine(f, &def_at, &ndef, e)?;
            let outside_def = f.is_param(e) || def1(&def_at, &ndef, e).is_some_and(|(db, _)| !m.get(db as usize).copied().unwrap_or(false));
            (eb == cbase && outside_def).then_some(ek)
        };
        let find_cmp = |b: BlockRef<'_>, from: usize| -> Option<(Cond, bool, i64, VReg, usize)> {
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
                for_defs(&f.ops, i, |d| redef |= d == cv || d == c);
                if redef {
                    cmp = None;
                }
            }
            cmp
        };
        let latch_cmp = if !multi && sb == l && matches!(lb.term, Term::Branch(_, a, b) if a == h || b == h) { find_cmp(lb, ak + 1) } else { None };
        let header_cmp = if latch_cmp.is_none() && !latches.contains(&h) {
            let hb = f.blocks.at(h as usize);
            if hb.insts.iter().any(|i| { let mut r = false; for_defs(&f.ops, i, |d| r |= d == c); r }) { None } else { find_cmp(hb, 0) }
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
                let header = f.blocks.at(h as usize);
                let Term::Branch(cv, _, _) = header.term else { unreachable!() };
                if header.insts.len() != 1 || outside_sites(cv).any(|(_, k)| k.is_none()) { continue; }
                f.blocks[h as usize].term = Term::Jump(if stay_on_true { bt } else { be });
                for &b in latches.iter() {
                    retarget(&mut f.blocks[b as usize].term, |s| if s == h { exit } else { s });
                }
            }
            for &b in members.iter() { touched[b as usize] = true; }
            dom = None;
            sites = None;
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
            eprintln!("  unrolled {}: {} copies", f.name(), t);
        }
        // iteration-local values: single-definition vregs defined in the loop whose every use is
        // in the loop, in a block the definition's block dominates (after it, in its own block).
        // Each copy gets its own: as clones of one definition they would be defined T+1 times,
        // and constant folding (the copy's counter is a constant) follows single definitions only
        let local = iteration_locals(f, &members, m, &ndef, c, &dom_by);
        // T copies
        let base = f.blocks.len() as u32;
        let idx = &members;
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
            for &lv in local.iter() {
                let cls = f.vregs[lv as usize].cls();
                fresh.insert(lv, f.vreg(cls));
            }
            for (q, &b) in idx.iter().enumerate() {
                let mut blk = f.blocks.at(b as usize).to_buf();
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
                    ins.vregs_mut(&mut f.ops, |r| rename(r, ii));
                }
                blk.term.vregs_mut(&mut f.ops, |r| rename(r, usize::MAX));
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
                        blk.pos.insert(at, p);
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
            for iv in counters.iter_mut() { iv.value = iv.next(); }
        }
        // the loop's entries enter the first copy
        let first_h = base + pos_of(h) as u32;
        for &p in outside.iter() {
            retarget(&mut f.blocks[p as usize].term, |s| if s == h { first_h } else { s });
        }
        for &b in idx.iter() {
            touched[b as usize] = true;
        }
        dom = None;
        sites = None;
        changed = true;
    }
    changed
}

/// A counter's step: block, instruction, type, counter, step, whether the step's value is a
/// constant in each copy.
type CounterStep = (u32, usize, IntTy, VReg, i64, bool);

#[derive(Clone, Copy)]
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

/// No definition seen (`def_at`).
const NO_DEF: (u32, u32) = (u32::MAX, u32::MAX);

/// The place of `v`'s one definition; none for a parameter.
fn def1(def_at: &[(u32, u32)], ndef: &[u32], v: VReg) -> Option<(u32, usize)> {
    let &(b, k) = def_at.get(v.0 as usize)?;
    (ndef[v.0 as usize] == 1 && (b, k) != NO_DEF).then_some((b, k as usize))
}

/// `v` as a base plus a constant, through single definitions (constants, slot addresses, moves,
/// adds and subtracts of constants); any other single definition or parameter is its own base.
fn affine(f: &Func, def_at: &[(u32, u32)], ndef: &[u32], v: VReg) -> Option<(Base, i64)> {
    let (mut v, mut off) = (v, 0i64);
    for _ in 0..32 {
        if ndef.get(v.0 as usize).copied() != Some(1) {
            return None;
        }
        match def1(def_at, ndef, v).map(|(b, k)| &f.blocks.insts(b as usize)[k]) {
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
    let mut ndef = filled(nv, 0u32);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let inloop = |b: usize| members.contains(&(b as u32));
    // values computed from the counter inside the loop (not through memory)
    let mut ctr = filled(nv, false);
    ctr[c.0 as usize] = true;
    loop {
        let mut grew = false;
        for &b in members {
            for i in f.blocks.insts(b as usize) {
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
    let mut root = filled(nv, NONE);
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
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
    let mut indexed = filled(nv, NONE);
    for &b in members {
        for i in f.blocks.insts(b as usize) {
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
    let mut bad = filled(ns, false);
    let mut uses = lease::<VReg>();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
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
                _ => for_uses(&f.ops, i, |u| check(u, false)),
            }
        }
        uses.clear();
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut uses);
        for u in uses.iter() {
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
    let mut ndef = filled(nv, 0u32);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // the slot a single-definition vreg points into (its address plus constant offsets)
    let mut root = filled(nv, NONE);
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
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
    let mut holds = filled(f.slots.len(), false);
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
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
    let mut ctr = filled(nv, false);
    ctr[c.0 as usize] = true;
    loop {
        let mut grew = false;
        for &b in members {
            for i in f.blocks.insts(b as usize) {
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
        f.blocks.insts(b as usize).iter().any(|i| match *i {
            Inst::IBin(IOp::Add, _, _, a, x) => (held(a) && ctr[x.0 as usize]) || (ctr[a.0 as usize] && held(x)),
            _ => false,
        })
    })
}

/// `c = conv(conv(c) + s)` ending in `Mov(c, x)` at `k` of block `b`: the counter step of a
/// narrow integer as lowering writes it (each link single-defined in `b` before `k`). Returns the
/// final conversion's type (the counter's representation) and the step.
fn narrow_step(ops: &OpPool, b: BlockRef<'_>, k: usize, c: VReg, x: VReg, ndef: &[u32]) -> Option<(IntTy, i64)> {
    let def_of = |v: VReg| -> Option<&Inst> {
        if ndef[v.0 as usize] != 1 {
            return None;
        }
        b.insts[..k].iter().rev().find(|i| {
            let mut d = false;
            for_defs(ops, i, |r| d |= r == v);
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
                    dominates: &impl Fn(u32, u32) -> bool) -> Lease<u32> {
    let nv = f.vregs.len();
    const NONE: u32 = u32::MAX;
    // definition site in the loop: (block, inst)
    let mut def_at = filled(nv, (NONE, 0u32));
    for &b in members {
        for (k, i) in f.blocks.insts(b as usize).iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                if ndef[d.0 as usize] == 1 && d != c {
                    def_at[d.0 as usize] = (b, k as u32);
                }
            });
        }
    }
    let mut ok = collected(def_at.iter().map(|d| d.0 != NONE));
    let mut tu = lease::<VReg>();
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
            for_uses(&f.ops, i, |u| check(u, k as u32));
        }
        relax_backend::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for &u in tu.iter() {
            check(u, u32::MAX);
        }
    }
    collected((0..nv as u32).filter(|v| ok[*v as usize]))
}

/// Empties the blocks the entry no longer reaches (a fully unrolled loop's original body, which
/// only its last copy's folded back edge entered): passes that scan every block (slot
/// promotion, SROA) would otherwise still see their accesses. Returns whether any block emptied.
pub fn clear_unreachable(f: &mut Func) -> bool {
    let reach = reachable(f);
    let mut any = false;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        if !reach[bi] && (!b.insts().is_empty() || !matches!(b.term, Term::Unreachable)) {
            b.clear();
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
    relax_backend::passes::set_memset(memset);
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
    let changed = MEMSET.get().is_some_and(|&ms| zero_fill_loops_in(options, f, ms, a));
    a.apply_if(changed, PassMut::Cfg)
}

fn zero_fill_loops_in(options: &relax_session::Options, f: &mut Func, ms: Sym, a: &mut FuncAnalysis) -> bool {
    if relax_backend::stats::opt_off(options, "-zerofill") || f.blocks.len() < 3 || relax_backend::passes::forward_only(f) {
        return false;
    }
    // a cheap screen: a zero vector / float / int constant stored in some loop body
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Store(..) | Inst::VStore(..))) && matches!(b.term, Term::Jump(_))) {
        return false;
    }
    // RELAX_ZEROFILL_TRACE=<fn name part>: the loops looked at, appended to
    // $RELAX_DUMP_DIR/zerofill.txt (stderr of compile threads is not kept)
    let tr = zerofill_trace().is_some_and(|w| f.name().contains(w));
    let mut log = String::new();
    let (_, preds, loops) = a.loops_cfg(f);
    if loops.is_empty() {
        return false;
    }
    let nv = f.vregs.len();
    let mut ndef = filled(nv, 0u32);
    let mut nuse = filled(nv, 0u32);
    // the block of each definition (the last one seen)
    let mut def_blk = filled(nv, u32::MAX);
    let mut kconst = filled(nv, None::<i64>);
    let mut zero = filled(nv, false);
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_blk[d.0 as usize] = bi as u32;
            });
            for_uses(&f.ops, i, |u| nuse[u.0 as usize] += 1);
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
            _ if let Some(vs) = f.ops.as_ret(&b.term) => vs.iter().for_each(|v| nuse[v.0 as usize] += 1),
            _ => {}
        }
    }
    let single_k = |v: VReg| if ndef[v.0 as usize] == 1 { kconst[v.0 as usize] } else { None };
    let mut changed = false;
    'next: for (h, m) in loops {
        let h = *h as usize;
        let members = collected((0..m.len()).filter(|b| m[*b]));
        if tr {
            log.push_str(&format!("zero-fill {}: loop b{} blocks {:?}\n", f.name(), h, &members[..]));
            for &bb in members.iter() {
                log.push_str(&format!("  b{}: {:?} -> {:?}\n", bb, f.blocks.insts(bb), f.blocks[bb].term));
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
        let (iv, n) = match f.blocks.insts(h) {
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
        let outside = collected(preds[h].iter().copied().filter(|p| !m[*p as usize]));
        let [pre] = outside.as_slice() else { continue };
        if !f.blocks.insts(*pre as usize).iter().any(|i| matches!(*i, Inst::Iconst(d, 0) if d == iv)) {
            continue;
        }
        let mut iv_uses = 0u32;
        let mut step = false;
        let (mut off, mut addr, mut base, mut stride): (Option<VReg>, Option<VReg>, Option<VReg>, Option<i64>) = (None, None, None, None);
        // a slot's address made in the body (Alloc remat leaves it there): (vreg, slot)
        let mut slot_base: Option<(VReg, u32)> = None;
        let mut spans = lease::<(i64, i64)>();
        let in_body = |v: VReg| def_blk[v.0 as usize] == body as u32 && ndef[v.0 as usize] == 1;
        for i in f.blocks.insts(body) {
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
        let consts_local = f.blocks.insts(body).iter().all(|i| match *i {
            Inst::Iconst(d, _) | Inst::Fconst(d, _, _) | Inst::VConst(d, _) => {
                let mut inner = 0u32;
                for j in f.blocks.insts(body) {
                    for_uses(&f.ops, j, |u| inner += (u == d) as u32);
                }
                inner == nuse[d.0 as usize]
            }
            _ => true,
        });
        if !consts_local {
            continue;
        }
        // the stores cover each element's bytes 0..stride exactly
        spans.sort_unstable();
        let mut covered = 0i64;
        for (lo, hi) in spans.iter() {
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
        let tp = f.blocks.term_pos(h);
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
        ins.extend([Inst::Iconst(zr, 0), Inst::Iconst(ln, len), f.ops.call(Callee::Host(ms), [base, zr, ln], [])]);
        let mut hb = f.blocks.at_mut(h);
        hb.set_insts(ins, tp);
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
                let _ = o.write_all(format!("zero-fill {}: {} loops\n{}", f.name(), loops.len(), log).as_bytes());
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
            let mut b = InstSlab::from(vec![BlockBuf {
                insts: vec![Inst::Iconst(k, 4), remainder, Inst::IBin(IOp::Sub, U64, end, n, rem),
                    Inst::ICmpI(Cond::Eq, false, c, rem, 0)],
                pos: vec![0; 4], term: Term::Branch(c, 1, 2), term_pos: 0, count: -1.0,
            }]);
            assert!(entry_congruence(&OpPool::default(), b.at(0), 1, n).implies(4, 0));
            assert!(!entry_congruence(&OpPool::default(), b.at(0), 2, n).implies(4, 0));
            assert!(entry_congruence(&OpPool::default(), b.at(0), 2, end).implies(4, 0));
            b.at_mut(0).insert(2, Inst::IBinI(IOp::Add, U64, n, n, 1), 0);
            assert!(!entry_congruence(&OpPool::default(), b.at(0), 1, n).implies(4, 0));
            assert!(!entry_congruence(&OpPool::default(), b.at(0), 2, end).implies(4, 0));
        }
    }

    #[test]
    fn unroll_requires_whole_groups_on_every_entry() {
        let mut scalar = Func::new("masked_trip".into(), 0);
        let [n, flag, i, again, sum] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        scalar.set_params([n, flag]);
        scalar.set_rets([Cls::I]);
        for _ in 0..5 { scalar.block(); }
        scalar.blocks.at_mut(0).set_insts(vec![Inst::Iconst(sum, 0)], 0);
        scalar.blocks[0].term = Term::Branch(flag, 1, 2);
        scalar.blocks.at_mut(1).set_insts(vec![Inst::Iconst(i, 0), Inst::IBinI(IOp::And, U64, n, n, -4)], 0);
        scalar.blocks[1].term = Term::Jump(3);
        scalar.blocks[2].term = Term::Jump(3);
        scalar.blocks.at_mut(3).set_insts(vec![
            Inst::IBin(IOp::Add, U64, sum, sum, i),
            Inst::IBinI(IOp::Add, U64, i, i, 1),
            Inst::ICmp(Cond::Lt, false, again, i, n),
        ], 0);
        scalar.blocks[3].term = Term::Branch(again, 3, 4);
        scalar.blocks[4].term = Term::Ret1(sum);
        for start in [0, 1, 4] {
            scalar.blocks.at_mut(2).set_insts(vec![
                Inst::Iconst(i, start), Inst::IBinI(IOp::Shr, U64, n, n, 2),
                Inst::IBinI(IOp::Shl, U64, n, n, 2),
            ], 0);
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
        f.set_params([p, n, seed]);
        for _ in 0..4 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::Store(word, p, 0, seed), Inst::Iconst(iv, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::Mov(i, iv),
            Inst::IBinI(IOp::Shl, U64, byte, i, 3),
            Inst::IBinI(IOp::Add, U64, next, i, 1),
            Inst::Mov(iv, next),
            Inst::ICmp(Cond::Lt, false, test, i, n),
        ], 0);
        f.blocks[1].term = Term::Branch(test, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![
            Inst::LoadX(word, old, p, byte, 0, 0),
            Inst::IBin(IOp::Add, U64, val, old, next),
            Inst::StoreX(word, p, next, 3, 0, val),
        ], 0);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret0;
        f.verify().unwrap();
        let mut folded = f.clone();
        assert!(forward_loop_store(&mut folded));
        folded.verify().unwrap();
        assert!(!folded.blocks.insts(2).iter().any(|i| matches!(i, Inst::LoadX(..))));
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
            other.blocks.at_mut(bi).set(k, bad);
            assert!(!forward_loop_store(&mut other));
        }
        for clobber in [Inst::Store(word, p, 0, seed), Inst::Mov(p, n)] {
            let mut other = f.clone();
            other.blocks.at_mut(1).push(clobber, 0);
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
        f.set_params([p, v]);
        if noalias { for v in [p, v] { f.mark(v, NOALIAS); } }
        f.push_ret(Cls::F32);
        for _ in 0..5 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(i, 0),
            Inst::Fconst(zero, 0, false),
            Inst::Fconst(g, u64::from((-0.75f32).to_bits()), false),
            Inst::Fconst(e, 0, false),
            Inst::Fconst(k, u64::from(0.5f32.to_bits()), false),
        ], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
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
        ], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![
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
        ], 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.at_mut(3).set_insts(vec![
            Inst::Load(Mem::F32, r, pv, 4),
            Inst::FBin(FOp::Add, false, e, e, r),
            Inst::IBinI(IOp::Add, U64_TY, i, i, 1),
            Inst::ICmpI(Cond::Lt, false, more, i, 8),
        ], 0);
        f.blocks[3].term = Term::Branch(more, 1, 4);
        f.blocks[4].term = Term::Ret1(e);
        if fixed {
            let address: Vec<Inst> = f.blocks.insts(1)[..3].to_vec();
            f.blocks.at_mut(1).remove_range(..3);
            f.blocks.at_mut(0).extend(address, 0);
        }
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
        let head = folded.blocks.at(1);
        assert!(matches!(head.term, Term::Branch(_, 1, 4)), "head, arm and latch are one self-loop:\n{}", folded.dump());
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Sel(..))).count(), 2, "one select per overwritten place");
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 2, "each place is stored once");
        assert_eq!(head.insts.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 2, "the arm's and the latch's reloads read registers");
        assert!(folded.blocks.insts(2).is_empty() && folded.blocks.insts(3).is_empty());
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
        let Inst::IBin(_, _, pv, v, index) = scalar.blocks.insts(1)[1] else { unreachable!() };
        let Inst::IBin(_, _, pp, p, _) = scalar.blocks.insts(1)[2] else { unreachable!() };
        let [copy, arm_p, arm_v] = std::array::from_fn(|_| scalar.vreg(Cls::I));
        let mut arm = scalar.blocks.at_mut(2);
        // Recompute both addresses with the opposite operand order, including a copy of p.
        for i in arm.insts_mut().iter_mut() {
            if let Inst::Load(_, _, b, _) | Inst::Store(_, b, _, _) = i {
                *b = if *b == pp { arm_p } else { arm_v };
            }
        }
        arm.splice(0..0, [Inst::Mov(copy, p), Inst::IBin(IOp::Add, U64_TY, arm_p, index, copy),
            Inst::IBin(IOp::Add, U64_TY, arm_v, index, v)], 0);
        let py = scalar.vreg(Cls::F32);
        let mut tail = scalar.blocks.at_mut(3);
        let Inst::FBin(_, _, sum, ..) = tail.insts()[1] else { unreachable!() };
        tail.splice(1..1, [Inst::Load(Mem::F32, py, pp, 4), Inst::FBin(FOp::Add, false, sum, sum, py)], 0);
        for bi in 0..scalar.blocks.len() {
            let mut b = scalar.blocks.at_mut(bi);
            b.set_all_pos((0..b.insts().len()).map(|k| (100 * bi + k) as u64));
        }
        let mut folded = scalar.clone();
        assert!(fold_overwriting_arm_stores(&options, &mut folded));
        folded.verify().unwrap();
        let head = folded.blocks.at(1);
        assert!(matches!(head.term, Term::Branch(_, 1, 4)), "head, arm and latch form one loop block");
        let n = scalar.blocks.insts(1).len();
        assert_eq!(&head.insts[..n], scalar.blocks.insts(1), "potentially aliasing head stores stay in place");
        let tail_at = head.insts.len() - scalar.blocks.insts(3).len();
        assert_eq!(&head.insts[tail_at..], scalar.blocks.insts(3), "both array loads survive the join");
        let expected_pos: Vec<_> = scalar.blocks.insts(2).iter().zip(scalar.blocks.pos(2))
            .flat_map(|(i, pos)| std::iter::repeat_n(pos, if matches!(i, Inst::Store(..)) { 3 } else { 1 })).collect();
        assert_eq!(head.pos().to_vec()[n..tail_at], expected_pos, "each conditional store expands at its original position");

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
        private.params[1] = input.into();
        let slot = private.slot(64, 8);
        private.blocks.at_mut(0).extend([Inst::SlotAddr(v, slot), Inst::Copy(v, input, 64)], 0);
        assert!(fold_overwriting_arm_stores(&options, &mut private));
        private.verify().unwrap();
        let insts = private.blocks.insts(1);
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
        assert_eq!(disabled.blocks.insts(1).iter().filter(|i| matches!(i, Inst::Store(..))).count(), 4,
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
            f.set_params([p, take]);
            f.push_ret(Cls::I);
            for _ in 0..3 { f.block(); }
            f.blocks.at_mut(0).extend([
                Inst::Mov(base, p), Inst::Iconst(old, 0x1234_5681), Inst::Iconst(new, 0x2345_6792),
                Inst::Iconst(fixed, 0x3456_78a3), Inst::Store(byte, base, 1, fixed),
                Inst::Store(byte, base, 0, old), Inst::Store(word, base, 8, take),
            ], 0);
            f.blocks[0].term = Term::Branch(take, 1, 2);
            f.blocks.at_mut(1).extend([
                Inst::Store(byte, base, 0, new), Inst::Load(byte, a, base, 0), Inst::Load(byte, b, base, 1),
                Inst::IBin(IOp::Add, U64_TY, sum, a, b), Inst::Store(word, base, 8, sum),
            ], 0);
            f.blocks[1].term = Term::Jump(2);
            f.blocks.at_mut(2).extend([
                Inst::Load(byte, x, base, 0), Inst::Load(byte, y, base, 1), Inst::Load(word, z, base, 8),
                Inst::IBin(IOp::Add, U64_TY, z, z, x), Inst::IBin(IOp::Add, U64_TY, z, z, y),
            ], 0);
            f.blocks[2].term = Term::Ret1(z);
            let mut clobbered = f.clone();
            clobbered.blocks.at_mut(2).insert(0, Inst::Iconst(fixed, 0), 0);
            assert!(fold_overwriting_arm_stores(&options, &mut clobbered));
            assert!(clobbered.blocks.insts(0).contains(&Inst::Load(byte, y, base, 1)), "the head's value was redefined");

            assert!(fold_overwriting_arm_stores(&options, &mut f));
            f.verify().unwrap();
            for dst in [a, b, x, y] {
                assert!(f.blocks.insts(0).iter().any(|i| matches!(i,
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
        let Inst::IBin(_, _, pv, v, index) = f.blocks.insts(1)[1] else { unreachable!() };
        let Inst::IBin(_, _, pp, ..) = f.blocks.insts(1)[2] else { unreachable!() };
        let Inst::Load(m, vy, _, _) = f.blocks.insts(1)[3] else { unreachable!() };
        let [entry_slot, head_slot, arm_slot, arm_ptr, arm_y, tail_slot, tail_ptr, indirect] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F32);
        let [px, vx] = std::array::from_fn(|_| f.vreg(Cls::F32));
        let [slot_x, ptr_x] = std::array::from_fn(|_| f.vreg(Cls::I));
        let s = f.slot(64, 8);
        let p = std::mem::replace(&mut f.params[0], indirect.into());
        f.blocks.at_mut(0).extend([Inst::SlotAddr(entry_slot, s), Inst::Copy(entry_slot, v, 64), Inst::Load(Mem::Int(8, false), p.vreg, indirect, 0)], 0);
        f.blocks.at_mut(1).set(1, Inst::IBin(IOp::Add, U64_TY, pv, head_slot, index));
        f.blocks.at_mut(1).insert(1, Inst::SlotAddr(head_slot, s), 0);
        f.blocks.at_mut(1).insert(5, Inst::Store(m, pv, 0, vy), 0); // x survives both arms
        // Moving the y store past this read of x requires comparing byte ranges
        // on two independently computed pointers into the same slot.
        f.blocks.at_mut(1).extend([Inst::SlotAddr(slot_x, s), Inst::IBin(IOp::Add, U64_TY, ptr_x, slot_x, index),
            Inst::Load(m, vx, ptr_x, 0), Inst::Load(m, px, pp, 0), Inst::FBin(FOp::Add, false, px, px, vx), Inst::Store(m, pp, 0, px)], 0);
        let mut arm = f.blocks.at_mut(2);
        for i in arm.insts_mut().iter_mut() {
            match i {
                Inst::Load(_, _, b, o) | Inst::Store(_, b, o, _) if *b == pv => { *b = arm_y; *o = 0; }
                _ => {}
            }
        }
        arm.splice(2..2, [Inst::SlotAddr(arm_slot, s), Inst::IBin(IOp::Add, U64_TY, arm_ptr, index, arm_slot),
            Inst::IBinI(IOp::Add, U64_TY, arm_y, arm_ptr, 4)], 0);
        let mut tail = f.blocks.at_mut(3);
        let Inst::Load(_, r, _, _) = tail.insts()[0] else { unreachable!() };
        tail.set(0, Inst::Load(m, r, tail_ptr, 4));
        tail.splice(0..0, [Inst::SlotAddr(tail_slot, s), Inst::IBin(IOp::Add, U64_TY, tail_ptr, tail_slot, index),
            Inst::Load(m, x, tail_ptr, 0)], 0);
        // Accumulate both components' squared length into the energy.
        let Inst::FBin(_, _, e, _, _) = tail.insts()[4] else { unreachable!() };
        tail.splice(4..5, [Inst::FBin(FOp::Mul, false, r, r, r), Inst::FBin(FOp::Mul, false, x, x, x),
            Inst::FBin(FOp::Add, false, e, e, r), Inst::FBin(FOp::Add, false, e, e, x)], 0);
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let original = f.clone();
        let mut escaped = f.clone();
        escaped.blocks.at_mut(0).push(escaped.ops.call(Callee::Fn(7), [entry_slot], []), 0);
        assert!(fold_overwriting_arm_stores(&options, &mut escaped));
        assert_eq!(escaped.blocks.insts(1).iter().filter(|i| matches!(i, Inst::Store(..))).count(), 6,
            "a published slot may alias the loaded pointer, so all four head stores stay");
        assert!(fold_overwriting_arm_stores(&options, &mut f));
        f.verify().unwrap();
        let head = f.blocks.insts(1);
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
            let Inst::IBin(_, _, pv, ..) = f.blocks.insts(1)[1] else { unreachable!() };
            let Inst::FUnary(_, _, tmp, _) = f.blocks.insts(2)[0] else { unreachable!() };
            let s = f.slot(64, 8);
            let dead = f.block() as usize;
            if noalias {
                f.blocks.at_mut(dead).push(Inst::Mov(tmp, tmp), 0);
            } else {
                // pv is actually loaded-root + index; the two arrays can coincide.
                f.blocks.at_mut(dead).push(Inst::SlotAddr(pv, s), 0);
            }
            assert!(fold_overwriting_arm_stores(&options, &mut f));
            assert_eq!(f.blocks.insts(1).iter().filter(|i| matches!(i, Inst::Store(..))).count(), if noalias { 2 } else { 4 },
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
        let Inst::Load(m, _, pv, _) = read.blocks.insts(2)[2] else { unreachable!() };
        let witness = read.vreg(Cls::F32);
        read.blocks.at_mut(1).push(Inst::Load(m, witness, pv, 0), 0);
        for invalidate in [read.ops.call(Callee::Fn(7), [], []), Inst::Mov(pv, read.params[0].vreg)] {
            let mut f = read.clone();
            f.blocks.at_mut(1).push(invalidate, 0);
            assert!(!fold_overwriting_arm_stores(&options, &mut f));
        }
        let mut no_write = read.clone();
        let Inst::Store(_, b, off, _) = no_write.blocks.insts(1)[5] else { unreachable!() };
        let loaded = no_write.vreg(Cls::F32);
        no_write.blocks.at_mut(1).set(5, Inst::Load(m, loaded, b, off));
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
        let selects = |f: &Func| f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::Sel(..))).count();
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
    use relax_backend::regalloc::{natural_loops, preds_of, term_uses};

    fn fill_args(ops: &OpPool, i: &Inst, memset: Option<Sym>) -> Option<(VReg, VReg)> {
        if let Some(CallRef { callee: Callee::Host(s), args, rets, .. }) = ops.as_call(i) {
            if Some(s) == memset && rets.is_empty() {
                if let [p, _, len] = args[..] { return Some((p, len)); }
            }
        }
        None
    }

    /// May-alias follows all definitions, including mutable cursors. Conflicting
    /// roots disqualify both slots, so a single representative per vreg suffices.
    fn slot_taint(f: &Func, reach: &[bool], memset: Option<Sym>) -> (Lease<Option<u32>>, Lease<bool>) {
        let mut taint = filled(f.vregs.len(), None::<u32>);
        let mut escaped = collected(f.slots.iter().map(|s| s.arg()));
        let live = || f.blocks.iter().zip(reach).filter_map(|(b, r)| r.then_some(b));
        // (from, to), then grouped by `from` in this order
        let mut derives = lease::<(u32, VReg)>();
        let mut pending = lease::<(VReg, u32)>();
        for i in live().flat_map(|b| b.insts) {
            match *i {
                Inst::SlotAddr(d, s) => pending.push((d, s)),
                Inst::Mov(d, a) => derives.push((a.0, d)),
                Inst::IBinI(IOp::Add | IOp::Sub, t, d, a, _) |
                Inst::IBin(IOp::Sub, t, d, a, _) if t.bits == 64 => derives.push((a.0, d)),
                Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, d, a, b) | Inst::Sel(d, _, a, b) => {
                    derives.push((a.0, d));
                    derives.push((b.0, d));
                }
                _ => {}
            }
        }
        // `to[ends[v - 1]..ends[v]]`: what v's address goes into
        let mut ends = filled(f.vregs.len() + 1, 0usize);
        for &(a, _) in derives.iter() { ends[a as usize + 1] += 1; }
        for v in 1..ends.len() { ends[v] += ends[v - 1]; }
        let mut to = filled(derives.len(), VReg(0));
        for &(a, d) in derives.iter() {
            let at = &mut ends[a as usize];
            to[*at] = d;
            *at += 1;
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
                let from = if at == 0 { 0 } else { ends[at - 1] };
                pending.extend(to[from..ends[at]].iter().map(|&d| (d, s)));
            }
        }
        let mut escape = |v: VReg| {
            if let Some(s) = taint[v.0 as usize] { escaped[s as usize] = true; }
        };
        let mut uses = lease::<VReg>();
        for b in live() {
            for i in b.insts {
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
                    _ if let Some(CallRef { args, .. }) = f.ops.as_call(i) && fill_args(&f.ops, i, memset).is_some() => {
                        escape(args[1]);
                        escape(args[2]);
                    }
                    _ => i.for_uses(&f.ops, &mut escape),
                }
            }
            uses.clear();
            term_uses(&f.ops, &b.term, &mut uses);
            uses.iter().copied().for_each(&mut escape);
        }
        (taint, escaped)
    }

    type Span = (i64, i64);
    type Site = (usize, usize);

    struct Slots {
        exact: SlotScan,
        taint: Lease<Option<u32>>,
        escaped: Lease<bool>,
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

    /// Where a slot's spans are in `Killed::spans`, and the room there.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Room {
        at: usize,
        len: usize,
        cap: usize,
    }

    /// The bytes later writes of a block fill: per slot, disjoint ascending spans in a room of its
    /// own, so that a slot's change moves no other slot's.
    pub(super) struct Killed {
        /// by slot number
        rooms: RegMap<Room>,
        spans: Lease<Span>,
    }

    impl Killed {
        pub(super) fn new() -> Self { Self { rooms: RegMap::new(), spans: lease() } }

        pub(super) fn clear(&mut self) {
            self.rooms.clear();
            self.spans.clear();
        }

        #[cfg(test)]
        pub(super) fn room(&self) -> usize { self.spans.len() }

        pub(super) fn of(&self, s: u32) -> &[Span] {
            self.rooms.get(VReg(s)).map_or(&[], |r| &self.spans[r.at..r.at + r.len])
        }

        pub(super) fn forget(&mut self, s: u32) {
            if self.rooms.contains(VReg(s)) { self.rooms.or_insert(VReg(s), Room::default()).len = 0; }
        }

        /// Puts `new` in the place of slot `s`'s spans `from..to`.
        fn splice(&mut self, s: u32, from: usize, to: usize, new: &[Span]) {
            let r = self.rooms.or_insert(VReg(s), Room::default());
            let len = r.len - (to - from) + new.len();
            if len > r.cap {
                // a room twice as large, at the end
                let at = self.spans.len();
                self.spans.extend_from_within(r.at..r.at + r.len);
                self.spans.resize(at + 2 * len, (0, 0));
                (r.at, r.cap) = (at, 2 * len);
            }
            let spans = &mut self.spans[r.at..r.at + r.cap];
            spans.copy_within(to..r.len, from + new.len());
            spans[from..from + new.len()].copy_from_slice(new);
            r.len = len;
        }

        pub(super) fn subtract(&mut self, s: u32, (lo, hi): Span) {
            // the spans the bytes touch
            let spans = self.of(s);
            let from = spans.partition_point(|p| p.1 <= lo);
            let to = from + spans[from..].partition_point(|p| p.0 < hi);
            if from == to { return; }
            let (first, last) = (spans[from].0, spans[to - 1].1);
            let parts = [(first, lo), (hi, last)];
            self.splice(s, from, to, &parts[usize::from(first >= lo)..1 + usize::from(last > hi)]);
        }

        /// Union the write into the sorted disjoint intervals. Return whether all its
        /// bytes already had a later write with no intervening read.
        pub(super) fn overwrite(&mut self, s: u32, (lo, hi): Span) -> bool {
            let spans = self.of(s);
            let at = spans.partition_point(|p| p.1 < lo);
            let end = at + spans[at..].partition_point(|p| p.0 <= hi);
            let mut all = (lo, hi);
            if at != end {
                let (first, last) = (spans[at], spans[end - 1]);
                if first.0 <= lo && hi <= first.1 { return true; }
                all = (lo.min(first.0), hi.max(last.1));
            }
            self.splice(s, at, end, &[all]);
            false
        }
    }

    fn load(vregs: &[VRegInfo], i: &Inst) -> Option<(VReg, i32, i64)> {
        match *i {
            Inst::Load(m, _, p, k) => Some((p, k, mem_size(m).into())),
            Inst::VLoad(d, p, k) => Some((p, k, vec_bytes(vregs, d))),
            _ => None,
        }
    }

    fn store(vregs: &[VRegInfo], i: &Inst) -> Option<(VReg, i32, i64)> {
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
        count: Lease<usize>,
        site: Lease<Option<Site>>,
        constant: Lease<Option<i64>>,
    }

    impl Defs {
        fn new(f: &Func, reach: &[bool]) -> Self {
            let n = f.vregs.len();
            let mut d = Self { count: filled(n, 0), site: filled(n, None), constant: filled(n, None) };
            for p in &f.params { d.count[p.vreg.0 as usize] += 1; }
            for (bi, b) in f.blocks.iter().enumerate().filter(|(b, _)| reach[*b]) {
                for (ii, i) in b.insts.iter().enumerate() {
                    i.for_defs(&f.ops, |v| {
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

        fn transfer(&self, ops: &OpPool, path: &mut FxHashMap<VReg, i64>, i: &Inst) {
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
            i.for_defs(ops, |v| { path.remove(&v); });
            if let Some((v, k)) = fact { path.insert(v, k); }
        }
    }

    /// First pass within a block. Record exact fill sizes at the call's position:
    /// a later assignment to a mutable length cannot change an earlier call.
    fn local_writes(ops: &OpPool, vregs: &[VRegInfo], b: BlockRef<'_>, slots: &Slots, defs: &Defs, memset: Option<Sym>,
                    killed: &mut Killed, mut dead: impl FnMut(usize), mut candidate: impl FnMut(usize, u32, i64)) {
        let mut fills = FxHashMap::default();
        if b.insts.iter().any(|i| fill_args(ops, i, memset).is_some()) {
            let mut path = FxHashMap::default();
            for (ii, i) in b.insts.iter().enumerate() {
                if let Some((p, len)) = fill_args(ops, i, memset) {
                    if let Some(span) = defs.value(&path, len).and_then(|n| slots.span(p, 0, n)) {
                        fills.insert(ii, span);
                    }
                }
                defs.transfer(ops, &mut path, i);
            }
        }
        killed.clear();
        for (ii, i) in b.insts.iter().enumerate().rev() {
            if let Some(&(s, span)) = fills.get(&ii) {
                if killed.overwrite(s, span) { dead(ii); }
                else if span.0 == 0 { candidate(ii, s, span.1); }
            } else if let Some((p, k, n)) = store(vregs, i) {
                if let Some((s, span)) = slots.span(p, k, n) {
                    if killed.overwrite(s, span) { dead(ii); }
                }
            } else if let Some((p, k, n)) = load(vregs, i) {
                if let Some(s) = slots.may(p) {
                    if let Some((_, span)) = slots.span(p, k, n) { killed.subtract(s, span); }
                    else { killed.forget(s); }
                }
            } else if let Some(p) = indexed_read(i) {
                if let Some(s) = slots.may(p) { killed.forget(s); }
            } else if let Inst::Copy(dst, src, n) = *i {
                let read = slots.may(src);
                if let Some(s) = read { killed.forget(s); }
                if let Some((s, span)) = slots.span(dst, 0, i64::from(n)) {
                    if Some(s) != read { killed.overwrite(s, span); }
                }
            } else if let Some(CallRef { args, .. }) = ops.as_call(i) {
                for s in args.iter().filter_map(|v| slots.may(*v)) { killed.forget(s); }
            }
        }
    }

    fn defines(ops: &OpPool, i: &Inst, v: VReg) -> bool {
        let mut yes = false;
        i.for_defs(ops, |d| yes |= d == v);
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
            let mut latches = blocks.iter().copied().filter(|&b| f.blocks[b].term.succs(&f.ops).any(|t| t as usize == header));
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
                for n in term.succs(&f.ops) {
                    if member[n as usize] {
                        if n as usize != header { indegree[n as usize] += 1; }
                    } else if b != test || n != exit {
                        let tail = f.blocks.at(n as usize);
                        if !matches!(tail.term, Term::Unreachable) { return None; }
                        for i in tail.insts {
                            let mut observes = false;
                            i.for_uses(&f.ops, |v| observes |= slots.may(v) == Some(s));
                            if observes { return None; }
                        }
                    }
                }
            }
            let mut ready = vec![header];
            let mut count = 0;
            while let Some(b) = ready.pop() {
                count += 1;
                for n in f.blocks[b].term.succs(&f.ops).map(|n| n as usize) {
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
                stack.extend(self.f.blocks[b].term.succs(&self.f.ops).map(|t| t as usize)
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
                let insts = self.f.blocks.insts(b);
                for (ii, i) in insts.iter().enumerate().filter(|(_, i)| defines(&self.f.ops, i, iv)) {
                    if found.is_some() || !self.must_exec(b) { return None; }
                    let op = match *i {
                        Inst::Mov(_, tmp) => insts[..ii].iter().rev().find(|i| defines(&self.f.ops, i, tmp))?,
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
            let block = self.f.blocks.at(self.test);
            let Term::Branch(cond, _, _) = block.term else { return None };
            let (ii, cmp) = block.insts.iter().enumerate().rev().find(|(_, i)| defines(&self.f.ops, i, cond))?;
            let (cc, sg, iv, bound) = match *cmp {
                Inst::ICmpI(cc, sg, _, iv, k) => (cc, sg, iv, k),
                Inst::ICmp(cc, sg, _, iv, bv) => {
                    // A path constant at entry is only a loop bound if it stays constant.
                    if defs.constant[bv.0 as usize].is_none() && self.blocks.iter()
                        .any(|&b| self.f.blocks.insts(b).iter().any(|i| defines(&self.f.ops, i, bv))) { return None; }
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
                for (ii, i) in self.f.blocks.insts(b).iter().enumerate() {
                    let Inst::StoreX(mem, p, idx, shift, 0, _) = *i else { continue };
                    let width = i64::from(mem_size(mem));
                    if slots.exact.vs[p.0 as usize] != (s, 0) || 1i64.checked_shl(shift.into()) != Some(width)
                        || !self.must_exec(b) { continue; }
                    let snapshot = defs.site[idx.0 as usize].filter(|&(sb, _)|
                        defs.count[idx.0 as usize] == 1 && self.member[sb])
                        .and_then(|at| match self.f.blocks.insts(at.0)[at.1] {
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
                    let reads_safe = self.blocks.iter().all(|&lb| self.f.blocks.insts(lb).iter()
                        .enumerate().all(|(li, ins)| {
                            if let Inst::LoadX(m, _, base, index, sh, disp) = *ins {
                                if slots.may(base) == Some(s) {
                                    return slots.exact.vs[base.0 as usize] == (s, 0) && index == idx && sh == shift
                                        && disp < 0 && i64::from(disp) + i64::from(mem_size(m)) <= 0
                                        && first + i64::from(disp) >= 0 && pre_index((lb, li));
                                }
                            }
                            reads_prefix(&self.f.ops, &self.f.vregs, ins, slots, s, hi)
                        }));
                    if reads_safe { return Some(hi.max(start.checked_add(trips)?.checked_mul(width)?)); }
                }
            }
            None
        }
    }

    fn reads_prefix(ops: &OpPool, vregs: &[VRegInfo], i: &Inst, slots: &Slots, s: u32, hi: i64) -> bool {
        if let Some((p, k, n)) = load(vregs, i) {
            return slots.may(p) != Some(s) || slots.span(p, k, n).is_some_and(|(_, (_, end))| end <= hi);
        }
        if indexed_read(i).is_some_and(|p| slots.may(p) == Some(s)) { return false; }
        match i {
            Inst::Copy(_, src, _) => slots.may(*src) != Some(s),
            _ if let Some(CallRef { args, .. }) = ops.as_call(i) => args.iter().all(|v| slots.may(*v) != Some(s)),
            _ => true,
        }
    }

    fn full_prefix(f: &Func, slots: &Slots, defs: &Defs, loops: &[(u32, Vec<bool>)],
                   (b0, i0): Site, s: u32, size: i64) -> Option<()> {
        let mut visited = vec![false; f.blocks.len()];
        let mut path = FxHashMap::default();
        for i in &f.blocks.insts(b0)[..=i0] { defs.transfer(&f.ops, &mut path, i); }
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
                        for i in f.blocks.insts(lb) { i.for_defs(&f.ops, |d| { path.remove(&d); }); }
                    }
                    b = iter.exit;
                    continue;
                }
            }
            let block = f.blocks.at(b);
            for i in &block.insts[start..] {
                if !reads_prefix(&f.ops, &f.vregs, i, slots, s, hi) { return None; }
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
                defs.transfer(&f.ops, &mut path, i);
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
        // A block needs two fixed writes for the backwards proof, or a fill
        // for the prefix proof. Most functions with a spill slot have neither.
        let worth = |b: BlockRef<'_>| {
            let mut writes = 0;
            b.insts.iter().any(|i| {
                if fill_args(&f.ops, i, memset).is_some() { return true; }
                if matches!(i, Inst::Store(..) | Inst::VStore(..) | Inst::Copy(..)) { writes += 1; }
                writes >= 2
            })
        };
        if !f.blocks.iter().any(worth) { return false; }
        let reach = reachable(f);
        if !f.blocks.iter().zip(reach.iter()).any(|(b, &r)| r && worth(b)) { return false; }
        let (taint, escaped) = slot_taint(f, &reach, memset);
        if escaped.iter().all(|e| *e) { return false; }
        let slots = Slots { exact: slot_scan(f), taint, escaped };
        let defs = Defs::new(f, &reach);
        let mut dead = lease::<Site>();
        let mut candidates = lease::<(Site, u32, i64)>();
        let mut killed = Killed::new();
        for (bi, b) in f.blocks.iter().enumerate().filter(|(b, _)| reach[*b]) {
            local_writes(&f.ops, &f.vregs, b, &slots, &defs, memset, &mut killed, |i| dead.push((bi, i)), |ii, s, n| {
                if n == i64::from(f.slots[s as usize].size) && n <= 4096 {
                    candidates.push(((bi, ii), s, n));
                }
            });
        }
        if !candidates.is_empty() {
            let loops = natural_loops(f, &reach, &preds_of(f, &reach), false);
            for &(at, s, n) in candidates.iter() {
                if full_prefix(f, &slots, &defs, &loops, at, s, n).is_some() { dead.push(at); }
            }
        }
        dead.sort_unstable();
        for gone in dead.chunk_by(|a, b| a.0 == b.0) {
            let mut b = f.blocks.at_mut(gone[0].0);
            let mut keep = filled(b.insts().len(), true);
            for &(_, i) in gone { keep[i] = false; }
            b.retain(|k, _| keep[k]);
        }
        !dead.is_empty()
    }
}

#[cfg(test)]
mod slot_init_tests {
    use super::*;
    use super::slot_init::Killed;
    const WORD: Mem = Mem::Int(4, false);

    #[test]
    fn later_writes_are_kept_per_slot() {
        // one write to each slot, last slot first (a block that fills them in order, read backwards)
        let mut killed = Killed::new();
        for s in (0..10_000).rev() { assert!(!killed.overwrite(s, (0, 8))); }
        assert_eq!(killed.room(), 20_000, "no slot's span was moved");
        assert!((0..10_000).all(|s| killed.overwrite(s, (0, 8))));
        // against the bytes themselves
        let mut r = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| { r ^= r << 13; r ^= r >> 7; r ^= r << 17; (r >> 20) % n };
        for _ in 0..50 {
            killed.clear();
            let mut bytes = [[false; 64]; 3];
            for _ in 0..60 {
                let (s, lo) = (next(3) as usize, next(60) as usize);
                let hi = (lo + 1 + next(12) as usize).min(64);
                let span = (lo as i64, hi as i64);
                match next(8) {
                    0 => { killed.forget(s as u32); bytes[s] = [false; 64]; }
                    1..=3 => { killed.subtract(s as u32, span); bytes[s][lo..hi].fill(false); }
                    _ => {
                        assert_eq!(killed.overwrite(s as u32, span), bytes[s][lo..hi].iter().all(|b| *b));
                        bytes[s][lo..hi].fill(true);
                    }
                }
                for (s, bytes) in bytes.iter().enumerate() {
                    let runs: Vec<_> = (0..64).filter(|&b| bytes[b] && (b == 0 || !bytes[b - 1]))
                        .map(|b| (b as i64, (b..64).find(|&e| !bytes[e]).unwrap_or(64) as i64)).collect();
                    assert_eq!(killed.of(s as u32), runs);
                }
            }
        }
    }

    fn block(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
        let n = f.block();
        let mut b = f.blocks.at_mut(n as usize);
        b.set_insts(insts, n as u64);
        b.term = term;
        n
    }

    #[test]
    fn dead_slot_init_removes_zero_stores_before_full_copy() {
        let mut f = Func::new("zero_before_copy".into(), 0);
        let [src, p, cursor, z, value] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(src.into());
        f.push_ret(Cls::I);
        let s = f.slot(64, 8);
        let mut insts = vec![Inst::SlotAddr(p, s), Inst::Iconst(z, 0), Inst::Mov(cursor, p)];
        for k in 0..8 { insts.push(Inst::Store(Mem::Int(8, false), p, 8*k, z)); }
        insts.extend([Inst::Copy(p, src, 64), Inst::IBinI(IOp::Add, U64_TY, cursor, cursor, 8),
                      Inst::Load(Mem::Int(8, false), value, cursor, 0)]);
        block(&mut f, insts, Term::Ret1(value));
        let original = f.clone();
        let options = relax_session::Options::default();
        assert!(dead_slot_init(&options, &mut f));
        f.verify().unwrap();
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Store(..))));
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
        read.blocks.at_mut(0).insert(11, Inst::Load(WORD, value, cursor, 0), 0);
        assert!(!dead_slot_init(&options, &mut read));
    }

    fn schedule(bytes: i64, disp: i32) -> Func {
        let mut f = Func::new("schedule".into(), 0);
        let [p, z, size, remaining, next_len, index, snap, next_index, small, ok,
             j, old_j, next_j, below, word] = std::array::from_fn(|_| f.vreg(Cls::I));
        let s = f.slot(256, 4);
        f.push_ret(Cls::I);
        let call = f.ops.call(Callee::Host(Sym::new(17)), [p, z, size], []);
        block(&mut f, vec![Inst::SlotAddr(p, s), Inst::Iconst(z, 0), Inst::Iconst(size, 256),
            call,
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
        block(&mut f, vec![Inst::Load(WORD, word, p, 252)], Term::Ret1(word));
        let call = f.ops.call(Callee::Fn(1), [], []);
        block(&mut f, vec![call], Term::Unreachable);
        f.verify().unwrap();
        f
    }

    fn removes_fill(f: &mut Func) -> bool {
        slot_init::eliminate(f, Some(Sym::new(17)));
        f.verify().unwrap();
        !f.blocks.insts(0).iter().any(|i| matches!(i, any_call!()))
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
        early.params.push(bypass.into());
        early.blocks[3].term = Term::Branch(bypass, 4, 10);
        early.blocks.at_mut(10).clear();
        early.blocks[10].term = Term::Jump(6);
        assert!(!removes_fill(&mut early), "ordinary early exit");
        let mut conditional = schedule(64, -64);
        let bypass = conditional.vreg(Cls::I);
        conditional.params.push(bypass.into());
        conditional.blocks[3].term = Term::Branch(bypass, 4, 5);
        assert!(!removes_fill(&mut conditional), "store bypassed");
        assert!(!removes_fill(&mut schedule(60, -64)), "gap before word 16");
        for disp in [0, 4, -68] {
            assert!(!removes_fill(&mut schedule(64, disp)), "uninitialized read at displacement {disp}");
        }
    }
}

#[cfg(test)]
mod merged_constant_tests {
    use super::*;

    /// Two byte stores of constants become one, whose constant is made on the path that stores it;
    /// a loop's is made once, at the entry.
    #[test]
    fn a_merged_constant_belongs_to_its_store() {
        for looped in [false, true] {
            let mut f = Func::new("arms".into(), 0);
            let [p, c, one, two] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p, c]);
            for _ in 0..3 { f.block(); }
            f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(one, 1), Inst::Iconst(two, 2)], 0);
            f.blocks[0].term = Term::Branch(c, 1, 2);
            f.blocks.at_mut(1).set_insts(vec![Inst::Store(Mem::Int(1, false), p, 0, two), Inst::Store(Mem::Int(1, false), p, 1, one)], 0);
            f.blocks[1].term = if looped { Term::Branch(c, 1, 2) } else { Term::Jump(2) };
            f.blocks[2].term = Term::Ret0;
            f.verify().unwrap();
            assert!(merge_stores(&relax_session::Options::default(), &mut f));
            f.verify().unwrap();
            let made = f.blocks.iter().position(|b| b.insts.iter().any(|i| matches!(i, Inst::Iconst(_, 0x102)))).unwrap();
            assert_eq!(made, !looped as usize, "{}", f.dump());
            assert!(matches!(f.blocks.insts(1)[..], [.., Inst::Store(Mem::Int(2, _), _, 0, _)]), "{}", f.dump());
        }
    }
}

#[cfg(test)]
mod shared_load_tests {
    use super::*;
    use relax_backend::rir_eval::{eval_in, Arg, Env, EvalInput, EvalOutcome};
    use relax_session::Options;

    const WORD: Mem = Mem::Int(8, false);

    /// `for x in 0..n { v.push(x) }` written out: v = { capacity, data pointer, length } with
    /// u64 elements. `unwinds`: the call that grows ends its block as an `Invoke`.
    fn pushes(n: i64, noalias: bool, unwinds: bool) -> Func {
        let mut f = Func::new("pushes".into(), 0);
        let (v, len) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([v]);
        f.set_rets([Cls::I]);
        if noalias { f.mark(v, NOALIAS); }
        let mut at = f.block();
        let mut insts = vec![Inst::Load(WORD, len, v, 16)];
        let mut len = len;
        for x in 0..n {
            let [cap, full, data, shifted, to, val, next] = std::array::from_fn(|_| f.vreg(Cls::I));
            let (grow, store) = (f.block(), f.block());
            insts.extend([Inst::Load(WORD, cap, v, 0), Inst::ICmp(Cond::Eq, false, full, len, cap)]);
            put(&mut f, at, insts, Term::Branch(full, grow, store));
            let term = if unwinds {
                let pad = f.block();
                put(&mut f, pad, vec![], Term::Unreachable);
                Term::Invoke(store, pad)
            } else { Term::Jump(store) };
            let call = f.ops.call(Callee::Fn(1), [v], []);
            put(&mut f, grow, vec![call], term);
            insts = vec![Inst::Load(WORD, data, v, 8), Inst::IBinI(IOp::Shl, U64_TY, shifted, len, 3), Inst::IBin(IOp::Add, U64_TY, to, data, shifted),
                Inst::Iconst(val, 100 + x), Inst::Store(WORD, to, 0, val), Inst::IBinI(IOp::Add, U64_TY, next, len, 1), Inst::Store(WORD, v, 16, next)];
            (at, len) = (store, next);
        }
        put(&mut f, at, insts, Term::Ret1(len));
        f
    }

    fn put(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        let mut b = f.blocks.at_mut(b as usize);
        b.set_insts(insts, 0);
        b.term = term;
    }

    /// Two more elements of room, and the elements in a new place 8 bytes on.
    fn grow() -> Func {
        let mut f = Func::new("grow".into(), 0);
        let [v, cap, data] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([v]);
        f.block();
        put(&mut f, 0, vec![Inst::Load(WORD, cap, v, 0), Inst::IBinI(IOp::Add, U64_TY, cap, cap, 2), Inst::Store(WORD, v, 0, cap),
            Inst::Load(WORD, data, v, 8), Inst::IBinI(IOp::Add, U64_TY, data, data, 8), Inst::Store(WORD, v, 8, data)], Term::Ret0);
        f
    }

    /// The vector with `cap` places in use up to `len`; its data pointer into the second buffer,
    /// or (`own`) at the vector itself.
    fn run(f: &Func, cap: u64, len: u64, own: bool) -> EvalOutcome {
        let grow = grow();
        // the pointer is written by a caller: the evaluator has no pointers in input bytes
        let mut outer = Func::new("outer".into(), 0);
        let [v, data, len_out] = std::array::from_fn(|_| outer.vreg(Cls::I));
        outer.set_params([v, data]);
        outer.set_rets([Cls::I]);
        outer.block();
        let call = outer.ops.call(Callee::Fn(2), [v], [len_out]);
        put(&mut outer, 0, vec![Inst::Store(WORD, v, 8, data), call], Term::Ret1(len_out));
        let head: Vec<u8> = [cap, 0, len].iter().flat_map(|x| x.to_le_bytes()).chain([0; 256]).collect();
        let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: usize::from(!own), off: 0 }], bufs: vec![head, vec![0; 512]], ro: vec![] };
        eval_in(&Env { funcs: &[(1, &grow), (2, f)], max_steps: 10_000 }, &outer, &input)
    }

    fn shared(f: &Func, off: &[&str]) -> (Func, bool) {
        let mut o = Options::default();
        o.opt.extend(off.iter().map(|x| x.to_string()));
        let mut g = f.clone();
        let changed = share_loads_around_calls(&o, &mut g, &mut FuncAnalysis::new());
        g.verify().unwrap();
        (g, changed)
    }

    /// Loads of `v + off` in blocks without a call before them: the way that never grows.
    fn hot_loads(f: &Func, off: i32) -> usize {
        let after_call: Vec<u32> = f.blocks.iter().filter_map(|b| match b.term { Term::Invoke(n, _) => Some(n), _ => None }).collect();
        f.blocks.iter().enumerate().filter(|(k, b)| !b.insts.iter().any(|i| matches!(i, any_call!()))
            && !(after_call.contains(&(*k as u32)) && matches!(b.term, Term::Jump(_))))
            .flat_map(|(_, b)| b.insts).filter(|i| matches!(**i, Inst::Load(_, _, VReg(0), o) if o == off)).count()
    }

    #[test]
    fn a_row_of_pushes_reads_its_header_once_unless_it_grows() {
        for unwinds in [false, true] {
            let f = pushes(5, true, unwinds);
            let (g, changed) = shared(&f, &[]);
            assert!(changed);
            assert_eq!((hot_loads(&f, 0), hot_loads(&f, 8)), (5, 5));
            assert_eq!((hot_loads(&g, 0), hot_loads(&g, 8)), (1, 1), "unwinds {unwinds}");
            for (cap, len) in [(0, 0), (1, 0), (2, 1), (3, 0), (4, 4), (5, 0), (20, 3)] {
                let (a, b) = (run(&f, cap, len, false), run(&g, cap, len, false));
                assert!(matches!(a, EvalOutcome::Return(..)));
                assert_eq!(a, b, "capacity {cap}, length {len}, unwinds {unwinds}");
            }
            assert!(!shared(&f, &["-loadpre"]).1);
        }
    }

    #[test]
    fn a_header_its_elements_may_overwrite_is_read_again() {
        let f = pushes(5, false, false);
        let (g, _) = shared(&f, &[]);
        assert_eq!((hot_loads(&g, 0), hot_loads(&g, 8)), (5, 5));
        // the elements lie on the vector's own header: the first push writes its capacity
        for (cap, len) in [(6, 0), (7, 3)] {
            assert_eq!(run(&f, cap, len, true), run(&g, cap, len, true));
        }
    }

    #[test]
    fn a_value_read_past_the_next_load_keeps_its_register() {
        // the first capacity is returned: a load after the call must not write over it
        let mut f = pushes(3, true, false);
        let first = f.blocks.insts(0).iter().find_map(|i| match *i { Inst::Load(_, d, _, 0) => Some(d), _ => None }).unwrap();
        for bi in 0..f.blocks.len() { let mut b = f.blocks.at_mut(bi); if let Some(v) = f.ops.as_ret(&b.term) { let mut v = v.to_vec(); v[0] = first; b.term = f.ops.ret(v); } }
        let (g, _) = shared(&f, &[]);
        for cap in 0..5 { assert_eq!(run(&f, cap, 0, false), run(&g, cap, 0, false)); }
    }

    #[test]
    fn a_records_first_field_goes_through_the_shared_sum() {
        // { [x + i * 20]: f32, the sum + 4: f32 }
        let build = |second: i32| {
            let mut f = Func::new("fields".into(), 0);
            let [x, i, at, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
            let (p, q) = (f.vreg(Cls::F32), f.vreg(Cls::F32));
            f.set_params([x, i, p, q]);
            f.block();
            put(&mut f, 0, vec![Inst::IBinI(IOp::Mul, U64_TY, at, i, 20), Inst::IBin(IOp::Add, U64_TY, sum, x, at),
                Inst::StoreX(Mem::F32, x, at, 0, 0, p), Inst::Store(Mem::F32, sum, second, q)], Term::Ret0);
            f
        };
        let mut o = Options::default();
        for (target, second, want) in [("aarch64-apple-darwin", 4, true), ("aarch64-apple-darwin", 12, false), ("x86_64-unknown-linux-gnu", 4, false)] {
            o.target = target.into();
            let mut f = build(second);
            assert_eq!(field_accesses_share_base(&o, &mut f), want, "{target} {second}");
            assert_eq!(matches!(f.blocks.insts(0)[2], Inst::Store(Mem::F32, VReg(3), 0, VReg(4))), want);
        }
        // the sum's own index changes before the store
        o.target = "aarch64-apple-darwin".into();
        let mut f = build(4);
        f.blocks.at_mut(0).insert(2, Inst::Iconst(VReg(2), 0), 0);
        assert!(!field_accesses_share_base(&o, &mut f));
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::scratch::{collected, filled, with_kept, LoopsScratch, MAX_RETAIN_BYTES};
    use super::*;
    use crate::vectorize as v;
    use relax_base::hints::RelaxHints;
    use relax_session::Options;

    const U8: IntTy = IntTy { bits: 8, signed: false };
    const MEMSET_SYM: Sym = Sym { id: 7, off: 0 };

    type Pass = fn(&Options, &mut Func) -> bool;

    fn drop_slot_init(_: &Options, f: &mut Func) -> bool { slot_init::eliminate(f, Some(MEMSET_SYM)) }

    fn fill_zero(o: &Options, f: &mut Func) -> bool {
        zero_fill_loops_in(o, f, MEMSET_SYM, &mut FuncAnalysis::new())
    }

    /// The loop, store and vector passes.
    const PASSES: [(&str, Pass); 21] = [
        ("dead_slot_init", drop_slot_init),
        ("zero_fill_loops", fill_zero),
        ("unroll_const_loops", |o, f| unroll_const_loops(o, f)),
        ("clear_unreachable", |_, f| clear_unreachable(f)),
        ("flatten_step_chains", |_, f| flatten_step_chains(f)),
        ("fold_overwriting_arm_stores", |o, f| fold_overwriting_arm_stores(o, f)),
        ("forward_loop_store", |_, f| forward_loop_store(f)),
        ("vectorize_reductions", |o, f| vectorize_reductions(o, f)),
        ("vectorize_stream_maps", |o, f| v::vectorize_stream_maps_with_analysis(o, f, &mut FuncAnalysis::new())),
        ("vectorize_lane_accumulators", |o, f| v::vectorize_lane_accumulators(o, f)),
        ("wasm_maps", |o, f| v::wasm_maps(o, f)),
        ("wasm_triples", |o, f| v::wasm_triples(o, f)),
        ("compact_expressions", |o, f| v::compact_expressions(o, f, true)),
        ("unroll_loops", |o, f| unroll_loops(o, f)),
        ("merge_loads", |o, f| merge_loads(o, f)),
        ("merge_stores", |o, f| merge_stores(o, f)),
        ("merge_constant_fields", |o, f| merge_constant_fields(o, f)),
        ("merge_lane_stores", |o, f| merge_lane_stores(o, f)),
        ("field_accesses_share_base", |o, f| field_accesses_share_base(o, f)),
        ("share_loads_around_calls", |o, f| share_loads_around_calls(o, f, &mut FuncAnalysis::new())),
        ("merge_lagging_counters", |o, f| merge_lagging_counters(o, f, &mut FuncAnalysis::new())),
    ];

    /// x64 with and without wide vectors, AArch64 and wasm32.
    fn targets() -> Vec<Options> {
        let target = |t: &str, set: fn(&mut Options)| {
            let mut o = Options::default();
            o.target = t.into();
            set(&mut o);
            o
        };
        vec![
            target("x86_64-unknown-linux-gnu", |_| {}),
            target("x86_64-unknown-linux-gnu", |o| (o.cpu.avx, o.cpu.avx2, o.cpu.fma) = (true, true, true)),
            target("x86_64-unknown-linux-gnu", |o| (o.cpu.avx, o.cpu.avx2, o.cpu.fma, o.cpu.avx512, o.cpu.avx512bw) = (true, true, true, true, true)),
            target("aarch64-apple-darwin", |_| {}),
            target("wasm32-unknown-unknown", |_| {}),
        ]
    }

    /// A random body of one to three parts, each a loop or a run of stores a pass here looks for, or
    /// almost: counted loops over pointers and indices, reductions, lanes, trees of float operations,
    /// fields, bytes, slots, branches in loops and calls. To be optimised, not run.
    fn random_loop_body(seed: u64) -> Func {
        let mut rng = (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = |n: usize| { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; (rng >> 20) as usize % n };
        let mut f = Func::new(format!("loops{seed}"), 0);
        if next(2) == 0 { f.aux_mut().hints = RelaxHints::SIMD_FAST; }
        let [p, q, n, x] = std::array::from_fn(|_| f.vreg(Cls::I));
        let (s32, s64) = (f.vreg(Cls::F32), f.vreg(Cls::F64));
        f.set_params([p, q, n, x, s32, s64]);
        if next(2) == 0 { f.mark(p, NOALIAS); }
        f.push_ret(Cls::I);
        let slot = f.slot(64, 8);
        let (sa, result) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let mut cur = f.block();
        let mut code = vec![Inst::SlotAddr(sa, slot), Inst::Mov(result, x)];
        let word = Mem::Int(8, false);
        fn seal(f: &mut Func, b: u32, code: &mut Vec<Inst>, term: Term) {
            let mut b = f.blocks.at_mut(b as usize);
            for (k, i) in code.drain(..).enumerate() { b.push(i, k as u64 + 1); }
            b.term = term;
        }
        for _ in 0..1 + next(3) {
            let part = next(12);
            match part {
                // a loop of one block
                0..=5 => {
                    let wide = next(2) == 0;
                    let float = part != 1 && next(3) != 0;
                    let (mem, cls, ty, size): (_, _, _, i32) = match (float, wide, next(3)) {
                        (true, true, _) => (Mem::F64, Cls::F64, U64_TY, 8),
                        (true, false, _) => (Mem::F32, Cls::F32, U32, 4),
                        (false, _, 0) => (Mem::Int(1, false), Cls::I, U8, 1),
                        (false, true, _) => (Mem::Int(8, false), Cls::I, U64_TY, 8),
                        (false, false, k) => (Mem::Int(4, k == 1), Cls::I, if k == 1 { I32 } else { U32 }, 4),
                    };
                    let [i, c, a, b, at, scaled, old] = std::array::from_fn(|_| f.vreg(Cls::I));
                    let invariant = match (float, wide) { (true, true) => s64, (true, false) => s32, _ => x };
                    let lanes = if part == 4 { 16 / size.max(4) as usize } else { 1 };
                    let accs: Vec<VReg> = (0..lanes).map(|_| f.vreg(cls)).collect();
                    code.extend([Inst::Mov(a, p), Inst::Mov(b, q)]);
                    for &s in &accs {
                        code.push(match cls { Cls::I => Inst::Iconst(s, 0), c => Inst::Fconst(s, 0, c == Cls::F64) });
                    }
                    let trips = [3, 4, 8, 64][next(4)];
                    let guard = next(4);
                    code.push(if guard == 1 { Inst::Mov(i, n) } else { Inst::Iconst(i, 0) });
                    if part == 0 { code.push(Inst::Store(word, q, 0, x)); }
                    code.push(Inst::Mov(old, i));
                    let (head, exit) = (f.block(), f.block());
                    seal(&mut f, cur, &mut code, Term::Jump(head));
                    let indexed = next(3) == 0;
                    let base = if indexed {
                        code.extend([Inst::IBinI(IOp::Shl, U64_TY, scaled, i, i64::from(size.trailing_zeros())), Inst::IBin(IOp::Add, U64_TY, at, p, scaled)]);
                        at
                    } else { a };
                    for (k, &s) in accs.iter().enumerate() {
                        let [v, w, t, r] = std::array::from_fn(|_| f.vreg(cls));
                        code.push(Inst::Load(mem, v, base, k as i32 * size));
                        let fop = [FOp::Add, FOp::Mul, FOp::Sub, FOp::Max][if part == 4 { 1 } else { next(4) }];
                        let iop = [IOp::Add, IOp::Xor, IOp::And, IOp::Mul, IOp::Or][next(5)];
                        code.push(if float { Inst::FBin(fop, wide, w, v, invariant) } else if next(3) == 0 { Inst::IBinI(iop, ty, w, v, 3) } else { Inst::IBin(iop, ty, w, v, invariant) });
                        match if part == 4 { 5 } else { next(5) } {
                            0 if float => {
                                let m = f.vreg(Cls::I);
                                code.extend([Inst::FCmp(Cond::Lt, wide, m, w, v), Inst::Sel(t, m, w, v)]);
                            }
                            1 if float => code.push(Inst::FUnary(FUn::Neg, wide, t, w)),
                            5 => code.push(if float { Inst::FBin(FOp::Mul, wide, t, w, invariant) } else { Inst::Mov(t, w) }),
                            _ => code.push(Inst::Mov(t, w)),
                        }
                        if part == 2 || part == 3 {
                            code.push(Inst::Store(mem, if indexed { base } else { b }, 0, t));
                        } else if next(2) == 0 {
                            code.extend([if float { Inst::FBin(FOp::Add, wide, r, s, t) } else { Inst::IBin(IOp::Add, ty, r, s, t) }, Inst::Mov(s, r)]);
                        } else {
                            code.push(if float { Inst::FBin(FOp::Add, wide, s, s, t) } else { Inst::IBin(IOp::Add, ty, s, s, t) });
                        }
                    }
                    if part == 5 { for k in 0..next(8) { code.push(Inst::IBinI(IOp::Add, U64_TY, result, result, k as i64)); } }
                    // the counter one iteration back, or a value one iteration back in memory
                    let lag = part == 1 && guard != 1;
                    if lag { code.push(Inst::IBin(IOp::Add, U64_TY, result, result, old)); }
                    if part == 0 && guard != 1 {
                        let [v, w] = std::array::from_fn(|_| f.vreg(Cls::I));
                        code.extend([Inst::LoadX(word, v, q, i, 3, 0), Inst::IBinI(IOp::Add, U64_TY, w, v, 1), Inst::StoreX(word, q, i, 3, 8, w)]);
                    }
                    let step = i64::from(size) * lanes as i64;
                    if !indexed { code.push(Inst::IBinI(IOp::Add, U64_TY, a, a, step)); }
                    if part == 2 || part == 3 { code.push(Inst::IBinI(IOp::Add, U64_TY, b, b, step)); }
                    code.push(if guard == 1 { Inst::IBinI(IOp::Sub, U64_TY, i, i, 1) } else { Inst::IBinI(IOp::Add, U64_TY, i, i, 1) });
                    if lag { code.push(Inst::Mov(old, i)); }
                    code.push(match guard {
                        0 => Inst::ICmpI(Cond::Lt, false, c, i, trips),
                        1 => Inst::ICmpI(Cond::Ne, false, c, i, 0),
                        2 => Inst::ICmp(Cond::Ne, false, c, i, n),
                        _ => Inst::ICmp(Cond::Lt, false, c, i, n),
                    });
                    seal(&mut f, head, &mut code, Term::Branch(c, head, exit));
                    for (k, &s) in accs.iter().enumerate() { code.push(Inst::Store(mem, q, k as i32 * size, s)); }
                    cur = exit;
                }
                // a loop with an arm, whose counter starts and steps in several ways
                6 | 7 => {
                    let [i, old, c, d, v, at] = std::array::from_fn(|_| f.vreg(Cls::I));
                    code.push(Inst::Iconst(i, 0));
                    let blocks: [u32; 5] = std::array::from_fn(|_| f.block());
                    let [head, body, arm, latch, exit] = blocks;
                    seal(&mut f, cur, &mut code, Term::Jump(head));
                    let trips = if part == 7 { 40 } else { 2 + next(7) as i64 };
                    code.push(if next(3) == 0 { Inst::ICmp(Cond::Lt, false, c, i, n) } else { Inst::ICmpI(Cond::Lt, false, c, i, trips) });
                    seal(&mut f, head, &mut code, Term::Branch(c, body, exit));
                    code.extend([if part == 7 { Inst::IBinI(IOp::Mul, U64_TY, v, i, 8) } else { Inst::IBinI(IOp::Shl, U64_TY, v, i, 3) }, Inst::IBin(IOp::Add, U64_TY, at, if next(2) == 0 { sa } else { p }, v)]);
                    if part == 6 { code.push(Inst::Store(word, at, 0, x)); }
                    if part == 7 {
                        let zero = f.vreg(Cls::I);
                        code.extend([Inst::Iconst(zero, 0), Inst::Store(word, at, 0, zero), Inst::IBinI(IOp::Add, U64_TY, i, i, 1)]);
                        seal(&mut f, body, &mut code, Term::Jump(head));
                        cur = exit;
                        continue;
                    }
                    if next(2) == 0 { code.extend([Inst::Mov(old, i), Inst::IBinI(IOp::Add, U64_TY, result, old, 1)]); }
                    code.push(Inst::ICmp(Cond::Lt, false, d, result, x));
                    seal(&mut f, body, &mut code, Term::Branch(d, arm, latch));
                    code.push(Inst::Store(word, at, 0, result));
                    if next(2) == 0 { code.push(Inst::IBinI(IOp::Add, U64_TY, result, result, 1)); }
                    seal(&mut f, arm, &mut code, Term::Jump(latch));
                    code.push(Inst::IBinI(IOp::Add, U64_TY, i, i, 1));
                    seal(&mut f, latch, &mut code, Term::Jump(head));
                    cur = exit;
                }
                // the bytes of a value, constants and copies in fields
                8 => {
                    let to = [p, sa][next(2)];
                    let (first, bytes, n_bytes) = (next(4) as i32, 4 + next(6) as i32, n);
                    for k in 0..bytes {
                        let v = f.vreg(Cls::I);
                        match next(6) {
                            0 => code.extend([Inst::Iconst(v, next(3) as i64), Inst::Store(Mem::Int(4, false), to, 8 * (k % 4) + 4, v)]),
                            _ if k == 0 => code.push(Inst::Store(Mem::Int(1, false), to, first, x)),
                            _ => code.extend([Inst::IBinI(IOp::Shr, U64_TY, v, x, 8 * i64::from(k)), Inst::Store(Mem::Int(1, false), to, first + k, v)]),
                        }
                    }
                    let same = [0, -1, 7][next(3)];
                    // fields through a sum and its parts, and steps from one address to the next
                    let [sum, t, u] = std::array::from_fn(|_| f.vreg(Cls::I));
                    code.extend([Inst::IBin(IOp::Add, U64_TY, sum, q, n_bytes), Inst::StoreX(word, q, n_bytes, 0, 0, x), Inst::Store(word, sum, 8, x),
                        Inst::IBinI(IOp::Add, U64_TY, t, q, 8), Inst::IBinI(IOp::Add, U64_TY, u, t, 8), Inst::Store(word, u, 0, result)]);
                    for k in 0..next(10) as i32 {
                        let z = f.vreg(if k == 5 { Cls::F32 } else { Cls::I });
                        code.extend(if k == 5 { [Inst::Fconst(z, 0x3f80_0000, false), Inst::Store(Mem::F32, to, 16 + 4 * k, z)] }
                            else { [Inst::Iconst(z, if next(8) == 0 { 1 } else { same }), Inst::Store(Mem::Int(4, false), to, 16 + 4 * k, z)] });
                    }
                }
                // packed float expressions stored in fields, or read again
                9 | 10 => {
                    let wide = next(2) == 0;
                    let (mem, cls, size, lanes) = if wide { (Mem::F64, Cls::F64, 8, 2) } else { (Mem::F32, Cls::F32, 4, 4) };
                    let from = if next(3) == 0 { sa } else { p };
                    let lanes = lanes * (1 + next(2));
                    let ops: Vec<usize> = (0..1 + next(7)).map(|_| next(4)).collect();
                    let sel = next(3) == 0;
                    let leaf = [s32, s64][usize::from(wide)];
                    let mut roots: Vec<VReg> = (0..lanes).map(|k| {
                        let v = f.vreg(cls);
                        code.push(Inst::Load(mem, v, from, k as i32 * size));
                        v
                    }).collect();
                    for (j, &o) in ops.iter().enumerate() {
                        for (k, r) in roots.iter_mut().enumerate() {
                            let d = f.vreg(cls);
                            let other = if j % 2 == 0 { leaf } else {
                                let v = f.vreg(cls);
                                code.push(Inst::Load(mem, v, q, (k + j * lanes) as i32 * size));
                                v
                            };
                            code.push(Inst::FBin([FOp::Add, FOp::Sub, FOp::Mul, FOp::Div][o], wide, d, *r, other));
                            *r = d;
                            if sel && j == 0 {
                                let [m, e] = [f.vreg(Cls::I), f.vreg(cls)];
                                code.extend([Inst::FCmp(Cond::Lt, wide, m, d, other), Inst::Sel(e, m, d, other)]);
                                *r = e;
                            }
                        }
                    }
                    if part == 9 {
                        for (k, &r) in roots.iter().enumerate() { code.push(Inst::Store(mem, q, k as i32 * size + 64, r)); }
                    } else {
                        let [a, b, sum] = std::array::from_fn(|_| f.vreg(cls));
                        let n = roots.len();
                        code.extend([Inst::FBin(FOp::Add, wide, a, roots[0], roots[1]), Inst::FBin(FOp::Add, wide, b, roots[n - 2], roots[n - 1]),
                            Inst::FBin(FOp::Add, wide, sum, a, b), Inst::Store(mem, q, 128, sum)]);
                    }
                }
                // a slot written over and read, and loads shared across a branch with a call
                _ => {
                    let zero = f.vreg(Cls::I);
                    code.push(Inst::Iconst(zero, 0));
                    for _ in 0..3 + next(6) {
                        let (size, v) = ([1u8, 2, 4, 8][next(4)], f.vreg(Cls::I));
                        let off = next(8) as i32 * i32::from(size);
                        match next(5) {
                            0 => code.extend([Inst::Load(Mem::Int(size, false), v, sa, off), Inst::IBin(IOp::Xor, U64_TY, result, result, v)]),
                            1 => code.push(Inst::Copy(sa, p, 8 * (1 + next(8) as u32))),
                            _ => code.push(Inst::Store(Mem::Int(size, false), sa, off, if next(2) == 0 { zero } else { x })),
                        }
                    }
                    let [c, u, w] = std::array::from_fn(|_| f.vreg(Cls::I));
                    code.extend([Inst::Load(word, c, p, 8), Inst::ICmpI(Cond::Ne, false, u, c, 0)]);
                    let [call, join] = std::array::from_fn(|_| f.block());
                    seal(&mut f, cur, &mut code, Term::Branch(u, call, join));
                    code.push(Inst::Store(word, q, 0, c));
                    seal(&mut f, call, &mut code, Term::Jump(join));
                    code.extend([Inst::Load(word, w, p, 8), Inst::IBin(IOp::Add, U64_TY, result, result, w)]);
                    cur = join;
                }
            }
        }
        seal(&mut f, cur, &mut code, Term::Ret1(result));
        f
    }

    fn corpus(seeds: std::ops::Range<u64>) -> impl Iterator<Item = Func> {
        seeds.flat_map(|s| [random_loop_body(s), crate::pass_oracle_tests::random_fixture(s).func])
            .chain(crate::pass_oracle_tests::all_fixtures().into_iter().map(|x| x.func))
    }

    /// A body and its source positions.
    fn text(f: &Func) -> (String, Vec<u64>) {
        let pos = (0..f.blocks.len()).flat_map(|b| f.blocks.pos(b).iter().chain([f.blocks.term_pos(b)]).collect::<Vec<_>>()).collect();
        (f.dump(), pos)
    }

    /// What each pass that changes `f` makes of it, then every pass in turn (which is first differs
    /// between bodies); and the passes that changed it.
    fn optimised(o: &Options, f: &Func) -> (Vec<(String, Vec<u64>)>, [bool; PASSES.len()]) {
        let (mut all, mut changed) = (Vec::new(), [false; PASSES.len()]);
        let mut chained = f.clone();
        for k in (0..PASSES.len()).map(|k| (k + f.vregs.len()) % PASSES.len()) {
            let mut alone = f.clone();
            changed[k] = PASSES[k].1(o, &mut alone);
            if changed[k] { all.push(text(&alone)); }
            changed[k] |= PASSES[k].1(o, &mut chained);
        }
        chained.verify().unwrap();
        all.push(text(&chained));
        (all, changed)
    }

    fn forget() { with_kept(|s| *s = LoopsScratch::default()) }

    fn kept() -> Vec<(*const u8, usize)> {
        let mut all = with_kept(|s| s.storage());
        all.retain(|b| b.1 != 0);
        all.sort_unstable();
        all
    }

    #[test]
    fn random_loop_bodies_reuse_scratch_and_keep_their_code() {
        let mut changed = [0; PASSES.len()];
        for o in &targets() {
            for f in corpus(0..100) {
                forget();
                let fresh = optimised(o, &f);
                for (n, c) in changed.iter_mut().zip(fresh.1) { *n += usize::from(c); }
                // what another body left
                optimised(o, &random_loop_body(f.vregs.len() as u64));
                assert!(optimised(o, &f) == fresh, "{}", f.name());
            }
        }
        for ((name, _), n) in PASSES.iter().zip(changed) { eprintln!("{name}: {n}"); }
        assert!(changed.iter().filter(|n| **n > 0).count() >= 16, "{changed:?}");
    }

    #[test]
    fn warm_loop_passes_make_no_buffer() {
        for o in &targets() {
            for f in corpus(0..12) {
                // (buffers change places until each has the room its places take)
                let warm = (0..24).any(|_| {
                    let before = kept();
                    optimised(o, &f);
                    kept() == before
                });
                assert!(warm, "{}", f.name());
            }
        }
    }

    /// A program's domain ends before the thread does: a block of it is not kept, whether it is
    /// handed back in the run, after it, or in a run that goes on in a domain already ended. (This
    /// crate's tests allocate from the system, so the block comes from the domain directly.)
    #[test]
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    fn a_domain_keeps_no_loop_buffer() {
        use super::scratch::arena_owns;
        use relax_base::zone_alloc::{self as z, domain};
        use std::alloc::{GlobalAlloc, Layout};
        if !z::compiler_arena_enabled() { return; }
        let (o, f) = (&targets()[1], random_loop_body(3));
        // (what the process sets up once is not made in the domain)
        let want = optimised(o, &f);
        domain::symbol(b"relax_alloc"); // binds the allocator's fast thread-local, as the loader does
        // SAFETY: no program allocator and no statics, so nothing is required of them.
        let heap = unsafe { domain::DomainHeap::new(None, (0, 0)) }.unwrap();
        let outer = domain::current();
        // SAFETY: `heap` outlives the scope, and this thread leaves it below.
        unsafe { domain::enter(&*heap) };
        let layout = Layout::array::<u32>(1 << 12).unwrap();
        let (block, in_run, same) = {
            let _run = relax_session::phase::run();
            // SAFETY: the layout is not empty; freed below with the same allocator and layout.
            let block = unsafe { z::RelaxAlloc.alloc(layout) };
            (block, z::domain_owns(block) && arena_owns(block), optimised(o, &f) == want)
        };
        let after = !relax_session::phase::in_run() && arena_owns(block);
        let held = kept().iter().any(|b| arena_owns(b.0));
        // The domain ends with this thread inside: its memory stays until the thread leaves.
        drop(heap);
        let ended = arena_owns(block) && {
            let _run = relax_session::phase::run();
            arena_owns(block)
        };
        // SAFETY: as allocated above, in the heap that stays mapped until this thread leaves it;
        // then the heap `current` named, still alive.
        unsafe {
            z::RelaxAlloc.dealloc(block, layout);
            domain::restore(outer);
        }
        assert!(in_run && after, "the domain's in the run and after it");
        assert!(ended, "the ended domain's while this thread is inside");
        assert!(same && !held && !kept().is_empty());
    }

    #[test]
    fn loop_scratch_is_bounded_and_dropped_on_unwind() {
        forget();
        drop(filled(MAX_RETAIN_BYTES / 4 + 1, 0u32));
        assert!(kept().is_empty(), "a buffer over the limit is freed");
        for _ in 0..3 {
            let (_a, _b, _c) = (filled(1 << 18, 0u64), filled(1 << 18, 0u32), filled(1 << 18, 0usize));
        }
        let kept_bytes = || kept().iter().map(|b| b.1).sum::<usize>();
        assert!(with_kept(|s| s.bytes()) == kept_bytes() && kept_bytes() <= MAX_RETAIN_BYTES);
        forget();
        let unwound = std::panic::catch_unwind(|| {
            let _held = collected(0..100u32);
            std::panic::resume_unwind(Box::new(()));
        });
        assert!(unwound.is_err() && kept().is_empty());
        // leases held together are apart
        let (mut a, b) = (filled(8, 1u32), filled(8, 2u32));
        a.push(3);
        assert!(a[..8] == [1; 8] && b[..] == [2; 8]);
    }
}
