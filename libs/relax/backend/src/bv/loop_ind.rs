//! Native code against the RIR it replaces, loops included: a symbolic
//! gate. Three tiers, each fail-closed (what it does not model is
//! [`NativeVerifyResult::Unknown`], never a proof):
//! - a body without slice parameters: both sides lifted whole over the same inputs and proved
//!   equal for every input;
//! - a body over a slice, bounded: both sides run at every element count `n` up to a bound, each
//!   count a separate proof over every element value (memory safety, callee-saved registers, the
//!   result and the slice's bytes);
//! - stride induction: the candidate's vector loop, one trip of `S` elements, proved equal to `S`
//!   iterations of the baseline's scalar loop from a generic state (an accumulator related through
//!   the candidate's own epilogue), its first trip from the entry, and its last trip and tail for
//!   each residue of `n` mod `S`; with the bounded tier below that, every `n`.
//!
//! The RIR side is [`super::lift_rir`], which lifts acyclic functions: a loop is carved into an
//! acyclic copy (each block copied per arrival at the loop header) that starts at the entry or at
//! the header, stops at a chosen arrival and returns what the proof observes there. Each lift has
//! its own variables; [`Import`] copies its terms into the native side's dag, its variables moved
//! past the native ones or replaced by native terms.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::time::Instant;

use super::dag::{mask, BvId, BvNode, Dag, MemId, MemNode, SymPtr};
use super::lift_rir::{func_obligation, liveness, BufVars, Layout, ParamVars, RirLimits};
use super::{check_unsat, lift_arm64, lift_x64, LiftErr, ProofBudget, ProofOutcome, StepFn, StepOutcome, SymState, UnknownReason, Val, VAR_FREE, VAR_GPR, VAR_VEC};
use crate::rir::{any_ret, NOALIAS, BlockBuf, Cls, Func, IOp, Inst, Mem, Term, VReg, I64};

/// The machine a candidate runs on
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeArch {
    X86_64,
    Aarch64,
}

impl NativeArch {
    pub fn host() -> NativeArch {
        if cfg!(target_arch = "aarch64") {
            NativeArch::Aarch64
        } else {
            NativeArch::X86_64
        }
    }
}

/// A parameter or result as the C convention passes it
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeClass {
    /// An integer of `bits` (at most 64), passed extended to 64 bits by its signedness
    Int { bits: u8, signed: bool },
    F32,
    F64,
    /// A pointer to the caller's elements of `elem_size` bytes; a [`NativeClass::Len`] parameter
    /// counts them. `mutable`: the body may write them (their bytes are compared after it)
    Buf { elem_size: u8, mutable: bool },
    /// The element count of the `Buf` parameter at this index
    Len { buf: u8 },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NativeParam {
    pub name: String,
    pub class: NativeClass,
    /// Inclusive bounds every caller keeps an integer parameter in (a precondition of the proof)
    pub range: Option<(i64, i64)>,
}

/// The candidate's calling contract: parameters in the host C convention's order and registers,
/// and its result (None: nothing; an `Int`, `F32` or `F64`)
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NativeAbi {
    pub params: Vec<NativeParam>,
    pub ret: Option<NativeClass>,
}

/// Inputs on which the candidate differs from its baseline, confirmed by concrete evaluation
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SymbolicCe {
    /// The element count (`n = ..`) and every parameter's value
    pub input_desc: String,
    pub expected_hex: String,
    pub actual_hex: String,
    /// An access outside its buffer or the stack: where, and how far
    pub oob_detail: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum NativeVerifyResult {
    /// Equal on every input
    ProvedFull,
    /// Equal on every input whose slice has at most `max_len` elements
    ProvedBounded { max_len: u16 },
    Counterexample(SymbolicCe),
    Unknown(&'static str),
}

/// Whether `candidate_code` (machine code for `arch`, entered at offset 0) computes what
/// `baseline` does under `abi`: the same result, the same bytes in every mutable buffer, every
/// access inside its buffer, the callee-saved registers kept. `budget.deadline` bounds the whole
/// check, `budget.max_conflicts` and `budget.max_aig_nodes` each proof.
pub fn verify_native_against_rir(arch: NativeArch, baseline: &Func, candidate_code: &[u8], abi: &NativeAbi, budget: ProofBudget) -> NativeVerifyResult {
    let clock = Clock { start: Instant::now(), budget };
    let s = match Shape::new(arch, baseline, abi) {
        Ok(s) => s,
        Err(why) => return NativeVerifyResult::Unknown(why),
    };
    let Some(buf) = s.buf else {
        return match check_flat(&s, baseline, candidate_code, None, &clock) {
            Flat::Holds => NativeVerifyResult::ProvedFull,
            Flat::Fails(ce) => NativeVerifyResult::Counterexample(ce),
            Flat::Unknown(why) => NativeVerifyResult::Unknown(why),
        };
    };
    let k = bound(buf.esize);
    for n in 0..=k {
        match check_flat(&s, baseline, candidate_code, Some(n), &clock) {
            Flat::Holds => {}
            Flat::Fails(ce) => return NativeVerifyResult::Counterexample(ce),
            Flat::Unknown(why) if n == 0 => return NativeVerifyResult::Unknown(why),
            Flat::Unknown(_) => return NativeVerifyResult::ProvedBounded { max_len: (n - 1) as u16 },
        }
    }
    match induction(&s, baseline, candidate_code, k, &clock) {
        Ok(()) => NativeVerifyResult::ProvedFull,
        Err(why) => {
            note(|| format!("stride induction: {}", why));
            NativeVerifyResult::ProvedBounded { max_len: k as u16 }
        }
    }
}

/// The largest element count the bounded tier runs: two vector strides of 64 bytes (at least 16
/// elements each) and one more, at most 65
fn bound(esize: u8) -> u64 {
    let s = (64 / esize as u64).max(16);
    (2 * s + 1).min(65)
}

// ---- the contract

/// A convention's registers
struct Target {
    step: StepFn,
    /// Integer and pointer arguments, in order
    int_args: &'static [usize],
    float_args: usize,
    ret: usize,
    saved: &'static [usize],
    /// Vector registers whose low 64 bits are callee-saved
    saved_vec: &'static [usize],
}

const X64: Target = Target { step: lift_x64::step, int_args: &[7, 6, 2, 1, 8, 9], float_args: 8, ret: 0, saved: &[3, 5, 12, 13, 14, 15], saved_vec: &[] };
const A64: Target = Target {
    step: lift_arm64::step,
    int_args: &[0, 1, 2, 3, 4, 5, 6, 7],
    float_args: 8,
    ret: 0,
    saved: &[19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29],
    saved_vec: &[8, 9, 10, 11, 12, 13, 14, 15],
};

impl NativeArch {
    fn target(self) -> &'static Target {
        match self {
            NativeArch::X86_64 => &X64,
            NativeArch::Aarch64 => &A64,
        }
    }

    fn entry(self, dag: &mut Dag) -> SymState {
        match self {
            NativeArch::X86_64 => lift_x64::entry_state(dag),
            NativeArch::Aarch64 => lift_arm64::entry_state(dag),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Loc {
    Gpr(usize),
    Vec(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BufParam {
    /// The pointer's and the count's parameter index
    param: usize,
    len: usize,
    esize: u8,
    mutable: bool,
}

/// The contract checked against the baseline's signature, with each parameter's register
struct Shape<'a> {
    arch: NativeArch,
    t: &'static Target,
    abi: &'a NativeAbi,
    locs: Vec<Loc>,
    buf: Option<BufParam>,
}

impl<'a> Shape<'a> {
    fn new(arch: NativeArch, f: &Func, abi: &'a NativeAbi) -> Result<Shape<'a>, &'static str> {
        let t = arch.target();
        if f.params.len() != abi.params.len() {
            return Err("the contract's parameters are not the baseline's");
        }
        let (mut ni, mut nf) = (0usize, 0usize);
        let mut locs = Vec::new();
        let (mut bufs, mut lens) = (Vec::new(), Vec::new());
        for (k, (p, &v)) in abi.params.iter().zip(&f.params).enumerate() {
            let cls = f.vregs.get(v.vreg.0 as usize).map(|i| i.cls());
            let (want, float) = match p.class {
                NativeClass::Int { bits, .. } if (1..=64).contains(&bits) => (Cls::I, false),
                NativeClass::Int { .. } => return Err("an integer parameter wider than 64 bits"),
                NativeClass::F32 => (Cls::F32, true),
                NativeClass::F64 => (Cls::F64, true),
                NativeClass::Buf { elem_size, mutable } => {
                    if !matches!(elem_size, 1 | 2 | 4 | 8) {
                        return Err("a slice element of an unmodelled size");
                    }
                    bufs.push((k, elem_size, mutable));
                    (Cls::I, false)
                }
                NativeClass::Len { buf } => {
                    lens.push((k, buf as usize));
                    (Cls::I, false)
                }
            };
            if cls != Some(want) {
                return Err("a parameter's class differs from the baseline's");
            }
            locs.push(if float {
                nf += 1;
                if nf > t.float_args {
                    return Err("float arguments past the registers");
                }
                Loc::Vec(nf - 1)
            } else {
                ni += 1;
                let Some(&r) = t.int_args.get(ni - 1) else { return Err("integer arguments past the registers") };
                Loc::Gpr(r)
            });
        }
        let want_ret: &[Cls] = match abi.ret {
            None => &[],
            Some(NativeClass::Int { bits, .. }) if (1..=64).contains(&bits) => &[Cls::I],
            Some(NativeClass::F32) => &[Cls::F32],
            Some(NativeClass::F64) => &[Cls::F64],
            Some(_) => return Err("a result of an unmodelled class"),
        };
        if f.rets() != want_ret {
            return Err("the contract's result is not the baseline's");
        }
        let buf = match (bufs.as_slice(), lens.as_slice()) {
            ([], []) => None,
            (&[(param, esize, mutable)], &[(len, of)]) if of == param => Some(BufParam { param, len, esize, mutable }),
            _ => return Err("more than one slice, or a slice without its length"),
        };
        Ok(Shape { arch, t, abi, locs, buf })
    }
}

// ---- time

struct Clock {
    start: Instant,
    budget: ProofBudget,
}

impl Clock {
    /// The budget of the next proof: what is left of the deadline
    fn left(&self) -> Result<ProofBudget, &'static str> {
        self.budget.left(self.start).ok_or("the deadline passed")
    }
}

fn unknown_why(r: UnknownReason) -> &'static str {
    match r {
        UnknownReason::AigNodes => "the proof is too large",
        UnknownReason::Conflicts => "the SAT conflict budget ran out",
        UnknownReason::Deadline => "the deadline passed",
        UnknownReason::Unsupported(why) => why,
        UnknownReason::Unconfirmed => "a model concrete evaluation does not confirm",
        UnknownReason::ModelCheck => "a SAT model failed its check",
    }
}

enum Verdict {
    Holds,
    Fails(HashMap<u16, u128>),
    Unknown(&'static str),
}

fn all(dag: &mut Dag, xs: &[BvId]) -> BvId {
    let mut acc = dag.mk_bool(true);
    for &x in xs {
        acc = dag.mk_and(acc, x);
    }
    acc
}

/// Whether every goal holds wherever every precondition does; a proof also needs some input to
/// satisfy the preconditions (a contradiction among them proves nothing)
fn decide(dag: &mut Dag, pre: &[BvId], goals: &[BvId], clock: &Clock) -> Verdict {
    let p = all(dag, pre);
    let g = all(dag, goals);
    let ng = dag.mk_not(g);
    let miter = dag.mk_and(p, ng);
    let b = match clock.left() {
        Ok(b) => b,
        Err(why) => return Verdict::Unknown(why),
    };
    match check_unsat(dag, miter, &b) {
        ProofOutcome::Proven => {}
        ProofOutcome::Counterexample(c) => return Verdict::Fails(c.env()),
        ProofOutcome::Unknown(r) => return Verdict::Unknown(unknown_why(r)),
    }
    if dag.as_const(p) == Some(1) {
        return Verdict::Holds;
    }
    let b = match clock.left() {
        Ok(b) => b,
        Err(why) => return Verdict::Unknown(why),
    };
    match check_unsat(dag, p, &b) {
        ProofOutcome::Counterexample(_) => Verdict::Holds,
        ProofOutcome::Proven => Verdict::Unknown("the preconditions contradict each other"),
        ProofOutcome::Unknown(r) => Verdict::Unknown(unknown_why(r)),
    }
}

/// `id` under `env`, a variable `env` lacks read as 0
fn eval0(dag: &Dag, id: BvId, env: &HashMap<u16, u128>) -> u128 {
    let mut full = env.clone();
    for (v, _) in dag.cone_vars(&[id]) {
        full.entry(v).or_insert(0);
    }
    dag.eval(id, &full).unwrap_or(0)
}

// A test build's account of why a check gave up (nothing outside tests)
#[cfg(test)]
thread_local! {
    static NOTES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn note(what: impl FnOnce() -> String) {
    NOTES.with(|n| n.borrow_mut().push(what()));
}

#[cfg(not(test))]
fn note(_: impl FnOnce() -> String) {}

// ---- carving a loop into acyclic RIR

/// What a carve returns at an exit
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Obs {
    /// An integer register's bits
    Reg(VReg),
    /// `a - b` of two pointers into one region
    Diff(VReg, VReg),
    /// `a + (i << shift) - b`: an index into `a`'s elements as a pointer difference
    At(VReg, VReg, u8, VReg),
    /// `bytes` (1 or 8) bytes at `base + off`, zero-extended
    Load(VReg, i32, u8),
}

/// An acyclic copy of a function: from the entry (`start` None) or from loop header `start` as its
/// first arrival, each block copied per number of arrivals at a header of `headers`. The copy
/// returns `[marker, the function's results, at_stop.., at_ret..]`: marker 0 at a return of the
/// function, 1 at arrival `stop_at`, 2 past arrival `budget` (values that do not apply are zeros).
/// `only_stop`: the function's returns and the budget's exit are `Term::Unreachable` instead, so
/// the outputs are the stop's alone.
struct Spec<'a> {
    start: Option<u32>,
    headers: &'a [u32],
    stop_at: Option<u32>,
    budget: u32,
    only_stop: bool,
    params: Vec<VReg>,
    prologue: Vec<Inst>,
    /// Registers the lift must take for pointers (a load through each sits in a block nothing
    /// reaches)
    roots: Vec<VReg>,
    at_stop: Vec<Obs>,
    at_ret: Vec<Obs>,
    noalias: Vec<VReg>,
}

const MARK_RET: u128 = 0;
const MARK_STOP: u128 = 1;
const MAX_CARVE_BLOCKS: usize = 1 << 13;

struct Carver<'a> {
    f: &'a Func,
    s: &'a Spec<'a>,
    g: Func,
    ids: HashMap<(u32, u32), u32>,
    work: Vec<(u32, u32, u32)>,
    exits: [Option<u32>; 3],
}

fn new_block(g: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
    g.blocks.push(BlockBuf::at(insts, term, 0));
    (g.blocks.len() - 1) as u32
}

impl Carver<'_> {
    fn node(&mut self, b: u32, a: u32) -> Result<u32, &'static str> {
        if let Some(&id) = self.ids.get(&(b, a)) {
            return Ok(id);
        }
        if b as usize >= self.f.blocks.len() {
            return Err("a branch to a block that does not exist");
        }
        if self.g.blocks.len() >= MAX_CARVE_BLOCKS {
            return Err("the loop carve is too large");
        }
        let id = new_block(&mut self.g, Vec::new(), Term::Unreachable);
        self.ids.insert((b, a), id);
        self.work.push((b, a, id));
        Ok(id)
    }

    /// Where an edge into block `t` goes after `a` arrivals
    fn dest(&mut self, t: u32, a: u32) -> Result<u32, &'static str> {
        if !self.s.headers.contains(&t) {
            return self.node(t, a);
        }
        let na = a + 1;
        if Some(na) == self.s.stop_at {
            return Ok(self.exit(1));
        }
        if na > self.s.budget {
            return Ok(self.exit(2));
        }
        self.node(t, na)
    }

    fn exit(&mut self, marker: usize) -> u32 {
        if let Some(id) = self.exits[marker] {
            return id;
        }
        let id = if self.s.only_stop && marker != 1 {
            new_block(&mut self.g, Vec::new(), Term::Unreachable)
        } else {
            let mut insts = Vec::new();
            let vals = self.tail(&mut insts, marker as i64, None);
            let term = self.g.ops.ret(vals);
            new_block(&mut self.g, insts, term)
        };
        self.exits[marker] = Some(id);
        id
    }

    fn dummy(&mut self, insts: &mut Vec<Inst>, c: Cls) -> VReg {
        let d = self.g.vreg(c);
        insts.push(match c {
            Cls::F32 => Inst::Fconst(d, 0, false),
            Cls::F64 => Inst::Fconst(d, 0, true),
            Cls::V128 | Cls::V256 | Cls::V512 => Inst::VConst(d, 0),
            Cls::I => Inst::Iconst(d, 0),
        });
        d
    }

    fn obs(&mut self, insts: &mut Vec<Inst>, o: Obs) -> VReg {
        match o {
            Obs::Reg(v) => v,
            Obs::Diff(a, b) => {
                let d = self.g.vreg(Cls::I);
                insts.push(Inst::IBin(IOp::Sub, I64, d, a, b));
                d
            }
            Obs::At(a, i, shift, b) => {
                let (t, at, d) = (self.g.vreg(Cls::I), self.g.vreg(Cls::I), self.g.vreg(Cls::I));
                insts.push(Inst::IBinI(IOp::Shl, I64, t, i, shift as i64));
                insts.push(Inst::IBin(IOp::Add, I64, at, a, t));
                insts.push(Inst::IBin(IOp::Sub, I64, d, at, b));
                d
            }
            Obs::Load(base, off, bytes) => {
                let d = self.g.vreg(Cls::I);
                insts.push(Inst::Load(Mem::Int(bytes, false), d, base, off));
                d
            }
        }
    }

    /// The values an exit returns
    fn tail(&mut self, insts: &mut Vec<Inst>, marker: i64, rets: Option<&[VReg]>) -> Vec<VReg> {
        let m = self.g.vreg(Cls::I);
        insts.push(Inst::Iconst(m, marker));
        let mut out = vec![m];
        match rets {
            Some(r) => out.extend_from_slice(r),
            None => {
                for k in 0..self.f.rets().len() {
                    let c = self.f.rets()[k];
                    out.push(self.dummy(insts, c));
                }
            }
        }
        for k in 0..self.s.at_stop.len() {
            let v = if marker == 1 { self.obs(insts, self.s.at_stop[k]) } else { self.dummy(insts, Cls::I) };
            out.push(v);
        }
        for k in 0..self.s.at_ret.len() {
            let v = if marker == 0 { self.obs(insts, self.s.at_ret[k]) } else { self.dummy(insts, Cls::I) };
            out.push(v);
        }
        out
    }

    fn fill(&mut self) -> Result<(), &'static str> {
        while let Some((b, a, id)) = self.work.pop() {
            let f = self.f;
            let src = f.blocks.at(b as usize);
            let mut insts = src.insts.to_vec();
            let term = match &src.term {
                any_ret!() if self.s.only_stop => Term::Unreachable,
                _ if let Some(vals) = f.ops.as_ret(&src.term) => {
                    let vals = self.tail(&mut insts, 0, Some(vals));
                    self.g.ops.ret(vals)
                }
                Term::Unreachable => Term::Unreachable,
                Term::Invoke(..) | Term::Resume => return Err("the baseline calls"),
                t => {
                    let mut t = t.clone();
                    let mut map: HashMap<u32, u32> = HashMap::new();
                    for x in t.succs(&f.ops).collect::<Vec<u32>>() {
                        if !map.contains_key(&x) {
                            let d = self.dest(x, a)?;
                            map.insert(x, d);
                        }
                    }
                    // (`g` began as a copy of `f`: its pools hold the ids of `f`)
                    t.map_succs(&mut self.g.ops, |x| map[&x]);
                    t
                }
            };
            let mut blk = self.g.blocks.at_mut(id as usize);
            blk.set_insts(insts, 0);
            blk.term = term;
        }
        Ok(())
    }
}

