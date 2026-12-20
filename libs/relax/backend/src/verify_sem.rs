//! Translation validation of the optimiser (`RELAX_VERIFY_SEM=1`): a checked pass's input and
//! output are lifted into one bitvector DAG ([`crate::bv::lift_rir`]) and proven to compute the
//! same thing. A pass that changes what a function computes panics with inputs that show it (the
//! reference evaluator [`crate::rir_eval`] confirming them where it runs the function). Whatever
//! the lift does not model, or the prover does not settle within its budget, is
//! [`SemVerdict::Unknown`] and counted ([`VERIFY_SEM_UNKNOWN`]), never taken as a proof.
//!
//! A function is checked whole when it is acyclic, without calls and of at most 32 blocks;
//! otherwise, when the pass kept its blocks and their edges, block by block: each block the pass
//! changed, from any entry state, must end at the same exit with the same registers live after
//! it, the same memory and no new undefined behaviour. A block's counterexample may start from a
//! state no run reaches, so it is only Unknown.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use crate::bv::lift_rir::{self, Layout, Obligation, RirLimits};
use crate::bv::{prove_equiv, Dag, LiftErr, ProofBudget, ProofOutcome, UnknownReason};
use crate::rir::{Func, VReg};
use crate::rir_eval::{self, EvalOutcome};

/// Checks that ended without a verdict: the lift refused, or the budget ran out
pub static VERIFY_SEM_UNKNOWN: AtomicU64 = AtomicU64::new(0);
/// Checks that proved the pass kept what the function computes
pub static VERIFY_SEM_PROVED: AtomicU64 = AtomicU64::new(0);

static FORCE: AtomicBool = AtomicBool::new(false);

/// RELAX_VERIFY_SEM=1 or =trace (read once per process), or `force_verify_sem`
pub fn verify_sem_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    FORCE.load(Ordering::Relaxed) || *ON.get_or_init(|| std::env::var_os("RELAX_VERIFY_SEM").is_some_and(|v| v == "1" || v == "trace"))
}

/// RELAX_VERIFY_SEM=trace: one line per check of a changed function, its verdict and what
/// stopped an Unknown (a sweep's coverage)
fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_VERIFY_SEM").is_some_and(|v| v == "trace"))
}

