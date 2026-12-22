//! Bounded bitvector equivalence: the shared, dependency-free core of Relax's translation
//! validation (pass checking, machine-code lifters and superoptimizer gating build on it). Two
//! computations are proven equal for every input, refuted with concrete inputs that tell them
//! apart, or left unknown, which callers treat as "not proven":
//! 1. [`dag`]: terms in a hash-consed DAG of bitvectors up to 128 bits, exact-IEEE float atoms
//!    kept uninterpreted, and region-partitioned functional memory;
//! 2. [`rewrite`]: normalizing constructors, so equal computations usually meet in one node
//!    (proven at once), including constant division by multiply-high;
//! 3. word-level simulation of the miter on corner, constant-guided and random inputs, with
//!    exact semantics (a hit is a counterexample as it stands);
//! 4. [`aig`]: bit-blasting to a structurally hashed AIG and 64-way bit-parallel simulation;
//! 5. [`sat`]: FRAIG-lite sweeping (nodes the simulation pairs up, merged once small SAT checks
//!    prove them equal), then CDCL on the Tseitin encoding of what is left of the miter:
//!    unsatisfiable is proven, a model is a counterexample once [`dag::Dag::eval`] confirms it,
//!    and running out of budget is [`ProofOutcome::Unknown`].
//!
//! Machine code enters through two fail-closed lifters, [`lift_x64`] and [`lift_arm64`]: they
//! decode raw instruction bytes into terms over a [`SymState`] and refuse ([`LiftErr`]) every
//! encoding, operand form or side effect they do not model bit for bit. RIR enters through
//! [`lift_rir`], as fail-closed, for [`crate::verify_sem`]'s checks of the optimiser's passes.

#![forbid(unsafe_code)]

pub mod aig;
pub mod dag;
pub mod lift_arm64;
pub mod lift_rir;
pub mod lift_x64;
pub mod loop_ind;
pub mod rewrite;
pub mod sat;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use aig::{Aig, AigNode, BlastError};
pub use dag::{BvId, BvNode, ConeEval, Dag, FpOpKind, KnownBits, MemId, MemNode, MemRegion, SymPtr};
pub use loop_ind::{verify_native_against_rir, NativeAbi, NativeArch, NativeClass, NativeParam, NativeVerifyResult, SymbolicCe};
use sat::{AigVerdict, SatLimits, SatStop};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ProofBudget {
    pub max_aig_nodes: usize,
    pub max_conflicts: u64,
    /// AIG nodes [`sat::sweep`] may encode over all its small checks: most take no conflict, so
    /// the conflicts alone do not bound its work
    pub max_sweep_nodes: usize,
    /// For the whole proof, from the call; [`ProofBudget::NO_DEADLINE`] never reads the clock
    pub deadline: Duration,
}

impl ProofBudget {
    pub const NO_DEADLINE: Duration = Duration::MAX;

    /// Bounded by work alone (nodes and conflicts), so a verdict does not depend on how fast or
    /// how loaded the machine is
    pub const fn deterministic() -> ProofBudget {
        ProofBudget { max_aig_nodes: aig::MAX_AIG_NODES, max_conflicts: 4_000, max_sweep_nodes: 1 << 20, deadline: ProofBudget::NO_DEADLINE }
    }

    /// The budget once `start` is `start.elapsed()` ago (None: the deadline passed)
    pub(crate) fn left(&self, start: Instant) -> Option<ProofBudget> {
        if self.deadline == ProofBudget::NO_DEADLINE {
            return Some(*self);
        }
        let deadline = self.deadline.checked_sub(start.elapsed()).filter(|d| !d.is_zero())?;
        Some(ProofBudget { deadline, ..*self })
    }

    fn stop_at(&self) -> Option<Instant> {
        if self.deadline == ProofBudget::NO_DEADLINE {
            return None;
        }
        Instant::now().checked_add(self.deadline)
    }
}

impl Default for ProofBudget {
    fn default() -> ProofBudget {
        ProofBudget { max_aig_nodes: aig::MAX_AIG_NODES, max_conflicts: 20_000, max_sweep_nodes: usize::MAX, deadline: Duration::from_millis(50) }
    }
}

/// Inputs on which the two sides differ, checked by concrete evaluation
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Counterexample {
    /// Every variable the obligation reads, sorted
    pub inputs: Vec<(u16, u128)>,
    /// The two sides there; for [`check_unsat`] the formula (1) and 0
    pub lhs: u128,
    pub rhs: u128,
}

impl Counterexample {
    pub fn env(&self) -> HashMap<u16, u128> {
        self.inputs.iter().copied().collect()
    }

