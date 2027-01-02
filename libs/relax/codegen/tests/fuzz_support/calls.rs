//! Whole RIR programs for the tier fuzzer: several functions that call one another with
//! aggregates in stack slots (by-pointer arguments, results in memory, up to two integer and two
//! float result registers), atomics, throws, and invokes whose cleanup pads run on the way out.
//! `Gen` makes the plain code; this file adds the rest (`Ext`), an evaluator that unwinds, and
//! the native image with a small unwinder.
//!
//! Functions call only later ones, so every program ends. Results never depend on an address, on
//! a by-value argument's copy after its call, or on a result buffer whose call threw.
use super::*;
use relax_backend::rir_eval::{self, Arg, EvalInput, EvalOutcome, MemDigest, TrapKind, Val};
use relax_codegen::opt::{self, InlineLimits, ATTR_ALWAYS, ATTR_HINT};
use std::cell::{Cell, RefCell};

/// The slot of the function that throws: a trampoline natively, no body for the optimiser.
pub const THROW: u32 = 1000;
/// The bytes of input a generated program starts from.
pub const INPUT_LEN: usize = 700;
/// Instructions a run may take; a longer program is skipped.
const MAX_STEPS: u64 = 200_000;
const NAME: &str = "fuzz_rir_";

/// What a function takes and returns. Parameters: the result buffer, `mem`, the integers, the
/// aggregate.
#[derive(Clone, Default)]
pub struct Sig {
    /// words of the result returned in memory
    sret: Option<u32>,
    ints: usize,
    /// words of the by-value aggregate, passed as the address of the callee's own copy
    agg: Option<u32>,
    rets: Vec<Cls>,
    throws: bool,
}

/// An aggregate the code can read and write: its address and its words, all initialised.
#[derive(Clone, Copy)]
struct Agg {
    base: VReg,
    words: u32,
}

/// The generator's state for whole programs.
pub struct Ext {
    id: u32,
    /// every function's; those after `id` have bodies
    sigs: Vec<Sig>,
    aggs: Vec<Agg>,
    throws: bool,
}

pub struct Program {
    pub funcs: Vec<Func>,
    /// The inliner's attributes of each function; None: it is never inlined.
    attrs: Vec<Option<u8>>,
}

impl Ext {
    pub fn aggs(&self) -> usize {
        self.aggs.len()
    }
    pub fn truncate(&mut self, aggs: usize) {
        self.aggs.truncate(aggs);
    }
}

const ORDS: [AtomOrd; 3] = [AtomOrd::Relaxed, AtomOrd::SeqCst, AtomOrd::Acquire];
const RMWS: [RmwOp; 11] = [RmwOp::Add, RmwOp::Xchg, RmwOp::Sub, RmwOp::And, RmwOp::Nand, RmwOp::Or, RmwOp::Xor, RmwOp::Max, RmwOp::Min, RmwOp::UMax, RmwOp::UMin];
const I8M: Mem = Mem::Int(8, false);

impl Gen<'_, '_> {
    fn ext(&mut self) -> &mut Ext {
        self.ext.as_mut().expect("a whole-program generator")
    }

    /// The address of a new slot of `words` words.
    fn new_slot(&mut self, words: u32) -> VReg {
        let slot = self.f.slot(8 * words, 8);
        let base = self.f.vreg(Cls::I);
        self.i(Inst::SlotAddr(base, slot));
        base
    }

    fn new_int(&mut self) -> VReg {
        let v = self.f.vreg(Cls::I);
        self.ints.push(v);
        v
    }

    fn any_agg(&mut self) -> Option<Agg> {
        let n = self.ext().aggs.len();
        (n > 0).then(|| {
            let k = self.r.below(n as u64) as usize;
            self.ext().aggs[k]
        })
    }

