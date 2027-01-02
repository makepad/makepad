//! Translation validation of the optimiser (`RELAX_VERIFY_SEM=1`): a checked pass's input and
//! output are lifted into one bitvector DAG ([`crate::bv::lift_rir`]) and proven to compute the
//! same thing. A pass that changes what a function computes panics with inputs that show it (the
//! reference evaluator [`crate::rir_eval`] confirming them where it runs the function). Whatever
//! the lift does not model, or the prover does not settle within its budget, is
//! [`SemVerdict::Unknown`], never taken as a proof. The budget is [`ProofBudget::deterministic`]:
//! the same rewrite gets the same verdict on a loaded machine.
//!
//! The verdicts are counted per pass ([`pass_counts`]); as the process ends it prints one line per
//! pass on stderr ([`summary`]; tools/run/fixture/diff_fast.sh sums them over its runs):
//! `verify_sem: pass=simplify proved=9 unknown=2 counterexample=0 lift-refused=1 conflicts=1`.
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

/// The passes checked, each a row of [`TALLIES`]; a name not here counts in the last row. (A fixed
/// table: a check runs inside a compile job, whose allocations end with it.)
const PASSES: [&str; 9] = [
    "simplify",
    "fold_ranges",
    "vectorize_reductions",
    "merge_stores / merge_loads / merge_lane_stores",
    "drop_undemanded_masks",
    "form_bzhi",
    "expand_bit_ops",
    "pair256",
    "other",
];

/// What stopped an Unknown: its text in [`SemVerdict::Unknown`] and its key in [`summary`]. Any
/// other text is an operation the prover does not model, the last column of a [`Tally`].
const REASONS: [(&str, &str); 10] = [
    (LIFT_REFUSED, "lift-refused"),
    (RESHAPED, "reshaped"),
    (AIG_NODES, "aig-nodes"),
    (CONFLICTS, "conflicts"),
    (DEADLINE, "deadline"),
    (UNCONFIRMED, "unconfirmed"),
    (MODEL_CHECK, "model-check"),
    (BLOCK_DIFFERS, "block-differs"),
    (NOT_CONFIRMED, "evaluator-disagrees"),
    (ENTRY_LIVE_IN, "entry-live-in"),
];
const UNMODELLED: &str = "unmodelled-op";

struct Tally {
    proved: AtomicU64,
    counterexample: AtomicU64,
    /// By [`REASONS`], then [`UNMODELLED`]
    unknown: [AtomicU64; REASONS.len() + 1],
}

static TALLIES: [Tally; PASSES.len()] = [const { Tally { proved: AtomicU64::new(0), counterexample: AtomicU64::new(0), unknown: [const { AtomicU64::new(0) }; REASONS.len() + 1] } }; PASSES.len()];

fn tally(pass: &str) -> &'static Tally {
    &TALLIES[PASSES.iter().position(|p| *p == pass).unwrap_or(PASSES.len() - 1)]
}

/// One pass's verdicts in this process so far
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct PassCounts {
    pub proved: u64,
    pub counterexample: u64,
    /// The reasons that occurred, by their key, and how often
    pub unknown: Vec<(&'static str, u64)>,
}

impl PassCounts {
    pub fn unknowns(&self) -> u64 {
        self.unknown.iter().map(|u| u.1).sum()
    }
}

pub fn pass_counts(pass: &str) -> PassCounts {
    let t = tally(pass);
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let keys = REASONS.iter().map(|r| r.1).chain([UNMODELLED]);
    PassCounts { proved: n(&t.proved), counterexample: n(&t.counterexample), unknown: keys.zip(t.unknown.iter().map(n)).filter(|u| u.1 != 0).collect() }
}

/// One line per pass that was checked, then their total (printed also when nothing was: a reader
/// can tell a run without checks from one whose counts were lost)
pub fn summary() -> String {
    let mut out = String::new();
    let (mut proved, mut unknown, mut counterexample) = (0, 0, 0);
    for pass in PASSES {
        let c = pass_counts(pass);
        if c == PassCounts::default() {
            continue;
        }
        proved += c.proved;
        unknown += c.unknowns();
        counterexample += c.counterexample;
        out += &format!("verify_sem: pass={} proved={} unknown={} counterexample={}", pass.replace(" / ", "+"), c.proved, c.unknowns(), c.counterexample);
        for (why, n) in c.unknown {
            out += &format!(" {}={}", why, n);
        }
        out.push('\n');
    }
    out + &format!("verify_sem: total proved={} unknown={} counterexample={}\n", proved, unknown, counterexample)
}

extern "C" fn print_summary() {
    eprint!("{}", summary());
}

static FORCE: AtomicBool = AtomicBool::new(false);

/// RELAX_VERIFY_SEM=1 or =trace (read once per process; the counts are then printed as it ends),
/// `force_verify_sem`, or this crate's tests
pub fn verify_sem_on() -> bool {
    cfg!(test) || FORCE.load(Ordering::Relaxed) || asked()
}

/// The environment asks for the checks, and so for their coverage
fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("RELAX_VERIFY_SEM").is_some_and(|v| v == "1" || v == "trace");
        if on {
            // (the exit list outlives the compile job that may be the first to ask)
            let _k = relax_session::phase::kept();
            makepad_core_util::process_end::at_exit(print_summary);
        }
        on
    })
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