fn carve(f: &Func, s: &Spec) -> Result<Func, &'static str> {
    if f.rets().contains(&Cls::V256) || f.rets().contains(&Cls::V512) {
        return Err("a 256- or 512-bit result");
    }
    let mut g = f.clone();
    g.blocks.clear();
    let ints: Vec<_> = f.params.iter().filter_map(|p| Some((p.vreg, p.int()?))).collect();
    g.set_params(&s.params);
    g.clear_derefs();
    if s.start.is_some() {
        g.unmark_all(NOALIAS);
        g.set_sret(None);
    } else {
        for (v, (bytes, signed)) in ints {
            g.set_param_int(v, bytes, signed);
        }
    }
    for &v in &s.noalias {
        if !g.has(v, NOALIAS) {
            g.mark(v, NOALIAS);
        }
    }
    let mut rets = vec![Cls::I];
    rets.extend_from_slice(f.rets());
    rets.extend(std::iter::repeat_n(Cls::I, s.at_stop.len() + s.at_ret.len()));
    g.set_rets(rets);
    let entry = new_block(&mut g, s.prologue.clone(), Term::Unreachable);
    let mut c = Carver { f, s, g, ids: HashMap::new(), work: Vec::new(), exits: [None; 3] };
    let first = match s.start {
        None => c.dest(0, 0)?,
        Some(h) => c.node(h, 1)?,
    };
    c.g.blocks[entry as usize].term = Term::Jump(first);
    c.fill()?;
    let mut g = c.g;
    let mut probes = Vec::new();
    for &r in &s.roots {
        let t = g.vreg(Cls::I);
        probes.push(Inst::Load(Mem::Int(1, false), t, r, 0));
    }
    if !probes.is_empty() {
        new_block(&mut g, probes, Term::Unreachable);
    }
    Ok(g)
}

/// Edges a depth-first walk from the entry meets as back edges: `(latch, header)`
fn back_edges(f: &Func) -> Vec<(u32, u32)> {
    let nb = f.blocks.len();
    let mut out = Vec::new();
    if nb == 0 {
        return out;
    }
    let mut state = vec![0u8; nb];
    state[0] = 1;
    let mut stack: Vec<(u32, Vec<u32>, usize)> = vec![(0, f.blocks[0].term.succs(&f.ops).collect(), 0)];
    while let Some(top) = stack.last_mut() {
        let b = top.0;
        let Some(&t) = top.1.get(top.2) else {
            state[b as usize] = 2;
            stack.pop();
            continue;
        };
        top.2 += 1;
        match state.get(t as usize) {
            Some(0) => {
                state[t as usize] = 1;
                stack.push((t, f.blocks[t as usize].term.succs(&f.ops).collect(), 0));
            }
            Some(1) => out.push((b, t)),
            _ => {}
        }
    }
    out
}

// ---- lifting a carve

/// A lifted carve: its dag, its inputs, its outputs (by position) and its preconditions
struct Lifted {
    dag: Dag,
    lay: Layout,
    outs: Vec<BvId>,
    pre: Vec<BvId>,
}

impl Lifted {
    /// The variable of the integer or float parameter in register `v`
    fn var(&self, v: VReg) -> Result<u16, &'static str> {
        match self.lay.param_of(v) {
            Some(ParamVars::Int(x) | ParamVars::Bits(x)) => Ok(x),
            _ => Err("the baseline's inputs are not the contract's"),
        }
    }

    /// The caller buffer parameter `k` points to
    fn buf(&self, k: usize) -> Result<BufVars, &'static str> {
        match self.lay.param(k) {
            Some(ParamVars::Buf(b)) => Ok(b),
            _ => Err("the baseline's inputs are not the contract's"),
        }
    }
}

/// Imported variables of the `k`th lift of one dag sit at `(k + 1) * RIR_SHIFT`
const RIR_SHIFT: u16 = 0x4000;

fn lift_carve(g: &Func, cap: u32) -> Result<Lifted, &'static str> {
    let mut dag = Dag::new();
    let limits = RirLimits { max_blocks: MAX_CARVE_BLOCKS + 2, max_paths: 64, max_steps: 1 << 16, param_bytes: cap, max_slot: 4096 };
    let (ob, lay) = match func_obligation(&mut dag, g, g, limits) {
        Ok(x) => x,
        Err(e) => {
            note(|| format!("baseline lift: {:?}", e));
            return Err("the baseline's RIR is not modelled");
        }
    };
    if lay.var_count() >= RIR_SHIFT as u32 {
        return Err("the baseline's lift has too many variables");
    }
    if ob.outputs.len() < g.rets().len() {
        return Err("the baseline's lift lost a result");
    }
    let outs = ob.outputs.iter().map(|o| o.1).collect();
    Ok(Lifted { dag, lay, outs, pre: ob.pre })
}

// ---- copying terms between dags

/// Copies terms of `src` into another dag: a variable to the term `vars` gives it, else to itself
/// moved by `shift`; a region to the one `regions` gives (by its first byte's variable), else a new
/// one moved by `shift`
struct Import<'s> {
    src: &'s Dag,
    shift: u16,
    vars: HashMap<u16, BvId>,
    regions: HashMap<u16, u16>,
    memo: HashMap<BvId, BvId>,
    mems: HashMap<MemId, MemId>,
}