    /// A word of `agg`: at a constant offset, or one the program computes.
    fn word_of(&mut self, agg: Agg) -> (VReg, i32) {
        if agg.words >= 2 && self.r.chance(30) {
            let mask = (agg.words + 1).next_power_of_two() / 2 - 1;
            let x = self.int();
            let [m, t, a] = [self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I)];
            self.i(Inst::IBinI(IOp::And, W64, m, x, mask as i64));
            self.i(Inst::IBinI(IOp::Shl, W64, t, m, 3));
            self.i(Inst::IBin(IOp::Add, W64, a, agg.base, t));
            return (a, 0);
        }
        (agg.base, 8 * self.r.below(agg.words as u64) as i32)
    }

    /// A buffer of `words` words filled from values in scope: a copy of an aggregate, or stores.
    fn fill_words(&mut self, base: VReg, words: u32) {
        let from = self.any_agg().filter(|a| a.words >= words);
        if let Some(from) = from.filter(|_| self.r.chance(60)) {
            self.i(Inst::Copy(base, from.base, 8 * words));
            return;
        }
        for w in 0..words {
            let v = self.int();
            self.i(Inst::Store(I8M, base, 8 * w as i32, v));
        }
    }

    pub fn ext_op(&mut self) {
        match self.r.below(12) {
            0 => {
                let Some(agg) = self.any_agg() else { return self.new_agg() };
                let v = self.int();
                let (a, off) = self.word_of(agg);
                let m = [I8M, Mem::Int(4, false), Mem::Int(1, false)][self.r.below(3) as usize];
                self.i(Inst::Store(m, a, off, v));
            }
            1 | 2 => {
                let Some(agg) = self.any_agg() else { return self.new_agg() };
                let (a, off) = self.word_of(agg);
                let m = [I8M, Mem::Int(4, true), Mem::Int(2, false), Mem::Int(1, true)][self.r.below(4) as usize];
                let d = self.dst_i();
                self.i(Inst::Load(m, d, a, off));
            }
            3 => {
                let Some(agg) = self.any_agg() else { return self.new_agg() };
                let other = self.any_agg().filter(|o| o.base != agg.base);
                let at = 8 * self.r.below(INT_WORDS as u64 - 8) as i64;
                let place = other.map_or_else(
                    || {
                        let p = self.f.vreg(Cls::I);
                        let mem = self.mem;
                        self.i(Inst::IBinI(IOp::Add, W64, p, mem, at));
                        Agg { base: p, words: 8 }
                    },
                    |o| o,
                );
                let n = 8 * agg.words.min(place.words);
                let (to, from) = if self.r.chance(50) { (agg, place) } else { (place, agg) };
                self.i(Inst::Copy(to.base, from.base, n));
            }
            4 | 5 => self.atomic(),
            6 => self.throw_if(),
            7 => {
                let a = self.int();
                let d = self.dst_i();
                let bit = [BitOp::Popcnt, BitOp::Clz, BitOp::Ctz, BitOp::Bswap, BitOp::Rev];
                match self.r.below(7) as usize {
                    0 => self.i(Inst::INot(W64, d, a)),
                    1 => self.i(Inst::INeg(I64, d, a)),
                    k => self.i(Inst::IBit(bit[k - 2], d, a)),
                }
            }
            _ => self.call(),
        }
    }

    fn new_agg(&mut self) {
        let mut values = vec![self.int()];
        while values.len() < 6 && self.r.chance(70) {
            values.push(self.int());
        }
        let words = values.len() as u32;
        let base = self.new_slot(words);
        for (w, v) in values.into_iter().enumerate() {
            self.i(Inst::Store(I8M, base, 8 * w as i32, v));
        }
        self.ext().aggs.push(Agg { base, words });
    }

    fn atomic(&mut self) {
        let k = self.r.below(INT_WORDS as u64) as i64;
        let p = self.f.vreg(Cls::I);
        let mem = self.mem;
        self.i(Inst::IBinI(IOp::Add, W64, p, mem, 8 * k));
        let (bytes, signed) = ([8, 4, 2, 1][self.r.below(4) as usize], self.r.chance(50));
        let m = Mem::Int(bytes, signed);
        let ty = IntTy { bits: 8 * bytes, signed };
        let ord = ORDS[self.r.below(3) as usize];
        match self.r.below(6) {
            0 => {
                let d = self.dst_i();
                self.i(Inst::AtomicLoad(m, ord, d, p));
            }
            1 => {
                let v = self.int();
                let ord = if ord == AtomOrd::Acquire { AtomOrd::Release } else { ord };
                self.i(Inst::AtomicStore(m, ord, p, v));
            }
            2 | 3 => {
                let op = RMWS[self.r.below(11) as usize];
                // (a signed comparison is of a signed type)
                let signed = match op { RmwOp::Max | RmwOp::Min => true, RmwOp::UMax | RmwOp::UMin => false, _ => signed };
                let (m, ty) = (Mem::Int(bytes, signed), IntTy { bits: 8 * bytes, signed });
                let v = self.int();
                let v = self.canon(v, ty);
                let d = self.dst_i();
                self.i(Inst::AtomicRmw(op, m, ord, d, p, v));
            }
            4 => {
                // the expected value read first, so that half of the exchanges succeed
                let expected = if self.r.chance(50) {
                    let e = self.f.vreg(Cls::I);
                    self.i(Inst::AtomicLoad(m, AtomOrd::Relaxed, e, p));
                    e
                } else {
                    let e = self.int();
                    self.canon(e, ty)
                };
                let new = self.int();
                let new = self.canon(new, ty);
                let d = self.dst_i();
                self.i(Inst::AtomicCas(m, ord, AtomOrd::Relaxed, d, p, expected, new));
            }
            _ => {
                let single = self.r.chance(50);
                self.i(Inst::Fence(AtomOrd::SeqCst, single))
            }
        }
    }

    /// `if c { throw }`, the throw itself invoked at times.
    fn throw_if(&mut self) {
        let c = self.cond();
        let v = self.int();
        let [t, dead, j] = [self.f.block(), self.f.block(), self.f.block()];
        self.f.blocks[self.cur as usize].term = Term::Branch(c, t, j);
        self.cur = t;
        let call = self.f.ops.call(Callee::Fn(THROW), [v], []);
        self.i(call);
        if self.r.chance(50) {
            let pad = self.pad(None);
            self.f.blocks[t as usize].term = Term::Invoke(dead, pad);
        } else {
            self.f.blocks[t as usize].term = Term::Unreachable;
        }
        self.cur = j;
        self.ext().throws = true;
    }

    /// A cleanup pad: writes values in scope to memory and resumes. It reads no aggregate at
    /// `unwritten`, the result buffer of the call that threw.
    fn pad(&mut self, unwritten: Option<VReg>) -> u32 {
        let (pad, cur) = (self.f.block(), self.cur);
        self.cur = pad;
        for _ in 0..1 + self.r.below(3) {
            let at = 8 * self.r.below(INT_WORDS as u64) as i32;
            let agg = self.any_agg().filter(|a| Some(a.base) != unwritten);
            let v = match agg.filter(|_| self.r.chance(50)) {
                Some(agg) => {
                    let v = self.f.vreg(Cls::I);
                    self.i(Inst::Load(I8M, v, agg.base, 0));
                    v
                }
                None => self.int(),
            };
            let mem = self.mem;
            self.i(Inst::Store(I8M, mem, at, v));
        }
        self.f.blocks[pad as usize].term = Term::Resume;
        self.cur = cur;
        pad
    }

    fn call(&mut self) {
        let first = self.ext().id + 1;
        let n = self.ext().sigs.len() as u32;
        if first >= n {
            return self.new_agg();
        }
        let callee = first + self.r.below((n - first) as u64) as u32;
        let sig = self.ext().sigs[callee as usize].clone();
        // the arguments and the by-value copy before the results: a new result is not defined yet
        let ints: Vec<VReg> = (0..sig.ints).map(|_| self.int()).collect();
        let copy = sig.agg.map(|words| {
            let base = self.new_slot(words);
            self.fill_words(base, words);
            base
        });
        let result = sig.sret.map(|words| {
            let old = self.any_agg().filter(|a| a.words >= words);
            match old.filter(|_| self.r.chance(50)) {
                Some(old) => (old, false),
                None => (Agg { base: self.new_slot(words), words }, true),
            }
        });
        let args = result.iter().map(|r| r.0.base).chain([self.mem]).chain(ints).chain(copy).collect::<Vec<_>>();
        let rets: Vec<VReg> = sig.rets.iter().map(|&c| self.f.vreg(c)).collect();
        let call_block = self.cur;
        let flags = if result.is_some() { CALL_SRET } else { 0 };
        let call = self.f.ops.call_with(Callee::Fn(callee), flags, &args, &rets);
        self.i(call);
        if sig.throws && self.r.chance(60) {
            let pad = self.pad(result.map(|r| r.0.base));
            let normal = self.f.block();
            self.f.blocks[call_block as usize].term = Term::Invoke(normal, pad);
            self.cur = normal;
        } else {
            self.ext().throws |= sig.throws;
        }
        for (v, c) in rets.into_iter().zip(sig.rets) {
            if c == Cls::I { self.ints.push(v) } else { self.flts.push(v) }
        }
        if let Some((agg, fresh)) = result {
            if fresh {
                self.ext().aggs.push(agg);
            }
        }
    }

    /// The integers from `first` on, and most aggregates, folded into one.
    fn fold(&mut self, first: usize) -> VReg {
        let mut acc = self.ints[self.ints.len() - 1];
        let mut values = self.ints[first.min(self.ints.len() - 1)..self.ints.len() - 1].to_vec();
        for agg in self.ext().aggs.clone() {
            if self.r.chance(75) {
                for w in 0..agg.words {
                    let v = self.f.vreg(Cls::I);
                    self.i(Inst::Load(I8M, v, agg.base, 8 * w as i32));
                    values.push(v);
                }
            }
        }
        for f in self.flts.clone() {
            let v = self.f.vreg(Cls::I);
            self.i(Inst::Conv(Conv::FToInt(true, I64), v, f));
            values.push(v);
        }
        // (one instruction for each, so a small program stays small)
        for v in values {
            let a = self.f.vreg(Cls::I);
            self.i(Inst::IBin(IOp::Sub, W64, a, v, acc));
            acc = a;
        }
        acc
    }
}