/// Turns the checks on for the rest of the process (tests: the environment is read once per
/// process, and test targets may share one)
pub fn force_verify_sem() {
    FORCE.store(true, Ordering::Relaxed);
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SemVerdict {
    /// For every input the second function is defined where the first is, returns the same
    /// values and leaves the same bytes in its caller's memory
    Proved,
    /// The inputs on which they differ, and the first difference
    Counterexample(String),
    Unknown(&'static str),
}

const LIFT_REFUSED: &str = "the lift refused an instruction, a loop, a call, a memory shape or a bound";
const BLOCK_DIFFERS: &str = "a block differs from some entry state (maybe one no run reaches)";
/// A counterexample of the lift that the reference evaluator, running both functions on it, does
/// not see (the lift and the evaluator disagree: a lift bug)
pub const NOT_CONFIRMED: &str = "the reference evaluator does not confirm the counterexample";
const ENTRY_LIVE_IN: &str = "a register other than a parameter is live into the entry block";
const DEADLINE: &str = "the deadline passed";

fn reason(r: UnknownReason) -> &'static str {
    match r {
        UnknownReason::AigNodes => "the bit-blast budget ran out",
        UnknownReason::Conflicts => "the SAT conflict budget ran out",
        UnknownReason::Deadline => DEADLINE,
        UnknownReason::Unsupported(why) => why,
        UnknownReason::Unconfirmed => "a model of the uninterpreted operations that concrete evaluation does not confirm",
        UnknownReason::ModelCheck => "the SAT model failed its check",
    }
}

/// Whether `after` computes what `before` does (`budget`'s deadline bounds the whole check)
pub fn verify_rir_equiv(before: &Func, after: &Func, budget: ProofBudget) -> SemVerdict {
    explain_rir_equiv(before, after, budget).0
}

/// [`verify_rir_equiv`], and what stopped an Unknown
pub fn explain_rir_equiv(before: &Func, after: &Func, budget: ProofBudget) -> (SemVerdict, String) {
    let start = Instant::now();
    if unchanged(before, after) {
        return (SemVerdict::Proved, String::new());
    }
    let limits = RirLimits::default();
    let mut dag = new_dag();
    let (whole, why) = match lift_rir::func_obligation(&mut dag, before, after, limits) {
        Ok((ob, lay)) => match judge(&mut dag, &ob, &lay, before, after, &budget) {
            (SemVerdict::Unknown(why), detail) => (why, detail),
            done => return done,
        },
        Err(e) => (LIFT_REFUSED, format!("whole: {}", lift_detail(&e))),
    };
    // block by block when the whole function is out of reach; its verdict then stands, else
    // the whole function's
    match by_blocks(before, after, limits, &budget, start) {
        Some((SemVerdict::Proved, _)) => (SemVerdict::Proved, String::new()),
        Some((v, detail)) if whole == LIFT_REFUSED => (v, format!("{}; by blocks: {}", why, detail)),
        Some((_, detail)) => (SemVerdict::Unknown(whole), format!("{}; by blocks: {}", why, detail)),
        None => (SemVerdict::Unknown(whole), why),
    }
}

/// After pass `pass` turned `before` into `after`: nothing unless the checks are on and the pass
/// changed the code. Panics when it changed what the function computes; counts the rest.
pub fn verify_sem_pass(pass: &str, before: &Func, after: &Func) {
    if !verify_sem_on() || unchanged(before, after) {
        return;
    }
    let (verdict, why) = explain_rir_equiv(before, after, ProofBudget::default());
    if trace_on() {
        eprintln!("relax: RELAX_VERIFY_SEM: {} on {}: {:?} {}", pass, after.name, verdict, why);
    }
    match verdict {
        SemVerdict::Proved => {
            VERIFY_SEM_PROVED.fetch_add(1, Ordering::Relaxed);
        }
        SemVerdict::Unknown(_) => {
            VERIFY_SEM_UNKNOWN.fetch_add(1, Ordering::Relaxed);
        }
        SemVerdict::Counterexample(cex) => {
            panic!("relax: RELAX_VERIFY_SEM: pass `{}` changed what `{}` computes: {}\nbefore:\n{}after:\n{}", pass, after.name, cex, before.dump(), after.dump())
        }
    }
}

fn new_dag() -> Dag {
    let mut d = Dag::new();
    // RIR leaves a scalar NaN's payload unspecified: float addition and product commute
    d.fp_nan_host = true;
    d
}

fn lift_detail(e: &LiftErr) -> String {
    match e {
        LiftErr::Unsupported { detail, .. } => detail.clone(),
        other => format!("{:?}", other),
    }
}

/// The same code
fn unchanged(before: &Func, after: &Func) -> bool {
    same_shape(before, after) && (0..before.blocks.len()).all(|b| same_block(before, after, b))
}

/// The same parameters, results and stack slots, and as many blocks
fn same_shape(before: &Func, after: &Func) -> bool {
    before.blocks.len() == after.blocks.len() && before.params == after.params && before.rets == after.rets && before.slots.len() == after.slots.len() && before.slots.iter().zip(&after.slots).all(|(x, y)| x.size == y.size)
}

/// Block `b` holds the same instructions and terminator in both, its registers of one class
fn same_block(before: &Func, after: &Func, b: usize) -> bool {
    let (x, y) = (&before.blocks[b], &after.blocks[b]);
    if x.insts != y.insts || x.term != y.term {
        return false;
    }
    let mut same = true;
    let mut check = |v: VReg| same &= before.vregs.get(v.0 as usize).is_some_and(|c| after.vregs.get(v.0 as usize) == Some(c));
    for i in &x.insts {
        i.for_uses(&mut check);
        i.for_defs(&mut check);
    }
    let mut tu = Vec::new();
    crate::regalloc::term_uses(&x.term, &mut tu);
    tu.into_iter().for_each(check);
    same
}

fn prove(dag: &mut Dag, ob: &Obligation, budget: &ProofBudget) -> ProofOutcome {
    let yes = dag.mk_bool(true);
    prove_equiv(dag, &ob.pre, ob.goal, yes, budget)
}

fn show(v: Option<u128>) -> String {
    v.map_or("(not pinned down: a NaN)".into(), |x| format!("{:#x}", x))
}

/// The first output on which the two sides differ under `env`
fn first_difference(dag: &Dag, ob: &Obligation, env: &HashMap<u16, u128>) -> String {
    for (what, x, y) in &ob.outputs {
        let (a, b) = (dag.eval(*x, env), dag.eval(*y, env));
        if a != b {
            return format!("{}: before {}, after {}", what, show(a), show(b));
        }
    }
    if dag.eval(ob.ub_after, env) == Some(1) {
        return "the output is undefined there (a division by zero or overflowing, an access out of bounds, or Unreachable)".into();
    }
    "the outputs differ".into()
}

fn outcome(o: &EvalOutcome) -> String {
    match o {
        EvalOutcome::Return(vals, _) => format!("returns {:?}", vals),
        other => format!("{:?}", other),
    }
}

/// A whole-function obligation's verdict; a counterexample the reference evaluator runs is one
/// only when it confirms it
fn judge(dag: &mut Dag, ob: &Obligation, lay: &Layout, before: &Func, after: &Func, budget: &ProofBudget) -> (SemVerdict, String) {
    let c = match prove(dag, ob, budget) {
        ProofOutcome::Proven => return (SemVerdict::Proved, String::new()),
        ProofOutcome::Unknown(r) => return (SemVerdict::Unknown(reason(r)), String::new()),
        ProofOutcome::Counterexample(c) => c,
    };
    let env = c.env();
    let mut what = format!("with {}: {}", lay.describe(&env), first_difference(dag, ob, &env));
    if let Some(input) = lay.eval_input(&env) {
        let (rb, ra) = (rir_eval::eval(before, &input), rir_eval::eval(after, &input));
        let runs = |o: &EvalOutcome| !matches!(o, EvalOutcome::Unsupported(_) | EvalOutcome::Timeout);
        if runs(&rb) && runs(&ra) {
            if rb == ra || !matches!(rb, EvalOutcome::Return(..)) {
                return (SemVerdict::Unknown(NOT_CONFIRMED), format!("{}; the reference evaluator: before {}, after {}", what, outcome(&rb), outcome(&ra)));
            }
            what += &format!(" (the reference evaluator: before {}, after {})", outcome(&rb), outcome(&ra));
        }
    }
    (SemVerdict::Counterexample(what), String::new())
}

/// Block by block, when the pass kept every block and edge (None: it did not)
fn by_blocks(before: &Func, after: &Func, limits: RirLimits, budget: &ProofBudget, start: Instant) -> Option<(SemVerdict, String)> {
    if !same_shape(before, after) || before.blocks.is_empty() {
        return None;
    }
    let (lb, la) = (lift_rir::liveness(before), lift_rir::liveness(after));
    if lb.reach != la.reach {
        return None;
    }
    // a register live into the entry would be poison there, not an input both share
    if lb.live_in[0].iter().chain(&la.live_in[0]).any(|v| !after.params.contains(v)) {
        return Some((SemVerdict::Unknown(ENTRY_LIVE_IN), String::new()));
    }
    for b in 0..before.blocks.len() {
        if !la.reach[b] || same_block(before, after, b) {
            continue;
        }
        let mut live: Vec<VReg> = lb.live_out[b].iter().chain(&la.live_out[b]).copied().collect();
        live.sort_by_key(|v| v.0);
        live.dedup();
        let mut dag = new_dag();
        let (ob, lay) = match lift_rir::block_obligation(&mut dag, before, after, b, &live, limits) {
            Ok(x) => x,
            Err(e) => return Some((SemVerdict::Unknown(LIFT_REFUSED), lift_detail(&e))),
        };
        let left = budget.deadline.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Some((SemVerdict::Unknown(DEADLINE), format!("at block {}", b)));
        }
        match prove(&mut dag, &ob, &ProofBudget { deadline: left, ..*budget }) {
            ProofOutcome::Proven => {}
            ProofOutcome::Counterexample(c) => {
                let env = c.env();
                return Some((SemVerdict::Unknown(BLOCK_DIFFERS), format!("block {} with {}: {}", b, lay.describe(&env), first_difference(&dag, &ob, &env))));
            }
            ProofOutcome::Unknown(r) => return Some((SemVerdict::Unknown(reason(r)), format!("at block {}", b))),
        }
    }
    Some((SemVerdict::Proved, String::new()))
}