    pub fn input(&self, var: u16) -> Option<u128> {
        self.inputs.iter().find(|i| i.0 == var).map(|i| i.1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnknownReason {
    /// Bit-blasting passed [`ProofBudget::max_aig_nodes`]
    AigNodes,
    Conflicts,
    Deadline,
    Unsupported(&'static str),
    /// A model of the abstraction (uninterpreted products, quotients or float ops) that concrete
    /// evaluation does not confirm
    Unconfirmed,
    /// The SAT model failed its own check
    ModelCheck,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProofOutcome {
    Proven,
    Counterexample(Counterexample),
    Unknown(UnknownReason),
}

/// Rounds of 64 patterns the AIG simulator runs
const AIG_SIM_ROUNDS: u32 = 4;
const SEED: u64 = 0x5eed_b17e_c7a1_0001;

/// Whether `lhs == rhs` for every input satisfying all `preconds` (1-bit terms)
pub fn prove_equiv(dag: &mut Dag, preconds: &[BvId], lhs: BvId, rhs: BvId, budget: &ProofBudget) -> ProofOutcome {
    if dag.width(lhs) != dag.width(rhs) {
        return ProofOutcome::Unknown(UnknownReason::Unsupported("lhs and rhs widths differ"));
    }
    if preconds.iter().any(|&p| dag.width(p) != 1) {
        return ProofOutcome::Unknown(UnknownReason::Unsupported("a precondition is not 1 bit"));
    }
    let mut pre = dag.mk_bool(true);
    for &p in preconds {
        pre = dag.mk_and(pre, p);
    }
    if lhs == rhs || dag.as_const(pre) == Some(0) {
        return ProofOutcome::Proven;
    }
    let ne = dag.mk_ne(lhs, rhs);
    let miter = dag.mk_and(pre, ne);
    refute(dag, miter, lhs, rhs, budget)
}

/// Whether the 1-bit `formula` is 0 for every input
pub fn check_unsat(dag: &mut Dag, formula: BvId, budget: &ProofBudget) -> ProofOutcome {
    if dag.width(formula) != 1 {
        return ProofOutcome::Unknown(UnknownReason::Unsupported("the formula is not 1 bit"));
    }
    let zero = dag.mk_bool(false);
    refute(dag, formula, formula, zero, budget)
}

/// Looks for inputs that make `f` 1
fn refute(dag: &Dag, f: BvId, lhs: BvId, rhs: BvId, budget: &ProofBudget) -> ProofOutcome {
    let deadline = budget.stop_at();
    if dag.as_const(f) == Some(0) {
        return ProofOutcome::Proven;
    }
    let mut confirm = Confirm { ev: ConeEval::new(dag, &[f, lhs, rhs]), f, lhs, rhs };
    let mut rng = Rng(SEED);

    // word-level simulation: exact semantics, so a hit needs no further check
    let vars = dag.cone_vars(&[f]);
    let consts = cone_consts(dag, f);
    for round in 0..2 {
        for p in 0..64 {
            let env = vars.iter().enumerate().map(|(i, &(v, w))| (v, pattern(&mut rng, &consts, round, p, i, w))).collect();
            if let Some(c) = confirm.check(&env) {
                return ProofOutcome::Counterexample(c);
            }
        }
    }

    let mut b = match aig::blast(dag, &[f], budget.max_aig_nodes) {
        Ok(b) => b,
        Err(BlastError::Budget) => return ProofOutcome::Unknown(UnknownReason::AigNodes),
        Err(BlastError::Unsupported(why)) => return ProofOutcome::Unknown(UnknownReason::Unsupported(why)),
    };
    let root = b.aig.and(b.outs[0][0], b.congruence);
    if b.aig.over_budget() {
        return ProofOutcome::Unknown(UnknownReason::AigNodes);
    }
    if root == aig::Lit::FALSE {
        return ProofOutcome::Proven;
    }

    // 64-way simulation of the AIG; the uninterpreted outputs get random bits, so a hit is
    // only a candidate
    let mut sims = Vec::with_capacity(AIG_SIM_ROUNDS as usize);
    for round in 1..=AIG_SIM_ROUNDS {
        let words = sim_words(&b, &consts, &mut rng, round);
        let sim = b.aig.simulate(&words);
        let hit = Aig::lit_value(&sim, root);
        if hit != 0 {
            let k = hit.trailing_zeros();
            let env = b.env(|l| Aig::lit_value(&sim, l) >> k & 1 == 1);
            if let Some(c) = confirm.check(&env) {
                return ProofOutcome::Counterexample(c);
            }
        }
        sims.push(sim);
    }

    // merge the nodes simulation pairs up (with at most half the conflicts), then the miter
    // that is left
    let swept = sat::sweep(&b.aig, root, &sims, budget.max_conflicts / 2, budget.max_sweep_nodes, deadline);
    let limits = SatLimits { max_conflicts: budget.max_conflicts - swept.conflicts, deadline };
    let verdict = if swept.root == aig::Lit::FALSE {
        AigVerdict::Unsat
    } else {
        sat::solve_aig(&swept.aig, swept.root, &limits).0
    };
    match verdict {
        AigVerdict::Unsat => ProofOutcome::Proven,
        AigVerdict::Sat(vals) => {
            let env = b.env(|l| {
                let m = swept.map[l.node() as usize].negate_if(l.is_inv());
                vals[m.node() as usize] != m.is_inv()
            });
            confirm.check(&env).map_or(ProofOutcome::Unknown(UnknownReason::Unconfirmed), ProofOutcome::Counterexample)
        }
        AigVerdict::Unknown(SatStop::Conflicts) => ProofOutcome::Unknown(UnknownReason::Conflicts),
        AigVerdict::Unknown(SatStop::Deadline) => ProofOutcome::Unknown(UnknownReason::Deadline),
        AigVerdict::Unknown(SatStop::ModelCheck) => ProofOutcome::Unknown(UnknownReason::ModelCheck),
    }
}

/// Concrete evaluation of the miter, the gate every counterexample passes
struct Confirm<'a> {
    ev: ConeEval<'a>,
    f: BvId,
    lhs: BvId,
    rhs: BvId,
}

impl Confirm<'_> {
    fn check(&mut self, env: &HashMap<u16, u128>) -> Option<Counterexample> {
        self.ev.run(env);
        if self.ev.get(self.f)? != 1 {
            return None;
        }
        let mut inputs: Vec<(u16, u128)> = env.iter().map(|(&v, &x)| (v, x)).collect();
        inputs.sort_unstable();
        Some(Counterexample { inputs, lhs: self.ev.get(self.lhs)?, rhs: self.ev.get(self.rhs)? })
    }
}

/// Distinct non-trivial constants of the cone (divisors, masks, magic numbers): inputs near their
/// multiples find off-by-one bugs random inputs miss
fn cone_consts(dag: &Dag, f: BvId) -> Vec<u128> {
    let mut out: Vec<u128> = dag.cone(&[f]).into_iter().filter_map(|id| dag.as_const(id)).filter(|&c| c > 1).collect();
    out.sort_unstable();
    out.dedup();
    out.truncate(32);
    out
}

/// splitmix64
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn wide(&mut self) -> u128 {
        (self.next() as u128) << 64 | self.next() as u128
    }
}

/// Input value number `p` (of 64) in `round` for the `ordinal`-th variable: round 0 runs the
/// corners (0, all ones, 1, the signed extremes, −2), mixes of them across variables, powers of
/// two, and the cone's constants with their neighbours and small multiples; then random values,
/// every other one at a random magnitude
fn pattern(rng: &mut Rng, consts: &[u128], round: u32, p: u32, ordinal: usize, w: u16) -> u128 {
    let m = dag::mask(w);
    let r = rng.wide() & m;
    if round == 0 {
        let corners = [0, m, 1, 1u128 << (w - 1), m >> 1, m ^ 1];
        let p = p as usize;
        match p {
            0..=5 => return corners[p],
            6..=21 => return corners[(p + ordinal) % corners.len()],
            22..=37 => return 1u128 << ((p * 7 + ordinal * 3) % w as usize),
            _ if !consts.is_empty() => {
                // every constant once as it is, then its neighbours and small multiples
                let q = p - 38;
                let c = consts[(q + ordinal) % consts.len()];
                let (k, delta) = [(1, 0), (2, 0), (1, 1), (1, m), (3, 0), (2 + (rng.next() % 64) as u128, 0)][(q / consts.len()) % 6];
                return c.wrapping_mul(k).wrapping_add(delta) & m;
            }
            _ => {}
        }
    }
    if p % 2 == 1 {
        r >> (rng.next() % w as u64)
    } else {
        r
    }
}

/// One simulation word per AIG input: variables follow [`pattern`], uninterpreted outputs are
/// random
fn sim_words(b: &aig::Blasted, consts: &[u128], rng: &mut Rng, round: u32) -> Vec<u64> {
    let mut words: Vec<u64> = (0..b.aig.num_inputs()).map(|_| rng.next()).collect();
    for (i, (_, bits)) in b.vars.iter().enumerate() {
        let w = bits.len() as u16;
        let vals: Vec<u128> = (0..64).map(|p| pattern(rng, consts, round, p, i, w)).collect();
        for (j, l) in bits.iter().enumerate() {
            if let AigNode::Input(n) = b.aig.node(l.node()) {
                words[n as usize] = vals.iter().enumerate().fold(0u64, |acc, (p, v)| acc | ((v >> j & 1) as u64) << p);
            }
        }
    }
    words
}

// ---- machine-code lifting: what [`lift_x64`] and [`lift_arm64`] share

/// Why a lifter stopped. Every error is final: a caller reads it as "not proven".
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LiftErr {
    /// An encoding, operand form or side effect the lifter does not model bit for bit; also a
    /// pointer used where its unknown address would matter, and running past [`LiftLimits`]
    Unsupported { offset: usize, detail: String },
    /// The code ends inside the instruction at `offset`, or execution runs off its end
    Truncated { offset: usize },
    /// The branch at `offset` leaves the code
    InvalidBranchTarget { offset: usize, target: isize },
    /// An access no correct run makes: a store into a read-only region, a clobbered return
    /// address, a stack pointer not restored at the return
    MemoryFault(String),
}

impl LiftErr {
    pub fn unsupported(offset: usize, detail: impl Into<String>) -> LiftErr {
        LiftErr::Unsupported { offset, detail: detail.into() }
    }
}

/// A general register's 64 bits: plain bits, or an address inside one region. A region's base
/// address is never known, so a pointer stays exact only through offset arithmetic and
/// comparisons with pointers into the same region.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Val {
    Bits(BvId),
    Ptr(SymPtr),
}

/// What a lifter knows of a memory region beyond its bytes
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RegionInfo {
    /// Its length in bytes (64 bits): every access must end inside it
    pub len: BvId,
    pub writable: bool,
    /// The alignment its base is known to have (a power of two)
    pub align: u32,
}

/// The condition flags, each an exact 1-bit term, or `None` once an instruction leaves it
/// undefined (an instruction that reads it then refuses). x86-64: `c` CF, `z` ZF, `n` SF, `v`
/// OF, `p` PF (AF is never read by a lifted instruction, so it is not tracked); AArch64: NZCV,
/// `p` unused.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Flags {
    pub c: Option<BvId>,
    pub z: Option<BvId>,
    pub n: Option<BvId>,
    pub v: Option<BvId>,
    pub p: Option<BvId>,
}

/// Variable ids of a fresh [`SymState`]: general register `r` is `VAR_GPR + r` (64 bits), vector
/// register `r`'s low 128 bits `VAR_VEC + r`, an x86 ymm register's high 128 bits `VAR_VEC_HI +
/// r`, the flags `VAR_FLAGS + 0..5` (c z n v p, 1 bit), the stack's bytes from `VAR_STACK`;
/// callers number their own variables and regions from [`VAR_FREE`]
pub const VAR_GPR: u16 = 0;
pub const VAR_VEC: u16 = 64;
pub const VAR_VEC_HI: u16 = 96;
pub const VAR_FLAGS: u16 = 128;
/// The address the code runs at (64 bits): what a pc-relative address is relative to
pub const VAR_CODE_BASE: u16 = 140;
pub const VAR_STACK: u16 = 256;
/// The stack region's length: the frame the code may use below its entry stack pointer (and on
/// x86-64 the return address above it)
pub const STACK_BYTES: u16 = 1024;
pub const VAR_FREE: u16 = VAR_STACK + STACK_BYTES;

/// Machine state during symbolic execution (shaped by [`lift_x64::entry_state`] or
/// [`lift_arm64::entry_state`]). Several runs may share one dag: each makes its own stack, and
/// [`SymState::share_region`] hands a buffer one run made to another.
#[derive(Clone, Debug)]
pub struct SymState {
    /// x86-64: rax..r15 by encoding number; AArch64: x0..x30, then sp at 31
    pub gpr: Vec<Val>,
    /// Bits 0..128 of each vector register (xmm0..15, v0..v31)
    pub vec: Vec<BvId>,
    /// x86-64 only: bits 128..256 of ymm0..15
    pub vec_hi: Vec<BvId>,
    pub flags: Flags,
    pub mem: MemId,
    /// By the dag's region id: what this run may access (`None` for a region of another run
    /// sharing the dag; the first run's stack is region 0)
    pub regions: Vec<Option<RegionInfo>>,
    /// 1-bit obligations, each true on every input for a run to be safe: an access inside its
    /// region and aligned as its instruction demands, a compared pointer inside its region
    pub mem_safety: Vec<BvId>,
    /// The stack's region
    pub stack: u16,
    /// The stack pointer's offset into the stack on entry
    pub entry_sp: u64,
    /// The return address as the code finds it (x86-64: the 8 bytes at the entry stack pointer;
    /// AArch64: x30)
    pub ret_addr: BvId,
}

impl SymState {
    /// Fresh variables for every register and flag, and the stack as the dag's next region (region
    /// 0 when it is the first): the stack pointer `sp` at offset `entry_sp`, base 16-aligned. A
    /// second run in the same dag starts from the same register and stack variables.
    pub(crate) fn fresh(dag: &mut Dag, n_gpr: usize, n_vec: usize, n_vec_hi: usize, sp: usize, entry_sp: u64) -> SymState {
        let gpr: Vec<Val> = (0..n_gpr).map(|r| Val::Bits(dag.mk_var(VAR_GPR + r as u16, 64))).collect();
        let vec = (0..n_vec).map(|r| dag.mk_var(VAR_VEC + r as u16, 128)).collect();
        let vec_hi = (0..n_vec_hi).map(|r| dag.mk_var(VAR_VEC_HI + r as u16, 128)).collect();
        let mut flag = |k: u16| Some(dag.mk_var(VAR_FLAGS + k, 1));
        let flags = Flags { c: flag(0), z: flag(1), n: flag(2), v: flag(3), p: flag(4) };
        let zero = dag.mk_const(64, 0);
        let mut st = SymState { gpr, vec, vec_hi, flags, mem: MemId::INIT, regions: Vec::new(), mem_safety: Vec::new(), stack: 0, entry_sp, ret_addr: zero };
        let len = dag.mk_const(64, STACK_BYTES as u128);
        let stack = st.add_region(dag, VAR_STACK, STACK_BYTES, len, true, 16);
        st.stack = stack;
        let off = dag.mk_const(64, entry_sp as u128);
        st.gpr[sp] = Val::Ptr(SymPtr { region: stack, off });
        st
    }