fn function(r: &mut Rng, id: u32, sigs: &[Sig]) -> (Func, bool) {
    let sig = &sigs[id as usize];
    let mut f = Func::new(format!("{NAME}{id}"), 0);
    let entry = f.block();
    let sret = sig.sret.map(|words| (f.vreg(Cls::I), words));
    let mem = f.vreg(Cls::I);
    let ps: Vec<VReg> = (0..sig.ints).map(|_| f.vreg(Cls::I)).collect();
    let agg = sig.agg.map(|words| Agg { base: f.vreg(Cls::I), words });
    f.set_params(sret.iter().map(|s| s.0).chain([mem]).chain(ps.iter().copied()).chain(agg.map(|a| a.base)).collect::<Vec<_>>());
    f.set_rets(sig.rets.clone());
    f.set_deref(mem, 8 * WORDS as u32);
    f.set_sret(sret.map(|s| s.0));
    if let Some((s, _)) = sret { f.mark(s, NOALIAS); }
    if let Some(agg) = agg {
        f.mark(agg.base, NOALIAS);
        f.mark(agg.base, OWNED);
        f.set_deref(agg.base, 8 * agg.words);
    }
    // (no host calls in these programs: the evaluators know only RIR functions)
    let ext = Ext { id, sigs: sigs.to_vec(), aggs: agg.into_iter().collect(), throws: false };
    let mut g = Gen { f, r, mem, ints: ps, flts: Vec::new(), cur: entry, host2: mem, host6: mem, budget: 0, counters: Vec::new(), ext: Some(ext) };
    if g.ints.is_empty() {
        let v = g.new_int();
        g.i(Inst::Iconst(v, 1));
    }
    let first = g.ints.len();
    // (each item of a list says whether one more follows: cutting an item's bytes cuts the item)
    for _ in 0..12 {
        if !g.r.chance(85) {
            break;
        }
        let (p, k) = (g.int(), g.r.below(1000) as i64 - 300);
        let v = g.new_int();
        g.i(Inst::IBinI(IOp::Add, W64, v, p, k));
    }
    while g.r.chance(50) {
        g.new_agg();
    }
    g.budget = g.r.below(if id == 0 { 60 } else { 30 }) as u32;
    while g.budget > 0 && !g.r.done() {
        g.seq(if id == 0 { 0 } else { 1 });
    }
    if let Some((to, words)) = sret {
        g.fill_words(to, words);
    }
    let mut rets = Vec::new();
    for c in &sigs[id as usize].rets {
        rets.push(if *c == Cls::I { g.fold(first) } else { g.flt() });
    }
    let cur = g.cur;
    g.f.blocks[cur as usize].term = g.f.ops.ret(rets);
    let throws = g.ext().throws;
    (g.f, throws)
}

/// The program an input stands for: function 0 is f(mem, a, b, c) -> u64.
pub fn program(r: &mut Rng) -> Program {
    let n = 1 + r.below(4) as usize;
    let mut sigs = vec![Sig { ints: 3, rets: vec![Cls::I], ..Sig::default() }];
    for _ in 1..n {
        let rets = [vec![Cls::I], vec![], vec![Cls::I, Cls::I], vec![Cls::F64], vec![Cls::I, Cls::F64], vec![Cls::F64, Cls::I, Cls::F64, Cls::I]];
        let sret = r.chance(35).then(|| 1 + r.below(6) as u32);
        sigs.push(Sig {
            ints: r.below(9) as usize,
            agg: r.chance(35).then(|| 1 + r.below(6) as u32),
            rets: if sret.is_some() { Vec::new() } else { rets[r.below(rets.len() as u64) as usize].clone() },
            sret,
            throws: false,
        });
    }
    let attrs = (0..n).map(|_| [Some(0), Some(ATTR_HINT), Some(ATTR_ALWAYS), None][r.below(4) as usize]).collect();
    // the callees first: a caller invokes only calls that may throw
    let mut funcs = Vec::new();
    for id in (0..n).rev() {
        let (f, throws) = function(r, id as u32, &sigs);
        sigs[id].throws = throws;
        funcs.push(f);
    }
    funcs.reverse();
    let mut p = Program { funcs, attrs };
    p.drop_uncalled();
    p
}