/// Every check of the optimiser's own work, on for the rest of the process: what a crate above
/// this one calls where its tests compile (its `cfg(test)` does not reach this crate).
pub fn strict() {
    crate::rir::force_verify_passes();
    force_verify_sem();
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
const RESHAPED: &str = "the lift refused the whole function, and the pass changed its blocks or their edges";
const BLOCK_DIFFERS: &str = "a block differs from some entry state (maybe one no run reaches)";
/// A counterexample of the lift that the reference evaluator, running both functions on it, does
/// not see (the lift and the evaluator disagree: a lift bug)
pub const NOT_CONFIRMED: &str = "the reference evaluator does not confirm the counterexample";
const ENTRY_LIVE_IN: &str = "a register other than a parameter is live into the entry block";
const DEADLINE: &str = "the deadline passed";
const AIG_NODES: &str = "the bit-blast budget ran out";
const CONFLICTS: &str = "the SAT conflict budget ran out";
const UNCONFIRMED: &str = "a model of the uninterpreted operations that concrete evaluation does not confirm";
const MODEL_CHECK: &str = "the SAT model failed its check";

fn reason(r: UnknownReason) -> &'static str {
    match r {
        UnknownReason::AigNodes => AIG_NODES,
        UnknownReason::Conflicts => CONFLICTS,
        UnknownReason::Deadline => DEADLINE,
        UnknownReason::Unsupported(why) => why,
        UnknownReason::Unconfirmed => UNCONFIRMED,
        UnknownReason::ModelCheck => MODEL_CHECK,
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
    let (whole, why) = match explain_whole(before, after, &budget) {
        (SemVerdict::Unknown(why), detail) => (why, detail),
        done => return done,
    };
    // block by block when the whole function is out of reach; its verdict then stands, else
    // the whole function's
    match by_blocks(before, after, RirLimits::default(), &budget, start) {
        Some((SemVerdict::Proved, _)) => (SemVerdict::Proved, String::new()),
        Some((v, detail)) if whole == LIFT_REFUSED => (v, format!("{}; by blocks: {}", why, detail)),
        Some((_, detail)) => (SemVerdict::Unknown(whole), format!("{}; by blocks: {}", why, detail)),
        None if whole == LIFT_REFUSED => (SemVerdict::Unknown(RESHAPED), why),
        None => (SemVerdict::Unknown(whole), why),
    }
}

/// The function as a whole: the only check that finds a counterexample ([`by_blocks`] proves more
/// functions, and refutes none)
fn explain_whole(before: &Func, after: &Func, budget: &ProofBudget) -> (SemVerdict, String) {
    let mut dag = new_dag();
    match lift_rir::func_obligation(&mut dag, before, after, RirLimits::default()) {
        Ok((ob, lay)) => judge(&mut dag, &ob, &lay, before, after, budget),
        Err(e) => (SemVerdict::Unknown(LIFT_REFUSED), format!("whole: {}", lift_detail(&e))),
    }
}

/// After pass `pass` turned `before` into `after`: nothing unless the checks are on and the pass
/// changed the code. Panics when it changed what the function computes; counts every verdict.
/// Checks a test run turned on look for counterexamples alone, so that they stay cheap: a function
/// not decided whole is Unknown there.
pub fn verify_sem_pass(pass: &str, before: &Func, after: &Func) {
    if !verify_sem_on() || unchanged(before, after) {
        return;
    }
    let budget = ProofBudget::deterministic();
    let (verdict, why) = if asked() { explain_rir_equiv(before, after, budget) } else { explain_whole(before, after, &budget) };
    if trace_on() {
        eprintln!("relax: RELAX_VERIFY_SEM: {} on {}: {:?} {}", pass, after.name(), verdict, why);
    }
    let t = tally(pass);
    match verdict {
        SemVerdict::Proved => {
            t.proved.fetch_add(1, Ordering::Relaxed);
        }
        SemVerdict::Unknown(why) => {
            let k = REASONS.iter().position(|r| r.0 == why).unwrap_or(REASONS.len());
            t.unknown[k].fetch_add(1, Ordering::Relaxed);
        }
        SemVerdict::Counterexample(cex) => {
            t.counterexample.fetch_add(1, Ordering::Relaxed);
            // (the count is what a gate reads: an idle O3 build that panics is only parked)
            panic!("relax: RELAX_VERIFY_SEM: pass `{}` changed what `{}` computes: {}\nbefore:\n{}after:\n{}", pass, after.name(), cex, before.dump(), after.dump())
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
    before.blocks.len() == after.blocks.len() && before.param_vregs().eq(after.param_vregs()) && before.rets() == after.rets() && before.slots.len() == after.slots.len() && before.slots.iter().zip(&after.slots).all(|(x, y)| x.size == y.size)
}

/// Block `b` holds the same instructions and terminator in both, its registers of one class
fn same_block(before: &Func, after: &Func, b: usize) -> bool {
    let (x, y) = (before.blocks.at(b), after.blocks.at(b));
    if x.insts.len() != y.insts.len() || x.insts.iter().zip(y.insts).any(|(i, j)| before.ops.inst(i) != after.ops.inst(j)) || before.ops.term(&x.term) != after.ops.term(&y.term) {
        return false;
    }
    let mut same = true;
    let mut check = |v: VReg| same &= before.vregs.get(v.0 as usize).is_some_and(|c| after.vregs.get(v.0 as usize).map(|d| d.cls()) == Some(c.cls()));
    for i in x.insts {
        i.for_uses(&before.ops, &mut check);
        i.for_defs(&before.ops, &mut check);
    }
    let mut tu = Vec::new();
    crate::regalloc::term_uses(&before.ops, &x.term, &mut tu);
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
    if lb.live_in[0].iter().chain(&la.live_in[0]).any(|v| !after.is_param(*v)) {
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
        let Some(left) = budget.left(start) else {
            return Some((SemVerdict::Unknown(DEADLINE), format!("at block {}", b)));
        };
        match prove(&mut dag, &ob, &left) {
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