fn map_node(n: BvNode, f: impl Fn(BvId) -> BvId) -> BvNode {
    use BvNode::*;
    match n {
        Const { .. } | Var { .. } => n,
        Add(a, b) => Add(f(a), f(b)),
        Sub(a, b) => Sub(f(a), f(b)),
        Mul(a, b) => Mul(f(a), f(b)),
        UDiv(a, b) => UDiv(f(a), f(b)),
        SDiv(a, b) => SDiv(f(a), f(b)),
        URem(a, b) => URem(f(a), f(b)),
        SRem(a, b) => SRem(f(a), f(b)),
        And(a, b) => And(f(a), f(b)),
        Or(a, b) => Or(f(a), f(b)),
        Xor(a, b) => Xor(f(a), f(b)),
        Not(a) => Not(f(a)),
        Shl(a, b) => Shl(f(a), f(b)),
        LShr(a, b) => LShr(f(a), f(b)),
        AShr(a, b) => AShr(f(a), f(b)),
        Popcnt(a) => Popcnt(f(a)),
        Clz(a) => Clz(f(a)),
        Ctz(a) => Ctz(f(a)),
        Bswap(a) => Bswap(f(a)),
        BitRev(a) => BitRev(f(a)),
        Extract { src, lo, width } => Extract { src: f(src), lo, width },
        Concat(a, b) => Concat(f(a), f(b)),
        ZExt { src, width } => ZExt { src: f(src), width },
        SExt { src, width } => SExt { src: f(src), width },
        Eq(a, b) => Eq(f(a), f(b)),
        ULt(a, b) => ULt(f(a), f(b)),
        SLt(a, b) => SLt(f(a), f(b)),
        Ite { cond, then_v, else_v } => Ite { cond: f(cond), then_v: f(then_v), else_v: f(else_v) },
        FpAtom { kind, width, mut args, arity } => {
            for a in &mut args[..arity as usize] {
                *a = f(*a);
            }
            FpAtom { kind, width, args, arity }
        }
        Load { mem, region, offset, bytes } => Load { mem, region, offset: f(offset), bytes },
    }
}

/// A new region of `dst` whose bytes are `base..base + cap`, unless one of those variables has
/// another width already
fn free_region(dst: &Dag, base: u16, cap: u16) -> Result<(), &'static str> {
    if base as u32 + cap as u32 > 1 << 16 {
        return Err("a region's bytes run past the variables");
    }
    if (0..cap).any(|k| dst.var_width(base + k).is_some_and(|w| w != 8)) {
        return Err("a region's bytes collide with other variables");
    }
    Ok(())
}

impl<'s> Import<'s> {
    fn new(src: &'s Dag, shift: u16) -> Import<'s> {
        Import { src, shift, vars: HashMap::new(), regions: HashMap::new(), memo: HashMap::new(), mems: HashMap::new() }
    }

    fn all(&mut self, dst: &mut Dag, ids: &[BvId]) -> Result<Vec<BvId>, &'static str> {
        for x in self.src.cone(ids) {
            if self.memo.contains_key(&x) {
                continue;
            }
            let y = self.node(dst, x)?;
            self.memo.insert(x, y);
        }
        Ok(ids.iter().map(|i| self.memo[i]).collect())
    }

    fn one(&mut self, dst: &mut Dag, id: BvId) -> Result<BvId, &'static str> {
        Ok(self.all(dst, &[id])?[0])
    }

    fn region(&mut self, dst: &mut Dag, r: u16) -> Result<u16, &'static str> {
        let sr = self.src.region(r);
        if let Some(&d) = self.regions.get(&sr.base_var) {
            return Ok(d);
        }
        let base = sr.base_var.checked_add(self.shift).ok_or("a region's bytes run past the variables")?;
        free_region(dst, base, sr.cap)?;
        let d = dst.add_region(base, sr.cap);
        self.regions.insert(sr.base_var, d);
        Ok(d)
    }

    fn mem(&mut self, dst: &mut Dag, m: MemId) -> Result<MemId, &'static str> {
        if let Some(&x) = self.mems.get(&m) {
            return Ok(x);
        }
        let out = match self.src.mem(m) {
            MemNode::Init => MemId::INIT,
            MemNode::Store { mem, region, offset, val } => {
                let prev = self.mem(dst, mem)?;
                let r = self.region(dst, region)?;
                let (off, v) = (self.memo[&offset], self.memo[&val]);
                dst.mk_store(prev, SymPtr { region: r, off }, v)
            }
        };
        self.mems.insert(m, out);
        Ok(out)
    }

    fn node(&mut self, dst: &mut Dag, x: BvId) -> Result<BvId, &'static str> {
        match self.src.node(x) {
            BvNode::Var { id, width } => {
                if let Some(&t) = self.vars.get(&id) {
                    if dst.width(t) != width {
                        return Err("an imported input changes width");
                    }
                    return Ok(t);
                }
                let v = id.checked_add(self.shift).ok_or("an imported variable runs past the variables")?;
                if dst.var_width(v).is_some_and(|w| w != width) {
                    return Err("an imported variable collides with another");
                }
                Ok(dst.mk_var(v, width))
            }
            BvNode::Load { mem, region, offset, bytes } => {
                let off = self.memo[&offset];
                let m = self.mem(dst, mem)?;
                let r = self.region(dst, region)?;
                Ok(dst.mk_load(m, SymPtr { region: r, off }, bytes))
            }
            n => {
                let memo = &self.memo;
                Ok(dst.mk(map_node(n, |c| memo[&c])))
            }
        }
    }
}

// ---- running the candidate

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Ret,
    /// Reached an offset the run stops at
    At(usize),
}

struct Path {
    cond: BvId,
    st: SymState,
    end: End,
    /// The code offset of each `st.mem_safety` obligation's instruction
    at: Vec<usize>,
}

const STEP_CAP: usize = 4096;
const MAX_PATHS: usize = 64;

/// Runs `code` from `pc` until every path returns or takes a transfer `stop` picks (from an
/// instruction's offset to the next one's; the start itself does not stop)
fn run(dag: &mut Dag, step: StepFn, st: SymState, code: &[u8], pc: usize, stop: &dyn Fn(usize, usize) -> bool) -> Result<Vec<Path>, LiftErr> {
    let yes = dag.mk_bool(true);
    let at = vec![usize::MAX; st.mem_safety.len()];
    let mut work = vec![(pc, yes, st, at)];
    let mut done = Vec::new();
    let mut steps = 0usize;
    while let Some((mut pc, mut cond, mut st, mut at)) = work.pop() {
        loop {
            if pc >= code.len() {
                return Err(LiftErr::Truncated { offset: pc });
            }
            steps += 1;
            if steps > STEP_CAP {
                return Err(LiftErr::unsupported(pc, format!("more than {} steps", STEP_CAP)));
            }
            let out = step(dag, &mut st, code, pc)?;
            at.resize(st.mem_safety.len(), pc);
            let next = match out {
                StepOutcome::Next(n) | StepOutcome::Jump(n) => n,
                StepOutcome::Ret => {
                    done.push(Path { cond, st, end: End::Ret, at });
                    break;
                }
                StepOutcome::Branch { cond: c, taken, fallthrough } => match dag.as_const(c) {
                    Some(v) => {
                        if v != 0 {
                            taken
                        } else {
                            fallthrough
                        }
                    }
                    None => {
                        let nc = dag.mk_not(c);
                        let (ct, cf) = (dag.mk_and(cond, c), dag.mk_and(cond, nc));
                        if dag.as_const(ct) != Some(0) {
                            if done.len() + work.len() + 2 > MAX_PATHS {
                                return Err(LiftErr::unsupported(pc, format!("more than {} paths", MAX_PATHS)));
                            }
                            if stop(pc, taken) {
                                done.push(Path { cond: ct, st: st.clone(), end: End::At(taken), at: at.clone() });
                            } else {
                                work.push((taken, ct, st.clone(), at.clone()));
                            }
                        }
                        if dag.as_const(cf) == Some(0) {
                            break;
                        }
                        cond = cf;
                        fallthrough
                    }
                },
            };
            if stop(pc, next) {
                done.push(Path { cond, st, end: End::At(next), at });
                break;
            }
            pc = next;
        }
    }
    Ok(done)
}

/// The first loop on the walk from the entry that follows every undecided branch's fall-through:
/// the target and the offset of the first backward jump, or backward branch whose condition is
/// not constant
fn find_loop(dag: &mut Dag, step: StepFn, mut st: SymState, code: &[u8]) -> Option<(usize, usize)> {
    let mut pc = 0;
    for _ in 0..STEP_CAP {
        if pc >= code.len() {
            return None;
        }
        pc = match step(dag, &mut st, code, pc).ok()? {
            StepOutcome::Next(n) => n,
            StepOutcome::Jump(n) if n <= pc => return Some((n, pc)),
            StepOutcome::Jump(n) => n,
            StepOutcome::Branch { cond, taken, fallthrough } => match dag.as_const(cond) {
                Some(v) if v != 0 => taken,
                Some(_) => fallthrough,
                None if taken <= pc => return Some((taken, pc)),
                None => fallthrough,
            },
            StepOutcome::Ret => return None,
        };
    }
    None
}

// ---- one world: the contract's inputs on both sides

/// The entry state with each parameter where the convention passes it, tied to the inputs of
/// `lifted` (through `imp`): a slice of `n` elements (one value in two spellings, see [`spell`]: the
/// candidate's and the RIR's) in a region of `cap` bytes whose length the native side reads as
/// `native_len`; returns the state and the parameters' preconditions
fn enter(s: &Shape, f: &Func, dag: &mut Dag, lifted: &Lifted, imp: &mut Import, n: Option<(BvId, BvId)>, cap: u32, native_len: Option<BvId>) -> Result<(SymState, Vec<BvId>), &'static str> {
    let mut st = s.arch.entry(dag);
    let mut pre = Vec::new();
    for (k, p) in s.abi.params.iter().enumerate() {
        let reg = f.params[k];
        match (p.class, s.locs[k]) {
            (NativeClass::Int { bits, signed }, Loc::Gpr(g)) => {
                let Val::Bits(x) = st.gpr[g] else { return Err("an argument register holds a pointer") };
                // passed extended: the bits above it are its own, on both sides
                let low = dag.mk_extract(x, 0, bits as u16);
                let x = if signed { dag.mk_sext(low, 64) } else { dag.mk_zext(low, 64) };
                st.gpr[g] = Val::Bits(x);
                imp.vars.insert(lifted.var(reg.vreg)?, x);
                if let Some((lo, hi)) = p.range {
                    let (l, h) = (dag.mk_const(64, lo as u64 as u128), dag.mk_const(64, hi as u64 as u128));
                    let (a, b) = if signed { (dag.mk_sle(l, x), dag.mk_sle(x, h)) } else { (dag.mk_ule(l, x), dag.mk_ule(x, h)) };
                    pre.push(a);
                    pre.push(b);
                }
            }
            (NativeClass::Len { .. }, Loc::Gpr(g)) => {
                let (native, n) = n.ok_or("a slice length without a slice")?;
                st.gpr[g] = Val::Bits(native);
                imp.vars.insert(lifted.var(reg.vreg)?, n);
            }
            (NativeClass::Buf { elem_size, mutable }, Loc::Gpr(g)) => {
                let (_, n) = n.ok_or("a slice without a length")?;
                let BufVars { base_var: base, len_var, .. } = lifted.buf(k)?;
                let es = dag.mk_const(64, elem_size as u128);
                let exact = dag.mk_mul(n, es);
                imp.vars.insert(len_var, exact);
                let native = base.checked_add(imp.shift).ok_or("a region's bytes run past the variables")?;
                free_region(dag, native, cap as u16)?;
                let r = st.add_region(dag, native, cap as u16, native_len.unwrap_or(exact), mutable, elem_size as u32);
                imp.regions.insert(base, r);
                st.gpr[g] = SymState::region_ptr(dag, r);
            }
            (NativeClass::F32 | NativeClass::F64, Loc::Vec(v)) => {
                let w = if p.class == NativeClass::F32 { 32 } else { 64 };
                let x = dag.mk_extract(st.vec[v], 0, w);
                imp.vars.insert(lifted.var(reg.vreg)?, x);
            }
            _ => return Err("a parameter in the wrong register file"),
        }
    }
    Ok((st, pre))
}

/// The result as the contract compares it: the low bits of the result register
fn native_ret(s: &Shape, dag: &mut Dag, st: &SymState) -> Option<BvId> {
    match s.abi.ret? {
        NativeClass::Int { bits, .. } => match st.gpr[s.t.ret] {
            Val::Bits(x) => Some(dag.mk_extract(x, 0, bits as u16)),
            Val::Ptr(_) => None,
        },
        NativeClass::F32 => Some(dag.mk_extract(st.vec[0], 0, 32)),
        _ => Some(dag.mk_extract(st.vec[0], 0, 64)),
    }
}

fn rir_ret(s: &Shape, dag: &mut Dag, x: BvId) -> BvId {
    match s.abi.ret {
        Some(NativeClass::Int { bits, .. }) => dag.mk_extract(x, 0, bits as u16),
        _ => x,
    }
}

/// The callee-saved registers as they were on entry (1 bit)
fn saved_kept(s: &Shape, dag: &mut Dag, st: &SymState) -> BvId {
    let mut ok = dag.mk_bool(true);
    for &r in s.t.saved {
        let e = match st.gpr[r] {
            Val::Bits(x) => {
                let v = dag.mk_var(VAR_GPR + r as u16, 64);
                dag.mk_eq(x, v)
            }
            Val::Ptr(_) => dag.mk_bool(false),
        };
        ok = dag.mk_and(ok, e);
    }
    for &r in s.t.saved_vec {
        let v = dag.mk_var(VAR_VEC + r as u16, 128);
        let (a, b) = (dag.mk_extract(st.vec[r], 0, 64), dag.mk_extract(v, 0, 64));
        let e = dag.mk_eq(a, b);
        ok = dag.mk_and(ok, e);
    }
    ok
}