fn callees(f: &Func) -> impl Iterator<Item = u32> + '_ {
    f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| if let Some(CallRef { callee: Callee::Fn(id), .. }) = f.ops.as_call(i) { Some(id) } else { None })
}

impl Program {
    /// Empties the functions nothing calls: they compile to nothing worth reading or running.
    fn drop_uncalled(&mut self) {
        let mut called = vec![false; self.funcs.len()];
        called[0] = true;
        for id in 0..self.funcs.len() {
            if called[id] {
                for c in callees(&self.funcs[id]).filter(|&c| c != THROW) {
                    called[c as usize] = true;
                }
            }
        }
        while called.last() == Some(&false) {
            called.pop();
            self.funcs.pop();
        }
        for (f, _) in self.funcs.iter_mut().zip(called).filter(|(_, c)| !c) {
            f.blocks.truncate(1);
            f.blocks.at_mut(0).clear();
            f.blocks[0].term = Term::Unreachable;
        }
    }

    pub fn dump(&self) -> String {
        self.funcs.iter().map(|f| f.dump()).collect::<Vec<_>>().join("\n")
    }

    /// Whether each function may unwind (a caller's functions come first).
    fn nounwind(&self) -> Vec<bool> {
        let mut nounwind = vec![false; self.funcs.len()];
        for id in (0..self.funcs.len()).rev() {
            nounwind[id] = !opt::body_may_unwind(&self.funcs[id], &|c| c != THROW && nounwind[c as usize]);
        }
        nounwind
    }

    /// The program after `pipe`: O3 inlines each function's callees, bottom up.
    pub fn optimise(&self, o: &relax_session::Options, p: Pipe) -> Vec<Func> {
        if !matches!(p, Pipe::O3) {
            return self.funcs.iter().map(|f| pipe(o, f, p)).collect();
        }
        let nounwind = self.nounwind();
        let nounwind = |id: u32| id != THROW && nounwind[id as usize];
        let mut summaries: Vec<(u32, IpSummary)> = Vec::new();
        for id in (0..self.funcs.len()).rev() {
            let known = |c: u32| summaries.iter().find(|s| s.0 == c).map_or(IpSummary::UNKNOWN, |s| s.1);
            let s = opt::summarize_body(&self.funcs[id], &known, &|_| IpSummary::UNKNOWN, &nounwind);
            summaries.push((id as u32, s));
        }
        summaries.retain(|s| s.1.has_facts());
        summaries.reverse();
        // what a caller takes in: the callee's body after the O2 passes
        let bodies: Vec<Func> = self.funcs.iter().map(|f| pipe(o, f, Pipe::O2)).collect();
        let get = |id: u32| if id == THROW { None } else { self.attrs[id as usize].map(|a| (&bodies[id as usize] as *const Func, a)) };
        self.funcs.iter().enumerate().map(|(id, f)| {
            let mut g = f.clone();
            g.aux_mut().call_summaries = summaries.clone();
            optimise_o3(o, &mut g, |g| {
                opt::inline_calls(o, g, id as u32, &get, &nounwind, &InlineLimits::tier1());
                opt::demote_invokes(g, &nounwind);
            });
            g
        }).collect()
    }
}

/// The O3 passes in the JIT's order (codegen's pass oracle runs the same ones singly).
fn optimise_o3(o: &relax_session::Options, f: &mut Func, inline: impl FnOnce(&mut Func)) {
    use relax_codegen::{loops, ranges, version};
    opt::forward_const_slots(f, None);
    opt::forward_slot_copies(f);
    passes::simplify(o, f, None, true, true);
    inline(f);
    opt::forward_slot_dests(f);
    opt::forward_slot_copies(f);
    opt::forward_slot_loads(f);
    passes::sroa(f);
    passes::live_dce(f);
    passes::simplify(o, f, None, true, true);
    passes::licm(o, f);
    passes::simplify(o, f, None, true, true);
    ranges::fold_ranges(o, f);
    loops::unroll_const_loops(o, f);
    loops::clear_unreachable(f);
    passes::simplify(o, f, None, true, true);
    version::prev_iv_copies(o, f);
    opt::fold_post_increments(f);
    opt::min_max_non_nan(o, f);
    version::version_bounds_loops(o, f);
    version::unswitch_loops(o, f);
    passes::simplify(o, f, None, true, true);
    opt::dead_slot_stores(f);
    opt::coalesce_slot_copies(f, true);
    opt::merge_copy_runs(f);
    opt::promote_loop_memory(f);
    passes::simplify_tail_combine(o, f);
    passes::split_branch_conditions(o, f);
    passes::rotate_loops(f);
    loops::vectorize_reductions(o, f);
    loops::unroll_loops(o, f);
    loops::merge_stores(o, f);
    passes::addr_modes(f);
    opt::sink_single_uses(f);
    opt::sink_loads_to_successor(f);
    passes::live_dce(f);
    passes::sink_consts(f);
    opt::compact_slots(f);
    passes::relayout(f);
}

// ---- what a program does

/// A run's outcome: its result, or None when it threw out of function 0; and its memory.
#[derive(Clone)]
pub struct Outcome {
    result: Option<u64>,
    mem: [u64; WORDS],
}

/// Equal, any two NaNs of the float words alike.
fn same(a: &Outcome, b: &Outcome) -> bool {
    a.result == b.result && same_words(&a.mem, &b.mem)
}