    /// A new region (the dag's next) whose initial bytes are the variables `base_var..base_var +
    /// cap`, `len` bytes long (64 bits; past `cap` its bytes read as 0, so keep `cap` at least
    /// what can be read)
    pub fn add_region(&mut self, dag: &mut Dag, base_var: u16, cap: u16, len: BvId, writable: bool, align: u32) -> u16 {
        let r = dag.add_region(base_var, cap);
        self.share_region(r, RegionInfo { len, writable, align });
        r
    }

    /// Lets this run access `region`, which another run in the same dag added
    pub fn share_region(&mut self, region: u16, info: RegionInfo) {
        assert!(info.align.is_power_of_two(), "a region's alignment is a power of two");
        let r = region as usize;
        if self.regions.len() <= r {
            self.regions.resize(r + 1, None);
        }
        self.regions[r] = Some(info);
    }

    /// A pointer to the start of `region`
    pub fn region_ptr(dag: &mut Dag, region: u16) -> Val {
        let off = dag.mk_const(64, 0);
        Val::Ptr(SymPtr { region, off })
    }

    /// Records that an access of `bytes` bytes at `ptr`, aligned to `align` (1 for none), stays
    /// inside its region: refused when the region's base is not known to be that aligned
    fn guard(&mut self, dag: &mut Dag, ptr: SymPtr, bytes: u32, align: u32, at: usize) -> Result<RegionInfo, LiftErr> {
        let Some(&Some(info)) = self.regions.get(ptr.region as usize) else {
            return Err(LiftErr::unsupported(at, "an access into an unknown region"));
        };
        let ok = dag.assert_safe_access(ptr.off, bytes, info.len);
        self.mem_safety.push(ok);
        if align > 1 {
            if info.align < align {
                return Err(LiftErr::unsupported(at, format!("a {}-byte aligned access into region {} of alignment {}", align, ptr.region, info.align)));
            }
            let low = dag.mk_extract(ptr.off, 0, align.trailing_zeros() as u16);
            let zero = dag.mk_const(dag.width(low), 0);
            let aligned = dag.mk_eq(low, zero);
            self.mem_safety.push(aligned);
        }
        Ok(info)
    }

    /// The `bytes` (1 to 16) little-endian bytes at `ptr`
    pub fn load(&mut self, dag: &mut Dag, ptr: SymPtr, bytes: u8, align: u32, at: usize) -> Result<BvId, LiftErr> {
        self.guard(dag, ptr, bytes as u32, align, at)?;
        Ok(dag.mk_load(self.mem, ptr, bytes))
    }

    /// Writes `val` (whole bytes, at most 16) at `ptr`
    pub fn store(&mut self, dag: &mut Dag, ptr: SymPtr, val: BvId, align: u32, at: usize) -> Result<(), LiftErr> {
        let info = self.guard(dag, ptr, dag.width(val) as u32 / 8, align, at)?;
        if !info.writable {
            return Err(LiftErr::MemoryFault(format!("a store into read-only region {} at offset {}", ptr.region, at)));
        }
        self.mem = dag.mk_store(self.mem, ptr, val);
        Ok(())
    }

    /// `a − b` for two pointers into one region (exact: the base cancels) and whether `a < b` as
    /// addresses, which holds as offsets once both are inside the region (recorded as obligations,
    /// one past the end allowed); `None` for pointers into different regions
    pub(crate) fn ptr_diff(&mut self, dag: &mut Dag, a: SymPtr, b: SymPtr) -> Option<(BvId, BvId)> {
        if a.region != b.region {
            return None;
        }
        let len = (*self.regions.get(a.region as usize)?)?.len;
        for off in [a.off, b.off] {
            let inside = dag.mk_ule(off, len);
            self.mem_safety.push(inside);
        }
        Some((dag.mk_sub(a.off, b.off), dag.mk_ult(a.off, b.off)))
    }
}