/// A failed access obligation in words: how far it reaches and where
fn oob_words(dag: &Dag, id: BvId, pc: usize, env: &HashMap<u16, u128>) -> String {
    let at = if pc == usize::MAX { "before the loop".to_string() } else { format!("at code offset {:#x}", pc) };
    if let BvNode::Not(x) = dag.node(id) {
        if let BvNode::ULt(len, end) = dag.node(x) {
            let (l, e) = (eval0(dag, len, env), eval0(dag, end, env));
            if e > l {
                return format!("an access {} ends at byte {} of a {}-byte region: {} byte(s) past its end", at, e, l, e - l);
            }
            return format!("an access {} starts before its region (end offset {:#x}, region length {})", at, e, l);
        }
    }
    if let BvNode::Eq(..) = dag.node(id) {
        return format!("a misaligned access {}", at);
    }
    format!("an access {} leaves its region", at)
}

// ---- the flat check: no loop, or a slice of a known length

enum Flat {
    Holds,
    Fails(SymbolicCe),
    Unknown(&'static str),
}

/// The candidate against the baseline on every input: with a slice, of exactly `n` elements
/// (the baseline's loops unrolled up to `n + 3` arrivals at their headers)
fn check_flat(s: &Shape, f: &Func, code: &[u8], n: Option<u64>, clock: &Clock) -> Flat {
    match flat(s, f, code, n, clock) {
        Ok(x) => x,
        Err(why) => {
            note(|| format!("bounded tier at n = {:?}: {}", n, why));
            Flat::Unknown(why)
        }
    }
}

fn flat(s: &Shape, f: &Func, code: &[u8], n: Option<u64>, clock: &Clock) -> Result<Flat, &'static str> {
    clock.left()?;
    let headers: Vec<u32> = back_edges(f).iter().map(|e| e.1).collect();
    let mut prologue = Vec::new();
    let mut roots = Vec::new();
    let mut at_ret = Vec::new();
    let mut noalias = Vec::new();
    let mut words = Vec::new();
    let mut g0 = f.clone();
    if let (Some(b), Some(n)) = (s.buf, n) {
        let p = f.params[b.param].vreg;
        let saved = g0.vreg(Cls::I);
        prologue.push(Inst::Mov(saved, p));
        prologue.push(Inst::Iconst(f.params[b.len].vreg, n as i64));
        roots.push(p);
        roots.push(saved);
        if b.mutable {
            noalias.push(p);
            let bytes = n * b.esize as u64;
            let mut off = 0u64;
            while off < bytes {
                let w = if bytes - off >= 8 { 8 } else { 1 };
                at_ret.push(Obs::Load(saved, off as i32, w));
                words.push((off, w));
                off += w as u64;
            }
        }
    } else if !headers.is_empty() {
        return Err("a loop over no slice");
    }
    let budget = n.map_or(0, |n| n as u32 + 3);
    let spec = Spec { start: None, headers: &headers, stop_at: None, budget, only_stop: false, params: f.param_vregs().collect(), prologue, roots, at_stop: Vec::new(), at_ret, noalias };
    let g = carve(&g0, &spec)?;
    let cap = match (s.buf, n) {
        (Some(b), Some(n)) => (n * b.esize as u64).max(16) as u32,
        _ => 16,
    };
    let lifted = lift_carve(&g, cap)?;
    let mut dag = Dag::new();
    let mut imp = Import::new(&lifted.dag, RIR_SHIFT);
    let n_term = n.map(|n| dag.mk_const(64, n as u128));
    let (st, mut pre) = enter(s, f, &mut dag, &lifted, &mut imp, n_term.map(|c| (c, c)), cap, None)?;
    let outs = imp.all(&mut dag, &lifted.outs)?;
    pre.extend(imp.all(&mut dag, &lifted.pre)?);
    let entry = st.clone();
    let paths = match run(&mut dag, s.t.step, st, code, 0, &|_, _| false) {
        Ok(p) => p,
        Err(e) => {
            note(|| format!("candidate lift: {:?}", e));
            return Err(match e {
                LiftErr::MemoryFault(_) => "the candidate faults (a store into read-only memory, the stack or return address clobbered)",
                _ => "the candidate's code is not modelled",
            });
        }
    };
    // the baseline must finish inside the carve
    let marker = outs[0];
    let zero = dag.mk_const(64, MARK_RET);
    let finished = dag.mk_eq(marker, zero);
    if dag.as_const(finished) != Some(1) {
        match decide(&mut dag, &pre, &[finished], clock) {
            Verdict::Holds => {}
            _ => return Err("the baseline's loop runs past the bound"),
        }
    }
    // goals: safety and the callee-saved registers per path, then the outputs
    let mut goals = Vec::new();
    let mut safety: Vec<(BvId, usize, BvId)> = Vec::new();
    let mut saved = Vec::new();
    for p in &paths {
        let ok = all(&mut dag, &p.st.mem_safety);
        goals.push(implies(&mut dag, p.cond, ok));
        for (&o, &pc) in p.st.mem_safety.iter().zip(&p.at) {
            safety.push((p.cond, pc, o));
        }
        let kept = saved_kept(s, &mut dag, &p.st);
        saved.push((p.cond, kept));
        goals.push(implies(&mut dag, p.cond, kept));
    }
    let mut cmp: Vec<(String, BvId, BvId)> = Vec::new();
    if s.abi.ret.is_some() {
        let mut vals = Vec::new();
        for p in &paths {
            vals.push((p.cond, native_ret(s, &mut dag, &p.st).ok_or("the candidate returns a pointer")?));
        }
        let Some((last, rest)) = vals.split_last() else { return Err("the candidate never returns") };
        let mut acc = last.1;
        for &(c, v) in rest.iter().rev() {
            acc = dag.mk_ite(c, v, acc);
        }
        let want = rir_ret(s, &mut dag, outs[1]);
        cmp.push(("the result".to_string(), want, acc));
    }
    if let Some(b) = s.buf {
        let first = 1 + f.rets().len();
        for (k, &(off, w)) in words.iter().enumerate() {
            let want = dag.mk_extract(outs[first + k], 0, 8 * w as u16);
            let mut acc: Option<BvId> = None;
            for p in paths.iter().rev() {
                let Val::Ptr(base) = entry.gpr[match s.locs[b.param] {
                    Loc::Gpr(g) => g,
                    Loc::Vec(_) => return Err("a slice in a vector register"),
                }] else {
                    return Err("a slice pointer is no pointer");
                };
                let o = dag.mk_const(64, off as u128);
                let v = dag.mk_load(p.st.mem, SymPtr { region: base.region, off: o }, w);
                acc = Some(match acc {
                    None => v,
                    Some(a) => dag.mk_ite(p.cond, v, a),
                });
            }
            let Some(got) = acc else { return Err("the candidate never returns") };
            cmp.push((format!("{}[{}..{}]", s.abi.params[b.param].name, off, off + w as u64), want, got));
        }
    }
    for &(_, a, b) in &cmp {
        goals.push(dag.mk_eq(a, b));
    }
    match decide(&mut dag, &pre, &goals, clock) {
        Verdict::Holds => Ok(Flat::Holds),
        Verdict::Unknown(why) => Err(why),
        Verdict::Fails(env) => {
            let holds = |x: BvId| eval0(&dag, x, &env) == 1;
            let oob_detail = safety.iter().find(|&&(c, _, o)| holds(c) && !holds(o)).map(|&(_, pc, o)| oob_words(&dag, o, pc, &env));
            let lost = saved.iter().any(|&(c, k)| holds(c) && !holds(k));
            let diff = cmp.iter().find(|&&(_, a, b)| eval0(&dag, a, &env) != eval0(&dag, b, &env));
            let (expected_hex, actual_hex) = match diff.or(cmp.first()) {
                Some((what, a, b)) if diff.is_some() || !lost => (format!("{} = {:#x}", what, eval0(&dag, *a, &env)), format!("{} = {:#x}", what, eval0(&dag, *b, &env))),
                _ if lost => ("the callee-saved registers as on entry".to_string(), "a callee-saved register changed".to_string()),
                _ => ("-".to_string(), "-".to_string()),
            };
            let input_desc = describe_inputs(s, &dag, &entry, n, &env);
            Ok(Flat::Fails(SymbolicCe { input_desc, expected_hex, actual_hex, oob_detail }))
        }
    }
}

/// The inputs of a counterexample: `n` first, then each parameter
fn describe_inputs(s: &Shape, dag: &Dag, entry: &SymState, n: Option<u64>, env: &HashMap<u16, u128>) -> String {
    let mut parts = Vec::new();
    if let Some(n) = n {
        parts.push(format!("n = {}", n));
    }
    for (k, p) in s.abi.params.iter().enumerate() {
        match (p.class, s.locs[k]) {
            (NativeClass::Int { bits, signed }, Loc::Gpr(g)) => {
                let Val::Bits(x) = entry.gpr[g] else { continue };
                let v = eval0(dag, x, env) & mask(bits as u16);
                if signed {
                    parts.push(format!("{} = {}", p.name, super::dag::to_signed(v, bits as u16)));
                } else {
                    parts.push(format!("{} = {}", p.name, v));
                }
            }
            (NativeClass::F32 | NativeClass::F64, Loc::Vec(v)) => {
                let w = if p.class == NativeClass::F32 { 32 } else { 64 };
                let x = eval0(dag, entry.vec[v], env) & mask(w);
                parts.push(format!("{} = {:#x}", p.name, x));
            }
            (NativeClass::Buf { elem_size, .. }, Loc::Gpr(g)) => {
                let (Val::Ptr(ptr), Some(n)) = (entry.gpr[g], n) else { continue };
                let base = dag.region(ptr.region).base_var;
                let es = elem_size as u64;
                let elems: Vec<String> = (0..n.min(64))
                    .map(|i| {
                        let mut v = 0u128;
                        for b in (0..es).rev() {
                            let byte = env.get(&(base + (i * es + b) as u16)).copied().unwrap_or(0);
                            v = v << 8 | byte;
                        }
                        format!("{:#x}", v)
                    })
                    .collect();
                parts.push(format!("{} = [{}]", p.name, elems.join(", ")));
            }
            _ => {}
        }
    }
    parts.join(", ")
}

// ---- stride induction

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Equal at every trip
    Same,
    /// Moves by this much per trip (64-bit two's complement)
    Step(u128),
    /// Anything: a fresh variable at the generic trip
    Havoc,
}

/// The candidate's vector loop
struct CLoop {
    /// Its header, the offset of the jump back to it, and where it leaves the loop
    h: usize,
    b: usize,
    exit: usize,
    gpr: Vec<Kind>,
    vec: Vec<Kind>,
    hi: Vec<Kind>,
    /// Bytes and elements of the slice per trip
    stride: u64,
    s: u64,
}

/// The baseline's loop: its header and the integer registers live into it, the slice pointers
/// among them split into the one its loads go through (`anchor`) and the others; in an indexed
/// loop the carried integer its loads add to the anchor, shifted by the element size's log
#[derive(Clone)]
struct BShape {
    h: u32,
    anchor: VReg,
    index: Option<(VReg, u8)>,
    ptrs: Vec<VReg>,
    ints: Vec<VReg>,
}

/// The baseline's header carves and how each carried register moves per trip (`None`: the
/// accumulator)
struct HeaderCarves {
    body: Lifted,
    suffix: Lifted,
    dparams: Vec<VReg>,
    ptr_step: Vec<u128>,
    int_step: Vec<Option<u128>>,
    /// The window's first byte variable in both lifts
    window_base: u16,
}

/// Variables of the generic trip, past the native entry state's
const V_GPR: u16 = VAR_FREE;
const V_VEC: u16 = VAR_FREE + 32;
const V_HI: u16 = VAR_FREE + 64;
const V_FLAG: u16 = VAR_FREE + 96;
const V_N: u16 = VAR_FREE + 104;
const V_Q: u16 = VAR_FREE + 106;
const V_U: u16 = VAR_FREE + 107;
const V_R: u16 = VAR_FREE + 108;
/// Bytes of the slice a world models before the loop
const BUF_CAP: u32 = 256;

/// A register as an integer or an address into the slice
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Prov {
    None,
    Int,
    Slice,
    Mixed,
}

fn join(a: Prov, b: Prov) -> Prov {
    match (a, b) {
        (Prov::None, x) | (x, Prov::None) => x,
        (x, y) if x == y => x,
        _ => Prov::Mixed,
    }
}