pub fn same_words(a: &[u64; WORDS], b: &[u64; WORDS]) -> bool {
    a.iter().zip(b).enumerate().all(|(k, (x, y))| x == y || (k >= INT_WORDS && f64::from_bits(*x).is_nan() && f64::from_bits(*y).is_nan()))
}

fn differ(got: &Outcome, want: &Outcome) -> String {
    let result = |o: &Outcome| o.result.map_or("a throw".to_string(), |r| format!("{r:#x}"));
    let words: Vec<String> = got.mem.iter().zip(&want.mem).enumerate().filter(|(_, (x, y))| x != y).map(|(k, (x, y))| format!("word {k} {x:#x} want {y:#x}")).collect();
    format!("got {} want {}; {}", result(got), result(want), words.join(", "))
}

// ---- the evaluator

/// The memory of a run: the caller's buffer and the live frames' slots, each at its address.
pub struct Memory {
    regions: Vec<(u64, Vec<u8>)>,
}

impl Memory {
    pub fn new(base: u64, words: &[u64]) -> Memory {
        Memory { regions: vec![(base, words.iter().flat_map(|w| w.to_le_bytes()).collect())] }
    }
    pub fn words(&self) -> [u64; WORDS] {
        std::array::from_fn(|k| u64::from_le_bytes(self.regions[0].1[8 * k..8 * k + 8].try_into().unwrap()))
    }
    /// `n` bytes at `at`, inside one region and naturally aligned.
    fn bytes(&mut self, at: u64, n: usize) -> Option<&mut [u8]> {
        let (base, bytes) = self.regions.iter_mut().rev().find(|(base, bytes)| at >= *base && at - *base < bytes.len() as u64)?;
        bytes.get_mut((at - *base) as usize..(at - *base) as usize + n)
    }
    fn read(&mut self, at: u64, m: Mem) -> Option<u64> {
        let (n, signed) = match m { Mem::Int(n, s) => (n as usize, s), _ => (8, false) };
        let mut word = [0; 8];
        word[..n].copy_from_slice(self.bytes(at, n).filter(|_| at % n as u64 == 0)?);
        let bits = 8 * n as u32;
        Some(extend_const(u64::from_le_bytes(word) as i64, IntTy { bits: bits as _, signed }) as u64)
    }
    fn write(&mut self, at: u64, m: Mem, v: u64) -> Option<()> {
        let n = match m { Mem::Int(n, _) => n as usize, _ => 8 };
        self.bytes(at, n).filter(|_| at % n as u64 == 0)?.copy_from_slice(&v.to_le_bytes()[..n]);
        Some(())
    }
}

/// How a body ended.
pub enum Flow {
    Return(Vec<u64>),
    Throw,
}