/// What one instruction did to control flow
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StepOutcome {
    /// Falls through to the instruction at this offset
    Next(usize),
    Jump(usize),
    /// `cond` (1 bit) picks `taken`
    Branch { cond: BvId, taken: usize, fallthrough: usize },
    Ret,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LiftLimits {
    /// Instructions stepped over all paths together
    pub max_steps: usize,
    /// Paths finished or pending at once
    pub max_paths: usize,
}

impl Default for LiftLimits {
    fn default() -> LiftLimits {
        LiftLimits { max_steps: 4096, max_paths: 64 }
    }
}

/// One way through the code: its path condition (1 bit; the leaves of one run are disjoint and
/// cover every input) and the state at its return
#[derive(Clone, Debug)]
pub struct Leaf {
    pub cond: BvId,
    pub state: SymState,
}

/// Decodes and runs the instruction at `offset`
pub type StepFn = fn(&mut Dag, &mut SymState, &[u8], usize) -> Result<StepOutcome, LiftErr>;

/// Runs `code` from offset 0 to every return, following a branch whose condition is constant and
/// forking at one that is not; a loop runs until its exit is constant or the limits refuse it
pub fn explore(dag: &mut Dag, entry: SymState, code: &[u8], limits: &LiftLimits, step: StepFn) -> Result<Vec<Leaf>, LiftErr> {
    let yes = dag.mk_bool(true);
    let mut work = vec![(0usize, yes, entry)];
    let mut leaves = Vec::new();
    let mut steps = 0usize;
    while let Some((mut pc, mut cond, mut st)) = work.pop() {
        loop {
            if pc >= code.len() {
                return Err(LiftErr::Truncated { offset: pc });
            }
            steps += 1;
            if steps > limits.max_steps {
                return Err(LiftErr::unsupported(pc, format!("more than {} steps", limits.max_steps)));
            }
            match step(dag, &mut st, code, pc)? {
                StepOutcome::Next(n) | StepOutcome::Jump(n) => pc = n,
                StepOutcome::Ret => {
                    leaves.push(Leaf { cond, state: st });
                    break;
                }
                StepOutcome::Branch { cond: c, taken, fallthrough } => {
                    if let Some(v) = dag.as_const(c) {
                        pc = if v != 0 { taken } else { fallthrough };
                        continue;
                    }
                    let nc = dag.mk_not(c);
                    let (on_taken, on_fall) = (dag.mk_and(cond, c), dag.mk_and(cond, nc));
                    if dag.as_const(on_taken) != Some(0) {
                        if leaves.len() + work.len() + 2 > limits.max_paths {
                            return Err(LiftErr::unsupported(pc, format!("more than {} paths", limits.max_paths)));
                        }
                        work.push((taken, on_taken, st.clone()));
                    }
                    if dag.as_const(on_fall) == Some(0) {
                        break;
                    }
                    (pc, cond) = (fallthrough, on_fall);
                }
            }
        }
    }
    Ok(leaves)
}

/// One value over every leaf of a run: the value of the leaf whose path condition holds
pub fn merge_leaves(dag: &mut Dag, leaves: &[Leaf], mut value: impl FnMut(&mut Dag, &SymState) -> BvId) -> Option<BvId> {
    let (last, rest) = leaves.split_last()?;
    let mut acc = value(dag, &last.state);
    for l in rest.iter().rev() {
        let v = value(dag, &l.state);
        acc = dag.mk_ite(l.cond, v, acc);
    }
    Some(acc)
}

#[cfg(test)]
mod tests {
    use super::dag::{mask, to_signed};
    use super::*;

    fn budget() -> ProofBudget {
        // generous wall time: a loaded box must not turn a proof into a flake
        ProofBudget { deadline: Duration::from_secs(20), ..ProofBudget::default() }
    }

    fn env(pairs: &[(u16, u128)]) -> HashMap<u16, u128> {
        pairs.iter().copied().collect()
    }

    /// A proof that needs the AIG or SAT stage
    #[track_caller]
    fn proven(dag: &mut Dag, pre: &[BvId], lhs: BvId, rhs: BvId) {
        assert_ne!(lhs, rhs, "normalization already decided it");
        assert_eq!(prove_equiv(dag, pre, lhs, rhs, &budget()), ProofOutcome::Proven);
    }

    /// A refutation, with its inputs checked independently
    #[track_caller]
    fn refuted(dag: &mut Dag, pre: &[BvId], lhs: BvId, rhs: BvId) -> Counterexample {
        let c = match prove_equiv(dag, pre, lhs, rhs, &budget()) {
            ProofOutcome::Counterexample(c) => c,
            other => panic!("expected a counterexample, got {:?}", other),
        };
        let e = c.env();
        let (l, r) = (dag.eval(lhs, &e).unwrap(), dag.eval(rhs, &e).unwrap());
        assert_ne!(l, r, "the counterexample does not separate the sides");
        assert_eq!((l, r), (c.lhs, c.rhs));
        for &p in pre {
            assert_eq!(dag.eval(p, &e), Some(1), "the counterexample breaks a precondition");
        }
        c
    }

    // ---- stage 1

    #[test]
    fn algebra_normalizes() {
        let mut d = Dag::new();
        let (a, b, c, e) = (d.mk_var(0, 32), d.mk_var(1, 32), d.mk_var(2, 32), d.mk_var(3, 32));
        // (a + b) + (c + e) = ((e + c) + b) + a
        let ab = d.mk_add(a, b);
        let ce = d.mk_add(c, e);
        let l = d.mk_add(ab, ce);
        let ec = d.mk_add(e, c);
        let ecb = d.mk_add(ec, b);
        let r = d.mk_add(ecb, a);
        assert_eq!(l, r);
        // x ^ x = 0, x & 0 = 0, !!x = x, x + (−x) = 0, x | !0 = !0
        let z = d.mk_const(32, 0);
        let ones = d.mk_const(32, mask(32));
        assert_eq!(d.mk_xor(a, a), z);
        assert_eq!(d.mk_and(a, z), z);
        let na = d.mk_not(a);
        assert_eq!(d.mk_not(na), a);
        let ma = d.mk_neg(a);
        assert_eq!(d.mk_add(a, ma), z);
        assert_eq!(d.mk_or(a, ones), ones);
        assert_eq!(d.mk_and(a, na), z);
        // ((a ^ b) ^ c) ^ b = c ^ a
        let x1 = d.mk_xor(a, b);
        let x2 = d.mk_xor(x1, c);
        let x3 = d.mk_xor(x2, b);
        assert_eq!(x3, d.mk_xor(c, a));
        // (a & m1) & m2 = a & (m1 & m2)
        let (m1, m2) = (d.mk_const(32, 0xff0f_f0ff), d.mk_const(32, 0x0ff0_0ff0));
        let am1 = d.mk_and(a, m1);
        let l = d.mk_and(am1, m2);
        let m12 = d.mk_const(32, 0xff0f_f0ff & 0x0ff0_0ff0);
        assert_eq!(l, d.mk_and(a, m12));
        // (a << 5) >> 5 = a & 0x07ff_ffff
        let k = d.mk_const(32, 5);
        let sh = d.mk_shl(a, k);
        let l = d.mk_lshr(sh, k);
        let lm = d.mk_const(32, 0x07ff_ffff);
        assert_eq!(l, d.mk_and(a, lm));
        // (a << 3) + a = a * 9; a − b + b = a; 2a − a = a
        let three = d.mk_const(32, 3);
        let a8 = d.mk_shl(a, three);
        let l = d.mk_add(a8, a);
        let nine = d.mk_const(32, 9);
        assert_eq!(l, d.mk_mul(a, nine));
        let s = d.mk_sub(a, b);
        assert_eq!(d.mk_add(s, b), a);
        let a2 = d.mk_add(a, a);
        assert_eq!(d.mk_sub(a2, a), a);
        // ite folding
        let t = d.mk_bool(true);
        assert_eq!(d.mk_ite(t, a, b), a);
        let cnd = d.mk_ult(a, b);
        assert_eq!(d.mk_ite(cnd, c, c), c);
        let ncnd = d.mk_not(cnd);
        assert_eq!(d.mk_ite(ncnd, a, b), d.mk_ite(cnd, b, a));
        // constants fold through everything
        let (c7, c5) = (d.mk_const(32, 7), d.mk_const(32, 5));
        let q = d.mk_sdiv(c7, c5);
        assert_eq!(d.as_const(q), Some(1));
        let p = d.mk_popcnt(c7);
        assert_eq!(d.as_const(p), Some(3));
    }

    #[test]
    fn known_bits_discharge_compares() {
        let mut d = Dag::new();
        let x = d.mk_var(0, 8);
        let z = d.mk_zext(x, 32);
        let c256 = d.mk_const(32, 256);
        assert_eq!(d.mk_ult(z, c256), d.mk_bool(true));
        let c100 = d.mk_const(32, 0x100);
        let o = d.mk_or(z, c100);
        let c5 = d.mk_const(32, 5);
        assert_eq!(d.mk_eq(o, c5), d.mk_bool(false));
        let zero = d.mk_const(32, 0);
        assert_eq!(d.mk_slt(z, zero), d.mk_bool(false));
        let ff = d.mk_const(32, 0xff);
        assert_eq!(d.mk_and(z, ff), z);
        // a sum of two bytes stays below 2^9
        let y = d.mk_var(1, 8);
        let zy = d.mk_zext(y, 32);
        let s = d.mk_add(z, zy);
        let c512 = d.mk_const(32, 512);
        assert_eq!(d.mk_ult(s, c512), d.mk_bool(true));
        assert_eq!(d.known(s).zero, 0xffff_fe00);
        // a byte times 4 is a multiple of 4
        let four = d.mk_const(32, 4);
        let m = d.mk_mul(z, four);
        let three = d.mk_const(32, 3);
        let lo = d.mk_and(m, three);
        assert_eq!(lo, zero);
    }

    /// Four 32-bit lanes `v[0]` (lowest) to `v[3]` as one 128-bit value
    fn vec4(d: &mut Dag, v: [BvId; 4]) -> BvId {
        let hi = d.mk_concat(v[3], v[2]);
        let lo = d.mk_concat(v[1], v[0]);
        d.mk_concat(hi, lo)
    }

    fn lane(d: &mut Dag, v: BvId, i: u16) -> BvId {
        d.mk_extract(v, 32 * i, 32)
    }

    #[test]
    fn simd_shuffles_collapse_to_lanes() {
        let mut d = Dag::new();
        let a: [BvId; 4] = std::array::from_fn(|i| d.mk_var(i as u16, 32));
        let b: [BvId; 4] = std::array::from_fn(|i| d.mk_var(4 + i as u16, 32));
        let va = vec4(&mut d, a);
        let vb = vec4(&mut d, b);
        // pshufd 0x1b reverses the lanes; twice is the identity
        let pshufd = |d: &mut Dag, v: BvId, imm: u8| {
            let l: [BvId; 4] = std::array::from_fn(|i| lane(d, v, (imm >> (2 * i) & 3) as u16));
            vec4(d, l)
        };
        let rev = pshufd(&mut d, va, 0x1b);
        assert_eq!(rev, vec4(&mut d, [a[3], a[2], a[1], a[0]]));
        assert_eq!(pshufd(&mut d, rev, 0x1b), va);
        // zip1 / uzp1 (and punpckldq) on 32-bit lanes
        let zl: [BvId; 4] = [lane(&mut d, va, 0), lane(&mut d, vb, 0), lane(&mut d, va, 1), lane(&mut d, vb, 1)];
        let zip1 = vec4(&mut d, zl);
        assert_eq!(zip1, vec4(&mut d, [a[0], b[0], a[1], b[1]]));
        let ul: [BvId; 4] = [lane(&mut d, va, 0), lane(&mut d, va, 2), lane(&mut d, vb, 0), lane(&mut d, vb, 2)];
        let uzp1 = vec4(&mut d, ul);
        assert_eq!(uzp1, vec4(&mut d, [a[0], a[2], b[0], b[2]]));
        // uzp1 of zip1 and zip2 gives back the first vector
        let z2: [BvId; 4] = [lane(&mut d, va, 2), lane(&mut d, vb, 2), lane(&mut d, va, 3), lane(&mut d, vb, 3)];
        let zip2 = vec4(&mut d, z2);
        let back: [BvId; 4] = [lane(&mut d, zip1, 0), lane(&mut d, zip1, 2), lane(&mut d, zip2, 0), lane(&mut d, zip2, 2)];
        assert_eq!(vec4(&mut d, back), va);
        // a 64-bit half of the vector, the low half of a lane, adjacent byte slices
        let half = d.mk_extract(va, 64, 64);
        assert_eq!(half, d.mk_concat(a[3], a[2]));
        let h16 = d.mk_extract(va, 32, 16);
        assert_eq!(h16, d.mk_extract(a[1], 0, 16));
        let (b1, b0) = (d.mk_extract(a[0], 8, 8), d.mk_extract(a[0], 0, 8));
        let cat = d.mk_concat(b1, b0);
        assert_eq!(cat, d.mk_extract(a[0], 0, 16));
        // a lane-wise op, then a lane extract, is the scalar op
        let sum: [BvId; 4] = std::array::from_fn(|i| d.mk_add(a[i], b[i]));
        let vsum = vec4(&mut d, sum);
        assert_eq!(lane(&mut d, vsum, 2), d.mk_add(a[2], b[2]));
        // 256-bit values as two words
        let w0 = d.split_words(vsum, 64);
        let w1: Vec<BvId> = (0..2).map(|i| d.mk_concat(sum[2 * i + 1], sum[2 * i])).collect();
        let eq = d.mk_eq_words(&w0, &w1);
        assert_eq!(eq, d.mk_bool(true));
    }

    #[test]
    fn float_atoms_keep_ieee_order() {
        let mut d = Dag::new();
        let (x, y) = (d.mk_var(0, 32), d.mk_var(1, 32));
        // FNeg and FAbs are sign-bit operations
        let sign = d.mk_const(32, 0x8000_0000);
        let nx = d.mk_fneg(x);
        assert_eq!(nx, d.mk_xor(x, sign));
        assert_eq!(d.mk_fneg(nx), x);
        let ax = d.mk_fabs(x);
        assert_eq!(d.mk_fabs(nx), ax);
        // a scalar and a lane-wise vector kernel meet node for node
        let s: Vec<BvId> = (0..4).map(|i| {
            let (a, b) = (d.mk_var(10 + i, 32), d.mk_var(20 + i, 32));
            d.mk_fp(FpOpKind::FMul, 32, &[a, b])
        }).collect();
        let va = {
            let l: [BvId; 4] = std::array::from_fn(|i| d.mk_var(10 + i as u16, 32));
            vec4(&mut d, l)
        };
        let vb = {
            let l: [BvId; 4] = std::array::from_fn(|i| d.mk_var(20 + i as u16, 32));
            vec4(&mut d, l)
        };
        let lanes: [BvId; 4] = std::array::from_fn(|i| {
            let (p, q) = (lane(&mut d, va, i as u16), lane(&mut d, vb, i as u16));
            d.mk_fp(FpOpKind::FMul, 32, &[p, q])
        });
        assert_eq!(vec4(&mut d, lanes), vec4(&mut d, [s[0], s[1], s[2], s[3]]));
        // exact IEEE: a + b and b + a are different atoms (NaN payloads depend on order) and are not proven equal
        let ab = d.mk_fp(FpOpKind::FAdd, 32, &[x, y]);
        let ba = d.mk_fp(FpOpKind::FAdd, 32, &[y, x]);
        assert_ne!(ab, ba);
        assert!(matches!(prove_equiv(&mut d, &[], ab, ba, &budget()), ProofOutcome::Unknown(_)));
        // a + a is one atom whichever way it is written
        let aa = d.mk_fp(FpOpKind::FAdd, 32, &[x, x]);
        assert_eq!(aa, d.mk_fp(FpOpKind::FAdd, 32, &[x, x]));
        // a host whose NaN does not depend on order may commute
        let mut h = Dag::new();
        h.fp_nan_host = true;
        let (x, y) = (h.mk_var(0, 32), h.mk_var(1, 32));
        let ab = h.mk_fp(FpOpKind::FAdd, 32, &[x, y]);
        assert_eq!(ab, h.mk_fp(FpOpKind::FAdd, 32, &[y, x]));
        // constant float ops fold when IEEE pins the result down
        let (one, two) = (h.mk_const(32, 1f32.to_bits() as u128), h.mk_const(32, 2f32.to_bits() as u128));
        let three = h.mk_fp(FpOpKind::FAdd, 32, &[one, two]);
        assert_eq!(h.as_const(three), Some(3f32.to_bits() as u128));
        let nan = h.mk_const(32, f32::NAN.to_bits() as u128);
        let n = h.mk_fp(FpOpKind::FAdd, 32, &[nan, one]);
        assert_eq!(h.as_const(n), None);
    }

    #[test]
    fn float_eval_is_exact_or_absent() {
        let mut d = Dag::new();
        let (x, y) = (d.mk_var(0, 32), d.mk_var(1, 32));
        let minlt = d.mk_fp(FpOpKind::FMinLt, 32, &[x, y]);
        let lt = d.mk_fp(FpOpKind::FCmp(crate::rir::Cond::Lt), 1, &[x, y]);
        let ne = d.mk_fp(FpOpKind::FCmp(crate::rir::Cond::Ne), 1, &[x, y]);
        let toi = d.mk_fp(FpOpKind::FToI { dst_bits: 32, signed: true }, 32, &[x]);
        let nan = f32::NAN.to_bits() as u128;
        let one = 1f32.to_bits() as u128;
        let e = env(&[(0, nan), (1, one)]);
        // minss returns its second operand when unordered
        assert_eq!(d.eval(minlt, &e), Some(one));
        assert_eq!(d.eval(lt, &e), Some(0));
        assert_eq!(d.eval(ne, &e), Some(1));
        assert_eq!(d.eval(toi, &e), None);
        let e = env(&[(0, (-7.9f32).to_bits() as u128), (1, one)]);
        assert_eq!(d.eval(toi, &e), Some(mask(32) - 6));
        let e = env(&[(0, 3e9f32.to_bits() as u128), (1, one)]);
        assert_eq!(d.eval(toi, &e), None);
        let i = d.mk_var(2, 64);
        let itof = d.mk_fp(FpOpKind::IToF { src_bits: 64, signed: false }, 32, &[i]);
        assert_eq!(d.eval(itof, &env(&[(2, u64::MAX as u128)])), Some((u64::MAX as f32).to_bits() as u128));
    }

    // ---- constant division

    /// The textbook unsigned multiplier for x / d at n bits: the least s with
    /// m = ceil(2^(n+s) / d) and m·d − 2^(n+s) <= 2^s (an m of 2^n or more needs the add-correction form)
    fn umagic(n: u32, d: u128) -> (u128, u32) {
        (0..=n)
            .find_map(|s| {
                let l = n + s;
                let m = (1u128 << l).div_ceil(d);
                (m * d - (1u128 << l) <= 1u128 << s).then_some((m, s))
            })
            .unwrap()
    }

    /// `x / d` as compilers emit it: multiply-high, shift, and the halving add when the
    /// multiplier needs n + 1 bits; `dm` nudges the multiplier
    fn emit_udiv(d: &mut Dag, x: BvId, n: u32, div: u128, dm: i128) -> BvId {
        let (m, s) = umagic(n, div);
        let m = (m as i128 + dm) as u128;
        if m >> n == 0 {
            let mc = d.mk_const(n as u16, m);
            let hi = d.mk_umulhi(x, mc);
            let sc = d.mk_const(n as u16, s as u128);
            d.mk_lshr(hi, sc)
        } else {
            let mc = d.mk_const(n as u16, m - (1 << n));
            let t = d.mk_umulhi(x, mc);
            let u = d.mk_sub(x, t);
            let one = d.mk_const(n as u16, 1);
            let v = d.mk_lshr(u, one);
            let w = d.mk_add(v, t);
            let sc = d.mk_const(n as u16, s as u128 - 1);
            d.mk_lshr(w, sc)
        }
    }

    /// What [`emit_udiv`] computes, in plain integers
    fn int_udiv(x: u128, n: u32, div: u128, dm: i128) -> u128 {
        let (m, s) = umagic(n, div);
        let m = (m as i128 + dm) as u128;
        if m >> n == 0 {
            (x * m) >> (n + s)
        } else {
            let t = (x * (m - (1 << n))) >> n;
            (((x - t) >> 1) + t) >> (s - 1)
        }
    }

    /// The textbook signed multiplier: s from ceil(log2 d) up, m = ceil(2^(n−1+s) / d), the
    /// first m that 2^s does not divide
    fn smagic(n: u32, d: u128) -> (u128, u32) {
        let mut s = 128 - (d - 1).leading_zeros();
        loop {
            let l = n - 1 + s;
            let m = (1u128 << l).div_ceil(d);
            if m % (1 << s) != 0 {
                return (m, l);
            }
            s += 1;
        }
    }

    fn emit_sdiv(d: &mut Dag, x: BvId, n: u32, div: i128, dm: i128) -> BvId {
        let (m, l) = smagic(n, div.unsigned_abs());
        let m = (m as i128 + dm) as u128;
        let w = n as u16;
        let mc = d.mk_const(w, m);
        let mut t = d.mk_smulhi(x, mc);
        if m >> (n - 1) != 0 {
            t = d.mk_add(t, x);
        }
        let sh = d.mk_const(w, (l - n) as u128);
        let t = d.mk_ashr(t, sh);
        let top = d.mk_const(w, n as u128 - 1);
        let sign = d.mk_lshr(x, top);
        let q = d.mk_add(t, sign);
        if div < 0 {
            d.mk_neg(q)
        } else {
            q
        }
    }

    fn int_sdiv(x: i128, n: u32, div: i128, dm: i128) -> i128 {
        let (m, l) = smagic(n, div.unsigned_abs());
        let m = m as i128 + dm;
        let q = ((x * m) >> l) + (x < 0) as i128;
        if div < 0 {
            -q
        } else {
            q
        }
    }

    fn probes(n: u32, div: u128) -> Vec<u128> {
        let top = mask(n as u16);
        let mut v = vec![0, 1, div - 1, div, div + 1, top, top - 1, top / div * div, top / div * div - 1, top >> 1, (top >> 1) + 1];
        let mut r = 0x2545_f491_4f6c_dd1du128;
        for k in 1..200u128 {
            r = r.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(k) & top;
            v.extend([r, r / div * div, (r / div * div).wrapping_sub(1) & top]);
        }
        v
    }

    #[test]
    fn magic_unsigned_division_proven_and_off_by_one_refuted() {
        for n in [32u32, 64] {
            for div in [3u128, 5, 7, 10, 100, 1000, 641, 0x7fff_ffff] {
                // the emitted sequence really divides
                for x in probes(n, div) {
                    assert_eq!(int_udiv(x, n, div, 0), x / div, "{}-bit x / {} at {}", n, div, x);
                }
                let mut d = Dag::new();
                let x = d.mk_var(0, n as u16);
                let dc = d.mk_const(n as u16, div);
                let want = d.mk_udiv(x, dc);
                let got = emit_udiv(&mut d, x, n, div, 0);
                assert_eq!(got, want, "{}-bit x / {} not recognized", n, div);
                assert_eq!(prove_equiv(&mut d, &[], got, want, &budget()), ProofOutcome::Proven);
                // one below the multiplier: rejected, then refuted by concrete inputs
                let bad = emit_udiv(&mut d, x, n, div, -1);
                assert_ne!(bad, want);
                let c = refuted(&mut d, &[], bad, want);
                let xv = c.input(0).unwrap();
                assert_eq!(c.lhs, int_udiv(xv, n, div, -1));
                assert_eq!(c.rhs, xv / div);
            }
        }
        // the add-correction form is the one taken for 7
        assert!(umagic(32, 7).0 >> 32 != 0 && umagic(64, 7).0 >> 64 != 0);
    }

    #[test]
    fn magic_signed_division_proven_and_off_by_one_refuted() {
        for n in [32u32, 64] {
            for div in [3i128, 5, 7, 10, 100, 1000, -3, -7, -1000] {
                let half = 1i128 << (n - 1);
                for x in probes(n, div.unsigned_abs()) {
                    let xs = to_signed(x, n as u16);
                    let want = xs / div;
                    assert_eq!(int_sdiv(xs, n, div, 0), want, "{}-bit {} / {}", n, xs, div);
                }
                assert_eq!(int_sdiv(-half, n, div, 0), -half / div);
                let mut d = Dag::new();
                let x = d.mk_var(0, n as u16);
                let dc = d.mk_const(n as u16, div as u128 & mask(n as u16));
                let want = d.mk_sdiv(x, dc);
                let got = emit_sdiv(&mut d, x, n, div, 0);
                assert_eq!(got, want, "{}-bit x / {} not recognized", n, div);
                let bad = emit_sdiv(&mut d, x, n, div, -1);
                assert_ne!(bad, want);
                refuted(&mut d, &[], bad, want);
            }
        }
    }

    #[test]
    fn magic_u8_matches_brute_force() {
        for div in 2u128..=255 {
            let mut d = Dag::new();
            let x = d.mk_var(0, 8);
            let dc = d.mk_const(8, div);
            let want = d.mk_udiv(x, dc);
            for s in 0..=8u32 {
                let l = 8 + s;
                let c = (1u128 << l).div_ceil(div);
                for m in [c.wrapping_sub(1), c, c + 1] {
                    if m == 0 || m >> 9 != 0 || (m >> 8 != 0 && s == 0) {
                        continue;
                    }
                    let (q, truth) = if m >> 8 == 0 {
                        let mc = d.mk_const(8, m);
                        let hi = d.mk_umulhi(x, mc);
                        let sc = d.mk_const(8, s as u128);
                        (d.mk_lshr(hi, sc), (0..256u128).all(|v| (v * m) >> l == v / div))
                    } else {
                        let mc = d.mk_const(8, m - 256);
                        let t = d.mk_umulhi(x, mc);
                        let u = d.mk_sub(x, t);
                        let one = d.mk_const(8, 1);
                        let v = d.mk_lshr(u, one);
                        let w = d.mk_add(v, t);
                        let sc = d.mk_const(8, s as u128 - 1);
                        (d.mk_lshr(w, sc), (0..256u128).all(|v| (v * m) >> l == v / div))
                    };
                    assert_eq!(q == want, truth, "x / {} with m {} s {}", div, m, s);
                    // whatever the matcher decides, the normalized term computes the sequence
                    for v in (0..256u128).step_by(15) {
                        assert_eq!(d.eval(q, &env(&[(0, v)])), Some((v * m) >> l), "x / {} with m {} s {} at {}", div, m, s, v);
                    }
                }
            }
        }
    }

    #[test]
    fn magic_i8_is_sound_against_brute_force() {
        let mut textbook = 0;
        // (a power of two has no textbook multiplier: it divides by shifting)
        for div in (-127i128..=127).filter(|d| d.abs() >= 2 && !d.unsigned_abs().is_power_of_two()) {
            let mut d = Dag::new();
            let x = d.mk_var(0, 8);
            let dc = d.mk_const(8, div as u128 & 0xff);
            let want = d.mk_sdiv(x, dc);
            for l in 8..=16u32 {
                let c = (1u128 << l).div_ceil(div.unsigned_abs());
                for m in [c - 1, c, c + 1] {
                    if m == 0 || m >> 8 != 0 {
                        continue;
                    }
                    let mc = d.mk_const(8, m);
                    let mut t = d.mk_smulhi(x, mc);
                    if m >> 7 != 0 {
                        t = d.mk_add(t, x);
                    }
                    let sh = d.mk_const(8, (l - 8) as u128);
                    let t = d.mk_ashr(t, sh);
                    let seven = d.mk_const(8, 7);
                    let sign = d.mk_lshr(x, seven);
                    let q = d.mk_add(t, sign);
                    let q = if div < 0 { d.mk_neg(q) } else { q };
                    let truth = (-128i128..128).all(|v| {
                        let r = ((v * m as i128) >> l) + (v < 0) as i128;
                        let r = if div < 0 { -r } else { r };
                        to_signed(r as u128 & 0xff, 8) == v / div
                    });
                    if q == want {
                        assert!(truth, "accepted a wrong x / {} with m {} l {}", div, m, l);
                    }
                    if (m, l) == smagic(8, div.unsigned_abs()) {
                        assert_eq!(q, want, "textbook x / {} not recognized", div);
                        textbook += 1;
                    }
                }
            }
        }
        assert_eq!(textbook, 2 * 120);
    }

    // ---- stage 3

    #[test]
    fn bit_tricks_proven() {
        let mut d = Dag::new();
        let (x, y) = (d.mk_var(0, 32), d.mk_var(1, 32));
        let one = d.mk_const(32, 1);
        // x & −x isolates the lowest set bit
        let nx = d.mk_neg(x);
        let lowest = d.mk_and(x, nx);
        let tz = d.mk_ctz(x);
        let bit = d.mk_shl(one, tz);
        proven(&mut d, &[], lowest, bit);
        // (x | y) − (x & y) = x ^ y
        let o = d.mk_or(x, y);
        let a = d.mk_and(x, y);
        let l = d.mk_sub(o, a);
        let r = d.mk_xor(x, y);
        proven(&mut d, &[], l, r);
        // branchless unsigned min and signed max
        let lt = d.mk_ult(x, y);
        let m = d.mk_zext(lt, 32);
        let mask_lt = d.mk_neg(m);
        let xy = d.mk_xor(x, y);
        let sel = d.mk_and(xy, mask_lt);
        let min = d.mk_xor(y, sel);
        let want = d.mk_ite(lt, x, y);
        proven(&mut d, &[], min, want);
        let slt = d.mk_slt(x, y);
        let sm = d.mk_sext(slt, 32);
        let sel = d.mk_and(xy, sm);
        let max = d.mk_xor(x, sel);
        let want = d.mk_ite(slt, y, x);
        proven(&mut d, &[], max, want);
        // bswap(bswap(x)) = x
        let b1 = d.mk_bswap(x);
        let b2 = d.mk_bswap(b1);
        proven(&mut d, &[], b2, x);
        // popcnt(x) + popcnt(!x) = 32
        let p = d.mk_popcnt(x);
        let n = d.mk_not(x);
        let q = d.mk_popcnt(n);
        let s = d.mk_add(p, q);
        let c32 = d.mk_const(32, 32);
        assert_eq!(s, c32);
        assert_eq!(prove_equiv(&mut d, &[], s, c32, &budget()), ProofOutcome::Proven);
        // ctz(x) = popcnt(!x & (x − 1)); clz(x) = ctz(bitrev(x))
        let xm1 = d.mk_sub(x, one);
        let t = d.mk_and(n, xm1);
        let pc = d.mk_popcnt(t);
        proven(&mut d, &[], tz, pc);
        let lz = d.mk_clz(x);
        let rv = d.mk_bitrev(x);
        let tzr = d.mk_ctz(rv);
        proven(&mut d, &[], lz, tzr);
        // rotl(x, k) = (x << k) | (x >> (32 − k)) = (x << k) | (x >> (−k & 31)) for 0 < k < 32
        let k = d.mk_var(2, 32);
        let zero = d.mk_const(32, 0);
        let c31 = d.mk_const(32, 31);
        let pre = [d.mk_ult(zero, k), d.mk_ult(k, c32)];
        let shl = d.mk_shl(x, k);
        let back = d.mk_sub(c32, k);
        let shr = d.mk_lshr(x, back);
        let rot1 = d.mk_or(shl, shr);
        let nk = d.mk_neg(k);
        let nk31 = d.mk_and(nk, c31);
        let shr2 = d.mk_lshr(x, nk31);
        let rot2 = d.mk_or(shl, shr2);
        proven(&mut d, &pre, rot1, rot2);
        // without the bound they differ at k = 32 + j
        let c = refuted(&mut d, &[], rot1, rot2);
        assert!(c.input(2).unwrap() >= 32);
    }

    #[test]
    fn swar_lane_add_matches_byte_adds() {
        let mut d = Dag::new();
        let (a, b) = (d.mk_var(0, 128), d.mk_var(1, 128));
        let low7 = d.mk_const(128, 0x7f7f_7f7f_7f7f_7f7f_7f7f_7f7f_7f7f_7f7f);
        let high = d.mk_const(128, 0x8080_8080_8080_8080_8080_8080_8080_8080);
        let (al, bl) = (d.mk_and(a, low7), d.mk_and(b, low7));
        let s = d.mk_add(al, bl);
        let ab = d.mk_xor(a, b);
        let carry = d.mk_and(ab, high);
        let swar = d.mk_xor(s, carry);
        let mut lanes = None;
        for i in (0..16).rev() {
            let (x, y) = (d.mk_extract(a, 8 * i, 8), d.mk_extract(b, 8 * i, 8));
            let s = d.mk_add(x, y);
            lanes = Some(match lanes {
                None => s,
                Some(hi) => d.mk_concat(hi, s),
            });
        }
        proven(&mut d, &[], swar, lanes.unwrap());
    }

    /// The SWAR population count of a 32-bit `x` (pair, nibble and byte sums, then a multiply)
    fn swar_popcount(d: &mut Dag, x: BvId) -> BvId {
        let c = |d: &mut Dag, v: u128| d.mk_const(32, v);
        let (one, two, four, c24) = (c(d, 1), c(d, 2), c(d, 4), c(d, 24));
        let (m1, m2, m4, h01) = (c(d, 0x5555_5555), c(d, 0x3333_3333), c(d, 0x0f0f_0f0f), c(d, 0x0101_0101));
        let s1 = d.mk_lshr(x, one);
        let s1 = d.mk_and(s1, m1);
        let v = d.mk_sub(x, s1);
        let lo = d.mk_and(v, m2);
        let s2 = d.mk_lshr(v, two);
        let hi = d.mk_and(s2, m2);
        let v = d.mk_add(lo, hi);
        let s4 = d.mk_lshr(v, four);
        let v = d.mk_add(v, s4);
        let v = d.mk_and(v, m4);
        let v = d.mk_mul(v, h01);
        d.mk_lshr(v, c24)
    }

    #[test]
    fn swar_popcount_and_bzhi_proven() {
        let mut d = Dag::new();
        let x = d.mk_var(0, 32);
        let swar = swar_popcount(&mut d, x);
        let pc = d.mk_popcnt(x);
        proven(&mut d, &[], swar, pc);
        // bzhi(x, n) = (x << (32 − n)) >> (32 − n) for 0 < n < 32
        let c = |d: &mut Dag, v: u128| d.mk_const(32, v);
        let one = c(&mut d, 1);
        let n = d.mk_var(1, 32);
        let (zero, c32) = (c(&mut d, 0), c(&mut d, 32));
        let pre = [d.mk_ult(zero, n), d.mk_ult(n, c32)];
        let bit = d.mk_shl(one, n);
        let lowmask = d.mk_sub(bit, one);
        let bzhi = d.mk_and(x, lowmask);
        let k = d.mk_sub(c32, n);
        let up = d.mk_shl(x, k);
        let down = d.mk_lshr(up, k);
        proven(&mut d, &pre, bzhi, down);
    }

    #[test]
    fn edge_bugs_caught_with_exact_inputs() {
        let mut d = Dag::new();
        let x = d.mk_var(0, 32);
        let zero = d.mk_const(32, 0);
        // |x| >= 0 fails only at the minimum
        let neg = d.mk_slt(x, zero);
        let nx = d.mk_neg(x);
        let abs = d.mk_ite(neg, nx, x);
        let below = d.mk_slt(abs, zero);
        let f = d.mk_bool(false);
        let c = refuted(&mut d, &[], below, f);
        assert_eq!(c.input(0), Some(0x8000_0000));
        // a single wrong input, hidden behind an xor so no constant names it
        let k1 = d.mk_const(32, 0x5a5a_5a5a);
        let k2 = d.mk_const(32, 0xdead_beef ^ 0x5a5a_5a5a);
        let h = d.mk_xor(x, k1);
        let hit = d.mk_eq(h, k2);
        let one = d.mk_const(32, 1);
        let x1 = d.mk_add(x, one);
        let buggy = d.mk_ite(hit, x1, x);
        let c = refuted(&mut d, &[], buggy, x);
        assert_eq!(c.input(0), Some(0xdead_beef));
        // check_unsat agrees
        match check_unsat(&mut d, hit, &budget()) {
            ProofOutcome::Counterexample(c) => assert_eq!(c.input(0), Some(0xdead_beef)),
            other => panic!("{:?}", other),
        }
        let nonneg = d.mk_not(neg);
        let never = d.mk_and(hit, nonneg);
        assert_eq!(check_unsat(&mut d, never, &budget()), ProofOutcome::Proven);
    }

    #[test]
    fn simd_over_read_caught_symbolically() {
        let mut d = Dag::new();
        let off = d.mk_var(0, 64);
        let len = d.mk_var(1, 64);
        let c15 = d.mk_const(64, 15);
        let c16 = d.mk_const(64, 16);
        // a 16-byte load at any in-bounds, 16-aligned offset of a 15-byte slice
        let in_bounds = d.mk_ult(off, c15);
        let c15m = d.mk_const(64, 15);
        let low = d.mk_and(off, c15m);
        let zero = d.mk_const(64, 0);
        let aligned = d.mk_eq(low, zero);
        let safe = d.assert_safe_access(off, 16, c15);
        let t = d.mk_bool(true);
        let c = refuted(&mut d, &[in_bounds, aligned], safe, t);
        assert_eq!(c.input(0), Some(0));
        // the loop guard `off < len − 15` with `len >= 16` keeps every 16-byte access in bounds
        let lm = d.mk_sub(len, c15);
        let guard = d.mk_ult(off, lm);
        let big = d.mk_ule(c16, len);
        let safe = d.assert_safe_access(off, 16, len);
        proven(&mut d, &[guard, big], safe, t);
        // ... but not when len may be below 16 (the subtraction wraps)
        refuted(&mut d, &[guard], safe, t);
    }

    #[test]
    fn memory_regions_and_stores() {
        let mut d = Dag::new();
        let buf = d.add_region(100, 8);
        let other = d.add_region(200, 8);
        let (p, q) = (d.mk_var(0, 64), d.mk_var(1, 64));
        let (a, b) = (d.mk_var(2, 8), d.mk_var(3, 8));
        let v32 = d.mk_var(4, 32);
        // a load sees the store at its own offset, looks past stores elsewhere and to other regions
        let m1 = d.mk_store(MemId::INIT, SymPtr { region: buf, off: p }, v32);
        assert_eq!(d.mk_load(m1, SymPtr { region: buf, off: p }, 4), v32);
        let c4 = d.mk_const(64, 4);
        let p4 = d.mk_add(p, c4);
        let past = d.mk_load(m1, SymPtr { region: buf, off: p4 }, 2);
        assert_eq!(past, d.mk_load(MemId::INIT, SymPtr { region: buf, off: p4 }, 2));
        let c2 = d.mk_const(64, 2);
        let p2 = d.mk_add(p, c2);
        let mid = d.mk_load(m1, SymPtr { region: buf, off: p2 }, 2);
        assert_eq!(mid, d.mk_extract(v32, 16, 16));
        let m2 = d.mk_store(m1, SymPtr { region: other, off: p }, a);
        assert_eq!(d.mk_load(m2, SymPtr { region: buf, off: p }, 4), v32);
        // constant offsets of the initial memory are its bytes
        let c1 = d.mk_const(64, 1);
        let init = d.mk_load(MemId::INIT, SymPtr { region: buf, off: c1 }, 2);
        let (b1, b2) = (d.mk_var(101, 8), d.mk_var(102, 8));
        assert_eq!(init, d.mk_concat(b2, b1));
        // two stores whose offsets may meet: the later one wins where they do
        let ma = d.mk_store(MemId::INIT, SymPtr { region: buf, off: p }, a);
        let mb = d.mk_store(ma, SymPtr { region: buf, off: q }, b);
        let rd = d.mk_load(mb, SymPtr { region: buf, off: p }, 1);
        let same = d.mk_eq(p, q);
        let want = d.mk_ite(same, b, a);
        proven(&mut d, &[], rd, want);
        let c = refuted(&mut d, &[], rd, a);
        assert_eq!(c.input(0), c.input(1));
        let ne = d.mk_ne(p, q);
        proven(&mut d, &[ne], rd, a);
        // a load at a symbolic offset reads the region's bytes (0 past its end) unless a store
        // at a constant offset covers it
        let c3 = d.mk_const(64, 3);
        let m3 = d.mk_store(MemId::INIT, SymPtr { region: buf, off: c3 }, a);
        let r3 = d.mk_load(m3, SymPtr { region: buf, off: q }, 1);
        let r0 = d.mk_load(MemId::INIT, SymPtr { region: buf, off: q }, 1);
        let not3 = d.mk_ne(q, c3);
        proven(&mut d, &[not3], r3, r0);
        let c = refuted(&mut d, &[], r3, r0);
        assert_eq!(c.input(1), Some(3));
        assert_eq!(d.eval(r0, &env(&[(1, 9)])), Some(0));
    }

    #[test]
    fn budgets_fail_closed() {
        let mut d = Dag::new();
        let x = d.mk_var(0, 32);
        let s = swar_popcount(&mut d, x);
        let p = d.mk_popcnt(x);
        let tiny = ProofBudget { max_aig_nodes: 64, ..budget() };
        assert_eq!(prove_equiv(&mut d, &[], s, p, &tiny), ProofOutcome::Unknown(UnknownReason::AigNodes));
        let one_conflict = ProofBudget { max_conflicts: 1, ..budget() };
        assert_eq!(prove_equiv(&mut d, &[], s, p, &one_conflict), ProofOutcome::Unknown(UnknownReason::Conflicts));
        assert_eq!(prove_equiv(&mut d, &[], s, p, &budget()), ProofOutcome::Proven);
        // 32-bit multiplication is associative, and far too hard to show in a millisecond
        let (y, z) = (d.mk_var(1, 32), d.mk_var(2, 32));
        let xy = d.mk_mul(x, y);
        let l = d.mk_mul(xy, z);
        let yz = d.mk_mul(y, z);
        let r = d.mk_mul(x, yz);
        assert_ne!(l, r);
        let quick = ProofBudget { max_conflicts: u64::MAX, deadline: Duration::from_millis(1), ..budget() };
        let t = Instant::now();
        assert_eq!(prove_equiv(&mut d, &[], l, r, &quick), ProofOutcome::Unknown(UnknownReason::Deadline));
        assert!(t.elapsed() < Duration::from_secs(2), "the deadline did not stop the search");
        // without a clock the work alone ends it, at the same place every time
        let work = ProofBudget { max_conflicts: 200, ..ProofBudget::deterministic() };
        for _ in 0..2 {
            assert_eq!(prove_equiv(&mut d, &[], l, r, &work), ProofOutcome::Unknown(UnknownReason::Conflicts));
        }
        assert_eq!(prove_equiv(&mut d, &[], s, p, &ProofBudget::deterministic()), ProofOutcome::Proven);
    }

    // ---- every stage against the concrete semantics

    #[derive(Clone, Copy)]
    enum Op {
        Bin(u8),
        Un(u8),
        Slice(u16, u16, bool),
        Cat(u16),
        Ite(u8),
        WithConst(u8, u128),
    }

    /// A random straight-line program over `w`-bit values, built twice: raw and normalized
    fn random_program(d: &mut Dag, rng: &mut Rng, w: u16, steps: usize) -> (Vec<BvId>, Vec<BvId>) {
        let vars: Vec<BvId> = (0..3).map(|i| d.mk_var(w * 10 + i, w)).collect();
        let (mut raw, mut norm) = (vars.clone(), vars);
        for _ in 0..steps {
            let pick = |rng: &mut Rng, n: usize| (rng.next() % n as u64) as usize;
            let op = match rng.next() % 6 {
                0 | 1 => Op::Bin((rng.next() % 13) as u8),
                2 => Op::Un((rng.next() % 6) as u8),
                3 => {
                    let lo = (rng.next() % w as u64) as u16;
                    let len = 1 + (rng.next() % (w - lo) as u64) as u16;
                    Op::Slice(lo, len, rng.next() & 1 == 1)
                }
                4 if w > 1 => Op::Cat(1 + (rng.next() % (w - 1) as u64) as u16),
                4 => Op::Ite((rng.next() % 3) as u8),
                _ if rng.next() & 1 == 1 => Op::Ite((rng.next() % 3) as u8),
                _ => Op::WithConst((rng.next() % 4) as u8, rng.wide() & mask(w) >> (rng.next() % w as u64)),
            };
            let (i, j, k, l) = (pick(rng, raw.len()), pick(rng, raw.len()), pick(rng, raw.len()), pick(rng, raw.len()));
            let build = |d: &mut Dag, v: &[BvId], normalize: bool| -> BvId {
                let mk = |d: &mut Dag, n: BvNode| if normalize { d.mk(n) } else { d.intern_raw(n) };
                let (a, b) = (v[i], v[j]);
                match op {
                    Op::Bin(o) => {
                        let n = [BvNode::Add(a, b), BvNode::Sub(a, b), BvNode::Mul(a, b), BvNode::UDiv(a, b), BvNode::SDiv(a, b), BvNode::URem(a, b), BvNode::SRem(a, b), BvNode::And(a, b), BvNode::Or(a, b), BvNode::Xor(a, b), BvNode::Shl(a, b), BvNode::LShr(a, b), BvNode::AShr(a, b)][o as usize];
                        mk(d, n)
                    }
                    Op::Un(o) => {
                        let n = match o {
                            0 => BvNode::Not(a),
                            1 => BvNode::Popcnt(a),
                            2 => BvNode::Clz(a),
                            3 => BvNode::Ctz(a),
                            4 if w % 8 == 0 => BvNode::Bswap(a),
                            _ => BvNode::BitRev(a),
                        };
                        mk(d, n)
                    }
                    Op::Slice(lo, len, signed) => {
                        let e = mk(d, BvNode::Extract { src: a, lo, width: len });
                        mk(d, if signed { BvNode::SExt { src: e, width: w } } else { BvNode::ZExt { src: e, width: w } })
                    }
                    Op::Cat(k) => {
                        let hi = mk(d, BvNode::Extract { src: a, lo: 0, width: w - k });
                        let lo = mk(d, BvNode::Extract { src: b, lo: w - k, width: k });
                        mk(d, BvNode::Concat(hi, lo))
                    }
                    Op::Ite(c) => {
                        let cond = mk(d, [BvNode::Eq(a, b), BvNode::ULt(a, b), BvNode::SLt(a, b)][c as usize]);
                        mk(d, BvNode::Ite { cond, then_v: v[k], else_v: v[l] })
                    }
                    Op::WithConst(o, c) => {
                        let c = mk(d, BvNode::Const { width: w, val: c });
                        let n = [BvNode::And(a, c), BvNode::Mul(a, c), BvNode::Add(a, c), BvNode::LShr(a, c)][o as usize];
                        mk(d, n)
                    }
                }
            };
            let r = build(d, &raw, false);
            let n = build(d, &norm, true);
            raw.push(r);
            norm.push(n);
        }
        (raw, norm)
    }

    #[test]
    fn normalization_and_known_bits_match_semantics() {
        let mut rng = Rng(7);
        for &w in &[1u16, 5, 8, 13, 32, 64, 128] {
            for _ in 0..12 {
                let mut d = Dag::new();
                let (raw, norm) = random_program(&mut d, &mut rng, w, 24);
                let roots: Vec<BvId> = raw.iter().chain(&norm).copied().collect();
                let mut ev = ConeEval::new(&d, &roots);
                let all = d.cone(&roots);
                for p in 0..48 {
                    let e: HashMap<u16, u128> = (0..3).map(|i| (w * 10 + i, pattern(&mut rng, &[], (p / 24) as u32, p, i as usize, w))).collect();
                    ev.run(&e);
                    for (&r, &n) in raw.iter().zip(&norm) {
                        assert_eq!(ev.get(r), ev.get(n), "width {}: {:?} vs {:?} under {:?}", w, d.node(r), d.node(n), e);
                    }
                    for &id in &all {
                        let (v, k) = (ev.get(id).unwrap(), d.known(id));
                        assert!(v & k.zero == 0 && v & k.one == k.one, "known bits of {:?} wrong at {}", d.node(id), v);
                    }
                }
            }
        }
    }

    #[test]
    fn aig_matches_semantics() {
        let mut rng = Rng(11);
        for &w in &[1u16, 7, 8, 16, 32] {
            for _ in 0..6 {
                let mut d = Dag::new();
                let (_, norm) = random_program(&mut d, &mut rng, w, 12);
                let b = aig::blast(&d, &norm, 1 << 20).unwrap();
                let words = sim_words(&b, &[], &mut rng, 0);
                let sim = b.aig.simulate(&words);
                let mut ev = ConeEval::new(&d, &norm);
                for p in 0..64 {
                    let e = b.env(|l| Aig::lit_value(&sim, l) >> p & 1 == 1);
                    ev.run(&e);
                    for (k, &root) in norm.iter().enumerate() {
                        let bits = b.outs[k].iter().enumerate().fold(0u128, |acc, (i, &l)| acc | ((Aig::lit_value(&sim, l) >> p & 1) as u128) << i);
                        assert_eq!(Some(bits), ev.get(root), "width {} pattern {}: {:?}", w, p, d.node(root));
                    }
                }
            }
        }
    }

    // ---- lifted machine code

    /// The x86-64 code and the AArch64 words lifted into one dag over shared inputs (rdi, rsi
    /// as x0, x1; xmm and v registers share their variables already), `setup` adding regions to
    /// both entry states first
    fn lift_pair(d: &mut Dag, x64: &[u8], arm: &[u32], setup: impl FnOnce(&mut Dag, &mut SymState, &mut SymState)) -> (Vec<Leaf>, Vec<Leaf>) {
        let mut x = lift_x64::entry_state(d);
        let mut a = lift_arm64::entry_state(d);
        (a.gpr[0], a.gpr[1]) = (x.gpr[7], x.gpr[6]);
        setup(d, &mut x, &mut a);
        let words: Vec<u8> = arm.iter().flat_map(|w| w.to_le_bytes()).collect();
        let lx = lift_x64::lift(d, x, x64, &LiftLimits::default()).unwrap();
        let la = lift_arm64::lift(d, a, &words, &LiftLimits::default()).unwrap();
        (lx, la)
    }

    /// General register `r` over every path
    fn gpr_out(d: &mut Dag, leaves: &[Leaf], r: usize) -> BvId {
        merge_leaves(d, leaves, |_, st| match st.gpr[r] {
            Val::Bits(b) => b,
            Val::Ptr(_) => panic!("a pointer where a result was expected"),
        })
        .unwrap()
    }

    /// Equal outright or proven equal
    #[track_caller]
    fn equivalent(d: &mut Dag, lhs: BvId, rhs: BvId) {
        if lhs != rhs {
            assert_eq!(prove_equiv(d, &[], lhs, rhs, &budget()), ProofOutcome::Proven);
        }
    }

    const RET: u32 = 0xD65F_03C0;

    #[test]
    fn x64_and_arm64_sequences_agree() {
        // unsigned minimum: mov rax, rsi; cmp rdi, rsi; cmovb rax, rdi; ret
        // against cmp x0, x1; csel x0, x0, x1, lo; ret
        let umin_x = [0x48, 0x89, 0xF0, 0x48, 0x39, 0xF7, 0x48, 0x0F, 0x42, 0xC7, 0xC3];
        let mut d = Dag::new();
        let (lx, la) = lift_pair(&mut d, &umin_x, &[0xEB01_001F, 0x9A81_3000, RET], |_, _, _| {});
        let (rx, ra) = (gpr_out(&mut d, &lx, 0), gpr_out(&mut d, &la, 0));
        equivalent(&mut d, rx, ra);
        // csel on hi is the maximum: refuted, with a counterexample that separates them
        let mut d = Dag::new();
        let (lx, la) = lift_pair(&mut d, &umin_x, &[0xEB01_001F, 0x9A81_8000, RET], |_, _, _| {});
        let (rx, ra) = (gpr_out(&mut d, &lx, 0), gpr_out(&mut d, &la, 0));
        let c = refuted(&mut d, &[], rx, ra);
        assert_ne!(c.input(VAR_GPR + 7), c.input(VAR_GPR + 6));

        // absolute value through a branch: mov rax, rdi; test rdi, rdi; jns +3; neg rax; ret
        // against cmp x0, #0; cneg x0, x0, lt; ret
        let mut d = Dag::new();
        let abs_x = [0x48, 0x89, 0xF8, 0x48, 0x85, 0xFF, 0x79, 0x03, 0x48, 0xF7, 0xD8, 0xC3];
        let (lx, la) = lift_pair(&mut d, &abs_x, &[0xF100_001F, 0xDA80_A400, RET], |_, _, _| {});
        assert_eq!((lx.len(), la.len()), (2, 1));
        let (rx, ra) = (gpr_out(&mut d, &lx, 0), gpr_out(&mut d, &la, 0));
        equivalent(&mut d, rx, ra);
        // ... and branch-free: mov rax, rdi; neg rax; cmovs rax, rdi; ret
        let mut d = Dag::new();
        let abs_cmov = [0x48, 0x89, 0xF8, 0x48, 0xF7, 0xD8, 0x48, 0x0F, 0x48, 0xC7, 0xC3];
        let (lx, la) = lift_pair(&mut d, &abs_cmov, &[0xF100_001F, 0xDA80_A400, RET], |_, _, _| {});
        let (rx, ra) = (gpr_out(&mut d, &lx, 0), gpr_out(&mut d, &la, 0));
        equivalent(&mut d, rx, ra);

        // a byte swap of a loaded word from one buffer both runs share:
        // mov rax, [rdi + 8]; bswap rax; ret against ldr x0, [x0, #8]; rev x0, x0; ret
        let mut d = Dag::new();
        let bswap_x = [0x48, 0x8B, 0x47, 0x08, 0x48, 0x0F, 0xC8, 0xC3];
        let (lx, la) = lift_pair(&mut d, &bswap_x, &[0xF940_0400, 0xDAC0_0C00, RET], |d, x, a| {
            let len = d.mk_const(64, 16);
            let buf = x.add_region(d, VAR_FREE, 16, len, false, 8);
            a.share_region(buf, x.regions[buf as usize].unwrap());
            x.gpr[7] = SymState::region_ptr(d, buf);
            a.gpr[0] = x.gpr[7];
        });
        let (rx, ra) = (gpr_out(&mut d, &lx, 0), gpr_out(&mut d, &la, 0));
        equivalent(&mut d, rx, ra);
        for st in [&lx[0].state, &la[0].state] {
            assert!(st.mem_safety.iter().all(|&s| d.as_const(s) == Some(1)), "a constant in-bounds access needs no proof");
        }

        // vectors: pshufd xmm0, xmm0, 0x4e against ext v0.16b, v0.16b, v0.16b, #8 (swap halves),
        // punpckldq xmm0, xmm1 against zip1 v0.4s, v0.4s, v1.4s
        for (x, a) in [(&[0x66, 0x0F, 0x70, 0xC0, 0x4E, 0xC3][..], 0x6E00_4000), (&[0x66, 0x0F, 0x62, 0xC1, 0xC3][..], 0x4E81_3800)] {
            let mut d = Dag::new();
            let (lx, la) = lift_pair(&mut d, x, &[a, RET], |_, _, _| {});
            let (vx, va) = (lx[0].state.vec[0], la[0].state.vec[0]);
            equivalent(&mut d, vx, va);
        }
    }
}