/// Every register of `f` as an integer or a slice address, flow-insensitively (one that is both
/// is `Mixed`)
fn provenance(f: &Func, slice: VReg) -> Vec<Prov> {
    let mut p = vec![Prov::None; f.vregs.len()];
    for &v in &f.params {
        if let Some(x) = p.get_mut(v.vreg.0 as usize) {
            *x = if v.vreg == slice { Prov::Slice } else { Prov::Int };
        }
    }
    let get = |p: &[Prov], v: VReg| p.get(v.0 as usize).copied().unwrap_or(Prov::Mixed);
    let wide = |bits: u8| bits == 0 || bits >= 64;
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
                let made = match *i {
                    Inst::Mov(d, s) => Some((d, get(&p, s))),
                    Inst::IBin(op @ (IOp::Add | IOp::Sub), it, d, a, b) if wide(it.bits) => {
                        let r = match (op, get(&p, a), get(&p, b)) {
                            (_, Prov::None, _) | (_, _, Prov::None) => Prov::None,
                            (_, Prov::Slice, Prov::Int) | (IOp::Add, Prov::Int, Prov::Slice) => Prov::Slice,
                            (IOp::Sub, Prov::Slice, Prov::Slice) | (_, Prov::Int, Prov::Int) => Prov::Int,
                            _ => Prov::Mixed,
                        };
                        Some((d, r))
                    }
                    Inst::IBinI(IOp::Add | IOp::Sub, it, d, a, _) if wide(it.bits) => Some((d, get(&p, a))),
                    _ => None,
                };
                let mut set = |d: VReg, x: Prov| {
                    if let Some(c) = p.get_mut(d.0 as usize) {
                        let y = join(*c, x);
                        if y != *c {
                            *c = y;
                            grew = true;
                        }
                    }
                };
                match made {
                    Some((d, x)) => set(d, x),
                    None => i.for_defs(&f.ops, |d| set(d, Prov::Int)),
                }
            }
        }
        if !grew {
            return p;
        }
    }
}

/// Registers a memory access of `f` takes its address from
fn access_bases(f: &Func) -> Vec<VReg> {
    let mut out = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            match *i {
                Inst::Load(_, _, b, _) | Inst::Store(_, b, _, _) | Inst::LoadX(_, _, b, ..) | Inst::StoreX(_, b, ..) | Inst::VLoad(_, b, _) | Inst::VStore(b, ..) | Inst::VLoadX(_, b, ..) | Inst::VStoreX(b, ..) => out.push(b),
                _ => {}
            }
        }
    }
    out
}

fn baseline_shape(f: &Func, buf: BufParam) -> Result<BShape, &'static str> {
    let be = back_edges(f);
    let &[(_, h)] = be.as_slice() else { return Err("the baseline has no loop, or more than one back edge") };
    let live = liveness(f);
    let Some(ins) = live.live_in.get(h as usize) else { return Err("the baseline's loop header has no liveness") };
    let prov = provenance(f, f.params[buf.param].vreg);
    let bases = access_bases(f);
    let (mut ptrs, mut ints) = (Vec::new(), Vec::new());
    for &v in ins {
        if f.vregs.get(v.0 as usize) .map(|i| i.cls()) != Some(Cls::I) {
            return Err("the baseline's loop carries a value other than an integer");
        }
        match prov.get(v.0 as usize) {
            Some(Prov::Slice) => ptrs.push(v),
            Some(Prov::Int) => ints.push(v),
            _ => return Err("the baseline's loop carries a register that is neither an integer nor a slice address"),
        }
    }
    let anchors: Vec<VReg> = ptrs.iter().copied().filter(|p| bases.contains(p)).collect();
    let anchor = match (anchors.as_slice(), ptrs.as_slice()) {
        (&[a], _) => a,
        // an indexed loop: its loads go through sums of its one pointer and an index
        (&[], &[p]) => p,
        _ => return Err("the baseline's loop does not load through exactly one carried pointer"),
    };
    ptrs.retain(|&p| p != anchor);
    let mut sh = BShape { h, anchor, index: None, ptrs, ints };
    sh.index = find_index(f, &sh, buf.esize)?;
    Ok(sh)
}

/// How the baseline's loop walks the slice: through its anchor alone (None), or through the
/// anchor plus a carried index scaled by the element size; the one with which an iteration from
/// a window's start lifts (an access anywhere else refuses) and moves one element
fn find_index(f: &Func, sh: &BShape, esize: u8) -> Result<Option<(VReg, u8)>, &'static str> {
    let shift = esize.trailing_zeros() as u8;
    let first = 1 + f.rets().len();
    for index in std::iter::once(None).chain(sh.ints.iter().map(|&i| Some((i, shift)))) {
        let probe = BShape { index, ..sh.clone() };
        let Ok(one) = header_fn(f, &probe).lift(&probe, Some(2), 2, true, BUF_CAP) else { continue };
        if one.dag.as_const(one.outs[first]) == Some(esize as u128) {
            return Ok(index);
        }
    }
    Err("the baseline's loop walks the slice other than by its pointer or an index")
}

/// What a carve from the baseline's header observes at its stop: the anchor's offset from `base`
/// (with the index's elements added in an indexed loop) and each other pointer's, then each
/// carried integer
fn header_obs(sh: &BShape, base: VReg) -> Vec<Obs> {
    let mut o = vec![match sh.index {
        None => Obs::Diff(sh.anchor, base),
        Some((i, shift)) => Obs::At(sh.anchor, i, shift, base),
    }];
    o.extend(sh.ptrs.iter().map(|&p| Obs::Diff(p, base)));
    o.extend(sh.ints.iter().map(|&v| Obs::Reg(v)));
    o
}

/// The baseline from its entry to the first arrival at its loop header
fn lift_prefix(f: &Func, buf: BufParam, sh: &BShape) -> Result<Lifted, &'static str> {
    let mut g = f.clone();
    let saved = g.vreg(Cls::I);
    let headers = [sh.h];
    let spec = Spec {
        start: None,
        headers: &headers,
        stop_at: Some(1),
        budget: 1,
        only_stop: false,
        params: f.param_vregs().collect(),
        prologue: vec![Inst::Mov(saved, f.params[buf.param].vreg)],
        roots: vec![f.params[buf.param].vreg, saved],
        at_stop: header_obs(sh, saved),
        at_ret: Vec::new(),
        noalias: Vec::new(),
    };
    lift_carve(&carve(&g, &spec)?, BUF_CAP)
}

/// The baseline from a generic arrival at its header, as a function: the anchor at the start of
/// a window parameter (an indexed loop's index elements before it), each other pointer at an
/// offset parameter from the window, the carried integers parameters themselves
struct HeaderFn {
    g: Func,
    window: VReg,
    params: Vec<VReg>,
    prologue: Vec<Inst>,
    dparams: Vec<VReg>,
}

fn header_fn(f: &Func, sh: &BShape) -> HeaderFn {
    let mut g = f.clone();
    let window = g.vreg(Cls::I);
    let mut prologue = match sh.index {
        None => vec![Inst::Mov(sh.anchor, window)],
        Some((i, shift)) => {
            let t = g.vreg(Cls::I);
            vec![Inst::IBinI(IOp::Shl, I64, t, i, shift as i64), Inst::IBin(IOp::Sub, I64, sh.anchor, window, t)]
        }
    };
    let mut dparams = Vec::new();
    for &p in &sh.ptrs {
        let (d, t) = (g.vreg(Cls::I), g.vreg(Cls::I));
        // through an integer-only copy, so the lift keeps the offset an integer
        prologue.push(Inst::IBinI(IOp::Or, I64, t, d, 0));
        prologue.push(Inst::IBin(IOp::Add, I64, p, window, t));
        dparams.push(d);
    }
    let mut params = vec![window];
    params.extend(&sh.ints);
    params.extend(&dparams);
    HeaderFn { g, window, params, prologue, dparams }
}

impl HeaderFn {
    /// Its carve to arrival `stop_at` (only that stop's outputs when `only_stop`) or a return,
    /// within `budget` arrivals, over a window of `cap` bytes
    fn lift(&self, sh: &BShape, stop_at: Option<u32>, budget: u32, only_stop: bool, cap: u32) -> Result<Lifted, &'static str> {
        let headers = [sh.h];
        let spec = Spec {
            start: Some(sh.h),
            headers: &headers,
            stop_at,
            budget,
            only_stop,
            params: self.params.clone(),
            prologue: self.prologue.clone(),
            roots: vec![self.window],
            at_stop: header_obs(sh, self.window),
            at_ret: Vec::new(),
            noalias: Vec::new(),
        };
        lift_carve(&carve(&self.g, &spec)?, cap)
    }
}

/// The baseline's header carves: `s` iterations (the body), to the return (the suffix), and the
/// body with only its stop (whose outputs give each register's step)
fn lift_header(f: &Func, sh: &BShape, cl: &CLoop) -> Result<HeaderCarves, &'static str> {
    let hf = header_fn(f, sh);
    let m = cl.s as u32;
    let cap = (2 * cl.stride) as u32;
    let body = hf.lift(sh, Some(m + 1), m + 1, false, cap)?;
    // (the last trip and the tail are at most 2m - 1 iterations: 2m arrivals, every load inside
    // the window's 2m elements)
    let suffix = hf.lift(sh, None, 2 * m, false, cap)?;
    let mut steps = hf.lift(sh, Some(m + 1), m + 1, true, cap)?;
    let window_base = body.buf(0)?.base_var;
    if suffix.buf(0)?.base_var != window_base || steps.buf(0)?.base_var != window_base {
        return Err("the baseline's header carves lay out their window differently");
    }
    let first = 1 + f.rets().len();
    let dparams = hf.dparams;
    let ptr_vars = dparams.iter().map(|&p| steps.var(p)).collect::<Result<Vec<u16>, _>>()?;
    let int_vars = sh.ints.iter().map(|&r| steps.var(r)).collect::<Result<Vec<u16>, _>>()?;
    let d = &mut steps.dag;
    let delta = |d: &mut Dag, out: BvId, input: u16| -> Option<u128> {
        let v = d.mk_var(input, 64);
        let x = d.mk_sub(out, v);
        d.as_const(x)
    };
    if d.as_const(steps.outs[first]) != Some(cl.stride as u128) {
        note(|| format!("baseline anchor step {:?}, candidate stride {}", d.as_const(steps.outs[first]), cl.stride));
        return Err("the baseline's loop does not move its pointer one vector stride per trip");
    }
    let mut ptr_step = Vec::new();
    for (k, &v) in ptr_vars.iter().enumerate() {
        ptr_step.push(delta(d, steps.outs[first + 1 + k], v).ok_or("a pointer moves by a variable amount in the baseline's loop")?);
    }
    let mut int_step = Vec::new();
    for (k, &v) in int_vars.iter().enumerate() {
        int_step.push(delta(d, steps.outs[first + 1 + sh.ptrs.len() + k], v));
    }
    if int_step.iter().filter(|x| x.is_none()).count() != 1 {
        return Err("the baseline's loop carries other than exactly one accumulator");
    }
    Ok(HeaderCarves { body, suffix, dparams, ptr_step, int_step, window_base })
}

/// The slice's length as a world's native side models it: its bytes, at most `cap`
fn native_len(dag: &mut Dag, n: BvId, esize: u8, cap: u32) -> BvId {
    let es = dag.mk_const(64, esize as u128);
    let bytes = dag.mk_mul(n, es);
    let c = dag.mk_const(64, cap as u128);
    let lt = dag.mk_ult(bytes, c);
    dag.mk_ite(lt, bytes, c)
}

/// `n = s·x + r` (`r` below `2^width(r)`) spelled for each side: a sum for the RIR (its byte
/// counts and offsets cancel against trip counts there) and, when `s` is `2^width(r)`, the bits
/// `x ++ r` for the candidate (its shifts and masks of `n` fold there). The two are one 64-bit
/// value for every `x` and `r`: `(x·2^w + r) mod 2^64` is `x`'s low `64 - w` bits over `r`.
fn spell(dag: &mut Dag, x: BvId, r: BvId, s: u64) -> (BvId, BvId) {
    let rb = dag.width(r);
    let rz = dag.mk_zext(r, 64);
    let sc = dag.mk_const(64, s as u128);
    let sx = dag.mk_mul(x, sc);
    let lin = dag.mk_add(sx, rz);
    if !s.is_power_of_two() || s.trailing_zeros() != rb as u32 {
        return (lin, lin);
    }
    let hi = dag.mk_extract(x, 0, 64 - rb);
    (dag.mk_concat(hi, r), lin)
}

/// One world of the induction: `n` as given, the candidate run from its entry to its loop
/// header, the baseline's prefix imported
struct World {
    dag: Dag,
    n: BvId,
    pre: Vec<BvId>,
    /// The slice's region
    slice: u16,
    /// The candidate at its first arrival at the header, and when it gets there
    c0: SymState,
    c_h: BvId,
    /// The paths that end without reaching the loop: a return, or a jump back into another loop
    rets: Vec<Path>,
    prefix: Vec<BvId>,
}