/// Runs `f`, whose callees are `funcs` (by slot) and the host functions. None: it did not end
/// within `steps` instructions, or did what only a reduction's broken program does (an access out of
/// place, a call of no known function).
pub fn run(funcs: &[Func], f: &Func, args: &[u64], mem: &mut Memory, steps: &mut u64) -> Option<Flow> {
    let mut r = vec![0u64; f.vregs.len()];
    for (p, a) in f.params.iter().zip(args) {
        r[p.vreg.0 as usize] = *a;
    }
    let frame = mem.regions.len();
    for s in &f.slots {
        // (far from every buffer; a frame's slots end with it)
        let base = 1 << 60 | (mem.regions.len() as u64) << 32;
        mem.regions.push((base, vec![0; s.size as usize]));
    }
    let mut b = 0;
    loop {
        let block = f.blocks.at(b);
        *steps = steps.checked_sub(1 + block.insts.len() as u64)?;
        // the instruction that threw: an Invoke's pad is its last call's, the block's last instruction
        let mut threw = None;
        for (k, i) in block.insts.iter().enumerate() {
            let g = |v: VReg| r[v.0 as usize];
            let (d, v) = match *i {
                Inst::Iconst(d, k) => (d, k as u64),
                Inst::Fconst(d, k, _) => (d, k),
                Inst::Mov(d, a) => (d, g(a)),
                Inst::IBin(op, it, d, a, x) => (d, passes::fold_ibin(op, it, g(a) as i64, g(x) as i64)? as u64),
                Inst::IBinI(op, it, d, a, k) => (d, passes::fold_ibin(op, it, g(a) as i64, k)? as u64),
                Inst::INeg(it, d, a) => (d, extend_const((g(a) as i64).wrapping_neg(), it) as u64),
                Inst::INot(it, d, a) => (d, extend_const(!g(a) as i64, it) as u64),
                Inst::IBit(op, d, a) => (d, match op {
                    BitOp::Popcnt => g(a).count_ones() as u64,
                    BitOp::Clz => g(a).leading_zeros() as u64,
                    BitOp::Ctz => g(a).trailing_zeros() as u64,
                    BitOp::Bswap => g(a).swap_bytes(),
                    BitOp::Rev => g(a).reverse_bits(),
                }),
                Inst::ICmp(c, s, d, a, x) => (d, passes::cmp_i(c, s, g(a) as i64, g(x) as i64) as u64),
                Inst::ICmpI(c, s, d, a, k) => (d, passes::cmp_i(c, s, g(a) as i64, k) as u64),
                Inst::Conv(Conv::IntToInt(it), d, a) => (d, extend_const(g(a) as i64, it) as u64),
                Inst::Sel(d, c, a, x) => (d, if g(c) != 0 { g(a) } else { g(x) }),
                Inst::FBin(op, w, d, a, x) => (d, passes::fold_fbin(op, w, g(a), g(x))),
                Inst::Conv(Conv::FToInt(w, it), d, a) => (d, passes::f_to_int(passes::fval(g(a), w), it) as u64),
                Inst::Conv(Conv::IntToF(it, true), d, a) => {
                    let x = extend_const(g(a) as i64, it);
                    (d, (if it.signed { x as f64 } else { x as u64 as f64 }).to_bits())
                }
                Inst::SlotAddr(d, s) => (d, mem.regions[frame + s as usize].0),
                Inst::Load(m, d, a, off) => (d, mem.read(g(a).wrapping_add(off as i64 as u64), m)?),
                Inst::AtomicLoad(m, _, d, a) => (d, mem.read(g(a), m)?),
                Inst::Store(m, a, off, v) => {
                    mem.write(g(a).wrapping_add(off as i64 as u64), m, g(v))?;
                    continue;
                }
                Inst::AtomicStore(m, _, a, v) => {
                    mem.write(g(a), m, g(v))?;
                    continue;
                }
                Inst::AtomicRmw(op, m, _, d, a, x) => {
                    let Mem::Int(n, _) = m else { return None };
                    let (old, x) = (mem.read(g(a), m)?, g(x));
                    let as_ty = |v: u64, signed| extend_const(v as i64, IntTy { bits: 8 * n, signed });
                    let new = match op {
                        RmwOp::Xchg => x,
                        RmwOp::Add => old.wrapping_add(x),
                        RmwOp::Sub => old.wrapping_sub(x),
                        RmwOp::And => old & x,
                        RmwOp::Nand => !(old & x),
                        RmwOp::Or => old | x,
                        RmwOp::Xor => old ^ x,
                        RmwOp::Max => as_ty(old, true).max(as_ty(x, true)) as u64,
                        RmwOp::Min => as_ty(old, true).min(as_ty(x, true)) as u64,
                        RmwOp::UMax => (as_ty(old, false) as u64).max(as_ty(x, false) as u64),
                        RmwOp::UMin => (as_ty(old, false) as u64).min(as_ty(x, false) as u64),
                    };
                    mem.write(g(a), m, new)?;
                    (d, old)
                }
                Inst::AtomicCas(m, _, _, d, a, expected, new) => {
                    let Mem::Int(n, signed) = m else { return None };
                    let old = mem.read(g(a), m)?;
                    if old == extend_const(g(expected) as i64, IntTy { bits: 8 * n, signed }) as u64 {
                        mem.write(g(a), m, g(new))?;
                    }
                    (d, old)
                }
                Inst::Fence(..) => continue,
                Inst::Copy(to, from, n) => {
                    let bytes = mem.bytes(g(from), n as usize)?.to_vec();
                    mem.bytes(g(to), n as usize)?.copy_from_slice(&bytes);
                    continue;
                }
                _ if let Some(CallRef { callee: Callee::Indirect(t), args, rets, .. }) = f.ops.as_call(i) => {
                    let a: Vec<u64> = args.iter().map(|v| g(*v)).collect();
                    (rets[0], if g(t) == host2 as *const () as u64 && a.len() == 2 {
                        host2(a[0], a[1])
                    } else if g(t) == host6 as *const () as u64 && a.len() == 6 {
                        host6(a[0], a[1], a[2], a[3], a[4], a[5])
                    } else {
                        return None;
                    })
                }
                _ if let Some(CallRef { callee: Callee::Fn(id), args, rets, .. }) = f.ops.as_call(i) => {
                    let a: Vec<u64> = args.iter().map(|v| g(*v)).collect();
                    let flow = if id == THROW { Flow::Throw } else { run(funcs, funcs.get(id as usize)?, &a, mem, steps)? };
                    match flow {
                        Flow::Return(vs) => rets.iter().zip(vs).for_each(|(d, v)| r[d.0 as usize] = v),
                        Flow::Throw => {
                            threw = Some(k + 1 == block.insts.len());
                            break;
                        }
                    }
                    continue;
                }
                ref other => panic!("evaluator: {other:?}"),
            };
            r[d.0 as usize] = v;
        }
        let end = match &block.term {
            Term::Invoke(_, pad) if threw == Some(true) => {
                b = *pad as usize;
                continue;
            }
            _ if threw.is_some() => Flow::Throw,
            Term::Jump(t) | Term::Invoke(t, _) => {
                b = *t as usize;
                continue;
            }
            Term::Branch(c, t, e) => {
                b = if r[c.0 as usize] != 0 { *t as usize } else { *e as usize };
                continue;
            }
            _ if let Some(v) = f.ops.as_ret(&block.term) => Flow::Return(v.iter().map(|v| r[v.0 as usize]).collect()),
            Term::Resume => Flow::Throw,
            other => panic!("evaluator: {other:?}"),
        };
        mem.regions.truncate(frame);
        return Some(end);
    }
}

fn evaluate(funcs: &[Func], args: &[u64; 3], words: &[u64; WORDS]) -> Option<Outcome> {
    const BASE: u64 = 1 << 40;
    let mut mem = Memory::new(BASE, words);
    let flow = run(funcs, &funcs[0], &[BASE, args[0], args[1], args[2]], &mut mem, &mut { MAX_STEPS })?;
    Some(Outcome { result: if let Flow::Return(v) = flow { Some(v[0]) } else { None }, mem: mem.words() })
}

/// `funcs` in the backend's reference evaluator, which has every instruction the passes make but
/// no unwinding: a throw ends its run (None).
fn reference(funcs: &[Func], args: &[u64; 3], words: &[u64; WORDS]) -> Result<Option<Outcome>, String> {
    let mut throw = Func::new("throw".to_string(), 0);
    let p = throw.vreg(Cls::I);
    throw.set_params([p]);
    throw.block();
    let table: Vec<(u32, &Func)> = funcs.iter().enumerate().map(|(k, f)| (k as u32, f)).chain([(THROW, &throw)]).collect();
    let input = EvalInput {
        args: [Arg::Buf { buf: 0, off: 0 }].into_iter().chain(args.iter().map(|&a| Arg::I(a))).collect(),
        bufs: vec![words.iter().flat_map(|w| w.to_le_bytes()).collect()],
        ro: Vec::new(),
    };
    match rir_eval::eval_in(&rir_eval::Env { funcs: &table, max_steps: 4 * MAX_STEPS }, &funcs[0], &input) {
        EvalOutcome::Return(v, MemDigest { bufs }) => match v[..] {
            [Val::I(result)] => Ok(Some(Outcome { result: Some(result), mem: Memory { regions: vec![(0, bufs[0].clone())] }.words() })),
            _ => Err(format!("returned {v:?}")),
        },
        EvalOutcome::Trap(TrapKind::Unreachable) => Ok(None),
        other => Err(format!("{other:?}")),
    }
}

// ---- native code and its unwinder

/// A program's code in one mapping, and each function's place and unwind facts.
struct Image {
    code: Code,
    funcs: Vec<(std::ops::Range<u64>, UnwindInfo)>,
}

thread_local! {
    static IMAGE: RefCell<Option<Image>> = const { RefCell::new(None) };
    static THREW: Cell<bool> = const { Cell::new(false) };
    /// The register block `land` reads, once the frame that held it is gone.
    static LAND: Cell<[u64; REG_WORDS]> = const { Cell::new([0; REG_WORDS]) };
    static GLUE: [Code; 2] = [Code::new(&tramp()).expect("executable memory"), Code::new(&target::land()).expect("executable memory")];
}

#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as target;
#[cfg(target_arch = "x86_64")]
use relax_backend::x64 as target;

/// The words of a register block: [fp, return address, the callee-saved registers ..].
#[cfg(target_arch = "aarch64")]
const REG_WORDS: usize = 36;
#[cfg(target_arch = "x86_64")]
const REG_WORDS: usize = 7;

/// Where callee-saved register `r` of the unwind facts is in a register block.
fn reg_slot(r: u32) -> usize {
    #[cfg(target_arch = "aarch64")]
    match r {
        19..=28 => 2 + (r - 19) as usize,
        0x108..=0x10f => 12 + (r - 0x108) as usize,
        _ => panic!("register {r:#x} saved by a prologue"),
    }
    #[cfg(target_arch = "x86_64")]
    match r {
        3 => 2,
        12..=15 => 3 + (r - 12) as usize,
        _ => panic!("register {r:#x} saved by a prologue"),
    }
}

/// What a throw and a Resume call: stores the caller's registers as a block and hands it to
/// `unwind`.
#[cfg(target_arch = "aarch64")]
fn tramp() -> Vec<u8> {
    extern "C" fn entry(_: u64, _: u64, _: u64, _: u64, _: u64, _: u64, regs: *const u64) -> ! {
        unwind(regs)
    }
    target::panic_tramp(entry as *const () as u64)
}

#[cfg(target_arch = "x86_64")]
fn tramp() -> Vec<u8> {
    extern "C" fn entry(regs: *const u64) -> ! {
        unwind(regs)
    }
    // mov rax, [rsp]; push r15, r14, r13, r12, rbx, rax, rbp; mov rdi, rsp; and rsp, -16;
    // mov rax, entry; call rax; ud2
    let mut code = vec![0x48, 0x8b, 0x04, 0x24, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x53, 0x50, 0x55, 0x48, 0x89, 0xe7, 0x48, 0x83, 0xe4, 0xf0, 0x48, 0xb8];
    code.extend((entry as *const () as u64).to_le_bytes());
    code.extend([0xff, 0xd0, 0x0f, 0x0b]);
    code
}

/// Continues at the landing of the innermost frame that has one for its call; with none, returns
/// from function 0 to the test, as its epilogue would.
fn unwind(regs: *const u64) -> ! {
    // SAFETY: the trampoline's block has REG_WORDS words; every frame walked is one of the image's
    // functions, whose unwind facts say where its prologue saved the registers it changes.
    unsafe {
        let mut r: [u64; REG_WORDS] = std::ptr::read(regs.cast());
        let mut sp = 0;
        let (fp, sp, pc) = loop {
            let (fp, ret) = (r[0], r[1]);
            let landing = IMAGE.with_borrow(|image| {
                let image = image.as_ref().expect("a throw inside a run");
                let (range, info) = image.funcs.iter().find(|(range, _)| range.contains(&(ret - 1)))?;
                if let Some(&(_, stub)) = info.pads.iter().find(|p| p.0 as u64 == ret - range.start) {
                    return Some(Some((fp, fp - info.sp_off as u64, range.start + stub as u64)));
                }
                for (k, &reg) in info.saved.iter().enumerate() {
                    r[reg_slot(reg)] = *((fp - 8 * (k as u64 + 1)) as *const u64);
                }
                Some(None)
            });
            match landing {
                Some(Some(landing)) => break landing,
                Some(None) => {
                    r[0] = *(fp as *const u64);
                    r[1] = *((fp + 8) as *const u64);
                    sp = fp + 16;
                }
                None => {
                    THREW.set(true);
                    break (fp, sp, ret);
                }
            }
        };
        LAND.set(r);
        let block = LAND.with(|l| l.as_ptr() as u64);
        let land: extern "C" fn(u64, u64, u64, u64) -> ! = std::mem::transmute(GLUE.with(|g| g[1].ptr()));
        land(block, fp, sp, pc)
    }
}