fn world(s: &Shape, f: &Func, code: &[u8], prefix: &Lifted, h: usize, buf: BufParam, mk_n: impl FnOnce(&mut Dag) -> (BvId, BvId)) -> Result<World, &'static str> {
    let mut dag = Dag::new();
    let (native, n) = mk_n(&mut dag);
    let mut imp = Import::new(&prefix.dag, RIR_SHIFT);
    let len = native_len(&mut dag, n, buf.esize, BUF_CAP);
    let (st, mut pre) = enter(s, f, &mut dag, prefix, &mut imp, Some((native, n)), BUF_CAP, Some(len))?;
    let Loc::Gpr(breg) = s.locs[buf.param] else { return Err("a slice in a vector register") };
    let Val::Ptr(bp) = st.gpr[breg] else { return Err("a slice pointer is no pointer") };
    let nmax = dag.mk_const(64, (i64::MAX as u64 / buf.esize as u64) as u128);
    pre.push(dag.mk_ule(n, nmax));
    let outs = imp.all(&mut dag, &prefix.outs)?;
    pre.extend(imp.all(&mut dag, &prefix.pre)?);
    let paths = match run(&mut dag, s.t.step, st, code, 0, &|from, to| to == h || to <= from) {
        Ok(p) => p,
        Err(e) => {
            note(|| format!("candidate to its loop: {:?}", e));
            return Err("the candidate's code before its loop is not modelled");
        }
    };
    let (at_h, rets): (Vec<Path>, Vec<Path>) = paths.into_iter().partition(|p| p.end == End::At(h));
    let Ok([c0]) = <[Path; 1]>::try_from(at_h) else { return Err("the candidate reaches its loop on other than one path") };
    Ok(World { dag, n, pre, slice: bp.region, c_h: c0.cond, c0: c0.st, rets, prefix: outs })
}

impl World {
    /// The candidate's state at trip `j` (64 bits): each register as its kind says, the slice
    /// from the trip's first element in a new region of `cap` bytes, `len` of them in the slice
    /// (the bytes left, at most `cap`)
    fn generic(&mut self, cl: &CLoop, j: BvId, w_base: u16, cap: u32, len: BvId, buf: BufParam) -> Result<SymState, &'static str> {
        let dag = &mut self.dag;
        let mut g = self.c0.clone();
        g.mem_safety.clear();
        free_region(dag, w_base, cap as u16)?;
        let w = g.add_region(dag, w_base, cap as u16, len, buf.mutable, buf.esize as u32);
        let times = |dag: &mut Dag, k: u128| {
            let c = dag.mk_const(64, k);
            dag.mk_mul(j, c)
        };
        let back = times(dag, cl.stride as u128);
        for r in 0..g.gpr.len() {
            g.gpr[r] = match (cl.gpr[r], self.c0.gpr[r]) {
                (Kind::Havoc, _) => Val::Bits(dag.mk_var(V_GPR + r as u16, 64)),
                (k, Val::Ptr(p)) => {
                    let d = if let Kind::Step(d) = k { d } else { 0 };
                    let moved = times(dag, d);
                    let off = dag.mk_add(p.off, moved);
                    if p.region == self.slice {
                        let off = dag.mk_sub(off, back);
                        Val::Ptr(SymPtr { region: w, off })
                    } else {
                        Val::Ptr(SymPtr { region: p.region, off })
                    }
                }
                (Kind::Step(d), Val::Bits(x)) => {
                    let moved = times(dag, d);
                    Val::Bits(dag.mk_add(x, moved))
                }
                (Kind::Same, v) => v,
            };
        }
        for r in 0..g.vec.len() {
            if cl.vec[r] == Kind::Havoc {
                g.vec[r] = dag.mk_var(V_VEC + r as u16, 128);
            }
        }
        for r in 0..g.vec_hi.len() {
            if cl.hi[r] == Kind::Havoc {
                g.vec_hi[r] = dag.mk_var(V_HI + r as u16, 128);
            }
        }
        for (k, fl) in [&mut g.flags.c, &mut g.flags.z, &mut g.flags.n, &mut g.flags.v, &mut g.flags.p].into_iter().enumerate() {
            if fl.is_some() {
                *fl = Some(dag.mk_var(V_FLAG + k as u16, 1));
            }
        }
        Ok(g)
    }
}

/// The candidate's epilogue map `phi` (a term over the generic trip's havoc'd variables) of
/// state `st`
fn phi_of(dag: &mut Dag, phi_dag: &Dag, phi: BvId, cl: &CLoop, st: &SymState) -> Result<BvId, &'static str> {
    let mut imp = Import::new(phi_dag, 0);
    for (r, k) in cl.gpr.iter().enumerate() {
        if *k == Kind::Havoc {
            let Val::Bits(x) = st.gpr[r] else { return Err("an accumulator register holds a pointer") };
            imp.vars.insert(V_GPR + r as u16, x);
        }
    }
    for (r, k) in cl.vec.iter().enumerate() {
        if *k == Kind::Havoc {
            imp.vars.insert(V_VEC + r as u16, st.vec[r]);
        }
    }
    for (r, k) in cl.hi.iter().enumerate() {
        if *k == Kind::Havoc {
            imp.vars.insert(V_HI + r as u16, st.vec_hi[r]);
        }
    }
    for (k, fl) in [st.flags.c, st.flags.z, st.flags.n, st.flags.v, st.flags.p].into_iter().enumerate() {
        if let Some(x) = fl {
            imp.vars.insert(V_FLAG + k as u16, x);
        }
    }
    imp.one(dag, phi)
}

/// The candidate's loop, found in a world where `n` is free: its header, one trip, how each
/// register moves
fn candidate_loop(s: &Shape, f: &Func, code: &[u8], prefix: &Lifted, buf: BufParam) -> Result<CLoop, &'static str> {
    let mut dag = Dag::new();
    let n = dag.mk_var(V_N, 64);
    let mut imp = Import::new(&prefix.dag, RIR_SHIFT);
    let len = native_len(&mut dag, n, buf.esize, BUF_CAP);
    let (st, _) = enter(s, f, &mut dag, prefix, &mut imp, Some((n, n)), BUF_CAP, Some(len))?;
    let Loc::Gpr(breg) = s.locs[buf.param] else { return Err("a slice in a vector register") };
    let Val::Ptr(bp) = st.gpr[breg] else { return Err("a slice pointer is no pointer") };
    let (h, b) = find_loop(&mut dag, s.t.step, st.clone(), code).ok_or("the candidate has no loop")?;
    let to_h = run(&mut dag, s.t.step, st, code, 0, &|from, to| to == h || to <= from).map_err(|_| "the candidate's code before its loop is not modelled")?;
    let at_h: Vec<&Path> = to_h.iter().filter(|p| p.end == End::At(h)).collect();
    let &[c0] = at_h.as_slice() else { return Err("the candidate reaches its loop on other than one path") };
    let mut g0 = c0.st.clone();
    g0.mem_safety.clear();
    let trip = run(&mut dag, s.t.step, g0, code, h, &|_, to| to == h || to < h || to > b).map_err(|_| "the candidate's loop is not modelled")?;
    let (back, out): (Vec<&Path>, Vec<&Path>) = trip.iter().partition(|p| p.end == End::At(h));
    let (&[c1], &[ex]) = (back.as_slice(), out.as_slice()) else { return Err("the candidate's loop trip forks") };
    let End::At(exit) = ex.end else { return Err("the candidate returns from inside its loop") };
    if c1.st.mem != c0.st.mem {
        return Err("the candidate's loop stores");
    }
    let mut m = c0.st.mem;
    while let MemNode::Store { mem, region, .. } = dag.mem(m) {
        if region != c0.st.stack {
            return Err("the candidate stores into the slice before its loop");
        }
        m = mem;
    }
    let mut gpr = Vec::new();
    let mut stride = None;
    for (&x, &y) in c0.st.gpr.iter().zip(&c1.st.gpr) {
        gpr.push(match (x, y) {
            (Val::Bits(a), Val::Bits(b)) => {
                let d = dag.mk_sub(b, a);
                match dag.as_const(d) {
                    Some(0) => Kind::Same,
                    Some(k) => Kind::Step(k),
                    None => Kind::Havoc,
                }
            }
            (Val::Ptr(p), Val::Ptr(q)) if p.region == q.region => {
                let d = dag.mk_sub(q.off, p.off);
                let Some(k) = dag.as_const(d) else { return Err("a pointer moves by a variable amount in the candidate's loop") };
                if p.region == bp.region && k != 0 {
                    if stride.is_some() {
                        return Err("more than one pointer walks the slice in the candidate's loop");
                    }
                    if dag.as_const(p.off) != Some(0) {
                        return Err("the candidate's loop does not start at the slice's start");
                    }
                    stride = Some(k);
                }
                if k == 0 {
                    Kind::Same
                } else {
                    Kind::Step(k)
                }
            }
            _ => return Err("a register switches between pointer and integer in the candidate's loop"),
        });
    }
    let same = |a: &[BvId], b: &[BvId]| a.iter().zip(b).map(|(x, y)| if x == y { Kind::Same } else { Kind::Havoc }).collect::<Vec<_>>();
    let vec = same(&c0.st.vec, &c1.st.vec);
    let hi = same(&c0.st.vec_hi, &c1.st.vec_hi);
    let stride = stride.ok_or("no pointer walks the slice in the candidate's loop")?;
    if stride >= 128 || stride % buf.esize as u128 != 0 {
        return Err("the candidate's loop stride is not whole elements of at most 127 bytes");
    }
    let stride = stride as u64;
    Ok(CLoop { h, b, exit, gpr, vec, hi, stride, s: stride / buf.esize as u64 })
}

/// A header carve's inputs at trip `j` and its outputs there
struct TripIn {
    g: SymState,
    outs: Vec<BvId>,
    ptr_in: Vec<BvId>,
    int_in: Vec<BvId>,
}

/// Everything about trip `j` (`rem` bytes of the slice left at its start, `len` the window's:
/// `rem` up to the window's size): the candidate's generic state and the header carve `lift`
/// from the matching baseline state, its preconditions added to `pre`
#[allow(clippy::too_many_arguments)]
fn trip(w: &mut World, cl: &CLoop, sh: &BShape, hc: &HeaderCarves, lift: &Lifted, phi_dag: &Dag, phi: BvId, j: BvId, rem: BvId, len: BvId, buf: BufParam, first: usize, pre: &mut Vec<BvId>) -> Result<TripIn, &'static str> {
    let w_base = hc.window_base.checked_add(2 * RIR_SHIFT).ok_or("too many variables")?;
    let g = w.generic(cl, j, w_base, (2 * cl.stride) as u32, len, buf)?;
    let window = (g.regions.len() - 1) as u16;
    let acc = phi_of(&mut w.dag, phi_dag, phi, cl, &g)?;
    let mut imp = Import::new(&lift.dag, 2 * RIR_SHIFT);
    imp.regions.insert(hc.window_base, window);
    imp.vars.insert(lift.buf(0)?.len_var, rem);
    let dag = &mut w.dag;
    let stride = dag.mk_const(64, cl.stride as u128);
    let back = dag.mk_mul(j, stride);
    let mut ptr_in = Vec::new();
    for (k, &d) in hc.dparams.iter().enumerate() {
        let c = dag.mk_const(64, hc.ptr_step[k]);
        let moved = dag.mk_mul(j, c);
        let at = dag.mk_add(w.prefix[first + 1 + k], moved);
        let x = dag.mk_sub(at, back);
        imp.vars.insert(lift.var(d)?, x);
        ptr_in.push(x);
    }
    let mut int_in = Vec::new();
    for (k, &r) in sh.ints.iter().enumerate() {
        let x = match hc.int_step[k] {
            Some(st) => {
                let c = dag.mk_const(64, st);
                let moved = dag.mk_mul(j, c);
                dag.mk_add(w.prefix[first + 1 + sh.ptrs.len() + k], moved)
            }
            None => acc,
        };
        imp.vars.insert(lift.var(r)?, x);
        int_in.push(x);
    }
    let outs = imp.all(dag, &lift.outs)?;
    pre.extend(imp.all(dag, &lift.pre)?);
    Ok(TripIn { g, outs, ptr_in, int_in })
}