/// Compiles `funcs` and links them into one mapping.
fn image(o: &relax_session::Options, funcs: &[Func], thorough: bool) -> Result<Image, String> {
    // (calls are relative branches: they hold wherever the image is mapped)
    let env = target::Env { near: true, ..target::Env::standalone(thorough) };
    let mut code = Vec::new();
    let mut parts = Vec::new();
    for f in funcs {
        let c = target::compile(o, f, &env)?;
        code.resize(code.len().next_multiple_of(64), 0);
        let info = split_unwind_info(&c.code).host.ok_or("no unwind facts")?;
        parts.push((code.len(), c.code.len(), info, c.relocs));
        code.extend(c.code);
    }
    // the throw's slot: a jump to the trampoline that keeps the return address
    code.resize(code.len().next_multiple_of(64), 0);
    let throw = code.len() as u64;
    let tramp = GLUE.with(|g| g[0].ptr() as u64);
    #[cfg(target_arch = "aarch64")]
    code.extend(target::jump_to(tramp));
    #[cfg(target_arch = "x86_64")]
    {
        // mov r11, tramp; jmp r11
        code.extend([0x49, 0xbb]);
        code.extend(tramp.to_le_bytes());
        code.extend([0x41, 0xff, 0xe3]);
    }
    let starts: Vec<u64> = parts.iter().map(|p| p.0 as u64).collect();
    for (at, len, _, relocs) in &parts {
        // (their targets are places in the image)
        if let Some(r) = relocs.iter().find(|r| !matches!(r.target, Reloc::Resume | Reloc::Call(_)) || !matches!(r.kind, RelocKind::X64Branch32 | RelocKind::A64Branch26)) {
            return Err(format!("a relocation the image has no value for: {r:?}"));
        }
        let value = |r: Reloc| match r {
            Reloc::Call(id) if id != THROW => starts[id as usize],
            _ => throw,
        };
        link(&mut code[*at..at + len], *at as u64, relocs, &value)?;
    }
    let code = Code::new(&code).ok_or("no executable memory")?;
    let base = code.ptr() as u64;
    let funcs = parts.into_iter().map(|(at, len, info, _)| (base + at as u64..base + (at + len) as u64, info)).collect();
    Ok(Image { code, funcs })
}

fn execute(entry: *const u8, args: &[u64; 3], words: &[u64; WORDS]) -> Outcome {
    let mut mem = *words;
    THREW.set(false);
    // SAFETY: `entry` is function 0 of a program that reads and writes only its own frame and `mem`.
    let result = unsafe {
        let run: extern "C" fn(*mut u64, u64, u64, u64) -> u64 = std::mem::transmute(entry);
        run(mem.as_mut_ptr(), args[0], args[1], args[2])
    };
    Outcome { result: (!THREW.get()).then_some(result), mem }
}

/// The threaded interpreter's code of a program that is one function (it calls through the JIT's
/// slot tables, which this image has none of).
#[cfg(target_arch = "aarch64")]
fn threaded(o: &relax_session::Options, funcs: &[Func]) -> Option<*const u8> {
    use relax_codegen::interp;
    static SELECT: std::sync::Once = std::sync::Once::new();
    SELECT.call_once(|| {
        if std::env::var_os("RELAX_INTERP").is_none() {
            std::env::set_var("RELAX_INTERP", NAME);
        }
    });
    if funcs.len() > 1 || callees(&funcs[0]).next().is_some() {
        return None;
    }
    let (blob, relocs) = interp::maybe_compile(o, &funcs[0], SlotsPtr::NONE, 0, 0, 0, 0)?;
    assert!(relocs.is_empty(), "interpreter code with relocations");
    Some(interp::install_linked(&blob, 0, 0, 0).expect("interpreter code installs") as *const u8)
}

/// Runs a program in the evaluators and in every tier. Panics on the first difference, naming the
/// program; each kind of failure panics on its own line, which is what the engine tells them
/// apart by.
pub fn check_program(p: &Program, inputs: &[([u64; 3], [u64; WORDS])], knobs: &[&str]) {
    for f in &p.funcs {
        if let Err(e) = f.verify() {
            panic!("the generator made invalid RIR: {e}\n{}", p.dump());
        }
        if let Some(e) = undefined_read(f) {
            panic!("the generator made an undefined read: {e}\n{}", p.dump());
        }
    }
    let mut cases = Vec::new();
    for (args, words) in inputs {
        let Some(want) = evaluate(&p.funcs, args, words) else { continue };
        match reference(&p.funcs, args, words) {
            Ok(Some(got)) if !same(&got, &want) => panic!("the two evaluators disagree on args {args:x?}: {}\n{}", differ(&got, &want), p.dump()),
            Ok(_) => {}
            Err(e) => panic!("the generator's program is undefined on args {args:x?}: {e}\n{}", p.dump()),
        }
        cases.push((args, words, want));
    }
    if cases.is_empty() {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(entry) = threaded(&options(&[]), &p.funcs) {
        for (args, words, want) in &cases {
            let got = execute(entry, args, words);
            assert!(same(&got, want), "the threaded interpreter on args {args:x?}: {}\n{}", differ(&got, want), p.dump());
        }
    }
    let o = options(knobs);
    for (pipe, allocs) in [(Pipe::Raw, &[false, true][..]), (Pipe::O2, &[false]), (Pipe::O3, &[true])] {
        let funcs = p.optimise(&o, pipe);
        let after = || funcs.iter().map(|f| f.dump()).collect::<Vec<_>>().join("\n");
        for f in &funcs {
            if let Err(e) = f.verify() {
                panic!("the {pipe:?} passes made invalid RIR: {e}\n{}\nafter them:\n{}", p.dump(), after());
            }
        }
        for (args, words, want) in &cases {
            match reference(&funcs, args, words) {
                Ok(Some(got)) if !same(&got, want) => panic!("the {pipe:?} passes changed the program ({knobs:?}) on args {args:x?}: {}\n{}\nafter them:\n{}", differ(&got, want), p.dump(), after()),
                Err(e) => panic!("the {pipe:?} passes made the program undefined ({knobs:?}) on args {args:x?}: {e}\n{}\nafter them:\n{}", p.dump(), after()),
                Ok(_) => {}
            }
        }
        for &thorough in allocs {
            let image = image(&o, &funcs, thorough).unwrap_or_else(|e| panic!("no {pipe:?} code ({knobs:?} thorough={thorough}): {e}\n{}", p.dump()));
            let entry = image.code.ptr();
            IMAGE.set(Some(image));
            for (args, words, want) in &cases {
                let got = execute(entry, args, words);
                if !same(&got, want) {
                    panic!("{pipe:?} code ({knobs:?} thorough={thorough}) on args {args:x?}: {}\n{}\nafter the passes:\n{}", differ(&got, want), p.dump(), after());
                }
            }
        }
    }
}