fn holds(dag: &mut Dag, pre: &[BvId], goals: &[BvId], what: &'static str, clock: &Clock) -> Result<(), &'static str> {
    match decide(dag, pre, goals, clock) {
        Verdict::Holds => Ok(()),
        Verdict::Fails(env) => {
            note(|| format!("{}: refuted on {:?}", what, env));
            Err(what)
        }
        Verdict::Unknown(why) => {
            note(|| format!("{}: {}", what, why));
            Err(why)
        }
    }
}

/// `c ⇒ x` (1 bit)
fn implies(dag: &mut Dag, c: BvId, x: BvId) -> BvId {
    let nc = dag.mk_not(c);
    dag.mk_or(nc, x)
}

/// Stride induction: every obligation; Ok when all hold. With the bounded tier up to `k`
/// elements, the candidate equals the baseline for every `n`.
fn induction(s: &Shape, f: &Func, code: &[u8], k: u64, clock: &Clock) -> Result<(), &'static str> {
    let buf = s.buf.ok_or("no slice")?;
    if buf.mutable {
        return Err("stride induction over a mutable slice");
    }
    clock.left()?;
    let sh = baseline_shape(f, buf)?;
    let prefix = lift_prefix(f, buf, &sh)?;
    let cl = candidate_loop(s, f, code, &prefix, buf)?;
    if cl.s > k {
        return Err("the candidate's stride is past the bounded tier");
    }
    let hc = lift_header(f, &sh, &cl)?;
    clock.left()?;
    let first = 1 + f.rets().len();
    let acc_k = hc.int_step.iter().position(|x| x.is_none()).ok_or("no accumulator")?;
    let w_base = hc.window_base.checked_add(2 * RIR_SHIFT).ok_or("too many variables")?;
    let cap = (2 * cl.stride) as u32;
    // every trip count of a slice (n·esize ≤ i64::MAX) fits: j < 2^63 / stride ≤ 2^jw, and
    // j·stride < 2^64 never wraps
    let jw = cl.stride.leading_zeros() as u16;
    // n's residue mod S in the bits of a power-of-two S, else in enough bits to hold S - 1
    let rb = (64 - (cl.s - 1).leading_zeros()).max(1) as u16;
    let var = |d: &mut Dag, id: u16| {
        let v = d.mk_var(id, jw);
        d.mk_zext(v, 64)
    };
    // n = S·Q + r for a residue r
    let whole = |d: &mut Dag, r: u64| {
        let q = var(d, V_Q);
        let rc = d.mk_const(rb, r as u128);
        spell(d, q, rc, cl.s)
    };

    // the epilogue map: from the loop's exit with nothing left, to the result
    let (phi_dag, phi) = {
        clock.left()?;
        let mut w = world(s, f, code, &prefix, cl.h, buf, |d| whole(d, 0))?;
        let j = var(&mut w.dag, V_Q);
        let zero = w.dag.mk_const(64, 0);
        let g = w.generic(&cl, j, w_base, cap, zero, buf)?;
        let paths = run(&mut w.dag, s.t.step, g, code, cl.exit, &|from, to| to == cl.h || to <= from).map_err(|_| "the candidate's epilogue is not modelled")?;
        let [p] = paths.as_slice() else { return Err("the candidate's epilogue forks") };
        if p.end != End::Ret {
            return Err("the candidate's epilogue loops");
        }
        let Val::Bits(r) = p.st.gpr[s.t.ret] else { return Err("the candidate returns a pointer") };
        if !w.dag.cone_vars(&[r]).iter().all(|&(v, _)| (V_GPR..V_N).contains(&v)) {
            return Err("the candidate's epilogue reads more than its loop's state");
        }
        (w.dag, r)
    };

    // the entry: the loop only with a full trip ahead, the baseline at its header with its
    // pointer at the slice's start and its accumulator the epilogue map of the candidate's
    {
        clock.left()?;
        let mut w = world(s, f, code, &prefix, cl.h, buf, |d| {
            let q = var(d, V_Q);
            let r = d.mk_var(V_R, rb);
            spell(d, q, r, cl.s)
        })?;
        let mut goals = Vec::new();
        let kk = w.dag.mk_const(64, k as u128);
        let small = w.dag.mk_ule(w.n, kk);
        for p in &w.rets {
            goals.push(implies(&mut w.dag, p.cond, small));
        }
        let mut inner = w.c0.mem_safety.clone();
        let sc = w.dag.mk_const(64, cl.s as u128);
        inner.push(w.dag.mk_ule(sc, w.n));
        let stop = w.dag.mk_const(64, MARK_STOP);
        inner.push(w.dag.mk_eq(w.prefix[0], stop));
        let zero = w.dag.mk_const(64, 0);
        inner.push(w.dag.mk_eq(w.prefix[first], zero));
        let c0 = w.c0.clone();
        let v0 = phi_of(&mut w.dag, &phi_dag, phi, &cl, &c0)?;
        inner.push(w.dag.mk_eq(v0, w.prefix[first + 1 + sh.ptrs.len() + acc_k]));
        let a = all(&mut w.dag, &inner);
        goals.push(implies(&mut w.dag, w.c_h, a));
        let pre = w.pre.clone();
        holds(&mut w.dag, &pre, &goals, "the loop's entry", clock)?;
    }

    // trip j = Q - 2 - u of n = S·Q + r (two strides or more left): back at the header, both
    // sides advanced alike
    {
        clock.left()?;
        let mut w = world(s, f, code, &prefix, cl.h, buf, |d| {
            let q = var(d, V_Q);
            let r = d.mk_var(V_R, rb);
            spell(d, q, r, cl.s)
        })?;
        let (q, u) = (var(&mut w.dag, V_Q), var(&mut w.dag, V_U));
        let two = w.dag.mk_const(64, 2);
        let u2 = w.dag.mk_add(u, two);
        let j = w.dag.mk_sub(q, u2);
        let es = w.dag.mk_const(64, buf.esize as u128);
        let bytes = w.dag.mk_mul(w.n, es);
        let stc = w.dag.mk_const(64, cl.stride as u128);
        let done = w.dag.mk_mul(j, stc);
        // stride·(2 + u) + esize·r: at least the window's two strides, never wrapping
        let rem = w.dag.mk_sub(bytes, done);
        let len = w.dag.mk_const(64, cap as u128);
        let mut pre = w.pre.clone();
        pre.push(w.dag.mk_ule(u2, q));
        pre.push(w.c_h);
        let stop = w.dag.mk_const(64, MARK_STOP);
        pre.push(w.dag.mk_eq(w.prefix[0], stop));
        let t = trip(&mut w, &cl, &sh, &hc, &hc.body, &phi_dag, phi, j, rem, len, buf, first, &mut pre)?;
        let paths = run(&mut w.dag, s.t.step, t.g.clone(), code, cl.h, &|_, to| to == cl.h || to < cl.h || to > cl.b).map_err(|_| "the candidate's loop is not modelled")?;
        let back: Vec<&Path> = paths.iter().filter(|p| p.end == End::At(cl.h)).collect();
        let &[c1] = back.as_slice() else { return Err("the candidate's loop trip forks") };
        if c1.st.mem != t.g.mem {
            return Err("the candidate's loop stores");
        }
        let d = &mut w.dag;
        let mut goals = vec![c1.cond];
        goals.extend(c1.st.mem_safety.iter().copied());
        for r in 0..t.g.gpr.len() {
            let step = match cl.gpr[r] {
                Kind::Havoc => continue,
                Kind::Same => 0,
                Kind::Step(x) => x,
            };
            let dc = d.mk_const(64, step);
            let e = match (t.g.gpr[r], c1.st.gpr[r]) {
                (Val::Bits(a), Val::Bits(b)) => {
                    let want = d.mk_add(a, dc);
                    d.mk_eq(b, want)
                }
                (Val::Ptr(p), Val::Ptr(q)) if p.region == q.region => {
                    let want = d.mk_add(p.off, dc);
                    d.mk_eq(q.off, want)
                }
                _ => return Err("a register changes kind in the candidate's loop"),
            };
            goals.push(e);
        }
        for r in 0..t.g.vec.len() {
            if cl.vec[r] == Kind::Same {
                goals.push(d.mk_eq(t.g.vec[r], c1.st.vec[r]));
            }
        }
        for r in 0..t.g.vec_hi.len() {
            if cl.hi[r] == Kind::Same {
                goals.push(d.mk_eq(t.g.vec_hi[r], c1.st.vec_hi[r]));
            }
        }
        let stop = d.mk_const(64, MARK_STOP);
        goals.push(d.mk_eq(t.outs[0], stop));
        goals.push(d.mk_eq(t.outs[first], stc));
        for (k, &x) in t.ptr_in.iter().enumerate() {
            let c = d.mk_const(64, hc.ptr_step[k]);
            let want = d.mk_add(x, c);
            goals.push(d.mk_eq(t.outs[first + 1 + k], want));
        }
        let acc = phi_of(d, &phi_dag, phi, &cl, &c1.st)?;
        for (k, &x) in t.int_in.iter().enumerate() {
            let want = match hc.int_step[k] {
                Some(st) => {
                    let c = d.mk_const(64, st);
                    d.mk_add(x, c)
                }
                None => acc,
            };
            goals.push(d.mk_eq(t.outs[first + 1 + sh.ptrs.len() + k], want));
        }
        holds(d, &pre, &goals, "the loop's step", clock)?;
    }

    // the last trip and the tail, per residue of n: the same result
    for r in 0..cl.s {
        clock.left()?;
        let mut w = world(s, f, code, &prefix, cl.h, buf, |d| whole(d, r))?;
        let q = var(&mut w.dag, V_Q);
        let one = w.dag.mk_const(64, 1);
        let j = w.dag.mk_sub(q, one);
        let rem = w.dag.mk_const(64, ((cl.s + r) * buf.esize as u64) as u128);
        let mut pre = w.pre.clone();
        pre.push(w.dag.mk_ule(one, q));
        pre.push(w.c_h);
        let stop = w.dag.mk_const(64, MARK_STOP);
        pre.push(w.dag.mk_eq(w.prefix[0], stop));
        let t = trip(&mut w, &cl, &sh, &hc, &hc.suffix, &phi_dag, phi, j, rem, rem, buf, first, &mut pre)?;
        let paths = run(&mut w.dag, s.t.step, t.g, code, cl.h, &|_, to| to == cl.h).map_err(|_| "the candidate's last trip is not modelled")?;
        let d = &mut w.dag;
        let ret = d.mk_const(64, MARK_RET);
        let mut goals = vec![d.mk_eq(t.outs[0], ret)];
        let mut vals = Vec::new();
        for p in &paths {
            match p.end {
                End::At(_) => goals.push(d.mk_not(p.cond)),
                End::Ret => {
                    let mut inner = p.st.mem_safety.clone();
                    inner.push(saved_kept(s, d, &p.st));
                    let a = all(d, &inner);
                    goals.push(implies(d, p.cond, a));
                    if s.abi.ret.is_some() {
                        vals.push((p.cond, native_ret(s, d, &p.st).ok_or("the candidate returns a pointer")?));
                    }
                }
            }
        }
        if s.abi.ret.is_some() {
            let Some((last, rest)) = vals.split_last() else { return Err("the candidate never returns") };
            let mut got = last.1;
            for &(c, v) in rest.iter().rev() {
                got = d.mk_ite(c, v, got);
            }
            let want = rir_ret(s, d, t.outs[1]);
            goals.push(d.mk_eq(want, got));
        }
        holds(d, &pre, &goals, "the loop's last trip", clock)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rir::{Cmp, Cond};
    use std::time::Duration;

    fn budget() -> ProofBudget {
        // generous wall time: a loaded box must not turn a proof into a flake
        ProofBudget { deadline: Duration::from_secs(20), ..ProofBudget::default() }
    }

    fn notes() -> String {
        NOTES.with(|n| n.borrow_mut().drain(..).collect::<Vec<_>>().join("; "))
    }

    fn code(src: &str) -> Vec<u8> {
        use crate::asm;
        let out = asm::assemble(asm::Arch::host(), asm::Format::host(), asm::Kind::Global, &[asm::Piece::Text(src.to_string())], &[], false).unwrap();
        assert!(out.fixups.is_empty());
        out.sections.into_iter().find(|s| s.exec).unwrap().bytes
    }

    fn put(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        let mut blk = f.blocks.at_mut(b as usize);
        blk.set_insts(insts, 0);
        blk.term = term;
    }

    fn int(name: &str) -> NativeParam {
        NativeParam { name: name.to_string(), class: NativeClass::Int { bits: 64, signed: false }, range: None }
    }

    /// The sum of `n` u32 into a u64 as a slice iterator lowers: a pointer stepped up to an end
    fn sum_u32_rir() -> Func {
        let mut f = Func::new("sum_u32".to_string(), 0);
        let (p, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, n]);
        f.set_rets([Cls::I]);
        let (acc, bytes, end, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
        put(&mut f, b0, vec![Inst::Iconst(acc, 0), Inst::IBinI(IOp::Shl, I64, bytes, n, 2), Inst::IBin(IOp::Add, I64, end, p, bytes)], Term::Jump(b1));
        let cmp = f.ops.new_cmp(Cmp::R(Cond::Eq, false, p, end));
        put(&mut f, b1, Vec::new(), Term::BranchCmp(cmp, b3, b2));
        put(&mut f, b2, vec![Inst::Load(Mem::Int(4, false), x, p, 0), Inst::IBin(IOp::Add, I64, acc, acc, x), Inst::IBinI(IOp::Add, I64, p, p, 4)], Term::Jump(b1));
        put(&mut f, b3, Vec::new(), Term::Ret1(acc));
        f
    }

    /// The same sum as an indexed loop lowers: `i` counted up to `n`, each element at `xs + 4·i`
    /// (`load_x`: one scaled-index load, else a shift, an add and a load)
    fn sum_u32_indexed_rir(load_x: bool) -> Func {
        let mut f = Func::new("sum_u32_indexed".to_string(), 0);
        let (p, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, n]);
        f.set_rets([Cls::I]);
        let (acc, i, t, a, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
        put(&mut f, b0, vec![Inst::Iconst(acc, 0), Inst::Iconst(i, 0)], Term::Jump(b1));
        let cmp = f.ops.new_cmp(Cmp::R(Cond::Eq, false, i, n));
        put(&mut f, b1, Vec::new(), Term::BranchCmp(cmp, b3, b2));
        let mut body = if load_x { vec![Inst::LoadX(Mem::Int(4, false), x, p, i, 2, 0)] } else { vec![Inst::IBinI(IOp::Shl, I64, t, i, 2), Inst::IBin(IOp::Add, I64, a, p, t), Inst::Load(Mem::Int(4, false), x, a, 0)] };
        body.extend([Inst::IBin(IOp::Add, I64, acc, acc, x), Inst::IBinI(IOp::Add, I64, i, i, 1)]);
        put(&mut f, b2, body, Term::Jump(b1));
        put(&mut f, b3, Vec::new(), Term::Ret1(acc));
        f
    }

    fn sum_abi() -> NativeAbi {
        NativeAbi {
            params: vec![NativeParam { name: "xs".to_string(), class: NativeClass::Buf { elem_size: 4, mutable: false }, range: None }, NativeParam { name: "n".to_string(), class: NativeClass::Len { buf: 0 }, range: None }],
            ret: Some(NativeClass::Int { bits: 64, signed: false }),
        }
    }

    /// The sum 16 elements a trip, then one at a time; `natural` ends the vector loop as compilers
    /// do (a scalar `addp`, `pshufd`), else through a lane swizzle, `bug` drops the last tail
    /// element once the vector loop ran (first wrong at n = 17), `over` reads one byte past each
    /// 64-byte block (first out of bounds at n = 16), `unmodelled` starts with a conversion
    #[cfg(target_arch = "aarch64")]
    fn sum_u32(natural: bool, bug: bool, over: bool, unmodelled: bool) -> String {
        format!(
            "{}movi v0.2d, #0\nmovi v1.2d, #0\nmov x2, x0\nmov x5, #0\nlsr x3, x1, #4\ncbz x3, 2f\n\
             1:\n{}ldr q2, [x2], #16\nldr q3, [x2], #16\nldr q4, [x2], #16\nldr q5, [x2], #16\n\
             uaddlp v2.2d, v2.4s\nuaddlp v3.2d, v3.4s\nuaddlp v4.2d, v4.4s\nuaddlp v5.2d, v5.4s\n\
             add v0.2d, v0.2d, v2.2d\nadd v1.2d, v1.2d, v3.2d\nadd v0.2d, v0.2d, v4.2d\nadd v1.2d, v1.2d, v5.2d\n\
             subs x3, x3, #1\nb.ne 1b\n{}\
             2:\nadd v0.2d, v0.2d, v1.2d\n{}and x3, x1, #15\ncbz x3, 4f\n{}\
             3:\nldr w4, [x2], #4\nadd x0, x0, x4\nsubs x3, x3, #1\nb.ne 3b\n4:\nret\n",
            if unmodelled { "scvtf d6, x1\n" } else { "" },
            if over { "ldur q6, [x2, #49]\n" } else { "" },
            if bug { "mov x5, #1\n" } else { "" },
            if natural { "addp d0, v0.2d\nfmov x0, d0\n" } else { "addp v0.2d, v0.2d, v0.2d\numov x0, v0.d[0]\n" },
            if bug { "sub x3, x3, x5\ncbz x3, 4f\n" } else { "" }
        )
    }

    #[cfg(not(target_arch = "aarch64"))]
    fn sum_u32(natural: bool, bug: bool, over: bool, unmodelled: bool) -> String {
        let mut body = String::new();
        if over {
            body += "movdqu xmm6, xmmword ptr [rdx + 49]\n";
        }
        for (k, r) in ["xmm2", "xmm3", "xmm4", "xmm5"].iter().enumerate() {
            body += &format!(
                "movdqu {r}, xmmword ptr [rdx + {o}]\nmovdqa xmm6, {r}\npunpckldq {r}, xmm7\npunpckhdq xmm6, xmm7\npaddq xmm0, {r}\npaddq xmm1, xmm6\n",
                r = r,
                o = 16 * k
            );
        }
        format!(
            "{}pxor xmm0, xmm0\npxor xmm1, xmm1\npxor xmm7, xmm7\nmov rdx, rdi\nxor r8d, r8d\nmov rcx, rsi\nshr rcx, 4\njz 2f\n\
             1:\n{}add rdx, 64\nsub rcx, 1\njnz 1b\n{}\
             2:\npaddq xmm0, xmm1\n{}paddq xmm0, xmm1\nmovq rax, xmm0\nmov rcx, rsi\nand rcx, 15\njz 4f\n{}\
             3:\nmov r9d, dword ptr [rdx]\nadd rax, r9\nadd rdx, 4\nsub rcx, 1\njnz 3b\n4:\nret\n",
            if unmodelled { "cvtsi2sd xmm6, rsi\n" } else { "" },
            body,
            if bug { "mov r8d, 1\n" } else { "" },
            if natural { "pshufd xmm1, xmm0, 0xee\n" } else { "movdqa xmm1, xmm0\npunpckhqdq xmm1, xmm1\n" },
            if bug { "sub rcx, r8\njz 4f\n" } else { "" }
        )
    }

    /// `a + b` (`wrong`: plus one; `clobber`: through a callee-saved register)
    #[cfg(target_arch = "aarch64")]
    fn add(wrong: bool, clobber: bool) -> String {
        format!("{}add x0, x0, x1\n{}ret\n", if clobber { "mov x19, x0\n" } else { "" }, if wrong { "add x0, x0, #1\n" } else { "" })
    }

    #[cfg(not(target_arch = "aarch64"))]
    fn add(wrong: bool, clobber: bool) -> String {
        format!("{}lea rax, [rdi + rsi{}]\nret\n", if clobber { "mov rbx, rdi\n" } else { "" }, if wrong { " + 1" } else { "" })
    }

    fn add_rir() -> Func {
        let mut f = Func::new("add".to_string(), 0);
        let (a, b, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([a, b]);
        f.set_rets([Cls::I]);
        let b0 = f.block();
        put(&mut f, b0, vec![Inst::IBin(IOp::Add, I64, d, a, b)], Term::Ret1(d));
        f
    }

    fn check(f: &Func, src: &str, abi: &NativeAbi, b: ProofBudget) -> NativeVerifyResult {
        verify_native_against_rir(NativeArch::host(), f, &code(src), abi, b)
    }

    #[test]
    fn straight_line_proved_and_refuted() {
        let abi = NativeAbi { params: vec![int("a"), int("b")], ret: Some(NativeClass::Int { bits: 64, signed: false }) };
        let f = add_rir();
        assert_eq!(check(&f, &add(false, false), &abi, budget()), NativeVerifyResult::ProvedFull, "{}", notes());
        let NativeVerifyResult::Counterexample(ce) = check(&f, &add(true, false), &abi, budget()) else { panic!("an off-by-one is refuted: {}", notes()) };
        assert!(ce.input_desc.contains("a = ") && ce.input_desc.contains("b = ") && ce.oob_detail.is_none(), "{:?}", ce);
        assert_ne!(ce.expected_hex, ce.actual_hex);
        let NativeVerifyResult::Counterexample(ce) = check(&f, &add(false, true), &abi, budget()) else { panic!("a lost callee-saved register is refuted: {}", notes()) };
        assert!(ce.actual_hex.contains("callee-saved"), "{:?}", ce);
    }

    /// A u8 parameter's register holds it zero-extended, so masking it changes nothing; the same
    /// code is refuted when the contract says i8
    #[test]
    fn a_narrow_parameter_arrives_extended() {
        let mut f = Func::new("id".to_string(), 0);
        let a = f.vreg(Cls::I);
        f.set_params([a]);
        f.set_rets([Cls::I]);
        let b0 = f.block();
        put(&mut f, b0, Vec::new(), Term::Ret1(a));
        let low_byte = if cfg!(target_arch = "aarch64") { "and x0, x0, #0xff\nret\n" } else { "movzx eax, dil\nret\n" };
        let abi = |signed| NativeAbi { params: vec![NativeParam { class: NativeClass::Int { bits: 8, signed }, ..int("a") }], ret: Some(NativeClass::Int { bits: 64, signed }) };
        assert_eq!(check(&f, low_byte, &abi(false), budget()), NativeVerifyResult::ProvedFull, "{}", notes());
        assert!(matches!(check(&f, low_byte, &abi(true), budget()), NativeVerifyResult::Counterexample(_)));
    }

    #[test]
    fn a_range_every_caller_keeps_is_a_precondition() {
        let mut f = Func::new("id".to_string(), 0);
        let a = f.vreg(Cls::I);
        f.set_params([a]);
        f.set_rets([Cls::I]);
        let b0 = f.block();
        put(&mut f, b0, Vec::new(), Term::Ret1(a));
        let low_byte = if cfg!(target_arch = "aarch64") { "and x0, x0, #0xff\nret\n" } else { "movzx eax, dil\nret\n" };
        let ret = Some(NativeClass::Int { bits: 64, signed: false });
        let ranged = NativeAbi { params: vec![NativeParam { range: Some((0, 255)), ..int("a") }], ret };
        assert_eq!(check(&f, low_byte, &ranged, budget()), NativeVerifyResult::ProvedFull, "{}", notes());
        let NativeVerifyResult::Counterexample(ce) = check(&f, low_byte, &NativeAbi { params: vec![int("a")], ret }, budget()) else { panic!("unranged, the high bits differ: {}", notes()) };
        assert!(ce.input_desc.starts_with("a = "), "{:?}", ce);
    }

    #[test]
    fn vector_loop_proved_for_every_length() {
        let r = check(&sum_u32_rir(), &sum_u32(false, false, false, false), &sum_abi(), budget());
        assert_eq!(r, NativeVerifyResult::ProvedFull, "{}", notes());
    }

    /// The epilogues compilers emit (`pshufd xmm1, xmm0, 0xee`; a scalar `addp d0, v0.2d`, then
    /// `fmov x0, d0`) prove for every length with no SAT search to speak of, and the dropped tail
    /// element behind them is still refuted
    #[test]
    fn natural_epilogues_proved_without_a_sat_stall() {
        let lean = ProofBudget { max_conflicts: 64, ..budget() };
        let r = check(&sum_u32_rir(), &sum_u32(true, false, false, false), &sum_abi(), lean);
        assert_eq!(r, NativeVerifyResult::ProvedFull, "{}", notes());
        let NativeVerifyResult::Counterexample(ce) = check(&sum_u32_rir(), &sum_u32(true, true, false, false), &sum_abi(), budget()) else { panic!("expected a counterexample: {}", notes()) };
        assert!(ce.input_desc.starts_with("n = 17, xs = ["), "{:?}", ce);
    }

    #[test]
    fn indexed_baseline_loop_proved_for_every_length() {
        for load_x in [false, true] {
            let r = check(&sum_u32_indexed_rir(load_x), &sum_u32(true, false, false, false), &sum_abi(), budget());
            assert_eq!(r, NativeVerifyResult::ProvedFull, "load_x {}: {}", load_x, notes());
        }
    }

    #[test]
    fn dropped_tail_element_refuted_at_its_first_length() {
        let NativeVerifyResult::Counterexample(ce) = check(&sum_u32_rir(), &sum_u32(false, true, false, false), &sum_abi(), budget()) else { panic!("expected a counterexample: {}", notes()) };
        assert!(ce.input_desc.starts_with("n = 17, xs = ["), "{:?}", ce);
        assert_ne!(ce.expected_hex, ce.actual_hex);
        assert!(ce.oob_detail.is_none());
    }

    #[test]
    fn one_byte_over_read_refuted_as_out_of_bounds() {
        let NativeVerifyResult::Counterexample(ce) = check(&sum_u32_rir(), &sum_u32(false, false, true, false), &sum_abi(), budget()) else { panic!("expected a counterexample: {}", notes()) };
        assert!(ce.input_desc.starts_with("n = 16,"), "{:?}", ce);
        assert!(ce.oob_detail.is_some(), "{:?}", ce);
    }

    #[test]
    fn what_is_not_modelled_or_out_of_time_is_unknown() {
        let r = check(&sum_u32_rir(), &sum_u32(false, false, false, true), &sum_abi(), budget());
        assert!(matches!(r, NativeVerifyResult::Unknown(_)), "a conversion: {:?}", r);
        let none = ProofBudget { deadline: Duration::ZERO, ..ProofBudget::default() };
        let r = check(&sum_u32_rir(), &sum_u32(false, false, false, false), &sum_abi(), none);
        assert!(matches!(r, NativeVerifyResult::Unknown(_)), "no time: {:?}", r);
        let one = NativeAbi { params: vec![int("a")], ret: Some(NativeClass::Int { bits: 64, signed: false }) };
        let r = check(&add_rir(), &add(false, false), &one, budget());
        assert_eq!(r, NativeVerifyResult::Unknown("the contract's parameters are not the baseline's"));
    }
}
