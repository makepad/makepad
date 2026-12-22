//! Cheap, target-independent O1 optimisations on RIR. Every pass is linear
//! (or a few linear sweeps) in the function size:
//! - inlining of tiny leaf callees (bottom-up: callees are already optimised),
//! - constant folding incl. loads from immutable data (const arrays, literals),
//! - copy propagation for single-definition vregs,
//! - immediate operand forms, branch folding, jump threading, dead code removal,
//! - block re-layout so fall-through follows the hot edge.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use relax_base::zone_alloc::pass_checkpoint;
use relax_backend::analysis::{FuncAnalysis, PassMut};
use relax_backend::regalloc::{for_defs, for_uses, reachable, term_uses};
use relax_backend::dom::{idoms, dom_numbers};
use relax_backend::frame::slot_colors_used;
use relax_backend::stats::{opt_off, pass_timer, NOCAPTURE, SLOT_OPTS};
pub use crate::OptObjective;

/// RELAX_OPT_HIST: opt-pipeline cpu ns (0..6) and function counts (6..12) by optimised size
pub static HIST: [std::sync::atomic::AtomicU64; 12] = [const { std::sync::atomic::AtomicU64::new(0) }; 12];
use relax_backend::rir::*;
use relax_backend::passes::*;

pub(crate) fn simd_fast(f: &Func) -> bool {
    f.hints.contains(relax_base::hints::RelaxHints::SIMD_FAST)
}

// The numeric contract belongs to a function. Integer indexing and iterator
// helpers can still inline across this boundary. Keep floating arithmetic with
// its own policy, including an arithmetic helper exposed by bottom-up inlining.
fn compatible_float_policy(caller: &Func, callee: &Func) -> bool {
    if simd_fast(caller) == simd_fast(callee) { return true; }
    // Inline the standard float clamp with its bounds check and panic path intact.
    // Its two ordered selections introduce no arithmetic or reassociation.
    if simd_fast(caller) && matches!(callee.name.as_str(),
        "core::num::float_impls::f32::clamp" | "core::num::float_impls::f64::clamp") { return true; }
    // A wrapper for one numeric min/max has no intermediate rounding or
    // internal reduction. Keep the operation visible to its caller's recurrence.
    if simd_fast(caller) && callee.blocks.len() == 1 {
        let b = &callee.blocks[0];
        let mut ops = b.insts.iter().filter(|i| !matches!(i, Inst::Mov(..)));
        if matches!(b.term, Term::Ret(_)) && matches!(ops.next(), Some(Inst::FBin(FOp::Min | FOp::Max, ..))) && ops.next().is_none() {
            return true;
        }
    }
    !callee.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::FBin(..) | Inst::FCmp(..) | Inst::SelCmp(_, Cmp::F(..), ..)
        | Inst::VX(VX::FMul(..) | VX::FAdd(..) | VX::FSub(..), ..))))
}

pub(crate) fn hardware_fma(options: &relax_session::Options) -> bool {
    options.target.starts_with("aarch64-") || (options.target.starts_with("x86_64-") && options.cpu.avx && options.cpu.fma)
}

/// Fold the ordered compare and select left by diamond if-conversion. RIR
/// registers are mutable: the selected operands must still be the compared values.
pub(crate) fn fast_minmax_selects(f: &mut Func) -> bool {
    if !simd_fast(f) { return false; }
    let mut changed = false;
    let mut def = vec![(usize::MAX, 0); f.vregs.len()];
    for (bi, b) in f.blocks.iter_mut().enumerate() {
        for j in 0..b.insts.len() {
            let select = match b.insts[j] {
                Inst::Sel(d, c, t, e) => {
                    let (block, at) = def[c.0 as usize];
                    if block != bi { None } else if let Inst::FCmp(cc, w, _, a, z) = b.insts[at] {
                        [a,z].iter().all(|r| {
                            let (bb, k) = def[r.0 as usize];
                            bb != bi || k < at
                        }).then_some((d, cc, w, a, z, t, e))
                    } else { None }
                }
                Inst::SelCmp(d, Cmp::F(cc, w, a, z), t, e) => Some((d, cc, w, a, z, t, e)),
                _ => None,
            };
            if let Some((d, cc @ (Cond::Lt | Cond::Gt), w, a, z, t, e)) = select {
                if (t,e) == (a,z) || (t,e) == (z,a) {
                    let min = (cc == Cond::Lt) == ((t,e) == (a,z));
                    b.insts[j] = Inst::FBin(if min { FOp::MinLt } else { FOp::MaxGt }, w, d, t, e);
                    changed = true;
                }
            }
            b.insts[j].defs(|r| def[r.0 as usize] = (bi,j));
        }
    }
    if changed {
        dce(f);
        // An inlined clamp often assigns both selections to the same Rust local.
        // Give the intermediate its own name for the single-def stream planner.
        for bi in 0..f.blocks.len() {
            for j in 1..f.blocks[bi].insts.len() {
                let pair = &f.blocks[bi].insts[j - 1..=j];
                let [Inst::FBin(first, w, d, a, b), Inst::FBin(second, w2, e, l, r)] = *pair else { continue };
                if d != e || w != w2 || (d != l && d != r)
                    || !matches!((first, second), (FOp::MinLt, FOp::MaxGt) | (FOp::MaxGt, FOp::MinLt)) { continue; }
                let mid = f.vreg(if w { Cls::F64 } else { Cls::F32 });
                f.blocks[bi].insts[j - 1] = Inst::FBin(first, w, mid, a, b);
                f.blocks[bi].insts[j] = Inst::FBin(second, w, d, if l == d { mid } else { l }, if r == d { mid } else { r });
            }
        }
    }
    // The outer test of a returning clamp can still be a diamond. Speculate
    // only the ordered inner min/max. The original condition keeps the first
    // arm's priority even for reversed or unordered bounds.
    for bi in 0..f.blocks.len() {
        let b = &f.blocks[bi];
        let Term::Branch(c, t, e) = b.term else { continue };
        let Some(&Inst::FCmp(cc, w, test, x, bound)) = b.insts.last() else { continue };
        let (yes, no) = (&f.blocks[t as usize], &f.blocks[e as usize]);
        let (Term::Jump(join), Term::Jump(other)) = (&yes.term, &no.term) else { continue };
        let [Inst::Mov(out, selected)] = *yes.insts.as_slice() else { continue };
        let [Inst::FBin(op, w2, temp, limit, value), Inst::Mov(dest, src)] = *no.insts.as_slice() else { continue };
        let ret = &f.blocks[*join as usize];
        if c != test || w != w2 || bound != selected || x != value || out != dest || src != temp || join != other
            || !matches!((cc, op), (Cond::Lt, FOp::MinLt) | (Cond::Gt, FOp::MaxGt))
            || !ret.insts.is_empty() || !matches!(&ret.term, Term::Ret(v) if v.as_slice() == [out]) { continue; }
        let mid = f.vreg(if w { Cls::F64 } else { Cls::F32 });
        let b = &mut f.blocks[bi];
        b.insts.extend([Inst::FBin(op, w, mid, limit, x), Inst::Sel(out, c, bound, mid)]);
        b.pos.resize(b.insts.len(), b.term_pos);
        b.term = Term::Ret(vec![out]);
        changed = true;
    }
    if changed { f.used_features |= IrFeature::FloatFmaMinMax.bit(); }
    changed
}

/// Fold scalar identities before the stream planner reads the expression.
pub(crate) fn fast_float_folds(f: &mut Func) -> bool {
    if !simd_fast(f) {
        return false;
    }
    let mut defs = vec![0usize; f.vregs.len()];
    let mut constants = vec![None; f.vregs.len()];
    for p in &f.params {
        defs[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            i.defs(|v| defs[v.0 as usize] += 1);
            if let Inst::Fconst(d, bits, double) = *i {
                constants[d.0 as usize] = Some((bits, double));
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut reciprocals = Vec::new();
        let mut positions = Vec::new();
        for j in 0..f.blocks[bi].insts.len() {
            let Inst::FBin(op, double, d, a, b) = f.blocks[bi].insts[j] else { continue };
            let value = |v: VReg| {
                let k = v.0 as usize;
                if defs[k] != 1 {
                    return None;
                }
                let (bits, width) = constants[k]?;
                (width == double).then(|| if double { f64::from_bits(bits) } else { f32::from_bits(bits as u32) as f64 })
            };
            let (x, y) = (value(a), value(b));
            let replacement = match op {
                FOp::Add if x == Some(0.0) => Inst::Mov(d, b),
                FOp::Add | FOp::Sub if y == Some(0.0) => Inst::Mov(d, a),
                FOp::Sub if a == b => Inst::Fconst(d, 0, double),
                FOp::Mul if x == Some(0.0) || y == Some(0.0) => Inst::Fconst(d, 0, double),
                FOp::Mul if x == Some(1.0) => Inst::Mov(d, b),
                FOp::Mul if y == Some(1.0) => Inst::Mov(d, a),
                FOp::Div => {
                    let Some(c) = y.filter(|v| v.is_finite() && *v != 0.0) else { continue };
                    let bits = if double {
                        let r = 1.0 / c;
                        if !r.is_normal() {
                            continue;
                        }
                        r.to_bits()
                    } else {
                        let r = 1.0f32 / c as f32;
                        if !r.is_normal() {
                            continue;
                        }
                        u64::from(r.to_bits())
                    };
                    let r = f.vreg(if double { Cls::F64 } else { Cls::F32 });
                    let block = &mut f.blocks[bi];
                    reciprocals.push(Inst::Fconst(r, bits, double));
                    if !block.pos.is_empty() {
                        positions.push(block.pos[j]);
                    }
                    Inst::FBin(FOp::Mul, double, d, a, r)
                }
                _ => continue,
            };
            f.blocks[bi].insts[j] = replacement;
            changed = true;
        }
        if !reciprocals.is_empty() {
            f.blocks[bi].insts.splice(..0, reciprocals);
            f.blocks[bi].pos.splice(..0, positions);
        }
    }
    changed
}

/// Contract after vectorisation, also catching the scalar tail. RIR registers
/// are mutable: both factors must still hold their values at the consumer.
pub(crate) fn contract_fast_products(options: &relax_session::Options, f: &mut Func) -> bool {
    if !simd_fast(f) || !hardware_fma(options) {
        return false;
    }
    let uses = copy_use_counts(f);
    let mut defs = vec![(usize::MAX, 0); f.vregs.len()];
    let mut changed = false;
    for (bi, block) in f.blocks.iter_mut().enumerate() {
        let mut first = 0;
        for j in 0..block.insts.len() {
            let consumer = match block.insts[j] {
                Inst::FBin(op @ (FOp::Add | FOp::Sub), w, d, a, b) => Some((false, w, op == FOp::Sub, d, a, b)),
                Inst::VX(op @ (VX::FAdd(w, NanBits::Host) | VX::FSub(w, NanBits::Host)), d, a, b)
                    if matches!(w, VW::S | VW::D) =>
                {
                    Some((true, w == VW::D, matches!(op, VX::FSub(..)), d, a, b))
                }
                Inst::Call(..) | Inst::FpEnv(..) => {
                    first = j + 1;
                    None
                }
                _ => None,
            };
            if let Some((vector, double, sub, d, lhs, rhs)) = consumer {
                for (prod, c, rhs_product) in [(lhs, rhs, false), (rhs, lhs, true)] {
                    let (pb, at) = defs[prod.0 as usize];
                    if pb != bi || at < first || uses[prod.0 as usize] != 1 {
                        continue;
                    }
                    let (a, b) = match block.insts[at] {
                        Inst::FBin(FOp::Mul, w, _, a, b) if !vector && w == double => (a, b),
                        Inst::VX(VX::FMul(w, NanBits::Host), _, a, b)
                            if vector && w == if double { VW::D } else { VW::S } =>
                        {
                            (a, b)
                        }
                        _ => continue,
                    };
                    if [a, b].iter().any(|v| {
                        let (bb, k) = defs[v.0 as usize];
                        bb == bi && k >= at
                    }) {
                        continue;
                    }
                    let (np, na) = (sub && rhs_product, sub && !rhs_product);
                    block.insts[j] = if vector {
                        Inst::VFma(np, na, false, double, d, a, b, c)
                    } else {
                        Inst::FMulAdd(np, na, double, d, a, b, c)
                    };
                    changed = true;
                    break;
                }
            }
            block.insts[j].defs(|v| defs[v.0 as usize] = (bi, j));
        }
    }
    if changed {
        f.used_features |= IrFeature::FloatFmaMinMax.bit();
        relax_backend::passes::dce(f);
    }
    changed
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OptCfg {
    /// O1: inline Relax core's builtins (scalar/math/slice helpers) into callers
    pub inline: bool,
    /// also inline small non-recursive leaf functions of user code (budget-based, O1)
    pub inline_all: bool,
    pub fold: bool,
    pub cse: bool,
    pub sroa: bool,
    pub licm: bool,
    pub imm: bool,
    pub layout: bool,
}

impl OptCfg {
    /// `RELAX_OPT=none` or a comma list of passes to disable (`-inline,-fold`).
    pub fn from_options(options: &relax_session::Options) -> OptCfg {
        crate::native::install_probe();
        let mut c = OptCfg { inline: true, inline_all: true, fold: true, cse: true, sroa: true, licm: true, imm: true, layout: true };
        {
            let v = &options.opt;
            if v.len() == 1 && v[0] == "none" {
                c = OptCfg { inline: false, inline_all: false, fold: false, cse: false, sroa: false, licm: false, imm: false, layout: false };
            }
            for part in v {
                match part.as_str() {
                    "-inline" => c.inline = false,
                    "-fold" => c.fold = false,
                    "-cse" => c.cse = false,
                    "-sroa" => c.sroa = false,
                    "-licm" => c.licm = false,
                    "-imm" => c.imm = false,
                    "-layout" => c.layout = false,
                    "+inline_all" => c.inline_all = true,
                    "-inline_all" => c.inline_all = false,
                    _ => {}
                }
            }
        }
        c
    }
}

/// Optimize a single standalone body, before switch lowering. Speed is the
/// existing standalone kernel preset. The compiler's interprocedural driver
/// can also use the objective-aware inliner and loop passes individually.
pub fn opt_with_objective(options: &relax_session::Options, f: &mut Func, objective: OptObjective) {
    opt_with_objective_ro(options, f, objective, None);
}

pub fn opt_with_objective_ro(options: &relax_session::Options, f: &mut Func, objective: OptObjective, ro: Option<RoReader>) {
    if objective == OptObjective::Speed {
        use relax_backend::standalone::{optimise, Passes};
        return optimise(options, f, Passes::Kernel);
    }
    let cfg = OptCfg::from_options(options);
    if cfg.fold {
        simplify_with_objective(options, f, ro, cfg.imm, cfg.cse, objective);
    }
    if cfg.sroa && !f.slots.is_empty() {
        fn run(f: &mut Func, scan: &mut Option<SlotScan>,
               pass: impl FnOnce(&mut Func, Option<&SlotScan>) -> bool) -> bool {
            let changed = pass(f, Some(scan.get_or_insert_with(|| slot_scan(f))));
            if changed { *scan = None; }
            changed
        }
        for _ in 0..3 {
            let mut changed = forward_const_slots(f, ro);
            changed |= merge_copy_runs(f);
            let mut scan = None;
            changed |= run(f, &mut scan, dead_slot_stores_with_scan);
            changed |= run(f, &mut scan, forward_slot_dests_with_scan);
            changed |= run(f, &mut scan, |f, sc| forward_slot_dests_x_with_scan(options, f, 16, sc));
            changed |= run(f, &mut scan, |f, sc| coalesce_slot_copies_with_scan(f, true, sc));
            changed |= run(f, &mut scan, split_wide_slot_accesses_with_scan);
            changed |= run(f, &mut scan, |f, sc| stores_for_copies_limited(f, 16, 4, true, sc));
            changed |= forward_diamond_slots(f);
            changed |= forward_narrow_stores(f);
            changed |= sroa(f);
            changed |= sroa_post_inline(f);
            compact_slots(f);
            scan = None;
            changed |= run(f, &mut scan, forward_slot_copies_with_scan);
            changed |= run(f, &mut scan, forward_slot_loads_with_scan);
            if !changed { break; }
            if cfg.fold { simplify_with_objective(options, f, ro, cfg.imm, false, objective); }
            if f.slots.is_empty() { break; }
        }
    }
    if cfg.fold {
        crate::loops::unroll_const_loops_with_objective(options, f, objective);
        crate::loops::vectorize_reductions_with_objective(options, f, objective);
        if cfg.cse { gvn_pure(f); }
        unify_slot_addrs(f);
        fold_shift_masks(f);
        drop_undemanded_masks(options, f);
        bool_selects(f);
        sink_phi_selects(f);
        merge_blocks(f);
        live_dce(f);
        simplify_with_objective(options, f, ro, cfg.imm, cfg.cse, objective);
        dce(f);
        if cfg.sroa { compact_slots(f); }
    }
    if cfg.layout {
        relayout(f);
    }
}

/// The full simplifier can copy a shared tail into its predecessors, speculate
/// both arms of a diamond, and expand division into a multiply and shifts.
/// The folding pass only redirects empty jumps and merges unique predecessors.
pub fn simplify_with_objective(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>, imm: bool, cse: bool, objective: OptObjective) {
    if objective == OptObjective::Speed {
        return simplify(options, f, ro, imm, cse);
    }
    simplify_fold_dce(f, ro, imm);
    if cse {
        local_cse(options, f);
    }
    fold_equal_arms(f);
    live_dce(f);
    simplify_fold_dce(f, ro, imm);
}

pub const INLINE_MAX_INSTS: usize = 40;
/// callees this small inline outside the per-caller budget
pub const INLINE_FREE_INSTS: usize = 24;
/// Leaf bodies at hot or repeated sites have their own O3 allowance.
pub const INLINE_TINY_LOOP_INSTS: usize = 12;
/// size limit for #[inline] callees (leaf or not)
pub const INLINE_HINT_INSTS: usize = 60;
pub const INLINE_MAX_BLOCKS: usize = 8;
pub const INLINE_BUDGET: usize = 600;

/// Leaf-inlining budget (insts, blocks); RELAX_INLINE_LEAF=insts,blocks overrides.
pub fn leaf_budget(options: &relax_session::Options) -> (usize, usize) {
    options.inline_leaf
}

/// Inlining rules (the first four also apply at O1; counted per rule in the stats):
pub const RULE_TINY: usize = 0; // body no bigger than the call sequence it replaces
pub const RULE_ALWAYS: usize = 1; // #[inline(always)], or #[inline] and small
pub const RULE_SMALL_LEAF: usize = 2; // small leaf under the size budget
pub const RULE_CHAIN: usize = 3; // core instance made for a closure (fused iterator chains)
pub const RULE_COST: usize = 4; // rustc's MIR cost model, at every non-cold site
pub const RULE_SINGLE: usize = 5; // LLVM's last call to a local function
pub const RULE_XCRATE_PGO: usize = 6; // a counted hot (or constant-specialised) site lifts ATTR_XCRATE (XCratePolicy)
pub const RULE_NAMES: [&str; 7] = ["tiny(<=call)", "inline-attr", "small-leaf", "closure-chain", "rustc-cost", "single-caller", "xcrate-pgo"];
pub const ATTR_ALWAYS: u8 = 1;
pub const ATTR_HINT: u8 = 2;
/// a core instance made for a closure or fn item (iterator adapter, Option/Result combinator)
pub const ATTR_CHAIN: u8 = 4;
/// the caller knows this callee is cold (a JIT: it has never run, so its call sits on a path
/// the program has not taken): it stays a call unless tiny or admitted by the cost model
pub const ATTR_COLD: u8 = 8;
/// rustc --release has no copy of this callee where the caller is compiled (a non-generic,
/// non-#[inline] fn of another crate, no LTO): LLVM only calls it. It inlines only where rustc's
/// cross_crate_inlinable would have made it available anyway: a body no bigger than the call, or
/// a small leaf that cannot unwind (rustc_mir_transform/src/cross_crate_inline.rs: no calls, no
/// landing pads or resumes, <= 100 statements)
pub const ATTR_XCRATE: u8 = 16;
/// `#[cold]` in the source: rustc's MIR inliner never inlines it (check_inline.rs: "cold") and
/// LLVM only within its cold-callsite threshold, so it stays a call unless no bigger than the free
/// size (the slow paths std keeps out of line: Vec's do_reserve_and_handle, capacity_overflow)
pub const ATTR_COLD_SRC: u8 = 32;
/// `#[inline]` written in the source, where `ATTR_HINT` may only be implied (Relax core at O3):
/// a precompiled caller's snapshot keeps such a wrapper however many calls it makes
pub const ATTR_SRC_HINT: u8 = 64;
/// A kept call through this slot can reach a replacement while its caller
/// is running, even if inlined copies have no runtime guard.
pub const ATTR_PATCHABLE: u8 = 128;
/// size limit of rule 4 (fused chains; the callee may call: its callees were inlined bottom-up)
pub const INLINE_CHAIN_INSTS: usize = 120;
/// ATTR_XCRATE: largest leaf (RIR instructions) taken as rustc's 100-statement cross-crate bound
pub const XCRATE_LEAF_INSTS: usize = 100;
const HISTORY_DEPTH_LIMIT: usize = 20;
const TOP_DOWN_DEPTH_LIMIT: usize = 5;

fn inline_call_like(inst: &Inst) -> bool {
    matches!(inst, Inst::Call(..)) || matches!(inst, Inst::Copy(_, _, n) if i64::from(*n) > INLINE_COPY_MAX)
}

/// The calls of `f` an inlined copy of it makes (its guards' slow calls aside: `Func::guard_size`).
fn inline_call_count(f: &Func) -> usize {
    f.blocks.iter().enumerate().map(|(bi, b)| b.insts.iter().enumerate().filter(|(ii, i)| inline_call_like(i) && !f.guard_call(bi, *ii)).count()).sum()
}

const RUSTC_INSTR_COST: usize = 5;
const RUSTC_CALL_PENALTY: usize = 25;
const RUSTC_LANDINGPAD_PENALTY: usize = 50;

/// rustc's CostChecker charge for one instruction (`invoked`: a call that ends a block whose
/// Invoke gives it a cleanup edge).
fn rustc_inst_cost(inst: &Inst, invoked: bool) -> usize {
    let c = match inst {
        Inst::Mov(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) => 0,
        i if inline_call_like(i) => RUSTC_CALL_PENALTY,
        _ => RUSTC_INSTR_COST,
    };
    c + if invoked && matches!(inst, Inst::Call(..)) { RUSTC_LANDINGPAD_PENALTY } else { 0 }
}

/// rustc_mir_transform's CostChecker on RIR. Calls replace the ordinary instruction
/// charge; operands (moves, constants and addresses) are free. Recursion is checked at
/// the site, independently of cost. RIR has no switch terminator. A live session's guards
/// (`Func::guard_size`) are not charged: they run only after a patch.
pub fn rustc_inline_cost(callee: &Func, _callee_id: u32) -> usize {
    if callee.blocks.is_empty() { return 0; }
    inline_cost(callee, inline_call_count(callee), guard_blocks(callee).as_deref())
}

fn inline_cost(callee: &Func, calls: usize, guards: Option<&[bool]>) -> usize {
    const RESUME_PENALTY: usize = 45;
    if callee.blocks.is_empty() { return 0; }
    let mut penalty: usize = 0;
    // As in rustc, this is a body-wide count, not a bonus per call/block.
    let mut bonus = if calls == 1 { RUSTC_CALL_PENALTY } else { 0 };
    let live = (callee.blocks.len() > 1).then(|| reachable(callee));
    for bi in 0..callee.blocks.len() {
        if live.as_ref().is_some_and(|r| !r[bi]) || guards.is_some_and(|g| g[bi]) { continue; }
        let block = &callee.blocks[bi];
        for (ii, inst) in block.insts.iter().enumerate() {
            // Only the last call is invoked; earlier calls in the block have no
            // cleanup edge (Term::Invoke's RIR invariant).
            penalty += rustc_inst_cost(inst, ii + 1 == block.insts.len() && matches!(block.term, Term::Invoke(..)));
        }
        match block.term {
            Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..) => penalty += RUSTC_INSTR_COST,
            Term::Resume => penalty += RESUME_PENALTY,
            Term::Unreachable => bonus += RUSTC_INSTR_COST,
            Term::Jump(..) | Term::Ret(..) | Term::Invoke(..) => {}
        }
    }
    penalty.saturating_sub(callee.guard_size.cost as usize).saturating_sub(bonus)
}

pub fn rustc_inline_threshold(callee: &Func, attrs: u8) -> usize {
    inline_threshold(inline_block_count(callee), attrs)
}

fn inline_threshold(blocks: usize, attrs: u8) -> usize {
    let threshold = if attrs & (ATTR_HINT | ATTR_ALWAYS) != 0 { 100 } else { 50 };
    threshold + if blocks <= 3 { threshold / 4 } else { 0 }
}

fn callee_shape(f: &Func, callee_id: u32) -> (bool, bool) {
    // (leaf, recursive)
    let mut leaf = true;
    let mut rec = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        // a call on a path that ends in Unreachable (a panic: unwrap's failure, a bounds check)
        // never returns: it does not make the callee a non-leaf
        let cold = matches!(b.term, Term::Unreachable | Term::Resume);
        for (ii, i) in b.insts.iter().enumerate() {
            match i {
                Inst::Call(..) if cold => {}
                // a guard's slow call runs only after a patch (`Func::guard_size`)
                Inst::Call(..) if f.guard_call(bi, ii) => {}
                Inst::Call(Callee::Host(_), _, _) | Inst::Call(Callee::CHost(..), _, _) => {}
                Inst::Call(Callee::Fn(c), _, _) => {
                    leaf = false;
                    if *c == callee_id {
                        rec = true;
                    }
                }
                Inst::Call(..) => leaf = false,
                _ => {}
            }
        }
    }
    (leaf, rec)
}

/// PGO-budgeted cross-crate inlining policy (Track F1a).
///
/// Lifts the blanket `ATTR_XCRATE` wall only at profiled (counted) hot call sites or
/// constant-argument specialization sites; every cold, unprofiled or straight-line setup site
/// keeps it (`ModelDraw::set_material` calling `DrawVars::set_uniform` 14 times at 1.0x entry
/// frequency stays 14 calls).
///
/// Scale: `relax_backend::profile::inline_freqs(f)[b]` is `(est[b] / entry) * 0.1`, so an
/// entry-relative ratio `R` is `freq >= R * 0.1` in those units (`hot_freq_ratio = 4.0` is
/// `freq >= 0.40`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XCratePolicy {
    /// Master enable. Off under `RELAX_OPT=-pgo-xcrate` (and redundant under `InlineLimits::lto`).
    pub enabled: bool,
    /// Least site frequency relative to the caller's entry that lifts `ATTR_XCRATE` at a general
    /// hot site. Default `4.0`.
    pub hot_freq_ratio: f32,
    /// ... and at a site in a profiled loop. Default `2.0`.
    pub loop_hot_freq_ratio: f32,
    /// Largest unspecialized callee (RIR instructions) a hot site takes. Default `220`.
    pub max_hot_insts: usize,
    /// Largest callee, before specialization, a constant-argument site may take. Default `320`.
    pub max_spec_insts: usize,
    /// Least shrink (percent) `specialize_for_args` must give such a callee
    /// (`spec_insts * 100 <= raw_insts * (100 - min_spec_shrink_pct)`). Default `35`.
    pub min_spec_shrink_pct: u8,
    /// Per-caller sum of the RIR instructions lifted sites bring in. Default `600`.
    pub caller_budget_insts: usize,
}

impl XCratePolicy {
    pub const fn disabled() -> Self {
        Self { enabled: false, hot_freq_ratio: 4.0, loop_hot_freq_ratio: 2.0, max_hot_insts: 220, max_spec_insts: 320, min_spec_shrink_pct: 35, caller_budget_insts: 600 }
    }

    pub const fn tier1_default() -> Self {
        Self { enabled: true, ..Self::disabled() }
    }

    /// `tier1`: an O3 root build (a bottom-up preparation lifts nothing).
    pub fn for_options(options: &relax_session::Options, tier1: bool) -> Self {
        if !tier1 || opt_off(options, "-pgo-xcrate") {
            return Self::disabled();
        }
        let mut p = Self::tier1_default();
        if let Some(r) = options.xcrate_hot_ratio {
            p.hot_freq_ratio = r;
        }
        if let Some(m) = options.xcrate_max_hot_insts {
            p.max_hot_insts = m;
        }
        p
    }

    /// The hot-site threshold in `relax_backend::profile::inline_freqs` units.
    #[inline]
    pub fn hot_freq_threshold(&self) -> f32 {
        self.hot_freq_ratio * 0.1
    }

    /// The loop-site threshold in `inline_freqs` units.
    #[inline]
    pub fn loop_hot_freq_threshold(&self) -> f32 {
        self.loop_hot_freq_ratio * 0.1
    }
}

/// A bounded top-down pass charges the actual body, including free calls
/// and calls whose constant arguments let us price a smaller body.
#[derive(Clone, Copy, Debug)]
pub struct InlineBounds {
    pub depth: usize,
    pub insts: usize,
    /// A large body with many loop call sites: its callees are prepared bottom-up, and a root
    /// build's second inlining round may grow it to four times its size.
    pub dense: bool,
}

/// Size limits of the inlining rules per tier (instructions of the callee's optimised RIR).
#[derive(Clone, Copy)]
pub struct InlineLimits {
    /// Instruction allowance (net growth at O3, raw callee size at O1).
    pub budget: usize,
    /// small-leaf rule
    pub leaf_insts: usize,
    pub leaf_blocks: usize,
    /// #[inline] (and Relax core at O3)
    pub hint_insts: usize,
    /// rule 4: core instances made for a closure / fn item
    pub chain_insts: usize,
    /// A closure visitor at its only caller, at a hot or repeated site.
    pub chain_single_insts: usize,
    /// #[inline(always)]
    pub always_insts: usize,
    /// any callee up to INLINE_FREE_INSTS instructions inlines (attributes or not)
    pub free_any: bool,
    /// O3 site priority and net-growth accounting.
    pub ordered: bool,
    pub hot_insts: usize,
    /// Original caller growth ceiling, shared by both O3 rounds.
    pub growth_limit: Option<usize>,
    pub bounds: Option<InlineBounds>,
    /// Size-first (an AOT build that ships its code, the wasm export): a site that is neither
    /// hot (frequency below HOT_FREQ) nor in a loop takes only callees that do not grow the
    /// caller (no bigger than the call, or within the free size) and single-caller bodies --
    /// LLVM's cold-callsite threshold with `minsize` (-Oz) on cold code
    pub cold_tiny: bool,
    /// A whole-program build (a wasm export; rustc's fat LTO): a cross-crate callee inlines as a
    /// local one, and a single caller takes its callee's body whatever its size (LLVM's last call
    /// to a local function: the body moves, nothing is duplicated)
    pub lto: bool,
    /// PGO-budgeted lifting of `ATTR_XCRATE` at counted hot sites (O3 root builds only)
    pub xcrate: XCratePolicy,
}

impl InlineLimits {
    /// O1 ("obviously inline"); RELAX_INLINE_LEAF=insts,blocks overrides the leaf rule
    pub fn tier0(options: &relax_session::Options) -> InlineLimits {
        let (leaf_insts, leaf_blocks) = leaf_budget(options);
        InlineLimits { budget: INLINE_BUDGET, leaf_insts, leaf_blocks, hint_insts: INLINE_HINT_INSTS, chain_insts: INLINE_CHAIN_INSTS, chain_single_insts: 0, always_insts: 200, free_any: false, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false, xcrate: XCratePolicy::disabled() }
    }
    /// O1 (startup code, no opt pipeline): only Relax core callees whose optimised
    /// body is about as small as the call that reaches them (accessors, index, len, next, the
    /// checked/wrapping integer helpers); jit.rs base_inline_wanted picks the candidates
    pub fn baseline() -> InlineLimits {
        InlineLimits { budget: 400, leaf_insts: 16, leaf_blocks: 3, hint_insts: 24, chain_insts: 0, chain_single_insts: 0, always_insts: 24, free_any: true, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false, xcrate: XCratePolicy::disabled() }
    }
    /// Raw baseline wrappers and their small, call-free callees.
    pub fn baseline_leaf() -> InlineLimits {
        InlineLimits { budget: 300, leaf_insts: INLINE_FREE_INSTS, leaf_blocks: 6, hint_insts: 0, chain_insts: 0, chain_single_insts: 0, always_insts: 0, free_any: true, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false, xcrate: XCratePolicy::disabled() }
    }
    /// O3 (hot functions): rustc --release-like reach
    pub fn tier1() -> InlineLimits {
        InlineLimits { budget: 4000, leaf_insts: 150, leaf_blocks: 24, hint_insts: 250, chain_insts: 300, chain_single_insts: 800, always_insts: 600, free_any: true, ordered: true, hot_insts: 80, growth_limit: None, bounds: None, cold_tiny: false, lto: false, xcrate: XCratePolicy::tier1_default() }
    }
}

/// The largest body any O3 rule admits for a callee with these attributes (the cost rule's
/// bodies are small: at most 25 instructions that are not moves or constants): a bottom-up
/// preparation whose O1 body is already larger rarely optimises down into range, so it is not
/// prepared and its sites decide on the snapshot body.
pub fn max_admitted_insts(attrs: u8) -> usize {
    max_admitted_insts_for(&InlineLimits::tier1(), attrs, false)
}

/// `max_admitted_insts` under `lim`. A cross-crate callee is admitted up to the leaf size, or, in
/// a counted caller (`caller_has_pgo`) whose policy lifts hot sites, up to what `XCratePolicy`
/// takes; an uncounted caller prepares nothing more for it.
pub fn max_admitted_insts_for(lim: &InlineLimits, attrs: u8, caller_has_pgo: bool) -> usize {
    if attrs & ATTR_XCRATE != 0 && !lim.lto {
        if caller_has_pgo && lim.xcrate.enabled {
            return lim.xcrate.max_hot_insts.max(lim.xcrate.max_spec_insts);
        }
        return lim.leaf_insts.max(lim.hot_insts);
    }
    let mut n = lim.leaf_insts.max(lim.hot_insts);
    if attrs & ATTR_ALWAYS != 0 { n = n.max(lim.always_insts); }
    if attrs & ATTR_HINT != 0 { n = n.max(lim.hint_insts); }
    if attrs & ATTR_CHAIN != 0 { n = n.max(lim.chain_insts).max(lim.chain_single_insts); }
    n
}

pub fn inline_rule(f: &Func, callee_id: u32, nargs: usize, nrets: usize, attrs: u8, lim: &InlineLimits) -> Option<usize> {
    inline_rule_sized(f, callee_id, nargs, nrets, attrs, lim, inline_inst_count(f))
}

fn inline_rule_sized(f: &Func, callee_id: u32, nargs: usize, nrets: usize, attrs: u8, lim: &InlineLimits, n: usize) -> Option<usize> {
    let (leaf, rec) = callee_shape(f, callee_id);
    // a naked fn is its asm only: never inlined (rustc: naked implies inline(never))
    if rec || f.naked {
        return None;
    }
    // a callee that never returns (panic helpers) only runs on cold paths: keep it a call
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Ret(_))) {
        return None;
    }
    inline_rule_for_shape(leaf, inline_block_count(f), nargs, nrets, attrs, lim, n)
}

fn inline_rule_for_shape(leaf: bool, blocks: usize, nargs: usize, nrets: usize, attrs: u8, lim: &InlineLimits, n: usize) -> Option<usize> {
    if n <= nargs + nrets + 2 && blocks <= 2 {
        return Some(RULE_TINY);
    }
    if attrs & ATTR_ALWAYS != 0 && n <= lim.always_insts {
        return Some(RULE_ALWAYS);
    }
    // #[inline] (and Relax core's small fns, which real std marks #[inline]): the callee may
    // call others (Vec::push's grow path)
    if attrs & ATTR_HINT != 0 && n <= lim.hint_insts {
        return Some(RULE_ALWAYS);
    }
    if attrs & ATTR_CHAIN != 0 && n <= lim.chain_insts {
        return Some(RULE_CHAIN);
    }
    if leaf && n <= lim.leaf_insts && blocks <= lim.leaf_blocks {
        return Some(RULE_SMALL_LEAF);
    }
    if lim.free_any && n <= INLINE_FREE_INSTS {
        return Some(RULE_TINY);
    }
    None
}

/// Inlines calls chosen by `inline_rule`. `get(id)` returns a callee's optimised RIR and
/// its inline attributes. Returns (inlined callee slot, rule) per inlined call site.
pub fn inline_calls(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits) -> Vec<(u32, usize)> {
    inline_calls_with_objective(options, f, self_id, get, nounwind, lim, OptObjective::Speed)
}

pub fn inline_calls_with_objective(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, objective: OptObjective) -> Vec<(u32, usize)> {
    inline_calls_inner(options, f, self_id, get, nounwind, lim, false, objective)
}

/// Inline direct wrappers and, inside each wrapper, only call-free bodies.
pub fn inline_calls_hop1(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits) -> Vec<(u32, usize)> {
    inline_calls_hop1_with_objective(options, f, self_id, get, nounwind, lim, OptObjective::Speed)
}

pub fn inline_calls_hop1_with_objective(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, objective: OptObjective) -> Vec<(u32, usize)> {
    inline_calls_inner(options, f, self_id, get, nounwind, lim, true, objective)
}

// A splice adds a call site and the callee's entire inline tree. Keep
// the call when its source positions would lose their inline context.
fn inline_contexts_fit(caller: &Func, callee: &Func) -> bool {
    caller.inl.len() + 1 + callee.inl.len() < POS_CTX_LOST as usize
}

// One call buys at most one straight-line operation. For compressed output
// keep the shared body even for a single operation (especially a literal).
// Empty returns and identity functions can disappear in either mode.
fn compact_inline(callee: &Func, objective: OptObjective) -> bool {
    let [b] = callee.blocks.as_slice() else { return false };
    matches!(b.term, Term::Ret(_)) && callee.slots.is_empty()
        && callee.patch_flag.is_none() && callee.copy_ver.is_none() && callee.unguarded_flags.is_empty()
        && !callee.patched_path && b.insts.len() <= usize::from(objective == OptObjective::SizeRaw)
        && !b.insts.iter().any(|i| matches!(i, Inst::Call(..) | Inst::Copy(..)))
}

fn inline_calls_inner(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, hop1_zero_call: bool, objective: OptObjective) -> Vec<(u32, usize)> {
    if objective == OptObjective::Speed && lim.ordered && !hop1_zero_call {
        return inline_calls_ordered(options, f, self_id, get, &|_| None, &|_, _| false, nounwind, lim, None, None);
    }
    if objective != OptObjective::Speed && f.patched_path { return Vec::new(); }
    let mut arg_slots = None;
    let mut inlined = Vec::new();
    let mut guards = Vec::new();
    let mut budget = lim.budget;
    // free inlines have their own allowance of the same size: thousands of tiny calls in one
    // big function (a parser's match) otherwise grew it without bound (R13: 246k insts, 1.9 MB
    // of arm64 code whose conditional branches no longer reached their targets)
    let mut free_budget = if opt_off(options, "-freecap") { usize::MAX } else { lim.budget };
    let mut block_depth = if hop1_zero_call { vec![0u8; f.blocks.len()] } else { Vec::new() };
    let use_coldpad = !opt_off(options, "-coldpad");
    let mut cold_blk = if use_coldpad {
        inline_cold_blocks(f)
    } else {
        f.blocks.iter().map(|b| matches!(b.term, Term::Unreachable | Term::Resume)).collect()
    };
    let mut bi = 0;
    while bi < f.blocks.len() {
        let depth = if hop1_zero_call { block_depth[bi] } else { 0 };
        if depth >= 2 { bi += 1; continue; }
        let mut ii = 0;
        // a block on a panic path or reachable only via Invoke unwind edges keeps its calls
        let cold = cold_blk[bi];
        while ii < f.blocks[bi].insts.len() && !cold {
            let (id, args, rets) = match &f.blocks[bi].insts[ii] {
                Inst::Call(Callee::Fn(id), a, r) if *id != self_id && !f.guard_call(bi, ii) => (*id, a, r),
                _ => {
                    ii += 1;
                    continue;
                }
            };
            let (cp, attrs) = match get(id) {
                Some(p) => p,
                None => {
                    ii += 1;
                    continue;
                }
            };
            let callee: &Func = unsafe { &*cp };
            if objective != OptObjective::Speed {
                // In a closed module the caller can prove a body will
                // disappear. Limit growth in local indices at each splice.
                let admit = if lim.lto {
                    !callee.patched_path && callee.patch_flag.is_none() && callee.copy_ver.is_none()
                        && callee.unguarded_flags.is_empty()
                        && (f.vregs.len() + callee.vregs.len() <= 2048
                            || callee.vregs.len() <= 16 && inline_inst_count(callee) <= 6)
                } else {
                    compact_inline(callee, objective)
                };
                if !admit { ii += 1; continue; }
            }
            if !inline_contexts_fit(f, callee) || !compatible_float_policy(f, callee) { ii += 1; continue; }
            if depth == 1 && callee.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Call(..)))) {
                ii += 1;
                continue;
            }
            let size = inline_inst_count(callee);
            let rule = inline_rule_sized(callee, id, args.len(), rets.len(), attrs, lim, size);
            // callees about as small as a call's own argument moves are free: the budget limits
            // growth, and inlining them shrinks the caller (LLVM's inline cost for a callee
            // below the call penalty); a big caller would otherwise keep its tiny calls
            let free = size <= INLINE_FREE_INSTS && size <= free_budget;
            let rule = if attrs & (ATTR_COLD | ATTR_COLD_SRC) != 0 && !free { None } else { rule };
            let rule = match rule {
                Some(r) if (free || size <= budget) && callee.params.len() == args.len() && callee.rets.len() == rets.len() => r,
                _ => {
                    ii += 1;
                    continue;
                }
            };
            if free {
                free_budget -= size;
            } else {
                budget -= size;
            }
            inlined.push((id, rule));
            // Most baseline callees stay calls. Copy operands only after admission,
            // when rewriting the caller actually needs to own them.
            let (args, rets) = (args.clone(), rets.clone());
            let start = f.blocks.len();
            let tracker = arg_slots.get_or_insert_with(|| ArgSlotTracker::new(f));
            guards.extend(inline_site_with_tracker(f, bi, ii, callee, &args, &rets, nounwind, false, Some(tracker)));
            let callee_cold = if use_coldpad && !cold_blk[bi] { callee_cold_blocks(callee) } else { None };
            extend_cold_blocks(f, &mut cold_blk, bi, start, callee.blocks.len(), callee_cold.as_deref(), use_coldpad);
            if hop1_zero_call {
                // The first appended block continues the caller. All others belong to the splice.
                block_depth.push(depth);
                block_depth.resize(f.blocks.len(), depth + 1);
            }
            break;
        }
        bi += 1;
    }
    unguard_prefix(f, guards);
    share_copy_ver_reads(options, f);
    inlined
}

/// Fraction of the hottest block required for the hot-site rule.
pub const HOT_FREQ: f32 = 0.05;

/// The size the inliner prices `f` at: its instructions, a live session's guards aside (code only a
/// patch runs: `Func::guard_size`, `guard_blocks`), so live inlining decides as a run without
/// patches does.
fn inline_inst_count(f: &Func) -> usize {
    let n = match guard_blocks(f) {
        Some(g) => f.blocks.iter().zip(&g).filter(|x| !*x.1).map(|x| x.0.insts.len()).sum(),
        None => f.blocks.iter().map(|b| b.insts.len()).sum::<usize>(),
    };
    n.saturating_sub(f.guard_size.insts as usize)
}

/// ... and its blocks, likewise.
fn inline_block_count(f: &Func) -> usize {
    let n = guard_blocks(f).map_or(f.blocks.len(), |g| g.iter().filter(|x| !**x).count());
    n.saturating_sub(f.guard_size.blocks as usize)
}

/// The share (`Func::guard_size`) of code a body's callers price it without: `insts`, the
/// `branches` that end its blocks, and the `blocks` it adds.
pub fn priced_out<'a>(insts: impl IntoIterator<Item = &'a Inst>, branches: usize, blocks: usize) -> GuardSize {
    let (mut n, mut cost) = (0, branches * RUSTC_INSTR_COST);
    for i in insts {
        n += 1;
        cost += rustc_inst_cost(i, false);
    }
    GuardSize { insts: n as u32, cost: cost as u32, blocks: blocks as u32 }
}

/// The blocks of `f` that hold a live session's guards: their slow calls' blocks (with what sroa
/// flushes and reloads around the call there), the check blocks that branch to them (the flag reads
/// of a copy version guard: `inline_site`), and what only those reach (the cleanup pads of invoked
/// slow calls, the pieces of a slow block split at an invoke). A run without patches has none of
/// them. None: no guards.
fn guard_blocks(f: &Func) -> Option<Vec<bool>> {
    if f.guard_calls.is_empty() {
        return None;
    }
    let nb = f.blocks.len();
    let all = reachable(f);
    let mut g: Vec<bool> = (0..nb).map(|b| all[b] && (0..f.blocks[b].insts.len()).any(|ii| f.guard_call(b, ii))).collect();
    let preds = relax_backend::regalloc::preds_of(f, &all);
    for c in 0..nb {
        if let Term::Branch(_, t, s) = f.blocks[c].term {
            if g[s as usize] && !g[c] && !preds[c].is_empty() && preds[c].iter().all(|&p| matches!(f.blocks[p as usize].term, Term::Branch(_, t2, e) if t2 == t && e as usize == c)) {
                g[c] = true;
            }
        }
    }
    let mut r = vec![false; nb];
    let mut stack = vec![0u32];
    while let Some(b) = stack.pop() {
        let b = b as usize;
        if g[b] || std::mem::replace(&mut r[b], true) {
            continue;
        }
        stack.extend(f.blocks[b].term.succs());
    }
    Some((0..nb).map(|b| g[b] || all[b] && !r[b]).collect())
}

/// Optional diagnostics. Rejections describe the last inline round; successes span both.
/// Hot sites count inlined sites plus remaining hot calls, without recounting queue tails.
/// Growth spans the first round's input through the last round's output.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Default)]
pub struct InlineStats {
    pub inlined: usize,
    /// sites admitted only as their constant arguments price the callee
    pub in_context: usize,
    pub rules: [usize; RULE_NAMES.len()],
    /// Priced instructions charged to the caller's cross-crate budget across inlining rounds.
    pub xcrate_insts: usize,
    hot_inlined: usize,
    hot_left: usize,
    growth_before: Option<usize>,
    growth_after: usize,
    pub left: [usize; 5],
    pub rejected: std::collections::BTreeMap<(String, &'static str), usize>,
    /// calls left in hot blocks (not cold, not panic paths): name, reason, callee size
    pub hot_rejected: std::collections::BTreeMap<(String, &'static str, usize), usize>,
    /// optimisation remarks (makepad inspect `asm`, `remarks`): every call site the queue kept as
    /// a call, at its source position, with the refusal and its numbers
    pub remarks: Vec<SiteRemark>,
    /// record only `remarks` (every O3 build): the end-of-pass census reads callee bodies, which
    /// would add to the build's recorded reads
    pub remarks_only: bool,
}

/// Why the inliner kept one call site a call (an O3 optimisation remark).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiteRemark {
    /// the call's source position (RIR `Block::pos`, inline context bits included)
    pub pos: u64,
    pub callee: u32,
    pub why: u8,
    /// the site is in a hot block (loop / sampled hot)
    pub hot: bool,
    /// the callee's size as priced (instructions)
    pub size: u32,
    pub a: u32,
    pub b: u32,
}

/// `SiteRemark::why` values.
pub const WHY_NO_BODY: u8 = 1;
pub const WHY_RECURSIVE: u8 = 2;
pub const WHY_NO_RULE: u8 = 3;
pub const WHY_COLD_ATTR: u8 = 4;
pub const WHY_ARITY: u8 = 5;
pub const WHY_FREE_SPENT: u8 = 6;
pub const WHY_GROWTH: u8 = 7;
pub const WHY_BUDGET: u8 = 8;
/// an inspect experiment forbade it (`-inl@<slot>`)
pub const WHY_FORBIDDEN: u8 = 9;
/// a size-first build's cold site (`InlineLimits::cold_tiny`) takes only callees that do not grow it
pub const WHY_COLD_SITE: u8 = 10;
/// the slow call of a guarded inline copy (a live session's patchable callee, `Func::guard_calls`)
pub const WHY_GUARD: u8 = 11;
/// a split body's fast half (`patched::split_patched_path`): a copy a patch must reach, at a site
/// no exit covers (a frame may have waited since the last one), or a body with guards of its own
pub const WHY_NO_EXIT: u8 = 12;
/// a split body's patched path, which keeps its calls (it runs once a patch moved the copy version)
pub const WHY_PATCHED_PATH: u8 = 13;

impl SiteRemark {
    /// The refusal in words, with its numbers.
    pub fn describe(&self) -> String {
        match self.why {
            WHY_NO_BODY => "no optimised body of the callee yet (not compiled, or no RIR: a host / foreign fn)".into(),
            WHY_RECURSIVE => "recursive: the callee is already being inlined on this path".into(),
            WHY_NO_RULE => format!(
                "no inline rule admits it: callee {} insts{}{} (rules: tiny <= call, #[inline]/always within their limits, small leaf, rustc cost model, single caller)",
                self.size,
                if self.a as u8 & ATTR_ALWAYS != 0 { ", #[inline(always)]" } else if self.a as u8 & ATTR_HINT != 0 { ", #[inline]" } else { ", no #[inline]" },
                if self.hot { ", hot site" } else { ", site not hot" }
            ),
            WHY_COLD_ATTR => format!("callee is #[cold] and {} insts (above the free size)", self.size),
            WHY_ARITY => "the call's arguments/results do not match the callee's signature (an ABI-lowered call)".into(),
            WHY_FREE_SPENT => format!("the free-size allowance is spent: callee {} insts, {} left", self.size, self.a),
            WHY_GROWTH => format!("growth ceiling: the caller would grow to {} insts, ceiling {} (callee {} insts)", self.a, self.b, self.size),
            WHY_BUDGET => format!("inline budget spent: callee costs {} insts, {} left", self.a, self.b),
            WHY_FORBIDDEN => "forbidden by an inspect experiment (noinline)".into(),
            WHY_COLD_SITE => format!("size-first build, site neither hot nor in a loop: callee {} insts grows the caller", self.size),
            WHY_GUARD => "the slot call of a guarded inline copy (live session: runs once a patch replaced the callee)".into(),
            WHY_NO_EXIT => "live session: a copy a patch must reach, where no exit to the patched path covers the site (a call or a loop since the last one), or a body with guards of its own".into(),
            WHY_PATCHED_PATH => "live session: the patched path keeps its calls (it runs only once a patch moved the build's copy version)".into(),
            _ => "kept a call".into(),
        }
    }

    /// The refusal's stable tag (JSON `reason`).
    pub fn why_code(&self) -> &'static str {
        match self.why {
            WHY_NO_BODY => "no_body",
            WHY_RECURSIVE => "recursive",
            WHY_NO_RULE => "no_rule",
            WHY_COLD_ATTR => "cold_attr",
            WHY_ARITY => "arity",
            WHY_FREE_SPENT => "free_spent",
            WHY_GROWTH => "growth",
            WHY_BUDGET => "budget",
            WHY_FORBIDDEN => "forbidden",
            WHY_COLD_SITE => "cold_site",
            WHY_GUARD => "guard",
            WHY_NO_EXIT => "no_exit",
            WHY_PATCHED_PATH => "patched_path",
            _ => "kept",
        }
    }
}

impl InlineStats {
    /// Stats that record only the optimisation remarks (every O3 build).
    pub fn remarks() -> InlineStats {
        InlineStats { remarks_only: true, ..Default::default() }
    }

    fn reject(&mut self, name: String, reason: usize, hot: Option<usize>) {
        const REASONS: [&str; 5] = ["cold", "no-rir", "no-rule", "budget", "arity"];
        if let Some(size) = hot {
            *self.hot_rejected.entry((name.clone(), REASONS[reason], size)).or_default() += 1;
        }
        self.left[reason] += 1;
        *self.rejected.entry((name, REASONS[reason])).or_default() += 1;
    }

    pub fn report(&self, name: &str) {
        let mut top: Vec<_> = self.rejected.iter().collect();
        top.sort_by_key(|(key, count)| (std::cmp::Reverse(**count), *key));
        let top = top.into_iter().enumerate()
            .filter(|(i, ((_, why), _))| *i < 5 || *why == "budget")
            .map(|(_, ((name, reason), n))| format!("{} ({}, {})", name, reason, n))
            .collect::<Vec<_>>().join("; ");
        eprintln!("inline-stats {}: sites {}, inlined {} ({} priced in context), hot {}, growth {}->{} insts, left: cold {}, no-rir {}, no-rule {}, budget {}, arity {}; top: {}",
            name, self.inlined + self.left.iter().sum::<usize>(), self.inlined, self.in_context,
            self.hot_inlined + self.hot_left, self.growth_before.unwrap_or(0), self.growth_after,
            self.left[0], self.left[1], self.left[2], self.left[3], self.left[4], top);
        if !self.hot_rejected.is_empty() {
            eprintln!("  hot calls left: {}", self.hot_rejected.iter().map(|((n, why, size), k)| format!("{} ({}, {} insts, {})", n, why, size, k)).collect::<Vec<_>>().join("; "));
        }
        eprintln!("  rules: {}", RULE_NAMES.iter().zip(self.rules).map(|(rule, n)| format!("{} {}", rule, n)).collect::<Vec<_>>().join(", "));
    }
}

/// O3's caller growth ceiling, scaled by the caller's measured hotness (HotSpot C2's frequent
/// vs small limits, .NET's profile-boosted size tolerance): a caller the sampler found hot
/// (its block frequencies are sampled) gets max(4x, +8000) instructions -- bottom-up inlining
/// made that room usable, max(2x, +4000) refused html_parse's and maps' hot sites for budget
/// (html 0.66, maps 0.97) --; every other caller max(2x, +4000): an app's lukewarm UI functions
/// grew 3x in code with the big room and its O3 compile CPU went up 4x.
/// The inlining room a single-caller body of `size` instructions brings when it moves into its
/// caller: what its own (cold) growth ceiling allowed it compiled alone (RELAX_OPT=-singleroom:
/// none, the body's size only).
pub fn single_room(options: &relax_session::Options, size: usize) -> usize {
    if opt_off(options, "-singleroom") { 0 } else { growth_ceiling(size, false) - size }
}

pub fn growth_ceiling(size: usize, hot: bool) -> usize {
    if hot {
        size.saturating_mul(4).max(size.saturating_add(8000))
    } else {
        size.saturating_mul(2).max(size.saturating_add(4000))
    }
}

/// In-context pricing (LLVM InlineCost's simplified values): the body a site whose arguments
/// include constants actually brings. Optimistic constant propagation over executable blocks
/// (Wegman-Zadeck SCCP), integer operations only; RIR registers are not SSA, so a register's
/// value is the meet of its definitions in executable blocks. In the result, an instruction
/// whose value is a constant is an `Iconst`, a branch on a constant a jump, a block no executable
/// edge reaches empty, and what nothing uses any more is gone. `consts`: per parameter, its
/// constant. None: the constants change nothing. (`hash::fast::mix_bytes` with a constant
/// length: the 16-byte loop and two of the three tails are dead.)
pub fn specialize_for_args(callee: &Func, consts: &[Option<i64>]) -> Option<Func> {
    #[derive(Clone, Copy, PartialEq)]
    enum V { Top, C(i64), Bot }
    fn meet(a: V, b: V) -> V {
        match (a, b) {
            (V::Top, x) | (x, V::Top) => x,
            (V::C(x), V::C(y)) if x == y => V::C(x),
            _ => V::Bot,
        }
    }
    if callee.blocks.is_empty() || !consts.iter().any(|c| c.is_some()) {
        return None;
    }
    let mut val = vec![V::Top; callee.vregs.len()];
    for (k, p) in callee.params.iter().enumerate() {
        val[p.0 as usize] = meet(val[p.0 as usize], consts.get(k).copied().flatten().map_or(V::Bot, V::C));
    }
    let mut exec = vec![false; callee.blocks.len()];
    exec[0] = true;
    let bin = |op: IOp, it: IntTy, a: V, b: V| match (a, b) {
        (V::C(x), V::C(y)) => fold_ibin(op, it, x, y).map_or(V::Bot, V::C),
        (V::Bot, _) | (_, V::Bot) => V::Bot,
        _ => V::Top,
    };
    loop {
        let mut changed = false;
        for bi in 0..callee.blocks.len() {
            if !exec[bi] { continue; }
            let b = &callee.blocks[bi];
            for i in &b.insts {
                let g = |v: &VReg| val[v.0 as usize];
                let r = match i {
                    Inst::Iconst(_, k) => V::C(*k),
                    Inst::Mov(_, a) => g(a),
                    Inst::IBin(op, it, _, a, b) => bin(*op, *it, g(a), g(b)),
                    Inst::IBinI(op, it, _, a, k) => bin(*op, *it, g(a), V::C(*k)),
                    Inst::INeg(it, _, a) => bin(IOp::Sub, *it, V::C(0), g(a)),
                    Inst::INot(it, _, a) => bin(IOp::Xor, *it, g(a), V::C(-1)),
                    Inst::ICmp(c, sg, _, a, b) => match (g(a), g(b)) {
                        (V::C(x), V::C(y)) => V::C(cmp_i(*c, *sg, x, y) as i64),
                        (V::Bot, _) | (_, V::Bot) => V::Bot,
                        _ => V::Top,
                    },
                    Inst::ICmpI(c, sg, _, a, k) => match g(a) {
                        V::C(x) => V::C(cmp_i(*c, *sg, x, *k) as i64),
                        x => x,
                    },
                    Inst::Conv(c @ Conv::IntToInt(_), _, a) => match g(a) {
                        V::C(x) => match fold_conv(*c, K::I(x)) { Some(K::I(y)) => V::C(y), _ => V::Bot },
                        x => x,
                    },
                    Inst::Sel(_, c, a, b) => match g(c) {
                        V::C(0) => g(b),
                        V::C(_) => g(a),
                        V::Top => V::Top,
                        V::Bot => meet(g(a), g(b)),
                    },
                    _ => V::Bot,
                };
                i.defs(|d| {
                    let m = meet(val[d.0 as usize], r);
                    if m != val[d.0 as usize] { val[d.0 as usize] = m; changed = true; }
                });
            }
            let mut mark = |t: u32, changed: &mut bool| if !exec[t as usize] { exec[t as usize] = true; *changed = true; };
            match &b.term {
                Term::Branch(c, t, e) => match val[c.0 as usize] {
                    V::C(0) => mark(*e, &mut changed),
                    V::C(_) => mark(*t, &mut changed),
                    V::Top => {}
                    V::Bot => { mark(*t, &mut changed); mark(*e, &mut changed); }
                },
                t => for s in t.succs() { mark(s, &mut changed); },
            }
        }
        if !changed { break; }
    }
    // Most refusals stay refusals. Only materialize a body on the first edit.
    let mut result = None;
    for (bi, b) in callee.blocks.iter().enumerate() {
        if !exec[bi] {
            if !b.insts.is_empty() || !matches!(b.term, Term::Unreachable) {
                let dead = &mut result.get_or_insert_with(|| callee.clone()).blocks[bi];
                dead.insts.clear();
                dead.pos.clear();
                dead.term = Term::Unreachable;
            }
            continue;
        }
        for (ii, i) in b.insts.iter().enumerate() {
            if matches!(i, Inst::Iconst(..)) || !is_pure(i) { continue; }
            let mut one = None;
            let mut n = 0;
            i.defs(|d| { one = Some(d); n += 1; });
            if let (1, Some(d)) = (n, one) {
                if let V::C(k) = val[d.0 as usize] {
                    if callee.vregs[d.0 as usize] == Cls::I {
                        result.get_or_insert_with(|| callee.clone()).blocks[bi].insts[ii] = Inst::Iconst(d, k);
                    }
                }
            }
        }
        if let Term::Branch(c, t, e) = b.term {
            if let V::C(k) = val[c.0 as usize] {
                result.get_or_insert_with(|| callee.clone()).blocks[bi].term = Term::Jump(if k != 0 { t } else { e });
            }
        }
    }
    let mut g = result?;
    dce(&mut g);
    Some(g)
}

impl InlineLimits {
    pub fn tier1_for(f: &Func, hot: bool) -> Self {
        let mut lim = Self::tier1();
        let size = inline_inst_count(f);
        lim.growth_limit = Some(growth_ceiling(size, hot));
        lim
    }
}

fn site_rule(options: &relax_session::Options, callee: &Func, id: u32, nargs: usize, nrets: usize, attrs: u8, hot: bool, in_loop: bool, unsampled: bool, single: bool, depth: usize, multi_depth: usize, large_caller: bool, lim: &InlineLimits, meta: &CalleeMeta) -> Option<usize> {
    // Unlike the leaf heuristic, recursion on a panic path still forbids inlining.
    let n = meta.inst_count;
    let site = meta.site(callee, id);
    // A snapshot can share one immutable body between distinct slot IDs.
    let recursive = if id == site.id { site.recursive } else {
        callee.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(c), _, _) if *c == id)))
    };
    if recursive || site.returns == 0 {
        return None;
    }
    if single && lim.lto && attrs & ATTR_COLD == 0 {
        return Some(RULE_SINGLE);
    }
    // A cross-crate body referenced once (this site) is not duplicated by inlining: its out-of-line
    // copy goes dead. ATTR_XCRATE stands for the code size rustc's crate boundary (lto = "off")
    // keeps out of each caller, which a single site does not pay, so it decides as a same-crate
    // body: the O3 implicit #[inline] the snapshot took off comes back (rust_tokenize: State::next,
    // 96 insts, called only from the bench loop, stayed a call and cost +11% instructions, +20% cycles)
    let attrs = if attrs & ATTR_XCRATE != 0 && single && !lim.lto && !opt_off(options, "-xcrate-single") {
        (attrs & !ATTR_XCRATE) | ATTR_HINT
    } else {
        attrs
    };
    if attrs & ATTR_XCRATE != 0 && !lim.lto {
        if n <= nargs + nrets + 2 && meta.blocks <= 2 {
            return Some(RULE_TINY);
        }
        return (site.leaf && !meta.unwinds && n <= XCRATE_LEAF_INSTS && meta.blocks <= lim.leaf_blocks).then_some(RULE_SMALL_LEAF);
    }
    if attrs & ATTR_CHAIN != 0 && single && (hot || in_loop) && n <= lim.chain_single_insts
        && !opt_off(options, "-chainsingle") && work_per_size(callee).unwrap_or(1.0) <= PGO_LOOP_WORK {
        return Some(RULE_CHAIN);
    }
    let skip_cost = large_caller && !hot && !in_loop && n > INLINE_TINY_LOOP_INSTS;
    if !skip_cost && !opt_off(options, "-costmodel") && depth < HISTORY_DEPTH_LIMIT {
        let past_depth = multi_depth > TOP_DOWN_DEPTH_LIMIT;
        let threshold = if past_depth { 30 } else { inline_threshold(meta.blocks, attrs) };
        if (!past_depth || meta.blocks == 1) && *site.cost.get_or_init(|| inline_cost(callee, site.calls, meta.guards.as_deref())) <= threshold {
            return Some(RULE_COST);
        }
    }
    // The existing size heuristics admit only tiny bodies or inline(always) at
    // unvisited sites; the two additional admissions above do not need samples.
    if unsampled && n > INLINE_FREE_INSTS {
        return (attrs & ATTR_ALWAYS != 0 && n <= lim.always_insts).then_some(RULE_ALWAYS);
    }
    // Keep ordinary low-priority sites inlinable, but reserve expansive
    // hinted bodies for hot sites and closure chains. This bound also applies
    // before samples exist, preventing structural builds from spending their
    // growth allowance on large peripheral helpers. A site in a loop is no peripheral helper:
    // rustc inlines an #[inline] body there by its cost alone (LLVM's inline-hint threshold), and
    // which loop block the samples or counts call hot varies from build to build (an app's
    // reconcile's derived `MirrorEntry::clone`, 138 insts, in the per-entity loop: inlined in one
    // O3 build, a call in the next; GAPB).
    let mut lim = *lim;
    let in_loop = in_loop && !opt_off(options, "-loopinline");
    if !hot && !in_loop && attrs & ATTR_CHAIN == 0 { lim.hint_insts = lim.hint_insts.min(120); }
    let ordinary = if callee.naked { None } else {
        inline_rule_for_shape(site.leaf, meta.blocks, nargs, nrets, attrs, &lim, n)
    };
    ordinary.or_else(|| {
        (hot && n <= lim.hot_insts).then_some(RULE_SMALL_LEAF)
    })
}

/// PGO: a site the counts saw run at least this often per call of the function being inlined
/// into (profile::inline_freqs units: 0.1 per run) is very hot: any body up to the
/// inline(always) size may inline there (LLVM's hot-callsite threshold, which rustc PGO uses: it
/// inlines html_parse's process_entity) -- if the body does not loop: what inlining saves is the
/// call, and a body that iterates per call (sdf_glyphs' esdt over a row: +5.6% instructions when
/// it went into each caller) pays for its call many times over.
const PGO_VERY_HOT: f32 = 1.0;
/// ... a body loops when it runs more instructions per call than this many times its size
/// (HotSpot's back-edge / invocation ratio: a loop body is one that iterates about that often per
/// call). Measured on the counts: llm_host's HostDecodeBench::step
/// 3.9 (inlined: its caller specialises it), sdf_glyphs' esdt 31 (kept out of line).
const PGO_LOOP_WORK: f64 = 8.0;

/// A counted body's instructions executed per call over its size (1: straight-line code; a loop
/// raises it by its trips). None: no counts.
pub fn work_per_size(f: &Func) -> Option<f64> {
    let entry = f.blocks.first().map_or(-1.0, |b| b.count);
    if entry <= 0.0 {
        return None;
    }
    let (mut work, mut size) = (0.0f64, 0usize);
    for b in &f.blocks {
        size += b.insts.len() + 1;
        work += b.count.max(0.0) as f64 * (b.insts.len() + 1) as f64;
    }
    Some(work / entry as f64 / size.max(1) as f64)
}

fn pgo_site_limits(lim: &InlineLimits, counted: bool, priority: u32, callee: &Func, meta: &CalleeMeta) -> InlineLimits {
    let loops = || match work_per_size(callee) {
        Some(w) => w > PGO_LOOP_WORK,
        None => meta.has_loop(callee),
    };
    if counted && f32::from_bits(priority) >= PGO_VERY_HOT && !loops() {
        InlineLimits { hot_insts: lim.hot_insts.max(lim.always_insts), ..*lim }
    } else {
        *lim
    }
}

/// What `XCratePolicy` decides for one cross-crate (`ATTR_XCRATE`) call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XCrateLift {
    /// The wall stays: cold, unprofiled, budget spent, or the callee too large.
    KeepWall,
    /// Lifted by the counted frequency of the site.
    HotPgo,
    /// Lifted because the site's constant arguments shrink the body enough.
    SpecializedPgo,
}

/// PGO-budgeted cross-crate lifting for one call site: never without counts (`counted`: an
/// unprofiled, structural or `--ahead` stand-in build keeps every wall), never for a cold callee,
/// never past the caller's budget (`xcrate_budget_used`), and a body that loops per call only
/// when it is a leaf-sized one. `raw_insts`: the callee as written; `spec_insts`: its size as
/// this site's constant arguments leave it, when the site is priced that way.
pub fn eval_xcrate_lift(policy: &XCratePolicy, callee: &Func, attrs: u8, counted: bool, freq: f32, in_loop: bool, raw_insts: usize, spec_insts: Option<usize>, xcrate_budget_used: usize) -> XCrateLift {
    let has_loop = || relax_backend::regalloc::loop_depths(callee, &reachable(callee)).iter().any(|d| *d > 0);
    eval_xcrate_lift_with_loop(policy, callee, attrs, counted, freq, in_loop, raw_insts, spec_insts, xcrate_budget_used, has_loop)
}

fn eval_xcrate_lift_with_loop(policy: &XCratePolicy, callee: &Func, attrs: u8, counted: bool, freq: f32, in_loop: bool, raw_insts: usize, spec_insts: Option<usize>, xcrate_budget_used: usize, has_loop: impl FnOnce() -> bool) -> XCrateLift {
    if !policy.enabled || !counted || attrs & ATTR_XCRATE == 0 || attrs & (ATTR_COLD | ATTR_COLD_SRC) != 0 {
        return XCrateLift::KeepWall;
    }
    if let Some(s) = spec_insts {
        if freq >= HOT_FREQ && raw_insts > 0 && raw_insts <= policy.max_spec_insts && s <= policy.max_hot_insts
            && s * 100 <= raw_insts * (100 - (policy.min_spec_shrink_pct as usize).min(100))
            && xcrate_budget_used.saturating_add(s) <= policy.caller_budget_insts {
            return XCrateLift::SpecializedPgo;
        }
    }
    let hot_enough = freq >= policy.hot_freq_threshold() || in_loop && freq >= policy.loop_hot_freq_threshold();
    if hot_enough && raw_insts <= policy.max_hot_insts && xcrate_budget_used.saturating_add(raw_insts) <= policy.caller_budget_insts {
        let loops = || match work_per_size(callee) {
            Some(w) => w > PGO_LOOP_WORK,
            None => has_loop(),
        };
        if raw_insts <= XCRATE_LEAF_INSTS || !loops() {
            return XCrateLift::HotPgo;
        }
    }
    XCrateLift::KeepWall
}

/// RELAX_INLINE_TRACE=<suffix>[,<suffix>...]: the callers whose site decisions (and O3 snapshot) are traced
pub fn inline_trace(name: &str) -> bool {
    static T: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&T, "RELAX_INLINE_TRACE").is_some_and(|t| t.split(',').any(|p| name.ends_with(p)))
}

struct AncestryNode {
    fn_id: u32,
    parent: u32,
    depth: u32,
}

struct AncestryTree {
    nodes: Vec<AncestryNode>,
    block_node: Vec<u32>,
}

impl AncestryTree {
    fn new(self_id: u32, nblocks: usize) -> Self {
        Self {
            nodes: vec![AncestryNode { fn_id: self_id, parent: u32::MAX, depth: 0 }],
            block_node: vec![0; nblocks],
        }
    }

    fn owner(&self, bi: usize) -> u32 { self.nodes[self.block_node[bi] as usize].fn_id }

    fn depth(&self, bi: usize) -> usize { self.nodes[self.block_node[bi] as usize].depth as usize }

    fn contains(&self, bi: usize, target: u32) -> bool {
        let mut cur = self.block_node[bi];
        while cur != u32::MAX {
            let n = &self.nodes[cur as usize];
            if n.fn_id == target { return true; }
            cur = n.parent;
        }
        false
    }

    fn push_child(&mut self, parent_bi: usize, callee_id: u32, start: usize, new_blocks: usize) {
        debug_assert_eq!(self.block_node.len(), start);
        debug_assert!(new_blocks > start);
        let parent = self.block_node[parent_bi];
        let node = self.nodes.len() as u32;
        self.nodes.push(AncestryNode { fn_id: callee_id, parent, depth: self.nodes[parent as usize].depth + 1 });
        self.block_node.push(parent); // caller's continuation
        self.block_node.resize(new_blocks, node);
    }
}

struct CalleeMeta {
    inst_count: usize,
    raw: usize,
    blocks: usize,
    unwinds: bool,
    has_loop: std::cell::OnceCell<bool>,
    guards: Option<Vec<bool>>,
    cold_blocks: std::cell::OnceCell<Option<Vec<bool>>>,
    site: std::cell::OnceCell<SiteFacts>,
    copy: std::cell::OnceCell<(usize, usize)>,
}

struct SiteFacts {
    id: u32,
    calls: usize,
    returns: usize,
    recursive: bool,
    leaf: bool,
    cost: std::cell::OnceCell<usize>,
}

impl CalleeMeta {
    fn new(f: &Func) -> Self {
        let guards = guard_blocks(f);
        let (mut raw, mut priced, mut blocks, mut unwinds) = (0, 0usize, 0usize, false);
        for (bi, b) in f.blocks.iter().enumerate() {
            raw += b.insts.len();
            if guards.as_ref().is_some_and(|g| g[bi]) { continue; }
            priced += b.insts.len();
            blocks += 1;
            unwinds |= matches!(b.term, Term::Resume | Term::Invoke(..));
        }
        Self {
            inst_count: priced.saturating_sub(f.guard_size.insts as usize),
            raw, blocks: blocks.saturating_sub(f.guard_size.blocks as usize), unwinds,
            has_loop: Default::default(),
            guards, cold_blocks: Default::default(), site: Default::default(), copy: Default::default(),
        }
    }

    // Queue ordering usually needs only the block sizes. Defer the DFS
    // until loop-sensitive pricing or an actual inline needs its answer.
    fn has_loop(&self, f: &Func) -> bool {
        *self.has_loop.get_or_init(|| has_back_edge(f))
    }

    /// What a copy brings: instructions, terminators and moves, and the calls an
    /// invoked site must split off.
    fn copy(&self, f: &Func) -> (usize, usize) {
        *self.copy.get_or_init(|| {
            let (mut cost, mut calls) = (f.params.len(), 0);
            for b in &f.blocks {
                cost += b.insts.len() + 1;
                if let Term::Ret(values) = &b.term { cost += values.len(); }
                calls += b.insts.iter().filter(|i| matches!(i, Inst::Call(..))).count();
            }
            (cost, calls)
        })
    }

    // Only sites actually priced by the queue need the full call census.
    fn site(&self, f: &Func, id: u32) -> &SiteFacts {
        self.site.get_or_init(|| {
            let (mut calls, mut returns, mut recursive, mut leaf) = (0, 0, false, true);
            for (bi, b) in f.blocks.iter().enumerate() {
                let cold = matches!(b.term, Term::Unreachable | Term::Resume);
                returns += usize::from(matches!(b.term, Term::Ret(_)));
                for (ii, i) in b.insts.iter().enumerate() {
                    if !inline_call_like(i) { continue; }
                    recursive |= matches!(i, Inst::Call(Callee::Fn(c), ..) if *c == id);
                    if f.guard_call(bi, ii) { continue; }
                    calls += 1;
                    if !cold && matches!(i, Inst::Call(c, ..) if !matches!(c, Callee::Host(_) | Callee::CHost(..))) {
                        leaf = false;
                    }
                }
            }
            SiteFacts { id, calls, returns, recursive, leaf, cost: Default::default() }
        })
    }
}

/// Blocks on panic paths (`dom::cold_blocks`) or reachable only via `Term::Invoke` unwind edges.
fn inline_cold_blocks(f: &Func) -> Vec<bool> {
    let n = f.blocks.len();
    if n == 0 {
        return Vec::new();
    }
    let reach = reachable(f);
    inline_cold_from_reach(f, &reach)
}

fn inline_cold_from_reach(f: &Func, reach: &[bool]) -> Vec<bool> {
    let mut panic = relax_backend::dom::cold_blocks(f, reach);
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..))) {
        for (c, &live) in panic.iter_mut().zip(reach) { *c |= !live; }
        return panic;
    }
    let mut normal = vec![false; f.blocks.len()];
    let mut st = vec![0u32];
    while let Some(b) = st.pop() {
        if normal[b as usize] {
            continue;
        }
        normal[b as usize] = true;
        match f.blocks[b as usize].term {
            Term::Invoke(t, _) => st.push(t),
            ref t => st.extend(t.succs()),
        }
    }
    for (c, live) in panic.iter_mut().zip(normal) { *c |= !live; }
    panic
}

/// Use the same panic and cleanup exclusions when gathering callees
/// as when copying their blocks. Most tiny helpers need no mask.
pub fn callee_cold_blocks(f: &Func) -> Option<Vec<bool>> {
    f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..) | Term::Resume | Term::Unreachable))
        .then(|| inline_cold_blocks(f))
}

fn extend_cold_blocks(f: &Func, cold_blk: &mut Vec<bool>, bi: usize, start: usize, callee_blocks: usize, callee_cold: Option<&[bool]>, use_coldpad: bool) {
    let parent_cold = cold_blk[bi];
    cold_blk.resize(f.blocks.len(), parent_cold);
    if use_coldpad {
        if !parent_cold {
            if let Some(cc) = callee_cold {
                for (cb, &c) in cc.iter().enumerate() {
                    cold_blk[start + 1 + cb] = c;
                }
                let extra_start = start + 1 + callee_blocks;
                if extra_start < f.blocks.len() {
                    for b in start + 1..f.blocks.len() {
                        if cold_blk[b] {
                            if let Term::Invoke(t, _) = f.blocks[b].term {
                                if (t as usize) >= extra_start {
                                    cold_blk[t as usize] = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        for b in start..f.blocks.len() {
            cold_blk[b] = matches!(f.blocks[b].term, Term::Unreachable | Term::Resume);
        }
    }
}

// Inlining needs only the presence of a reachable cycle. Keep the successor
// iterator in the DFS frame so even wide switch tables are visited only once.
fn has_back_edge(f: &Func) -> bool {
    let Some(entry) = f.blocks.first() else { return false };
    if matches!(entry.term, Term::Ret(_) | Term::Resume | Term::Unreachable) || forward_only(f) { return false; }
    let mut color = vec![0u8; f.blocks.len()];
    let mut stack = vec![(0, f.blocks[0].term.succs())];
    color[0] = 1;
    while let Some((b, succs)) = stack.last_mut() {
        match succs.next() {
            Some(t) => match color[t as usize] {
                1 => return true,
                0 => {
                    color[t as usize] = 1;
                    stack.push((t as usize, f.blocks[t as usize].term.succs()));
                }
                _ => {}
            },
            None => {
                color[*b] = 2;
                stack.pop();
            }
        }
    }
    false
}

// The snapshot, prepared bodies and boxed specializations are pinned for this round.
type CalleeMetas = FxHashMap<*const Func, CalleeMeta>;

fn meta_of<'a>(metas: &'a mut CalleeMetas, f: &Func) -> &'a CalleeMeta {
    metas.entry(f).or_insert_with(|| CalleeMeta::new(f))
}

/// Follow only ATTR_CHAIN forwarding bodies. A failed search closes the whole
/// visited set. A successful search proves only its root (other branches may cycle).
fn loop_chain(root: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, memo: &mut FxHashMap<u32, u8>, metas: &mut CalleeMetas) -> bool {
    const VISITING: u8 = 0;
    const NO: u8 = 1;
    const YES: u8 = 2;
    if let Some(&known) = memo.get(&root) { return known == YES; }
    let mut pending = vec![root];
    let mut seen = Vec::new();
    let mut reaches_loop = false;
    while let Some(id) = pending.pop() {
        if let Some(&known) = memo.get(&id) {
            if known == YES { reaches_loop = true; break; }
            continue;
        }
        memo.insert(id, VISITING);
        seen.push(id);
        let Some((p, attrs)) = get(id) else { continue };
        if attrs & ATTR_CHAIN == 0 { continue; }
        let callee = unsafe { &*p };
        let meta = meta_of(metas, callee);
        if meta.has_loop(callee) { reaches_loop = true; break; }
        for b in &callee.blocks {
            for inst in &b.insts {
                if let Inst::Call(Callee::Fn(c), ..) = inst { pending.push(*c); }
            }
        }
    }
    if reaches_loop {
        for id in seen { memo.remove(&id); }
        memo.insert(root, YES);
    } else {
        for id in seen { memo.insert(id, NO); }
    }
    reaches_loop
}

/// A covered call has just been spliced into the fast path. A wait or a back edge
/// kills coverage, including on any return that reaches the caller's continuation.
fn extend_inline_cover(f: &Func, start: usize, block_covered: &mut [bool]) {
    let boff = start + 1;
    let end = f.blocks.len();
    let succ: Vec<Vec<u32>> = f.blocks[boff..].iter().map(|b| b.term.succs()
        .filter(|&s| (boff..end).contains(&(s as usize)))
        .map(|s| s - boff as u32).collect()).collect();
    let (order, rank) = crate::patched::rpo(&succ, &[0]);
    let preds = crate::patched::preds_in(&succ, &order);
    let mut out_cov = vec![false; succ.len()];
    let mut ret_preds = Vec::new();
    for &u in &order {
        let in_cov = if u == 0 { preds[0].is_empty() } else {
            !preds[u].is_empty() && preds[u].iter().all(|&p| rank[p as usize] < rank[u] && out_cov[p as usize])
        };
        let b = boff + u;
        block_covered[b] = in_cov;
        out_cov[u] = in_cov && !(0..f.blocks[b].insts.len()).any(|k| crate::patched::is_wait(f, b, k));
        if f.blocks[b].term.succs().any(|s| s as usize == start) { ret_preds.push(u); }
    }
    block_covered[start] = !ret_preds.is_empty() && ret_preds.iter().all(|&u| out_cov[u]);
}

/// Size decisions use only the shared, unspecialized body. They bypass
/// preparation, PGO, and the ordered inliner's speed-rule statistics.
pub fn inline_calls_ordered_with_objective(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, prepared: &dyn Fn(u32) -> Option<(*const Func, *const Func)>, single: &dyn Fn(u32, u32) -> bool, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, freqs: Option<&[f32]>, stats: Option<&mut InlineStats>, objective: OptObjective) -> Vec<(u32, usize)> {
    if objective == OptObjective::Speed {
        inline_calls_ordered(options, f, self_id, get, prepared, single, nounwind, lim, freqs, stats)
    } else {
        inline_calls_with_objective(options, f, self_id, get, nounwind, lim, objective)
    }
}

/// Frequencies must describe this exact RIR. New blocks inherit the site's priority.
/// The queue uses stable block/instruction indices: splitting invalidates only the tail,
/// whose calls are enqueued again in the new continuation block.
/// `single(caller, callee)` proves that caller's O1 body owns the sole reference.
/// `prepared(callee)`: the callee bottom-up (O3), as (the body to inline: its own first inlining
/// round, unoptimised; the optimised body that prices the site). A site takes it when the priced
/// body passes the rules and fits, charging the growth ceiling with the priced size; otherwise
/// the site is decided on `get`'s body as before (top-down), whose calls then come up here again.
pub fn inline_calls_ordered(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, prepared: &dyn Fn(u32) -> Option<(*const Func, *const Func)>, single: &dyn Fn(u32, u32) -> bool, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, freqs: Option<&[f32]>, mut stats: Option<&mut InlineStats>) -> Vec<(u32, usize)> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let mut inst_count = inline_inst_count(f);
    if let Some(s) = stats.as_deref_mut() {
        s.growth_before.get_or_insert(inst_count);
        s.hot_left = 0;
        s.left = [0; 5];
        s.rejected.clear();
        s.hot_rejected.clear();
    }
    // remarks of this round (a later round sees the calls the first one kept again)
    if let Some(s) = stats.as_deref_mut() {
        s.remarks.clear();
    }
    if !f.patched_path && f.guard_calls.is_empty()
        && !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(_), ..)))) {
        if let Some(s) = stats.as_deref_mut().filter(|s| !s.remarks_only) { s.growth_after = inst_count; }
        return Vec::new();
    }
    let reach = reachable(f);
    let depths = relax_backend::regalloc::loop_depths(f, &reach);
    let freqs = freqs.filter(|v| v.len() == f.blocks.len());
    // PGO: a counted body's frequencies are per entry (profile::inline_freqs: 0.1 per run per call)
    let counted = freqs.is_some() && relax_backend::profile::has_counts(f);
    let mut priorities: Vec<(u32, bool, bool)> = depths.iter().enumerate().map(|(b, d)| {
        freqs.map_or((*d, *d >= 1 && f.blocks.len() <= 64, false), |v| (v[b].max(0.0).to_bits(), v[b] >= HOT_FREQ, v[b] == 0.0))
    }).collect();
    // PGO: a counted body's loop sites are the blocks the counts saw repeat per entry, not every
    // block a loop holds (a loop that never iterates gets no bottom-up preparation)
    let mut loop_sites: Vec<bool> = relax_backend::profile::repeated_blocks(f).unwrap_or_else(|| depths.iter().map(|d| *d > 0).collect());
    let mut ancestry = AncestryTree::new(self_id, f.blocks.len());
    let mut arg_slots = None;
    let mut multi_depths = vec![0; f.blocks.len()];
    let mut queue = BinaryHeap::new();
    let mut budget = lim.budget;
    let mut growth_limit = lim.growth_limit.unwrap_or_else(|| growth_ceiling(inst_count, false));
    // the size the ceiling sees: the actual size, but a priced callee counts its priced size
    let mut priced = inst_count;
    // Keep the separate raw-size free allowance.
    let mut free_budget = if opt_off(options, "-freecap") { usize::MAX } else { InlineLimits::tier1().budget };
    // A non-tiny cost-model inline cannot spend the allowance for tiny bodies.
    let mut tiny_budget = free_budget;
    let mut tiny_loop_budget = 8 * InlineLimits::tier1().budget;
    let tiny_loops = !opt_off(options, "-tinyloop");
    let big_cost_gate = !opt_off(options, "-bigcostgate");
    // the instructions XCratePolicy's lifted sites brought in (hottest sites first: the queue's order)
    let mut xcrate_budget_used: usize = 0;
    let mut inlined = Vec::new();
    let mut guards = Vec::new();
    // RELAX_INLINE_TRACE=<suffix>: every site decision of the callers whose name ends with it
    let trace = inline_trace(&f.name);
    // a split body (`patched::split_patched_path`): its fast half takes a copy a patch must reach in
    // only where an exit covers the site (one ran on every path since a frame last may have
    // waited, and no call is before the site in its block), unguarded; its patched path keeps its
    // calls. Carry coverage through each splice before its new calls enter the queue.
    let mut split = f.patched_path.then(|| crate::patched::exit_cover(options, f));
    let keep_rejected = stats.is_some() || trace;
    let mut structural_remarks = Vec::new();
    let mut metas = CalleeMetas::default();
    let mut loop_chains = FxHashMap::default();
    let mut chains = FxHashMap::default();
    let use_coldpad = !opt_off(options, "-coldpad");
    let use_colddepth = !opt_off(options, "-colddepth");
    let mut cold_blk = if use_coldpad {
        inline_cold_from_reach(f, &reach)
    } else {
        f.blocks.iter().map(|b| matches!(b.term, Term::Unreachable | Term::Resume)).collect()
    };
    let bounded = !counted && lim.bounds.is_some();
    let specialize = bounded && inst_count >= 1000;
    let constant = |defs: &[(u32, Option<i64>)], a: &VReg| {
        defs.get(a.0 as usize).and_then(|&(n, k)| if n == 1 { k } else { None })
    };
    let mut enqueue = |f: &Func, kdef: &[(u32, Option<i64>)], start: usize, split: &Option<(Vec<bool>, Vec<bool>)>, cold_blk: &[bool], priorities: &[(u32, bool, bool)], loop_sites: &[bool], ancestry: &AncestryTree, metas: &mut CalleeMetas, queue: &mut BinaryHeap<_>| {
        for bi in start..f.blocks.len() {
            if cold_blk[bi] || lim.bounds.is_some_and(|b| ancestry.depth(bi) >= b.depth) { continue; }
            // Hot and loop sites come first, hottest first: a chain only orders
            // sites of one frequency, so a cold chain (a setup path's
            // `Iterator::all`) never spends a bounded pass's room before a
            // hot loop's index or step is reached.
            let hot = priorities[bi].1 || loop_sites[bi];
            let in_patched = split.as_ref().is_some_and(|(block_patched, _)| block_patched[bi]);
            for (ii, inst) in f.blocks[bi].insts.iter().enumerate() {
                let Inst::Call(Callee::Fn(id), args, _) = inst else { continue };
                let found = if in_patched || f.guard_call(bi, ii) { None } else { get(*id) };
                let Some((p, attrs)) = found.filter(|_| !ancestry.contains(bi, *id)) else {
                    // Price rejected calls last. Splits discard stale tail entries
                    // before their continuations record the surviving sites.
                    if keep_rejected {
                        queue.push((hot, priorities[bi].0, false, Reverse(usize::MAX), Reverse(bi), Reverse(ii)));
                    }
                    continue;
                };
                let callee = unsafe { &*p };
                let priced = if loop_sites[bi] { prepared(*id).map_or(p, |x| x.1) } else { p };
                let size = meta_of(metas, unsafe { &*priced }).inst_count;
                // Complete a forwarding chain that exposes a loop before spending
                // growth on ordinary calls as hot. An ordinary wrapper may lead into one.
                let chain = *chains.entry(*id).or_insert_with(|| {
                    attrs & ATTR_CHAIN != 0 && loop_chain(*id, get, &mut loop_chains, metas)
                        || callee.blocks.iter().any(|b| b.insts.iter().any(|i| match i {
                            Inst::Call(Callee::Fn(c), ..) => loop_chain(*c, get, &mut loop_chains, metas),
                            _ => false,
                        }))
                });
                let chain = chain || loop_sites[bi] && attrs & ATTR_CHAIN != 0;
                // In an unprofiled loop a single surviving accessor can keep
                // a whole stack object in memory. Give tiny leaves and forced
                // copies with constant selectors first use of the shared room.
                let priority = if bounded && loop_sites[bi] && size <= INLINE_FREE_INSTS && callee.blocks.len() == 1
                    && !callee.blocks[0].insts.iter().any(|i| matches!(i, Inst::Call(..))) {
                    u32::MAX
                } else if specialize && loop_sites[bi] && attrs & ATTR_ALWAYS != 0 && size > INLINE_FREE_INSTS
                    && args.iter().any(|a| constant(kdef, a).is_some()) {
                    u32::MAX - 1
                } else {
                    priorities[bi].0
                };
                queue.push((hot, priority, chain, Reverse(size), Reverse(bi), Reverse(ii)));
            }
        }
    };
    // f's registers: (definitions, the constant of a single definition) -- a site's constant
    // arguments price its callee in context (specialize_for_args); kept current as bodies move in
    let mut kdef: Vec<(u32, Option<i64>)> = vec![(0, None); f.vregs.len()];
    fn note_defs(kdef: &mut Vec<(u32, Option<i64>)>, insts: &[Inst], nv: usize) {
        kdef.resize(nv, (0, None));
        for i in insts {
            let k = match i {
                Inst::Iconst(_, k) => Some(*k),
                Inst::Mov(_, a) if kdef[a.0 as usize].0 == 1 => kdef[a.0 as usize].1,
                _ => None,
            };
            i.defs(|d| {
                let e = &mut kdef[d.0 as usize];
                e.0 += 1;
                e.1 = if e.0 == 1 { k } else { None };
            });
        }
    }
    for p in &f.params { kdef[p.0 as usize].0 = 1; }
    for b in 0..f.blocks.len() { note_defs(&mut kdef, &f.blocks[b].insts, f.vregs.len()); }
    enqueue(f, &kdef, 0, &split, &cold_blk, &priorities, &loop_sites, &ancestry, &mut metas, &mut queue);
    let mut specialized: FxHashMap<(u32, bool, Vec<Option<i64>>), Option<Box<Func>>> = FxHashMap::default();
    let mut no_exit_calls = 0u32;
    let mut room = lim.bounds.map(|b| b.insts.saturating_sub(self::inst_count(f)));
    while let Some((.., Reverse(bi), Reverse(ii))) = queue.pop() {
        pass_checkpoint();
        let Some(Inst::Call(Callee::Fn(id), args, rets)) = f.blocks[bi].insts.get(ii) else { continue };
        if f.guard_call(bi, ii) {
            if stats.is_some() {
                structural_remarks.push((bi, SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: *id, why: WHY_GUARD, hot: priorities[bi].1, size: 0, a: 0, b: 0 }));
            }
            continue;
        }
        let (in_patched, covered) = match &split {
            Some((block_patched, block_covered)) => (block_patched[bi], block_covered[bi] && !(0..ii).any(|k| crate::patched::is_wait(f, bi, k))),
            None => (false, false),
        };
        if in_patched {
            if stats.is_some() {
                structural_remarks.push((bi, SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: *id, why: WHY_PATCHED_PATH, hot: priorities[bi].1, size: 0, a: 0, b: 0 }));
            }
            continue;
        }
        // a body this site may not take in: a split body, or (in a split body's fast half) a copy a
        // patch must reach where no exit covers the site, or one holding guards of its own
        let no_exit = |c: &Func| c.patched_path || split.is_some() && crate::patched::patch_reaches(c) && !(covered && c.guard_calls.is_empty());
        let mut kept_for_exit = false;
        let id = *id;
        let found = get(id);
        let recursive = ancestry.contains(bi, id);
        // The bottom-up body first, then the snapshot body (inlined body, priced body).
        let mut pick = None;
        // Charge a copy its unspecialized body, moves, possible invoke splits, and the slow call
        // and flag / version tests of a live guard. The deleted call pays for its own moves.
        let invoke = matches!(f.blocks[bi].term, Term::Invoke(..)) && ii + 1 == f.blocks[bi].insts.len();
        let credit = args.len() + rets.len() + 3;
        let guard_cost = if split.is_none() { 2 + 4 * usize::from(f.copy_ver.is_some()) } else { 0 };
        let copy_cost = |callee: &Func, metas: &mut CalleeMetas| {
            let (cost, calls) = meta_of(metas, callee).copy(callee);
            let flags = callee.unguarded_flags.len() + usize::from(callee.patch_flag.is_some());
            let guards = if flags > 0 && guard_cost > 0 { 3 * flags + guard_cost } else { 0 };
            (cost + if invoke { calls } else { 0 } + guards).saturating_sub(credit)
        };
        // Most sites of a full body are refused here, before anything prices them.
        // SAFETY: `get` returns bodies of the caller's snapshot, which outlives this pass.
        let over = room.zip(found).map(|(left, (p, _))| (unsafe { copy_cost(&*p, &mut metas) }, left)).filter(|(cost, left)| cost > left);
        let offered = found.filter(|_| over.is_none());
        // bottom-up bodies serve sites in loops (where a callee's own inlining pays per
        // iteration); elsewhere the snapshot body decides, top-down, and no preparation is made
        let bottom = if loop_sites[bi] && offered.is_some() && !recursive { prepared(id) } else { None };
        let plain = [bottom.map(|(b, s)| (true, b, s)), offered.map(|(p, _)| (false, p, p))];
        // Normally price as written first. A forced copy in a large loop
        // benefits from avoiding work on the arms its arguments exclude.
        let constant = |a: &VReg| constant(&kdef, a);
        let first = specialize && loop_sites[bi] && !recursive && found.is_some_and(|(_, a)| a & ATTR_ALWAYS != 0)
            && args.iter().any(|a| constant(a).is_some());
        let mut site_cold = None;
        let mut tries = 0;
        // The first refusal supplies the remark when nothing is taken.
        let mut why = over.map(|(cost, left)| SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: id, why: WHY_GROWTH, hot: priorities[bi].1, size: 0, a: cost as u32, b: left as u32 });
        let want_why = stats.is_some();
        for (in_context, (bottom_up, body, raw)) in [first, !first].into_iter()
            .flat_map(|spec| plain.into_iter().flatten().map(move |p| (spec, p))) {
            // SAFETY: snapshot and prepared bodies are pinned for this round.
            let (callee, raw) = unsafe { (&*body, &*raw) };
            let shape = if in_context {
                if recursive || !args.iter().any(|a| constant(a).is_some()) { break; }
                let consts: Vec<_> = args.iter().map(constant).collect();
                let spec = specialized.entry((id, bottom_up, consts)).or_insert_with_key(|key|
                    specialize_for_args(raw, &key.2).map(Box::new));
                let Some(g) = spec.as_deref() else { continue };
                g
            } else { raw };
            tries += 1;
            if !inline_contexts_fit(f, callee) || !compatible_float_policy(f, callee) { continue; }
            let raw_insts = in_context.then(|| meta_of(&mut metas, raw).inst_count);
            let meta = meta_of(&mut metas, shape);
            let size = meta.inst_count;
            let raw_insts = raw_insts.unwrap_or(size);
            let site = meta.site(shape, id);
            let cost = size.saturating_sub(args.len() + rets.len() + 3);
            // Preserve the raw-size R13 free cap; the paid budget charges net growth.
            let tiny = size <= INLINE_FREE_INSTS;
            let nested_cold = use_colddepth && !priorities[bi].1 && !loop_sites[bi] && ancestry.depth(bi) >= 2;
            let loop_free = tiny_loops && size <= INLINE_TINY_LOOP_INSTS && size <= tiny_loop_budget
                && (priorities[bi].1 || loop_sites[bi]) && meta.blocks <= 2 && site.leaf;
            let free = loop_free || tiny && !nested_cold && size <= tiny_budget;
            // A tiny body (no bigger than the call's own argument/return moves, or within the free
            // size) is admitted whatever the caller has grown to: refusing it keeps a call that costs
            // more than the body (a game on a pool node: encode_cascades left core::mem::drop x130,
            // rc::header_of x140, slice::iter::next x26 as calls -- "budget" -- once big chains had
            // filled the growth ceiling). Only the raw free allowance is charged for it.
            // ... and one no bigger than the call itself costs nothing: no allowance at all.
            let no_growth = cost == 0;
            let attrs = found.unwrap().1;
            let lim_b = pgo_site_limits(lim, counted, priorities[bi].0, shape, meta);
            let mut rule = site_rule(options, shape, id, args.len(), rets.len(), attrs, priorities[bi].1, loop_sites[bi], priorities[bi].2, single(ancestry.owner(bi), id), ancestry.depth(bi), multi_depths[bi], big_cost_gate && inst_count >= 3000, &lim_b, meta);
            // PGO: a cross-crate body the wall kept out comes in where the counts say the call
            // is paid for (XCratePolicy): it then decides as an #[inline] same-crate body does
            if attrs & ATTR_XCRATE != 0 && !lim.lto && rule.is_none()
                && eval_xcrate_lift_with_loop(&lim.xcrate, shape, attrs, counted, f32::from_bits(priorities[bi].0), loop_sites[bi], raw_insts, in_context.then_some(size), xcrate_budget_used, || meta.has_loop(shape)) != XCrateLift::KeepWall {
                let mut site_lim = lim_b;
                site_lim.hot_insts = lim_b.hot_insts.max(lim.xcrate.max_hot_insts);
                site_lim.hint_insts = lim_b.hint_insts.max(lim.xcrate.max_hot_insts);
                rule = site_rule(options, shape, id, args.len(), rets.len(), (attrs & !ATTR_XCRATE) | ATTR_HINT, priorities[bi].1, loop_sites[bi], priorities[bi].2, single(ancestry.owner(bi), id), ancestry.depth(bi), multi_depths[bi], big_cost_gate && inst_count >= 3000, &site_lim, meta).map(|_| RULE_XCRATE_PGO);
            }
            // New admissions respect the actual growth ceiling, including ABI moves.
            let growth = size.saturating_add(args.len()).saturating_add(
                site.returns.saturating_mul(rets.len())
            ).saturating_sub(1);
            let cold_site = lim.cold_tiny && !priorities[bi].1 && !loop_sites[bi] && !tiny && !no_growth && rule != Some(RULE_SINGLE);
            let uncovered = no_exit(callee);
            kept_for_exit |= uncovered;
            let refused = uncovered || cold_blk[bi]
                || recursive || rule.is_none() || cold_site
                || attrs & ATTR_COLD != 0 && !free && rule != Some(RULE_COST)
                || attrs & ATTR_COLD_SRC != 0 && !free
                || callee.params.len() != args.len() || callee.rets.len() != rets.len()
                || match rule.unwrap() {
                    _ if no_growth => false,
                    RULE_COST if tiny && !nested_cold => !free,
                    RULE_COST => size > free_budget || priced.saturating_add(growth) > growth_limit,
                    RULE_SINGLE => !lim.lto && priced.saturating_add(growth) > growth_limit,
                    _ => !free && (cost > budget || (!tiny || nested_cold) && priced > growth_limit),
                };
            if !refused {
                // Specialization preserves block indices. Use its mask for
                // scheduling only, and splice the original certified body.
                if bounded && use_coldpad && in_context && !bottom_up {
                    site_cold = meta.cold_blocks.get_or_init(|| callee_cold_blocks(shape)).clone();
                }
                pick = Some((callee, rule.unwrap(), growth, size, cost, free, loop_free, no_growth, in_context));
                break;
            }
            if want_why && why.is_none() {
                let mk = |why: u8, a: usize, b: usize| SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: id, why, hot: priorities[bi].1, size: size as u32, a: a.min(u32::MAX as usize) as u32, b: b.min(u32::MAX as usize) as u32 };
                why = Some(if uncovered {
                    mk(WHY_NO_EXIT, 0, 0)
                } else if recursive {
                    mk(WHY_RECURSIVE, 0, 0)
                } else if rule.is_none() {
                    mk(WHY_NO_RULE, attrs as usize, 0)
                } else if attrs & ATTR_COLD != 0 && !free && rule != Some(RULE_COST) || attrs & ATTR_COLD_SRC != 0 && !free {
                    mk(WHY_COLD_ATTR, 0, 0)
                } else if callee.params.len() != args.len() || callee.rets.len() != rets.len() {
                    mk(WHY_ARITY, 0, 0)
                } else if cold_site {
                    mk(WHY_COLD_SITE, 0, 0)
                } else {
                    match rule.unwrap() {
                        RULE_COST if tiny && !nested_cold => mk(WHY_FREE_SPENT, tiny_budget, 0),
                        RULE_COST if size > free_budget => mk(WHY_FREE_SPENT, free_budget, 0),
                        RULE_COST | RULE_SINGLE => mk(WHY_GROWTH, priced.saturating_add(growth), growth_limit),
                        _ if cost > budget => mk(WHY_BUDGET, cost, budget),
                        _ => mk(WHY_GROWTH, priced, growth_limit),
                    }
                });
            }
        }
        // makepad inspect experiments (`ab <fn> b=inline:<callee>` / `noinline:`): RELAX_OPT
        // tokens `+inl@<slot>` / `-inl@<slot>` force or forbid this callee's sites
        if !options.opt.is_empty() {
            let tok = |p: &str| options.opt.iter().any(|t| t.strip_prefix(p).and_then(|x| x.parse::<u32>().ok()) == Some(id));
            if tok("-inl@") {
                pick = None;
                why = Some(SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: id, why: WHY_FORBIDDEN, hot: priorities[bi].1, size: 0, a: 0, b: 0 });
            } else if pick.is_none() && tok("+inl@") && !recursive {
                if let Some((p, _)) = found {
                    let callee: &Func = unsafe { &*p };
                    if inline_contexts_fit(f, callee) && !no_exit(callee) && callee.params.len() == args.len()
                        && callee.rets.len() == rets.len() && callee.blocks.iter().any(|b| matches!(b.term, Term::Ret(_))) {
                        let size = meta_of(&mut metas, callee).inst_count;
                        let growth = size.saturating_add(args.len()).saturating_sub(1);
                        pick = Some((callee, RULE_ALWAYS, growth, size, size.saturating_sub(args.len() + rets.len() + 3), false, false, true, false));
                    }
                }
            }
        }
        if let (Some(left), Some((callee, ..))) = (&mut room, pick) {
            let cost = copy_cost(callee, &mut metas);
            if cost > *left {
                pick = None;
                why = Some(SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: id, why: WHY_GROWTH, hot: priorities[bi].1, size: 0, a: cost as u32, b: *left as u32 });
            } else {
                *left -= cost;
            }
        }
        if pick.is_none() {
            if let Some(s) = stats.as_deref_mut() {
                let r = why.unwrap_or(SiteRemark { pos: f.blocks[bi].pos.get(ii).copied().unwrap_or(0), callee: id, why: WHY_NO_BODY, hot: priorities[bi].1, size: 0, a: 0, b: 0 });
                if matches!(r.why, WHY_NO_BODY | WHY_RECURSIVE) {
                    structural_remarks.push((bi, r));
                } else {
                    s.remarks.push(r);
                }
            }
            no_exit_calls += u32::from(kept_for_exit);
        }
        if trace {
            let fq = f32::from_bits(priorities[bi].0);
            let name = found.map_or_else(|| format!("fn#{}", id), |(p, _)| unsafe { &*p }.name.clone());
            match &pick {
                Some((c, r, g, sz, cost, free, _, _, ic)) => eprintln!("inline-trace {}: take {} freq {:.2} rule {} size {} (body {}) growth {} cost {} free {} ctx {} | budget {} priced {} limit {}", f.name, name, fq, r, sz, meta_of(&mut metas, c).inst_count, g, cost, free, ic, budget, priced, growth_limit),
                None => eprintln!("inline-trace {}: left {} freq {:.2} tries {} work/size {:?} | budget {} priced {} limit {}{}", f.name, name, fq, tries, found.and_then(|(p, _)| work_per_size(unsafe { &*p })), budget, priced, growth_limit, if kept_for_exit { " | no exit covers the site" } else { "" }),
            }
        }
        let Some((callee, rule, growth, size, cost, free, loop_free, no_growth, in_context)) = pick else { continue };
        let (args, rets) = (args.clone(), rets.clone());
        if rule == RULE_XCRATE_PGO {
            xcrate_budget_used += size;
            if let Some(s) = stats.as_deref_mut() { s.xcrate_insts += size; }
        }
        let callee = Some(callee);
        let rule = Some(rule);
        match rule.unwrap() {
            // the body moves here (its one caller): the ceiling grows by the ceiling the body
            // had compiled alone (its size and its own room), so the calls around it (Vec::push
            // in the absorbed loop) and in it (an absorbed VM handler's #[inline] stack pops)
            // still fit -- moving a body in never shrinks the inlining it would have got on its
            // own (a game's run_core: 25 single-caller opcode handlers moved in with their
            // sizes only, and 47 pop_stack_resolved calls stayed calls on the growth ceiling)
            RULE_SINGLE => growth_limit = growth_limit.saturating_add(growth).saturating_add(single_room(options, size)),
            _ if no_growth => {}
            _ if loop_free => tiny_loop_budget -= size,
            RULE_COST if free => tiny_budget -= size,
            RULE_COST => free_budget -= size,
            _ if free => tiny_budget -= size,
            _ => budget -= cost,
        }
        inlined.push((id, rule.unwrap()));
        if let Some(s) = stats.as_deref_mut() {
            s.inlined += 1;
            s.in_context += usize::from(in_context);
            s.rules[rule.unwrap()] += 1;
            s.hot_inlined += usize::from(priorities[bi].1);
        }
        let start = f.blocks.len();
        let old_block_size = f.blocks[bi].insts.len();
        // the guard code the site adds (`inline_inst_count` does not count it): the callee's, and
        // the site's own guard
        let meta = meta_of(&mut metas, callee.unwrap());
        let mut guard_insts = meta.raw.saturating_sub(meta.inst_count);
        let tracker = arg_slots.get_or_insert_with(|| ArgSlotTracker::new(f));
        let g = inline_site_with_tracker(f, bi, ii, callee.unwrap(), &args, &rets, nounwind, split.is_some(), Some(tracker));
        if let Some((block_patched, block_covered)) = &mut split {
            let end = f.blocks.len();
            block_patched.resize(end, false);
            block_covered.resize(end, false);
            if covered && start + 1 < end {
                extend_inline_cover(f, start, block_covered);
            }
            #[cfg(test)]
            {
                let (_, full_cover) = crate::patched::exit_cover(options, f);
                assert!((0..end).all(|b| !block_covered[b] || full_cover[b]), "inline coverage exceeds exit_cover");
            }
        }
        guard_insts += g.as_ref().map_or(0, |g| g.added);
        guards.extend(g);
        // the call's results lose its definition; the parameter moves and the body add theirs
        // (block `start` is the continuation: instructions that were there already)
        for r in &rets { kdef[r.0 as usize].0 = kdef[r.0 as usize].0.saturating_sub(1); }
        let nv = f.vregs.len();
        note_defs(&mut kdef, &f.blocks[bi].insts[ii..], nv);
        for b in start + 1..f.blocks.len() { note_defs(&mut kdef, &f.blocks[b].insts, nv); }
        let before = inst_count;
        inst_count = (inst_count + f.blocks[bi].insts.len() + f.blocks[start..].iter().map(|b| b.insts.len()).sum::<usize>())
            .saturating_sub(old_block_size + guard_insts);
        // the ceiling counts what moved in (a bottom-up body's unoptimised size: its priced size
        // let collect_hybrid_decode_run take prepared bodies past the room top-down had, llm_host
        // +2.1%), except a body priced in context (its constants fold it right away)
        priced = if in_context { priced.saturating_add(growth) } else { priced + inst_count - before };
        priorities.resize(f.blocks.len(), priorities[bi]);
        let parent_loop = loop_sites[bi];
        loop_sites.resize(f.blocks.len(), parent_loop);
        if !parent_loop && meta.has_loop(callee.unwrap()) {
            let cf = callee.unwrap();
            for (cb, depth) in relax_backend::regalloc::loop_depths(cf, &reachable(cf)).iter().enumerate() {
                loop_sites[start + 1 + cb] = *depth > 0;
            }
        }
        ancestry.push_child(bi, id, start, f.blocks.len());
        let multi_depth = multi_depths[bi];
        multi_depths.resize(f.blocks.len(), multi_depth);
        if meta.site(callee.unwrap(), id).calls > 1 {
            for depth in &mut multi_depths[start + 1..] { *depth += 1; }
        }
        let callee_cold = site_cold.as_deref().or_else(|| use_coldpad.then(|| meta.cold_blocks
            .get_or_init(|| callee_cold_blocks(callee.unwrap())).as_deref()).flatten());
        extend_cold_blocks(f, &mut cold_blk, bi, start, callee.unwrap().blocks.len(), callee_cold, use_coldpad);
        enqueue(f, &kdef, start, &split, &cold_blk, &priorities, &loop_sites, &ancestry, &mut metas, &mut queue);
    }
    unguard_prefix(f, guards);
    share_copy_ver_reads(options, f);
    if let Some(s) = stats.as_deref_mut() {
        // Prefix guards and redundant patched exits can clear whole blocks after
        // the queue drains. Only report structural rejections that survived.
        s.remarks.extend(structural_remarks.into_iter().filter(|(bi, _)| !f.blocks[*bi].insts.is_empty()).map(|(_, r)| r));
    }
    if trace && split.is_some() {
        eprintln!("inline-trace {}: the fast half kept {} calls no exit covers", f.name, no_exit_calls);
    }
    if let Some(s) = stats.as_deref_mut().filter(|s| !s.remarks_only) {
        s.growth_after = inst_count;
        for (bi, block) in f.blocks.iter().enumerate() {
            for (ii, inst) in block.insts.iter().enumerate() {
                let Inst::Call(Callee::Fn(id), args, rets) = inst else { continue };
                if f.guard_call(bi, ii) {
                    continue;
                }
                s.hot_left += usize::from(priorities[bi].1 && !cold_blk[bi]);
                let found = get(*id);
                let callee = found.map(|(p, _)| unsafe { &*p });
                let reason = if cold_blk[bi] {
                    0
                } else if let Some((_, attrs)) = found {
                    let c = callee.unwrap();
                    let meta = meta_of(&mut metas, c);
                    let callee_insts = meta.inst_count;
                    let lim_b = pgo_site_limits(lim, counted, priorities[bi].0, c, meta);
                    let rule = site_rule(options, c, *id, args.len(), rets.len(), attrs, priorities[bi].1, loop_sites[bi], priorities[bi].2, single(ancestry.owner(bi), *id), ancestry.depth(bi), multi_depths[bi], big_cost_gate && inst_count >= 3000, &lim_b, meta);
                    let nested_cold = use_colddepth && !priorities[bi].1 && !loop_sites[bi] && ancestry.depth(bi) >= 2;
                    if ancestry.contains(bi, *id) || rule.is_none() {
                        2
                    } else if (attrs & ATTR_COLD != 0 && rule != Some(RULE_COST) || attrs & ATTR_COLD_SRC != 0) && !(callee_insts <= INLINE_FREE_INSTS && !nested_cold && callee_insts <= tiny_budget) {
                        0
                    } else if c.params.len() != args.len() || c.rets.len() != rets.len() {
                        4
                    } else {
                        3
                    }
                } else {
                    1
                };
                let hot = (priorities[bi].1 && reason != 0).then(|| callee.map_or(0, |c| meta_of(&mut metas, c).inst_count));
                s.reject(callee.map_or_else(|| format!("fn#{}", id), |c| c.name.clone()), reason, hot);
            }
        }
    }
    inlined
}


/// Slot-address provenance shared by all splices in one inlining round.
struct ArgSlotTracker {
    of: Vec<u32>,
    active_arg_slots: u32,
}

impl ArgSlotTracker {
    fn new(f: &Func) -> Self {
        let active_arg_slots = f.slots.iter().filter(|s| s.arg).count() as u32;
        let mut tracker = Self { of: Vec::new(), active_arg_slots };
        if active_arg_slots != 0 {
            tracker.of.resize(f.vregs.len(), u32::MAX);
            tracker.propagate_all(f);
        }
        tracker
    }

    fn live_slot(&self, f: &Func, v: VReg) -> u32 {
        let slot = self.of[v.0 as usize];
        if slot != u32::MAX && f.slots[slot as usize].arg { slot } else { u32::MAX }
    }

    fn step_inst(&mut self, f: &Func, inst: &Inst) -> bool {
        let (d, slot) = match *inst {
            Inst::SlotAddr(d, s) if f.slots[s as usize].arg => (d, s),
            Inst::Mov(d, a) | Inst::IBinI(_, _, d, a, _) => (d, self.live_slot(f, a)),
            _ => return false,
        };
        if slot == u32::MAX || self.live_slot(f, d) == slot {
            return false;
        }
        self.of[d.0 as usize] = slot;
        true
    }

    fn propagate_all(&mut self, f: &Func) {
        loop {
            pass_checkpoint();
            let mut changed = false;
            for b in &f.blocks {
                for inst in &b.insts { changed |= self.step_inst(f, inst); }
            }
            if !changed { break; }
        }
    }

    fn release(&mut self, f: &mut Func, args: &[VReg]) {
        if self.active_arg_slots == 0 { return; }
        for &arg in args {
            let slot = self.live_slot(f, arg);
            if slot != u32::MAX {
                f.slots[slot as usize].arg = false;
                self.active_arg_slots -= 1;
            }
        }
    }

    fn propagate_splice(&mut self, f: &Func, bi: usize, inst_start: usize, start: usize, slot_base: u32, rets: &[VReg]) {
        self.active_arg_slots += f.slots[slot_base as usize..].iter().filter(|s| s.arg).count() as u32;
        if self.active_arg_slots == 0 { return; }
        self.of.resize(f.vregs.len(), u32::MAX);
        let before: Vec<_> = rets.iter().map(|&r| self.live_slot(f, r)).collect();
        loop {
            pass_checkpoint();
            let mut changed = false;
            for i in &f.blocks[bi].insts[inst_start..] { changed |= self.step_inst(f, i); }
            // The continuation at start contains the caller's already visited tail.
            for b in &f.blocks[start + 1..] {
                for i in &b.insts { changed |= self.step_inst(f, i); }
            }
            if !changed { break; }
        }
        // Only a return move can give a pre-existing caller register a new tag.
        if rets.iter().zip(before).any(|(&r, old)| self.live_slot(f, r) != old) {
            self.propagate_all(f);
        }
    }
}

/// The caller's by-value argument copies (`Slot::arg`) handed to a call that is being inlined stop
/// being a call's copy: they become the inlined body's parameter memory, which the body may keep
/// pointers to past what was the call (`format!("{:?}", a)` stores `&a` in an `fmt::Argument` that
/// a later call reads). frame::slot_sets would otherwise read the one call the address now goes to
/// as the copy's owner and colour the copy onto a slot live while the pointer is still read.
fn release_arg_copies(f: &mut Func, args: &[VReg]) {
    if !f.slots.iter().any(|s| s.arg) {
        return;
    }
    // vreg -> the argument copy it addresses: SlotAddr, moves and address arithmetic
    let mut of: Vec<u32> = vec![u32::MAX; f.vregs.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, s) = match i {
                    Inst::SlotAddr(d, s) if f.slots[*s as usize].arg => (*d, *s),
                    Inst::Mov(d, a) | Inst::IBinI(_, _, d, a, _) if of[a.0 as usize] != u32::MAX => (*d, of[a.0 as usize]),
                    _ => continue,
                };
                if of[d.0 as usize] != s {
                    of[d.0 as usize] = s;
                    changed = true;
                }
            }
        }
    }
    for a in args {
        let s = of[a.0 as usize];
        if s != u32::MAX {
            f.slots[s as usize].arg = false;
        }
    }
}

#[cfg(test)]
fn inline_site(f: &mut Func, bi: usize, ii: usize, callee: &Func, args: &[VReg], rets: &[VReg], nounwind: &dyn Fn(u32) -> bool, unguarded: bool) -> Option<NewGuard> {
    inline_site_with_tracker(f, bi, ii, callee, args, rets, nounwind, unguarded, None)
}

fn inline_site_with_tracker(f: &mut Func, bi: usize, ii: usize, callee: &Func, args: &[VReg], rets: &[VReg], nounwind: &dyn Fn(u32) -> bool, unguarded: bool, mut arg_slots: Option<&mut ArgSlotTracker>) -> Option<NewGuard> {
    let id = match &f.blocks[bi].insts[ii] {
        Inst::Call(Callee::Fn(id) | Callee::CFn(id, _), _, _) => *id,
        _ => unreachable!("inline site must name a function instance"),
    };
    if let Some(tracker) = arg_slots.as_deref_mut() {
        tracker.release(f, args);
    } else {
        release_arg_copies(f, args);
    }
    for c in &callee.sret_callees {
        if !f.sret_callees.contains(c) {
            f.sret_callees.push(*c);
        }
    }
    f.used_features |= callee.used_features;
    for &note in &callee.notes {
        if !f.notes.contains(&note) {
            f.notes.push(note);
        }
    }
    for c in &callee.nocapture {
        if !f.nocapture.contains(c) {
            f.nocapture.push(c.clone());
        }
    }
    // the copy's calls keep what its build knew of their callees; a slot both bodies carry a
    // summary of keeps what holds of both (sorted by slot, as `Func::call_summary` searches)
    for &(c, sum) in &callee.call_summaries {
        match f.call_summaries.binary_search_by_key(&c, |x| x.0) {
            Ok(i) => {
                let m = f.call_summaries[i].1.meet(sum);
                if m.has_facts() {
                    f.call_summaries[i].1 = m;
                } else {
                    f.call_summaries.remove(i);
                }
            }
            Err(i) => f.call_summaries.insert(i, (c, sum)),
        }
    }
    // split the block after the call: the continuation takes the block's buffers, the block keeps
    // a copy of its head. The inliners take a block's sites front to back, so the rest of the
    // block is split again at the next one: a tail copied out instead left each piece of a
    // straight-line run holding the capacity of everything after it (rt_lock's `heavy`, 8k calls
    // in a 16k-instruction block: 9 GB for its O3 build)
    let blk = &mut f.blocks[bi];
    let mut head = Vec::with_capacity(ii + 1 + callee.params.len());
    head.extend(blk.insts.drain(..=ii));
    let tail = std::mem::replace(&mut blk.insts, head);
    let mut head_pos = Vec::with_capacity(ii + 1 + callee.params.len());
    head_pos.extend(blk.pos.drain(..=ii));
    let tail_pos = std::mem::replace(&mut blk.pos, head_pos);
    let call = blk.insts.pop().expect("inline site");
    let call_pos = blk.pos.pop().unwrap_or(0);
    let mut old_term = std::mem::replace(&mut blk.term, Term::Unreachable);
    let old_term_pos = blk.term_pos;
    // (the code after the call runs as often as the call)
    let call_count = blk.count;
    // the invoked call itself (last in its block): its body continues at the normal
    // target, and whatever unwinds in it continues at the invoke's cleanup pad
    let mut unwind = None;
    if let Term::Invoke(n, u) = old_term {
        if tail.is_empty() {
            old_term = Term::Jump(n);
            unwind = Some(u);
        }
    }
    let cont = f.blocks.len() as u32;
    f.blocks.push(Block { insts: tail, pos: tail_pos, term: old_term, term_pos: old_term_pos, count: call_count });
    // the inline stack: the callee's body runs in a new context under the call's (its own
    // contexts follow, renumbered); the callee is named by a position in its own body
    let root = f.inl.len() as u64 + 1;
    let anchor = callee.blocks.iter().flat_map(|b| b.pos.iter().copied().chain(std::iter::once(b.term_pos))).find(|&p| p != 0 && pos_ctx(p) == 0).unwrap_or(0);
    f.inl.push((call_pos, anchor));
    f.inl_slots.push(id);
    f.inl_slots.extend_from_slice(&callee.inl_slots);
    // the digest gate: what each new context took in, and whether a frame can wait in it (the
    // body holds a call, or a cycle: an edge to a block at or before its own), parallel to
    // inl_slots (a callee whose lists fell short of its contexts: unknown, and can wait)
    let waits = callee.blocks.iter().enumerate().any(|(b, blk)| blk.insts.iter().any(|i| matches!(i, Inst::Call(..))) || blk.term.succs().any(|t| t as usize <= b));
    f.inl_digest.push(callee.digest.clone());
    f.inl_waits.push(waits);
    for k in 0..callee.inl_slots.len() {
        f.inl_digest.push(callee.inl_digest.get(k).cloned().flatten());
        f.inl_waits.push(callee.inl_waits.get(k).copied().unwrap_or(true));
    }
    let base = f.inl.len() as u64;
    // a callee position in the caller: its own body (context 0) under the new context, its
    // context c (callee.inl[c - 1]) at f.inl[base + c - 1]
    let ctx_of = move |p: u64| -> u64 {
        match pos_ctx(p) {
            _ if p == 0 => 0,
            0 => pos_with_ctx(p, root),
            POS_CTX_LOST => p,
            c => pos_with_ctx(p, base + c),
        }
    };
    for &(cp, a) in &callee.inl {
        f.inl.push((ctx_of(cp), a));
    }
    // map callee vregs and slots
    let vbase = f.vregs.len() as u32;
    let m = |v: VReg| VReg(vbase + v.0);
    f.vregs.reserve(callee.vregs.len());
    for c in &callee.vregs {
        f.vreg(*c);
    }
    for v in &callee.nonnull {
        f.nonnull.push(m(*v));
    }
    for &(v, n, lo, hi) in &callee.ranged {
        f.ranged.push((m(v), n, lo, hi));
    }
    let slot_base = f.slots.len() as u32;
    // the callee's named locals, in its new contexts (side metadata: makepad inspect `locals`)
    for d in &callee.dbg {
        let c = if d.ctx == 0 { root } else { base + d.ctx as u64 };
        if c >= POS_CTX_LOST {
            continue;
        }
        let mv = |v: VReg| if v == DBG_NONE { DBG_NONE } else { m(v) };
        let loc = match &d.loc {
            DbgLoc::Regs(r) => DbgLoc::Regs(r.iter().map(|v| mv(*v)).collect()),
            DbgLoc::Slot(s, o) if *s != u32::MAX => DbgLoc::Slot(slot_base + s, *o),
            DbgLoc::Slot(s, o) => DbgLoc::Slot(*s, *o),
            DbgLoc::Mem(v, o) => DbgLoc::Mem(mv(*v), *o),
        };
        f.dbg.push(DbgVar { ctx: c as u16, local: d.local, loc, k: d.k.clone() });
    }
    // an inlined body's SlotAddrs were moved by its own optimisation: not `born` here
    f.slots.extend(callee.slots.iter().map(|s| Slot { born: false, ..s.clone() }));
    let boff = f.blocks.len() as u32;
    // parameter moves, then jump into the callee body
    for (k, p) in callee.params.iter().enumerate() {
        let d = m(*p);
        f.blocks[bi].insts.push(Inst::Mov(d, args[k]));
        f.blocks[bi].pos.push(call_pos);
    }
    f.blocks[bi].term = Term::Jump(boff);
    f.blocks[bi].term_pos = call_pos;
    // A live session's patchable callee (`Func::patch_flag`): the copy runs while its slot's patch
    // flag, and those of the copies its body inlined unguarded (`Func::unguarded_flags`), read 0;
    // once a patch sets one, the site calls the slot (its new body, or one rebuilt around the new
    // copy). The slow call is never inlined again (`guard_calls`); the callee's own slow calls
    // come along with its body. The inliner drops the guards no frame can wait before
    // (`unguard_prefix`). A build that read its slot's copy version (`Func::copy_ver`) checks that
    // one word first: while it holds the value the build read, no flag its code reads was set
    // after the build began, so the flags are read (in a block of their own) only once it moved.
    // In the copies' order, the ones its body took in first and its own flag last -- never by
    // symbol number: symbols are numbered as a run interns them, so a cached build and a fresh one
    // of the same inputs read the same flags in another order (another relocation list)
    let mut flags: Vec<Sym> = Vec::with_capacity(callee.unguarded_flags.len() + usize::from(callee.patch_flag.is_some()));
    for flag in callee.unguarded_flags.iter().copied().chain(callee.patch_flag) {
        if !flags.contains(&flag) {
            flags.push(flag);
        }
    }
    // a split body's fast half takes the copy in unguarded where an exit covers the site
    // (`patched::split_patched_path`): its flags are noted as a copy before any wait point's are
    if unguarded {
        for flag in flags.drain(..) {
            if !f.unguarded_flags.contains(&flag) {
                f.unguarded_flags.push(flag);
            }
        }
    }
    let mut guard = None;
    let cold = if call_count >= 0.0 { 0.0 } else { -1.0 };
    let slow = (!flags.is_empty()).then(|| {
        let guard_pos = call_pos | POS_GUARD;
        let mut chk = Vec::with_capacity(flags.len() * 3);
        let mut acc = None;
        for &flag in &flags {
            let (a, w) = (f.vreg(Cls::I), f.vreg(Cls::I));
            chk.extend([Inst::Addr(a, flag), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, w, a)]);
            acc = Some(match acc {
                None => w,
                Some(x) => {
                    let o = f.vreg(Cls::I);
                    chk.push(Inst::IBin(IOp::Or, IntTy { bits: 64, signed: false }, o, x, w));
                    o
                }
            });
        }
        let c = f.vreg(Cls::I);
        chk.push(Inst::ICmpI(Cond::Eq, false, c, acc.expect("a guard flag"), 0));
        let (cond, at_site, check) = match f.copy_ver {
            Some((word, ver)) => {
                let (a, w, h) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                let n = chk.len();
                let check = Block { insts: chk, pos: vec![guard_pos; n], term: Term::Unreachable, term_pos: call_pos, count: cold };
                (h, vec![Inst::Addr(a, word), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, w, a), Inst::ICmpI(Cond::Eq, false, h, w, ver as i64)], Some((c, check)))
            }
            None => (c, chk, None),
        };
        let n = at_site.len();
        // its share of the body (`Func::guard_size`): the compare and the branch
        let size = priced_out(&at_site, 1, 0);
        f.guard_size.add(size);
        let added = n + check.as_ref().map_or(0, |(_, b)| b.insts.len()) + 1;
        let blk = &mut f.blocks[bi];
        blk.insts.extend(at_site);
        blk.pos.extend(std::iter::repeat(guard_pos).take(n));
        // the slow call's own position: a call of the callee the front lowered at the same place
        // (an or-pattern's match guard, once per alternative) stays a plain call
        f.guard_calls.push((guard_pos, id));
        guard = Some(NewGuard { cond, fast: boff, check: None, slow: 0, insts: n, size, added, pos: guard_pos, slot: id, flags: std::mem::take(&mut flags) });
        let term = match unwind {
            Some(u) => Term::Invoke(cont, u),
            None => Term::Jump(cont),
        };
        (cond, check, Block { insts: vec![call], pos: vec![guard_pos], term, term_pos: call_pos, count: cold })
    });
    for &(p, s) in &callee.guard_calls {
        f.guard_calls.push((ctx_of(p), s));
    }
    f.guard_size.add(callee.guard_size);
    // calls that may unwind in the callee's blocks, when the callee is inlined at an
    // Invoke: each ends a block of its own whose Invoke continues at the caller's pad
    // (blocks split this way are appended after the callee's)
    let mut extra: Vec<Block> = Vec::new();
    let nextra_base = boff + callee.blocks.len() as u32;
    // PGO: a counted callee's block counts, scaled from its own entries to this call's
    let scale = (call_count >= 0.0 && callee.blocks.first().is_some_and(|b| b.count > 0.0)).then(|| call_count / callee.blocks[0].count);
    let scaled = |c: f32| match scale {
        Some(k) if c >= 0.0 => c * k,
        _ => -1.0,
    };
    for cb in &callee.blocks {
        let moves = if let Term::Ret(vals) = &cb.term { vals.len() } else { 0 };
        let mut insts = Vec::with_capacity(cb.insts.len() + moves);
        for x in &cb.insts {
            insts.push(map_inst(x, &m, slot_base));
        }
        let mut pos = Vec::with_capacity(cb.pos.len() + moves);
        pos.extend(cb.pos.iter().copied().map(ctx_of));
        let mut term = match &cb.term {
            Term::Jump(t) => Term::Jump(t + boff),
            Term::Branch(c, t, e) => Term::Branch(m(*c), t + boff, e + boff),
            Term::Ret(vals) => {
                for (k, v) in vals.iter().enumerate() {
                    insts.push(Inst::Mov(rets[k], m(*v)));
                    pos.push(ctx_of(cb.term_pos));
                }
                Term::Jump(cont)
            }
            Term::Unreachable => Term::Unreachable,
            Term::Switch(..) => unreachable!("Switch is made after optimisation"),
            Term::BranchCmp(..) => unreachable!("BranchCmp is made after optimisation"),
            Term::Invoke(t, e) => Term::Invoke(t + boff, e + boff),
            // the callee's cleanup is done: unwinding goes on in the caller, at the
            // invoke's pad if the call was invoked
            Term::Resume => match unwind {
                Some(u) => Term::Jump(u),
                None => Term::Resume,
            },
        };
        let mut term_pos = ctx_of(cb.term_pos);
        if let Some(u) = unwind {
            // split after every call that may unwind and is not already invoked
            let last_invoked = matches!(cb.term, Term::Invoke(..));
            let n = insts.len();
            let mut cuts: Vec<usize> = Vec::new();
            for (k, x) in insts.iter().enumerate() {
                if let Inst::Call(c, _, _) = x {
                    if may_unwind(c, nounwind) && !(last_invoked && k + 1 == n) {
                        cuts.push(k);
                    }
                }
            }
            if !cuts.is_empty() {
                // pieces: [0..=c0], [c0+1..=c1], ..., [ck+1..n] with the original term
                let mut rest_i = insts;
                let mut rest_p = pos;
                let mut pieces: Vec<(Vec<Inst>, Vec<u64>)> = Vec::new();
                let mut taken = 0;
                for &c in &cuts {
                    let tail_i = rest_i.split_off(c + 1 - taken);
                    let tail_p = rest_p.split_off(c + 1 - taken);
                    pieces.push((std::mem::replace(&mut rest_i, tail_i), std::mem::replace(&mut rest_p, tail_p)));
                    taken = c + 1;
                }
                // the first piece stays this block; the others become extra blocks
                let first_extra = nextra_base + extra.len() as u32;
                let mut it = pieces.into_iter();
                let (i0, p0) = it.next().unwrap();
                insts = i0;
                pos = p0;
                let orig_term = std::mem::replace(&mut term, Term::Invoke(first_extra, u));
                let orig_pos = term_pos;
                term_pos = pos.last().copied().unwrap_or(orig_pos);
                for (k, (ik, pk)) in it.enumerate() {
                    let tp = pk.last().copied().unwrap_or(orig_pos);
                    extra.push(Block { insts: ik, pos: pk, term: Term::Invoke(first_extra + k as u32 + 1, u), term_pos: tp, count: scaled(cb.count) });
                }
                extra.push(Block { insts: rest_i, pos: rest_p, term: orig_term, term_pos: orig_pos, count: scaled(cb.count) });
            }
        }
        f.blocks.push(Block { insts, pos, term, term_pos, count: scaled(cb.count) });
    }
    f.blocks.extend(extra);
    if let Some((c, check, b)) = slow {
        let mut at = f.blocks.len() as u32;
        f.blocks[bi].term = Term::Branch(c, boff, at);
        if let Some((fc, mut cb)) = check {
            cb.term = Term::Branch(fc, boff, at + 1);
            f.blocks.push(cb);
            if let Some(g) = guard.as_mut() {
                g.check = Some(at);
            }
            at += 1;
        }
        if let Some(g) = guard.as_mut() {
            g.slow = at;
        }
        f.blocks.push(b);
    }
    if let Some(tracker) = arg_slots { tracker.propagate_splice(f, bi, ii, cont as usize, slot_base, rets); }
    guard
}

/// A guard `inline_site` put before an inlined copy: the block ending in `Branch(cond, fast,
/// check or slow)` ends with its `insts` flag loads and compare, or with its host's copy version
/// check (`check`: the block that reads the flags then, `Branch(.., fast, slow)`); `slow` calls
/// `slot` at `pos`.
struct NewGuard {
    cond: VReg,
    fast: u32,
    check: Option<u32>,
    slow: u32,
    insts: usize,
    /// its share of the body's `guard_size`
    size: GuardSize,
    /// the instructions it added: the compare, the check block, the slow call
    added: usize,
    pos: u64,
    slot: u32,
    flags: Vec<Sym>,
}

/// The guards of this inlining round that no frame can reach after waiting: no call and no loop
/// on any path from the entry to the site (the guards' own slow calls aside: they run only after a
/// patch, which is at the copy). A frame there finishes its copy in bounded time, as one that just
/// passed the guard does, and a patch rebuilds the callers that inlined the body for their next
/// call (reload: `inlined_into`). Those copies run unguarded, their flags noted in
/// `Func::unguarded_flags` for the guard of a copy of this body elsewhere. A leaf of vector math
/// inlined into a leaf (a mesh's winding number) is then the code a run without patches builds.
fn unguard_prefix(f: &mut Func, guards: Vec<NewGuard>) {
    if guards.is_empty() {
        return;
    }
    let nb = f.blocks.len();
    // each guard's block (a later site in the same block moved it to a continuation)
    let guards: Vec<(usize, NewGuard)> = guards
        .into_iter()
        .filter_map(|g| {
            let gb = (0..nb).find(|&b| matches!(f.blocks[b].term, Term::Branch(c, t, e) if c == g.cond && t == g.fast && e == g.check.unwrap_or(g.slow)))?;
            let n = f.blocks[gb].insts.len();
            (n >= g.insts && matches!(f.blocks[gb].insts[n - 1], Inst::ICmpI(Cond::Eq, false, c, _, _) if c == g.cond)).then_some((gb, g))
        })
        .collect();
    let mut slow = vec![false; nb];
    for (_, g) in &guards {
        slow[g.slow as usize] = true;
    }
    let calls: Vec<bool> = (0..nb).map(|b| !slow[b] && f.blocks[b].insts.iter().any(|i| matches!(i, Inst::Call(..)))).collect();
    // `waited`: a frame may have waited on the way in. A depth-first search from the entry: an
    // edge to a block on its stack closes a cycle through that block (any cycle has one, also in
    // irreducible flow); every block after one, or after a call, follows.
    let mut seen = vec![0u8; nb];
    let mut waited = vec![false; nb];
    let mut work: Vec<usize> = Vec::new();
    let mut stack = vec![(0usize, f.blocks[0].term.succs())];
    seen[0] = 1;
    while let Some((b, next)) = stack.last_mut().map(|(b, it)| (*b, it.next())) {
        match next {
            Some(s) => match seen[s as usize] {
                0 => {
                    seen[s as usize] = 1;
                    stack.push((s as usize, f.blocks[s as usize].term.succs()));
                }
                1 => {
                    waited[s as usize] = true;
                    work.push(s as usize);
                }
                _ => {}
            },
            None => {
                seen[b] = 2;
                stack.pop();
                if calls[b] {
                    work.push(b);
                }
            }
        }
    }
    while let Some(b) = work.pop() {
        for s in f.blocks[b].term.succs() {
            if !waited[s as usize] {
                waited[s as usize] = true;
                work.push(s as usize);
            }
        }
    }
    for (gb, g) in guards {
        if waited[gb] || calls[gb] || seen[gb] == 0 {
            continue;
        }
        let blk = &mut f.blocks[gb];
        let n = blk.insts.len() - g.insts;
        blk.insts.truncate(n);
        blk.pos.truncate(n);
        blk.term = Term::Jump(g.fast);
        for b in g.check.into_iter().chain([g.slow]) {
            let sb = &mut f.blocks[b as usize];
            sb.insts.clear();
            sb.pos.clear();
            sb.term = Term::Unreachable;
        }
        if let Some(k) = f.guard_calls.iter().position(|&(p, s)| p == g.pos && s == g.slot) {
            f.guard_calls.remove(k);
        }
        f.guard_size.sub(g.size);
        for flag in g.flags {
            if !f.unguarded_flags.contains(&flag) {
                f.unguarded_flags.push(flag);
            }
        }
    }
}

/// A frame can wait at calls and loop back edges. Within a stretch without
/// either, sites testing the same word against the same value can share
/// the result of a dominating compare. A slow call proves its own guard
/// already failed. That word stays changed, but the call can invalidate
/// unrelated copies whose flags or version words previously matched.
/// Runs after each inlining and again after full unrolling: a constant loop inside a copy (a
/// box's three axes) ended the stretch until its back edge was gone (a mesh's distance walk kept 8
/// reads of the word in its two loops, where 2 do).
pub fn share_copy_ver_reads(options: &relax_session::Options, f: &mut Func) {
    share_copy_ver_reads_with_analysis(options, f, &mut FuncAnalysis::new());
}

/// A split body's deleted exits change its blocks; shared reads rewrite instructions only.
pub fn share_copy_ver_reads_with_analysis(options: &relax_session::Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if opt_off(options, "-guardshare") {
        return false;
    }
    // a split body's compares are its exits: one an earlier exit covers goes
    if f.patched_path {
        let n = crate::patched::share_exits(options, f);
        if n > 0 && inline_trace(&f.name) {
            eprintln!("inline-trace {}: {} exits an earlier one covers deleted", f.name, n);
        }
        return a.apply_if(n > 0, PassMut::Cfg);
    }
    if f.guard_calls.is_empty() {
        return false;
    }
    let nb = f.blocks.len();
    let nv = f.vregs.len();
    let (mut defs, mut uses) = (vec![0u32; nv], vec![0u32; nv]);
    for p in &f.params { defs[p.0 as usize] += 1; }
    let mut addr: Vec<Option<Sym>> = vec![None; nv];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            i.for_uses_defs(|u| uses[u.0 as usize] += 1, |d| defs[d.0 as usize] += 1);
            if let Inst::Addr(a, s) = i {
                addr[a.0 as usize] = Some(*s);
            }
        }
        term_uses(&b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
    }
    // a guard's compare at the end of block `bi`: (its load's index, word, value, result, whether
    // the load and compare may go), when the block branches on it to its fast path or its check
    // block (that reads the flags, then branches to the same fast path or to the slow call). A
    // body with no version word (a sealed pass's) reads a copy's one flag there instead and
    // branches to the slow call itself: the flag is the word, zero its value. Its result may have
    // other uses (sites that share it already, or since jump threading): they take the earlier
    // result with it.
    let site = |f: &Func, bi: usize| -> Option<(usize, Sym, i64, VReg, bool)> {
        let b = &f.blocks[bi];
        let Term::Branch(h, t, e) = b.term else { return None };
        let n = b.insts.len();
        let Some(&Inst::ICmpI(Cond::Eq, false, hh, w, ver)) = b.insts.last() else { return None };
        let j = n.checked_sub(2)?;
        let Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, ww, a) = b.insts[j] else { return None };
        if b.pos.get(j).is_none_or(|p| p & POS_GUARD == 0) {
            return None;
        }
        let slow_call = |s: u32| (0..f.blocks[s as usize].insts.len()).any(|ii| f.guard_call(s as usize, ii));
        if e == t || !slow_call(e) && !matches!(f.blocks[e as usize].term, Term::Branch(_, t2, slow) if t2 == t && slow_call(slow)) {
            return None;
        }
        let word = addr[a.0 as usize]?;
        let once = |v: VReg| defs[v.0 as usize] == 1;
        (hh == h && ww == w && once(h) && once(a)).then_some((j, word, ver, h, once(w) && uses[w.0 as usize] == 1))
    };
    let preds = a.preds(f);
    // reverse postorder: an edge to a block not after its source closes a cycle (a loop's back
    // edge, also in irreducible flow), where a frame may have waited
    let mut order = Vec::with_capacity(nb);
    let mut seen = vec![false; nb];
    let mut stack = vec![(0u32, f.blocks[0].term.succs())];
    seen[0] = true;
    while let Some((b, next)) = stack.last_mut().map(|(b, it)| (*b, it.next())) {
        match next {
            Some(t) if !seen[t as usize] => {
                seen[t as usize] = true;
                stack.push((t, f.blocks[t as usize].term.succs()));
            }
            Some(_) => {}
            None => {
                order.push(b as usize);
                stack.pop();
            }
        }
    }
    order.reverse();
    let mut rank = vec![usize::MAX; nb];
    for (k, &b) in order.iter().enumerate() {
        rank[b] = k;
    }
    // per block: the compares (word, value, result) that ran on every path to its end since a
    // frame last may have waited
    let mut out: Vec<Vec<(Sym, i64, VReg)>> = vec![Vec::new(); nb];
    let mut shared = 0u32;
    // a shared site's result -> the earlier one, for all its uses
    let mut ren: Vec<Option<VReg>> = vec![None; nv];
    for &bi in &order {
        let mut avail: Vec<(Sym, i64, VReg)> = if bi == 0 || preds[bi].iter().any(|&p| rank[p as usize] >= rank[bi]) {
            Vec::new()
        } else {
            let mut ps = preds[bi].iter().map(|&p| &out[p as usize]);
            let mut first = ps.next().cloned().unwrap_or_default();
            for other in ps { first.retain(|x| other.contains(x)); }
            first
        };
        let site = site(f, bi);
        let b = &f.blocks[bi];
        let upto = site.map_or(b.insts.len(), |s| s.0);
        if !avail.is_empty() && b.insts[..upto].iter().any(|i| matches!(i, Inst::Call(..))) {
            // A single flag branches straight to its slow call. A version
            // mismatch branches to the flag check, then to that call.
            let failed = |block: usize| {
                let &[pred] = preds[block].as_slice() else { return None };
                if block == 0 || rank[pred as usize] >= rank[block] { return None; }
                let Term::Branch(h, hot, cold) = f.blocks[pred as usize].term else { return None };
                (hot != cold && cold as usize == block).then_some((pred as usize, ren[h.0 as usize].unwrap_or(h)))
            };
            if let Some((pred, flag)) = failed(bi) {
                let version = failed(pred).map(|(_, h)| h);
                avail.retain(|&(_, _, h)| h == flag || Some(h) == version);
            } else {
                avail.clear();
            }
        }
        if let Some((j, word, ver, h, removable)) = site {
            match avail.iter().find(|x| x.0 == word && x.1 == ver) {
                Some(&(_, _, h0)) if removable => {
                    let b = &mut f.blocks[bi];
                    let a = match b.insts[j] { Inst::AtomicLoad(_, _, _, a) => a, _ => unreachable!() };
                    ren[h.0 as usize] = Some(h0);
                    b.insts.truncate(j);
                    b.pos.truncate(j);
                    let mut gone = GuardSize { insts: 2, cost: (2 * RUSTC_INSTR_COST) as u32, blocks: 0 };
                    // the word's address, when it was this site's own
                    if uses[a.0 as usize] == 1 && matches!(b.insts.last(), Some(Inst::Addr(x, _)) if *x == a) {
                        b.insts.pop();
                        b.pos.pop();
                        gone.insts += 1;
                    }
                    f.guard_size.sub(gone);
                    shared += 1;
                }
                Some(_) => {}
                None => avail.push((word, ver, h)),
            }
        }
        out[bi] = avail;
    }
    if shared > 0 {
        let to = |v: VReg| ren[v.0 as usize].unwrap_or(v);
        for b in &mut f.blocks {
            for i in &mut b.insts {
                let mut hit = false;
                for_uses(i, |u| hit |= ren[u.0 as usize].is_some());
                if hit {
                    *i = rename_operands(i, &to);
                }
            }
            relax_backend::regalloc::term_vregs_mut(&mut b.term, |v| *v = to(*v));
        }
    }
    if shared > 0 && inline_trace(&f.name) {
        eprintln!("inline-trace {}: {} guard compares share an earlier read", f.name, shared);
    }
    a.apply_if(shared > 0, PassMut::InstsOnly)
}

/// Instructions with effects beyond their result vregs (memory writes, calls, ordering).
pub fn is_mem_effect_pub(i: &Inst) -> bool {
    !relax_backend::passes::is_pure(i)
}

pub fn set_sincos(wide: bool, sin: Sym, cos: Sym, both: Sym) {
    SINCOS.lock().unwrap_or_else(|e| e.into_inner())[wide as usize] = Some((sin.id, cos.id, both));
}

/// The host memcpy / memmove addresses (the runtime registers them once): calls to them
/// with a known small size fold to inline copies.
pub fn set_mem_fns(memcpy: Sym, memmove: Sym) {
    let _ = MEM_FNS.set((memcpy, memmove));
}

static UNWIND_HOSTS: std::sync::OnceLock<Vec<Sym>> = std::sync::OnceLock::new();

/// The runtime functions a panic starts unwinding from (the panic entries): an inlined call of
/// one of them inside an invoked call's body unwinds into the caller's cleanup pad.
pub fn set_unwind_hosts(hosts: Vec<Sym>) {
    let _ = UNWIND_HOSTS.get_or_init(|| {
        let _k = relax_session::phase::kept();
        hosts.clone()
    });
}

/// Whether a call of `c` may unwind: Relax code not known to be nounwind, calls through
/// pointers, the panic entries. C ABI calls never unwind (rustc: `extern "C"` aborts instead).
pub fn may_unwind(c: &Callee, nounwind: &dyn Fn(u32) -> bool) -> bool {
    match c {
        Callee::Fn(id) => !nounwind(*id),
        Callee::Part(_) | Callee::Indirect(_) => true,
        // a C-unwind call: a panic may cross it (callee facts are per Rust slot, not asked)
        Callee::CFn(_, s) | Callee::CIndirect(_, s) => s.unwinds,
        Callee::Host(a) => UNWIND_HOSTS.get().map_or(false, |v| v.contains(a)),
        _ => false,
    }
}

/// Whether a function body can unwind out of itself: a reachable Resume, or a call that may
/// unwind outside an Invoke (an invoked call's unwinding is caught by its pad, which then
/// resumes -- counted by the Resume).
pub fn body_may_unwind(f: &Func, nounwind: &dyn Fn(u32) -> bool) -> bool {
    let reach = relax_backend::regalloc::reachable(f);
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        if matches!(b.term, Term::Resume) {
            return true;
        }
        let n = b.insts.len();
        for (k, i) in b.insts.iter().enumerate() {
            if let Inst::Call(c, _, _) = i {
                let invoked = k + 1 == n && matches!(b.term, Term::Invoke(..));
                if !invoked && may_unwind(c, nounwind) {
                    return true;
                }
            }
        }
    }
    false
}

/// Invokes whose call cannot unwind (callee known nounwind) or whose pad does nothing (a chain
/// of empty blocks to a Resume) become plain calls; their pads go away with dead blocks.
pub static INVOKES_SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static INVOKES_DEMOTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn demote_invokes(f: &mut Func, nounwind: &dyn Fn(u32) -> bool) -> bool {
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let (n, u) = match f.blocks[bi].term {
            Term::Invoke(n, u) => (n, u),
            _ => continue,
        };
        let callee_unwinds = match f.blocks[bi].insts.last() {
            Some(Inst::Call(c, _, _)) => may_unwind(c, nounwind),
            _ => true,
        };
        let mut x = u as usize;
        let mut empty_pad = false;
        for _ in 0..64 {
            let b = &f.blocks[x];
            if !b.insts.is_empty() {
                break;
            }
            match b.term {
                Term::Resume => {
                    empty_pad = true;
                    break;
                }
                Term::Jump(t) => x = t as usize,
                _ => break,
            }
        }
        INVOKES_SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !callee_unwinds || empty_pad {
            f.blocks[bi].term = Term::Jump(n);
            changed = true;
            INVOKES_DEMOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    changed
}

pub fn inst_count(f: &Func) -> usize {
    let mut n = 0;
    for b in &f.blocks {
        n += b.insts.len() + 1;
    }
    n
}

/// For the first 64 parameters, return the mask of local escapes and the
/// remaining (parameter, callee, argument) dependencies. A bit here includes
/// returning a derived value, since callers need a no-return guarantee too.
pub fn params_nocapture_local(f: &Func) -> (u64, Vec<(usize, Callee, usize)>) {
    let (escaped, calls) = capture_facts(f, &f.params[..f.params.len().min(64)], None);
    let mut edges = Vec::new();
    for (mut live, c, j) in calls {
        while live != 0 {
            let k = live.trailing_zeros() as usize;
            live &= live - 1;
            edges.push((k, c.clone(), j));
        }
    }
    (escaped, edges)
}

type CaptureFacts<'a> = (u64, Vec<(u64, &'a Callee, usize)>);

fn capture_facts<'a>(f: &'a Func, params: &[VReg], eager: Option<&dyn Fn(&Callee, usize) -> bool>) -> CaptureFacts<'a> {
    let _timer = pass_timer(NOCAPTURE);
    if params.is_empty() { return (0, Vec::new()); }
    // The recursive oracle asks about one argument, possibly beyond the
    // summary mask. A single bool per register is enough for that query.
    if params.len() == 1 && !relax_backend::stats::opt_env_off("-nocapsingle") {
        capture_origins(f, params, |_| true, eager)
    } else {
        capture_origins(f, params, |k| 1u64 << k, eager)
    }
}

// A register can have several definitions, including cycles. Union their
// origins until no bit grows. Only the diagnostic path supplies `eager` to
// query callees as soon as the escape scan reaches a call.
fn capture_origins<'a, T>(f: &'a Func, params: &[VReg], bit: impl Fn(usize) -> T, eager: Option<&dyn Fn(&Callee, usize) -> bool>) -> CaptureFacts<'a>
where
    T: Copy + Default + PartialEq + Into<u64> + std::ops::BitOr<Output = T> + std::ops::BitOrAssign,
{
    let mut t = vec![T::default(); f.vregs.len()];
    let mut all = 0;
    for (k, p) in params.iter().enumerate() {
        t[p.0 as usize] |= bit(k);
        all |= 1 << k;
    }
    loop {
        let mut more = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, x, y) = match *i {
                    Inst::Mov(d, x) | Inst::IBinI(_, _, d, x, _) | Inst::Conv(_, d, x) => (d, x, x),
                    Inst::IBin(_, _, d, x, y) | Inst::Sel(d, _, x, y) => (d, x, y),
                    _ => continue,
                };
                let source = t[x.0 as usize] | t[y.0 as usize];
                let dst = &mut t[d.0 as usize];
                let old = *dst;
                *dst |= source;
                more |= *dst != old;
            }
        }
        if !more { break; }
    }
    let mask = |v: VReg| -> u64 { t[v.0 as usize].into() };
    let mut escaped = 0;
    let mut calls = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match i {
                Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v)
                | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) => escaped |= mask(*v),
                Inst::AtomicCas(_, _, _, _, _, e, n) => escaped |= mask(*e) | mask(*n),
                Inst::Call(c, args, _) => {
                    if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                        escaped |= mask(*v);
                    }
                    // A guarded slow call may run a different, patched body.
                    let opaque = f.guard_call(bi, ii) || matches!(c, Callee::Asm(_));
                    for (j, a) in args.iter().enumerate() {
                        let bits = mask(*a) & !escaped;
                        if bits == 0 { continue; }
                        if opaque {
                            escaped |= bits;
                        } else if let Some(sub) = eager {
                            if !sub(c, j) { return (all, Vec::new()); }
                        } else {
                            calls.push((bits, c, j));
                        }
                    }
                }
                Inst::Mov(..) | Inst::IBinI(..) | Inst::Conv(..) | Inst::IBin(..) | Inst::Sel(..)
                | Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..)
                | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::AtomicLoad(..) | Inst::Copy(..) => {}
                // An unmodelled use might pass pointer bits on (for example via a vector).
                _ => for_uses(i, |v| escaped |= mask(v)),
            }
            if escaped == all { return (all, Vec::new()); }
        }
        if let Term::Ret(vals) = &b.term {
            for &v in vals { escaped |= mask(v); }
            if escaped == all { return (all, Vec::new()); }
        }
    }
    calls.retain_mut(|(bits, _, _)| {
        *bits &= !escaped;
        *bits != 0
    });
    if calls.len() > 1 {
        // Keep one question per direct target and argument, even when
        // different parameters feed that argument at different sites.
        calls.sort_unstable_by_key(|&(_, c, j)| match c {
            Callee::Fn(id) => (0, Sym::new(*id), j),
            Callee::Host(h) => (1, *h, j),
            _ => (2, Sym::new(0), j),
        });
        calls.dedup_by(|a, b| {
            if a.1 != b.1 || a.2 != b.2 { return false; }
            b.0 |= a.0;
            true
        });
    }
    (escaped, calls)
}

/// Whether `f` neither keeps nor returns the pointer it gets as parameter `k`.
/// Check every local escape before descending into any callees.
pub fn param_nocapture(f: &Func, k: usize, sub: &dyn Fn(&Callee, usize) -> bool) -> bool {
    let Some(p) = f.params.get(k) else { return false };
    let eager = relax_backend::stats::opt_env_off("-nocapmask").then_some(sub);
    let (escaped, calls) = capture_facts(f, std::slice::from_ref(p), eager);
    escaped == 0 && calls.into_iter().all(|(_, c, j)| sub(c, j))
}

/// What a caller's passes may assume of a call of `f` (`IpSummary`), from its body and the
/// summaries of what it calls: `sub` for its direct callees, `host_sub` for the runtime's
/// functions; `nounwind` answers whether a direct callee can unwind. Every fact is cleared by
/// anything that could break it:
/// - pure: no load, store or copy outside the body's own frame slots (a slot whose address goes
///   nowhere but an access base or a call argument, read and written within its size), no
///   atomic access, fence, FP environment, CPUID or XGETBV, no coverage probe, no thread-local
///   address, and only calls of pure callees (the math functions of `CSig::math` count).
/// - readonly: no store or copy to anything but such a slot, none of those effects, and only
///   calls of readonly callees.
/// - nounwind: `!body_may_unwind`.
/// - willreturn: a reachable return, no reachable trap or unwind terminator, no edge to a block
///   at or before its own, and only calls of callees that return.
/// - speculatable: pure, nounwind and willreturn, with no division or remainder but by a
///   constant that cannot trap, no load outside its slots, and only speculatable callees.
/// - `RelaxHints::PURE` gives pure and readonly, and willreturn when a return is reachable.
///   Unwinding and trapping are still read from the body.
/// - a body that returns in memory (`Func::sret`) writes its caller's buffer: never pure,
///   readonly or speculatable, with the hint or without, and no fact about a result.
/// - a guarded inline copy's slow call (`Func::guard_call`) runs a patched body: unknown.
/// - nonnull result: one integer result, and every reachable return's value has only
///   definitions that are non-null (a nonzero constant, a slot's, symbol's or function's
///   address, a load lowering marked, a dereferenceable parameter, a copy or select of such, the
///   result of a callee with the fact).
/// - result range: one integer result; the union over the reachable returns of what each
///   value's definitions bound it to, when that is less than every value.
/// - nocapture bit k: `param_nocapture` of parameter k, with the callees' own bits.
/// Cost: one walk of the body, three more for the ranges, one shared
/// nocapture analysis for the integer parameters.
pub fn summarize_body(f: &Func, sub: &dyn Fn(u32) -> IpSummary, host_sub: &dyn Fn(Sym) -> IpSummary, nounwind: &dyn Fn(u32) -> bool) -> IpSummary {
    if f.naked || f.cabi.is_some() || f.blocks.is_empty() {
        return IpSummary::UNKNOWN;
    }
    let reach = reachable(f);
    let nv = f.vregs.len();
    let sc = slot_scan(f);
    // an access of `n` bytes at `off` from `base` that stays inside one of the body's own slots
    let local = |base: VReg, off: i64, n: i64| -> bool {
        let (sl, o) = sc.vs[base.0 as usize];
        sl != u32::MAX && !sc.esc_other[sl as usize] && o.checked_add(off).is_some_and(|lo| {
            lo >= 0 && lo.checked_add(n).is_some_and(|hi| hi <= f.slots[sl as usize].size as i64)
        })
    };
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    let mut konst: Vec<Option<i64>> = vec![None; nv];
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            if let Inst::Iconst(d, k) = i {
                konst[d.0 as usize] = Some(*k);
            }
        }
    }
    // a load of a parameter's dereferenceable bytes cannot trap
    let deref = |base: VReg, off: i64, n: i64| {
        ndef[base.0 as usize] == 1 && off >= 0 && off.checked_add(n).is_some_and(|hi| {
            f.deref.iter().any(|(p, sz)| *p == base && hi <= *sz as i64)
        })
    };
    let vec_bytes = |v: VReg| vec_bytes(&f.vregs, v);
    // a divisor that cannot trap: a constant other than 0, and other than -1 when signed
    let safe_div = |it: &IntTy, k: i64| k != 0 && (!it.signed || k != -1);
    let (mut pure, mut readonly, mut traps) = (true, true, false);
    let mut willreturn = forward_only(f);
    let mut has_ret = false;
    let mut effect = |p: bool, r: bool, t: bool| {
        pure &= p;
        readonly &= r;
        traps |= t;
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        match b.term {
            Term::Ret(_) => has_ret = true,
            Term::Unreachable => {
                effect(true, true, true); // lowers to a hardware trap
                willreturn = false;
            }
            Term::Resume => willreturn = false,
            Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Invoke(..) | Term::Switch(..) => {}
        }
        for (k, i) in b.insts.iter().enumerate() {
            match i {
                Inst::Load(m, _, base, off) => {
                    let n = mem_size(*m) as i64;
                    if !local(*base, *off as i64, n) {
                        effect(false, true, !deref(*base, *off as i64, n));
                    }
                }
                Inst::VLoad(d, base, off) => {
                    let n = vec_bytes(*d);
                    if !local(*base, *off as i64, n) {
                        effect(false, true, !deref(*base, *off as i64, n));
                    }
                }
                Inst::LoadX(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::VMaskLoad(..) => effect(false, true, true),
                Inst::Store(m, base, off, _) => {
                    if !local(*base, *off as i64, mem_size(*m) as i64) {
                        effect(false, false, true);
                    }
                }
                Inst::VStore(base, off, v) => {
                    let n = vec_bytes(*v);
                    if !local(*base, *off as i64, n) {
                        effect(false, false, true);
                    }
                }
                Inst::StoreX(..) | Inst::VStoreX(..) | Inst::VMaskStore(..) => effect(false, false, true),
                Inst::Copy(d, src, n) => {
                    if !local(*d, 0, *n as i64) {
                        effect(false, false, true);
                    }
                    if !local(*src, 0, *n as i64) {
                        effect(false, true, !deref(*src, 0, *n as i64));
                    }
                }
                Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) | Inst::FpEnv(..) | Inst::Cpuid(..) | Inst::Xgetbv(..) => effect(false, false, true),
                // an observable trace effect
                Inst::Coverage { .. } => effect(false, false, true),
                // a pointer that depends on the thread
                Inst::TlsAddr(..) | Inst::TlsStatic(..) => effect(false, true, true),
                Inst::IBin(IOp::Div | IOp::Rem, it, _, _, y) => {
                    if !(ndef[y.0 as usize] == 1 && konst[y.0 as usize].is_some_and(|k| safe_div(it, k))) {
                        effect(true, true, true);
                    }
                }
                Inst::IBinI(IOp::Div | IOp::Rem, it, _, _, k) => {
                    if !safe_div(it, *k) {
                        effect(true, true, true);
                    }
                }
                Inst::Call(c, _, _) => {
                    let s = match c {
                        Callee::Fn(id) if !f.guard_call(bi, k) => sub(*id),
                        Callee::Host(h) => host_sub(*h),
                        // a libm math function: no memory, returns, traps nowhere
                        Callee::CHost(_, sig) if sig.math => continue,
                        _ => IpSummary::UNKNOWN,
                    };
                    effect(s.is_pure(), s.is_readonly(), !s.is_speculatable());
                    willreturn &= s.is_willreturn();
                }
                _ => {}
            }
        }
    }
    willreturn &= has_ret;
    let hinted = f.hints.contains(relax_base::hints::RelaxHints::PURE);
    if hinted {
        pure = true;
        readonly = true;
        willreturn = has_ret;
    }
    if f.sret.is_some() {
        pure = false;
        readonly = false;
    }
    let mut flags = IP_VALID;
    if pure {
        flags |= IP_PURE | IP_READONLY;
    } else if readonly {
        flags |= IP_READONLY;
    }
    let no_unwind = !body_may_unwind(f, nounwind);
    if no_unwind {
        flags |= IP_NOUNWIND;
    }
    if willreturn {
        flags |= IP_WILLRETURN;
    }
    if pure && no_unwind && willreturn && !traps {
        flags |= IP_SPECULATABLE;
    }
    let mut out = IpSummary { flags, ..IpSummary::UNKNOWN };
    // the calls of a slot some guarded copy falls back to: any of them may be that slow call
    let guarded = |id: u32| f.guard_calls.iter().any(|x| x.1 == id);
    let vouch = |c: &Callee, j: usize| match c {
        Callee::Fn(id) => !guarded(*id) && sub(*id).arg_nocapture(j),
        Callee::Host(h) => host_sub(*h).arg_nocapture(j),
        _ => false,
    };
    for (k, p) in f.params.iter().take(32).enumerate() {
        if f.vregs[p.0 as usize] == Cls::I { out.nocapture_mask |= 1 << k; }
    }
    if out.nocapture_mask != 0 {
        if relax_backend::stats::opt_env_off("-nocapmask") {
            for k in 0..f.params.len().min(32) {
                if out.arg_nocapture(k) && !param_nocapture(f, k, &vouch) {
                    out.nocapture_mask &= !(1 << k);
                }
            }
        } else {
            let (escaped, calls) = capture_facts(f, &f.params[..f.params.len().min(32)], None);
            out.nocapture_mask &= !(escaped as u32);
            for (bits, c, j) in calls {
                if out.nocapture_mask & bits as u32 != 0 && !vouch(c, j) {
                    out.nocapture_mask &= !(bits as u32);
                }
            }
        }
    }
    if f.sret.is_some() || f.rets.len() != 1 || f.rets[0] != Cls::I {
        return out;
    }
    let mut returned: Vec<VReg> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if let (true, Term::Ret(v)) = (reach[bi], &b.term) {
            if let [v] = v[..] {
                if !returned.contains(&v) {
                    returned.push(v);
                }
            }
        }
    }
    if returned.is_empty() {
        return out;
    }
    // non-null: optimistic over every definition, cleared to a fixpoint (as fold_nonnull)
    let marked = |v: VReg| f.nonnull.contains(&v);
    let mut nn = vec![true; nv];
    for v in 0..nv {
        nn[v] = ndef[v] > 0;
    }
    for p in &f.params {
        if !f.deref.iter().any(|(d, sz)| d == p && *sz > 0) {
            nn[p.0 as usize] = false;
        }
    }
    let mut more = true;
    while more {
        more = false;
        for (bi, b) in f.blocks.iter().enumerate() {
            for (k, i) in b.insts.iter().enumerate() {
                let good = match i {
                    Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) => true,
                    Inst::Iconst(_, x) => *x != 0,
                    Inst::Load(Mem::Int(8, _), d, ..) => marked(*d),
                    Inst::Mov(_, x) => nn[x.0 as usize],
                    Inst::Sel(_, _, x, y) => nn[x.0 as usize] && nn[y.0 as usize],
                    Inst::Call(Callee::Fn(id), _, rets) if rets.len() == 1 && !f.guard_call(bi, k) => sub(*id).is_nonnull_ret(),
                    _ => false,
                };
                if !good {
                    for_defs(i, |d| {
                        if nn[d.0 as usize] {
                            nn[d.0 as usize] = false;
                            more = true;
                        }
                    });
                }
            }
        }
    }
    if returned.iter().all(|v| nn[v.0 as usize]) {
        out.flags |= IP_NONNULL_RET;
    }
    // ranges: what every definition of a vreg bounds it to, as unsigned 64-bit intervals of the
    // whole register; unknown operands leave a value unknown (three rounds reach through the
    // copies and selects between a bounded value and the return)
    let nat_max = |it: &IntTy| -> u64 {
        if it.bits >= 64 {
            if it.signed { i64::MAX as u64 } else { u64::MAX }
        } else {
            (1u64 << (it.bits - it.signed as u8)) - 1
        }
    };
    let mut rng: Vec<Option<(u64, u64)>> = vec![None; nv];
    for _ in 0..3 {
        // per vreg: (definitions with a range, their union)
        let mut acc: Vec<(u32, u64, u64)> = vec![(0, u64::MAX, 0); nv];
        let mut put = |v: VReg, r: Option<(u64, u64)>| {
            if let Some((lo, hi)) = r {
                let a = &mut acc[v.0 as usize];
                *a = (a.0 + 1, a.1.min(lo), a.2.max(hi));
            }
        };
        for &(v, bytes, signed) in &f.param_ints {
            if !signed && bytes < 8 && f.params.contains(&v) {
                put(v, Some((0, (1u64 << (8 * bytes as u32)) - 1)));
            }
        }
        for (bi, b) in f.blocks.iter().enumerate() {
            for (k, i) in b.insts.iter().enumerate() {
                let r = match i {
                    Inst::Iconst(_, x) => Some((*x as u64, *x as u64)),
                    Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::VAny(..) => Some((0, 1)),
                    Inst::IBinI(IOp::And, it, _, _, x) if *x >= 0 && *x as u64 <= nat_max(it) => Some((0, *x as u64)),
                    Inst::IBinI(IOp::Rem, it, _, _, x) if !it.signed && *x > 0 => Some((0, *x as u64 - 1)),
                    // (a count of the type's width or more is not this shift: the backends mask an
                    // immediate count to the width, `u32 >> 32` is the value unshifted)
                    Inst::IBinI(IOp::Shr, it, _, _, x) if !it.signed && *x > 0 && *x < it.bits as i64 => Some((0, nat_max(it) >> *x)),
                    Inst::Load(Mem::Int(n, false), d, ..) => {
                        let nat = if *n < 8 { Some((0u64, (1u64 << (8 * *n as u32)) - 1)) } else { None };
                        // (the load's type limits its values: `Func::ranged`, of this width)
                        match f.ranged.iter().find(|x| x.0 == *d && x.1 == *n) {
                            Some(&(_, _, lo, hi)) if lo <= hi => Some((lo, hi)),
                            _ => nat,
                        }
                    }
                    Inst::Conv(Conv::IntToInt(it), ..) if !it.signed && it.bits < 64 => Some((0, nat_max(it))),
                    Inst::Mov(_, x) => rng[x.0 as usize],
                    Inst::Sel(_, _, x, y) => match (rng[x.0 as usize], rng[y.0 as usize]) {
                        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
                        _ => None,
                    },
                    Inst::Call(Callee::Fn(id), _, rets) if rets.len() == 1 && !f.guard_call(bi, k) => sub(*id).return_range().map(|(_, lo, hi)| (lo, hi)),
                    _ => None,
                };
                for_defs(i, |d| put(d, r));
            }
        }
        let mut grew = false;
        for v in 0..nv {
            let r = (acc[v].0 == ndef[v] && ndef[v] > 0).then_some((acc[v].1, acc[v].2));
            grew |= r != rng[v];
            rng[v] = r;
        }
        if !grew {
            break;
        }
    }
    let mut union: Option<(u64, u64)> = Some((u64::MAX, 0));
    for v in &returned {
        union = match (union, rng[v.0 as usize]) {
            (Some(u), Some(r)) => Some((u.0.min(r.0), u.1.max(r.1))),
            _ => None,
        };
    }
    if let Some((lo, hi)) = union {
        if lo <= hi && (lo, hi) != (0, u64::MAX) {
            out.flags |= IP_HAS_RANGE;
            out.ret_bytes = if hi <= 0xff { 1 } else if hi <= 0xffff { 2 } else if hi <= 0xffff_ffff { 4 } else { 8 };
            out.ret_lo = lo;
            out.ret_hi = hi;
        }
    }
    out
}

/// How `f` uses the pointer it gets as parameter `k`, as LLVM's capture tracking with `returned`
/// plus the bytes it touches through it: None when it may keep a copy (a derived value stored to
/// memory, used as an indirect callee, or passed to a call `sub` cannot vouch for); Some((r, e))
/// when it keeps none, `r` when a value derived from it may be returned, `e` the bytes it may read
/// and those it may write through it (`Extent`: loads read, stores write, a copy reads its source
/// and writes its destination, atomics at known offsets from it, and the accesses `sub` gives
/// for the calls it is passed to, shifted by the offset it is passed at; None as soon as one
/// access is at an offset not known). `sub(callee, arg)`
/// answers the same for those calls: a call that may return it gives a derived result.
pub fn param_escape(f: &Func, k: usize, sub: &dyn Fn(&Callee, usize) -> Option<(bool, Extent)>) -> Option<(bool, Extent)> {
    let _timer = pass_timer(NOCAPTURE);
    // a derived value's offset from the parameter: not seen yet, known, or not known
    #[derive(Clone, Copy, PartialEq)]
    enum Off { Unset, At(i64), Any }
    fn join(o: &mut Off, n: Off) -> bool {
        let j = match (*o, n) {
            (Off::Unset, x) => x,
            (x, Off::Unset) => x,
            (Off::At(a), Off::At(b)) if a == b => Off::At(a),
            _ => Off::Any,
        };
        let changed = j != *o;
        *o = j;
        changed
    }
    let &p = f.params.get(k)?;
    let mut off = vec![Off::Unset; f.vregs.len()];
    off[p.0 as usize] = Off::At(0);
    let t = |off: &[Off], v: VReg| off[v.0 as usize] != Off::Unset;
    let mut returned = false;
    // The flattened-body oracle also tracks returned pointers and extents.
    // Ask once per callee argument after local escapes have settled. Only
    // a returned pointer can introduce more derived values to propagate.
    let defer = !relax_backend::stats::opt_env_off("-nocapmask");
    let mut calls: Vec<(&Callee, usize, Option<(bool, Extent)>)> = Vec::new();
    loop {
        let mut more = false;
        for (bi, b) in f.blocks.iter().enumerate() {
            for (ii, i) in b.insts.iter().enumerate() {
                let from = match i {
                    Inst::Mov(_, x) if t(&off, *x) => off[x.0 as usize],
                    Inst::IBinI(IOp::Add, _, _, x, c) if t(&off, *x) => match off[x.0 as usize] { Off::At(o) => Off::At(o.wrapping_add(*c)), o => o },
                    Inst::IBinI(IOp::Sub, _, _, x, c) if t(&off, *x) => match off[x.0 as usize] { Off::At(o) => Off::At(o.wrapping_sub(*c)), o => o },
                    Inst::IBinI(_, _, _, x, _) | Inst::Conv(_, _, x) if t(&off, *x) => Off::Any,
                    Inst::IBin(_, _, _, x, y) | Inst::Sel(_, _, x, y) if t(&off, *x) || t(&off, *y) => Off::Any,
                    Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v) | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) if t(&off, *v) => return None,
                    Inst::AtomicCas(_, _, _, _, _, e, n) if t(&off, *e) || t(&off, *n) => return None,
                    Inst::Call(c, args, _) => {
                        if matches!(c, Callee::Indirect(v) | Callee::CIndirect(v, _) if t(&off, *v)) || matches!(c, Callee::Asm(_)) && args.iter().any(|a| t(&off, *a)) {
                            return None;
                        }
                        let mut r = false;
                        for (j, a) in args.iter().enumerate() {
                            if t(&off, *a) {
                                if f.guard_call(bi, ii) { return None; }
                                if let Some(&(_, _, answer)) = calls.iter().find(|x| x.0 == c && x.1 == j) {
                                    r |= answer.is_some_and(|a| a.0);
                                } else if defer {
                                    calls.push((c, j, None));
                                } else {
                                    let answer = sub(c, j)?;
                                    r |= answer.0;
                                    calls.push((c, j, Some(answer)));
                                }
                            }
                        }
                        if r { Off::Any } else { Off::Unset }
                    }
                    // Modelled propagation and memory bases above do not keep the address.
                    Inst::Mov(..) | Inst::IBinI(..) | Inst::Conv(..) | Inst::IBin(..) | Inst::Sel(..)
                    | Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..)
                    | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::AtomicLoad(..) | Inst::Copy(..)
                    | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..)
                    | Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) => Off::Unset,
                    _ => {
                        let mut derived = false;
                        for_uses(i, |v| derived |= t(&off, v));
                        if derived { return None; }
                        Off::Unset
                    }
                };
                if from != Off::Unset {
                    i.defs(|d| {
                        if join(&mut off[d.0 as usize], from) {
                            more = true;
                        }
                    });
                }
            }
            if let Term::Ret(vals) = &b.term {
                returned |= vals.iter().any(|v| t(&off, *v));
            }
        }
        if more { continue; }
        for (c, j, answer) in &mut calls {
            if answer.is_none() {
                let result = sub(c, *j)?;
                *answer = Some(result);
                more |= result.0;
            }
        }
        if !more { break; }
    }
    // the bytes touched through it, now that every derived value's offset is final:
    // (base, offset, size, write) of each access and of each call's reads and writes
    let mut acc: Vec<(VReg, i64, i64, bool)> = Vec::new();
    let mut known = true;
    let vw = |v: VReg| vec_bytes(&f.vregs, v);
    for b in &f.blocks {
        for i in &b.insts {
            match *i {
                Inst::Mov(..) | Inst::IBinI(..) | Inst::Conv(..) | Inst::IBin(..) | Inst::Sel(..) | Inst::ICmp(..) | Inst::ICmpI(..) => {}
                Inst::Load(m, _, b, o) => acc.push((b, o as i64, mem_size(m) as i64, false)),
                Inst::Store(m, b, o, _) => acc.push((b, o as i64, mem_size(m) as i64, true)),
                Inst::VLoad(d, b, o) => acc.push((b, o as i64, vw(d), false)),
                Inst::VStore(b, o, v) => acc.push((b, o as i64, vw(v), true)),
                Inst::AtomicLoad(m, _, _, a) => acc.push((a, 0, mem_size(m) as i64, false)),
                Inst::AtomicStore(m, _, a, _) => acc.push((a, 0, mem_size(m) as i64, true)),
                Inst::AtomicRmw(_, m, _, _, a, _) | Inst::AtomicCas(m, _, _, _, a, _, _) => {
                    acc.push((a, 0, mem_size(m) as i64, false));
                    acc.push((a, 0, mem_size(m) as i64, true));
                }
                Inst::Copy(d, s2, n) => {
                    acc.push((d, 0, n as i64, true));
                    acc.push((s2, 0, n as i64, false));
                }
                Inst::Call(ref c, ref args, _) => {
                    for (j, a) in args.iter().enumerate() {
                        if !t(&off, *a) {
                            continue;
                        }
                        match calls.iter().find(|x| x.0 == c && x.1 == j).and_then(|x| x.2?.1) {
                            Some(e) => {
                                acc.push((*a, e.read.0 as i64, e.read.1 as i64 - e.read.0 as i64, false));
                                acc.push((*a, e.write.0 as i64, e.write.1 as i64 - e.write.0 as i64, true));
                            }
                            None => known = false,
                        }
                    }
                }
                _ => for_uses(i, |v| if t(&off, v) { known = false }),
            }
        }
    }
    // (read, write) as offsets from the parameter
    let mut rw: [Option<(i64, i64)>; 2] = [None, None];
    for (v, o, n, w) in acc {
        match off[v.0 as usize] {
            Off::Unset => {}
            Off::At(b) if n > 0 => {
                let lo = b.wrapping_add(o);
                let hi = lo.wrapping_add(n);
                let r = &mut rw[w as usize];
                *r = Some(r.map_or((lo, hi), |(x, y)| (x.min(lo), y.max(hi))));
            }
            Off::At(_) => {}
            Off::Any => known = false,
        }
    }
    let fit = |r: Option<(i64, i64)>| match r {
        None => Some((0, 0)),
        Some((lo, hi)) => (lo >= i32::MIN as i64 && hi <= i32::MAX as i64).then_some((lo as i32, hi as i32)),
    };
    let ext = match (known, fit(rw[0]), fit(rw[1])) {
        (true, Some(read), Some(write)) => Some(Access { read, write }),
        _ => None,
    };
    Some((returned, ext))
}

/// Keep addressable 16-byte SIMD values in vector registers, including the
/// integer lanes used by the aggregate ABI and partial slice copies. SROA's
/// disjoint scalar cells cannot represent these overlapping accesses.
/// Only slots reached by a vector access (or a whole copy of one) qualify.
/// Unknown uses reject the slot. Terminal panic blocks get the current value
/// materialized at entry and retain their original memory operations.
/// Slots promote_vector_slots can hold in V128 registers: whole 16-byte chunks, up to 64 bytes.
fn vec_slot_size(n: u32) -> bool {
    n >= 16 && n <= 64 && n % 16 == 0
}

pub fn promote_vector_slots(f: &mut Func) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    if !f.slots.iter().any(|s| vec_slot_size(s.size)) || !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::VLoad(..) | Inst::VStore(..)))) {
        return false;
    }
    if f.blocks.iter().any(|b| b.term.succs().any(|s| s == 0)) {
        return false;
    }
    unify_slot_addrs(f);
    let sc = slot_scan_inner(f, true);
    const NONE: u32 = u32::MAX;
    let at = |v: VReg, off: i32| {
        let (s, o) = sc.vs[v.0 as usize];
        (s, o + off as i64)
    };
    let mut ok: Vec<bool> = f.slots.iter().enumerate().map(|(s, x)| vec_slot_size(x.size) && !sc.esc[s]).collect();
    let mut vector = vec![false; ok.len()];
    let ssz: Vec<i64> = f.slots.iter().map(|x| x.size as i64).collect();
    for b in &f.blocks {
        for i in &b.insts {
            let mut access = |v: VReg, off: i32, n: u32, valid: bool| {
                let (s, o) = at(v, off);
                if s != NONE && (!valid || o < 0 || o + n as i64 > ssz[s as usize] || (n < 16 && o % n.max(1) as i64 != 0) || (n == 16 && o % 16 != 0)) {
                    ok[s as usize] = false;
                }
            };
            match *i {
                Inst::VLoad(v, p, o) | Inst::VStore(p, o, v) => {
                    // the cells are V128: a 32-byte access keeps its slot in memory
                    let n = vec_bytes(&f.vregs, v) as u32;
                    access(p, o, n, n == 16);
                    let (s, _) = at(p, o);
                    if s != NONE {
                        vector[s as usize] = true;
                    }
                }
                Inst::Load(m, _, p, o) | Inst::Store(m, p, o, _) => {
                    // f32 lanes too (`a.0[0]` of a core::arch __m128: _mm_cvtss_f32, _mm_add_ss)
                    access(p, o, mem_size(m) as u32, matches!(m, Mem::Int(1 | 2 | 4 | 8, _) | Mem::F32));
                }
                Inst::Copy(d, s, n) => {
                    // Copies are split into aligned lanes below, so their byte
                    // offsets need not align to the entire copy's length.
                    for p in [d, s] {
                        let (sl, o) = at(p, 0);
                        if sl != NONE && (o < 0 || o + n as i64 > ssz[sl as usize]) {
                            ok[sl as usize] = false;
                        }
                    }
                }
                Inst::LoadX(_, _, p, ..) | Inst::StoreX(_, p, ..) | Inst::VMaskLoad(_, p, ..) | Inst::VMaskStore(p, ..) => access(p, 0, 0, false),
                _ => {}
            }
        }
    }
    loop {
        let mut changed = false;
        for b in &f.blocks {
            for i in &b.insts {
                if let Inst::Copy(d, s, n) = *i {
                    if n % 16 != 0 {
                        continue;
                    }
                    let (ds, ss) = (at(d, 0).0, at(s, 0).0);
                    if ds != NONE && ss != NONE && (vector[ds as usize] || vector[ss as usize]) {
                        for sl in [ds, ss] {
                            if !vector[sl as usize] {
                                vector[sl as usize] = true;
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    for s in 0..ok.len() {
        ok[s] &= vector[s];
    }
    if !ok.iter().any(|x| *x) {
        return false;
    }
    // one V128 per 16-byte chunk of a promoted slot
    let mut regs: Vec<Vec<VReg>> = vec![Vec::new(); ok.len()];
    let mut ptrs = vec![VReg(NONE); ok.len()];
    let mut init = Vec::new();
    for s in 0..ok.len() {
        if ok[s] {
            ptrs[s] = f.vreg(Cls::I);
            for _ in 0..ssz[s] / 16 {
                let r = f.vreg(Cls::V128);
                init.push(Inst::VConst(r, 0));
                regs[s].push(r);
            }
            init.push(Inst::SlotAddr(ptrs[s], s as u32));
        }
    }
    let cell = |p: VReg, o: i32| -> Option<(VReg, u8)> {
        let (s, off) = at(p, o);
        if s != NONE && ok[s as usize] {
            Some((regs[s as usize][(off / 16) as usize], (off % 16) as u8))
        } else {
            None
        }
    };
    let width = |n| match n {
        1 => VW::B,
        2 => VW::H,
        4 => VW::S,
        8 => VW::D,
        _ => unreachable!(),
    };
    for bi in 0..f.blocks.len() {
        if matches!(f.blocks[bi].term, Term::Unreachable) {
            // No successor can read a promoted value after these calls. The
            // original instructions preserve mutations and aliases within the
            // terminal block, including addresses retained by panic formatting.
            let mut flush = Vec::new();
            for s in 0..ok.len() {
                if ok[s]
                    && f.blocks[bi].insts.iter().any(|i| {
                        let mut hit = false;
                        for_uses(i, |v| hit |= at(v, 0).0 == s as u32);
                        hit
                    })
                {
                    for (k, r) in regs[s].iter().enumerate() {
                        flush.push(Inst::VStore(ptrs[s], 16 * k as i32, *r));
                    }
                }
            }
            let p = f.blocks[bi].pos.first().copied().unwrap_or(f.blocks[bi].term_pos);
            f.blocks[bi].pos.splice(0..0, std::iter::repeat(p).take(flush.len()));
            f.blocks[bi].insts.splice(0..0, flush);
            continue;
        }
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let oldp = std::mem::take(&mut f.blocks[bi].pos);
        let mut out = Vec::new();
        let mut pos = Vec::new();
        for (i, p) in old.into_iter().zip(oldp) {
            match i {
                Inst::VLoad(d, b, o) if cell(b, o).is_some() => out.push(Inst::Mov(d, cell(b, o).unwrap().0)),
                Inst::VStore(b, o, v) if cell(b, o).is_some() => out.push(Inst::Mov(cell(b, o).unwrap().0, v)),
                Inst::Load(Mem::Int(n, sg), d, b, o) if cell(b, o).is_some() => {
                    let (v, off) = cell(b, o).unwrap();
                    out.push(Inst::VX(VX::Extract(width(n), off / n), d, v, v));
                    if sg && n < 8 {
                        out.push(Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed: true }), d, d));
                    }
                }
                Inst::Store(Mem::Int(n, _), b, o, x) if cell(b, o).is_some() => {
                    let (v, off) = cell(b, o).unwrap();
                    out.push(Inst::VX(VX::Insert(width(n), off / n), v, v, x));
                }
                Inst::Load(Mem::F32, d, b, o) if cell(b, o).is_some() => {
                    let (v, off) = cell(b, o).unwrap();
                    out.push(Inst::VExtract(d, v, off / 4));
                }
                Inst::Store(Mem::F32, b, o, x) if cell(b, o).is_some() => {
                    let (v, off) = cell(b, o).unwrap();
                    out.push(Inst::VInsert(v, v, off / 4, x));
                }
                Inst::Copy(d, s, n) if cell(d, 0).is_some() || cell(s, 0).is_some() => {
                    if n % 16 == 0 && [d, s].iter().all(|&p| cell(p, 0).map_or(true, |(_, off)| off == 0)) {
                        // whole 16-byte chunks: read every chunk before writing any
                        let mut tmp = Vec::new();
                        for k in 0..(n / 16) as i32 {
                            let r = f.vreg(Cls::V128);
                            out.push(match cell(s, 16 * k) {
                                Some((v, _)) => Inst::Mov(r, v),
                                None => Inst::VLoad(r, s, 16 * k),
                            });
                            tmp.push(r);
                        }
                        for (k, r) in tmp.into_iter().enumerate() {
                            out.push(match cell(d, 16 * k as i32) {
                                Some((v, _)) => Inst::Mov(v, r),
                                None => Inst::VStore(d, 16 * k as i32, r),
                            });
                        }
                    } else {
                        // Read all lanes before writing, preserving Copy's
                        // snapshot semantics even for overlapping slot ranges.
                        let mut lanes = Vec::new();
                        let mut o = 0;
                        while o < n {
                            let mut w = 8u8;
                            while w as u32 > n - o || [d, s].iter().any(|&p| cell(p, o as i32).map_or(false, |(_, off)| off % w != 0)) {
                                w /= 2;
                            }
                            let r = f.vreg(Cls::I);
                            out.push(match cell(s, o as i32) {
                                Some((v, off)) => Inst::VX(VX::Extract(width(w), off / w), r, v, v),
                                None => Inst::Load(Mem::Int(w, false), r, s, o as i32),
                            });
                            lanes.push((o, w, r));
                            o += w as u32;
                        }
                        for (o, w, r) in lanes {
                            out.push(match cell(d, o as i32) {
                                Some((v, off)) => Inst::VX(VX::Insert(width(w), off / w), v, v, r),
                                None => Inst::Store(Mem::Int(w, false), d, o as i32, r),
                            });
                        }
                    }
                }
                _ => out.push(i),
            }
            pos.resize(out.len(), p);
        }
        f.blocks[bi].insts = out;
        f.blocks[bi].pos = pos;
    }
    let p = f.blocks[0].pos.first().copied().unwrap_or(f.blocks[0].term_pos);
    f.blocks[0].pos.splice(0..0, std::iter::repeat(p).take(init.len()));
    f.blocks[0].insts.splice(0..0, init);
    // Lowering initializes byte arrays one field at a time. Fold those lane
    // writes after promotion so a zeroed buffer remains one vector constant,
    // rather than sixteen dependent inserts on every call. Facts are local:
    // promoted registers can have different values on incoming loop edges.
    for b in &mut f.blocks {
        let mut ints = vec![None; f.vregs.len()];
        let mut vectors = vec![None; f.vregs.len()];
        for i in &mut b.insts {
            let (ik, vk) = match *i {
                Inst::Iconst(_, k) => (Some(k), None),
                Inst::VConst(_, k) => (None, Some((k as u128) * 0x00000001000000010000000100000001)),
                Inst::Mov(_, s) => (ints[s.0 as usize], vectors[s.0 as usize]),
                Inst::VX(VX::Insert(w, lane), _, a, x) => {
                    let v = vectors[a.0 as usize].zip(ints[x.0 as usize]).map(|(v, x)| {
                        let bits = w.bits();
                        let shift = lane as u32 * bits;
                        let mask = (1u128 << bits) - 1;
                        (v & !(mask << shift)) | (((x as u128) & mask) << shift)
                    });
                    (None, v)
                }
                _ => (None, None),
            };
            if let (Inst::VX(VX::Insert(..), d, ..), Some(v)) = (&*i, vk) {
                let word = v as u32;
                if v == (word as u128) * 0x00000001000000010000000100000001 {
                    *i = Inst::VConst(*d, word);
                }
            }
            for_defs(i, |d| {
                ints[d.0 as usize] = ik;
                vectors[d.0 as usize] = vk;
            });
        }
    }
    true
}

/// Post-inline sroa (O3, after the last inlining round): groups copied both in and out
/// are tiled (LLVM's whole-alloca slicing). Not at O1: tiling a callee's copies grows the
/// body the inliner sizes (tsr's RangeRecord `get` stopped inlining: +40% at O3).
pub fn sroa_post_inline(f: &mut Func) -> bool {
    sroa_post_inline_with_scan(f, None)
}

pub fn sroa_post_inline_with_scan(f: &mut Func, scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    sroa_with_scan(f, true, scan)
}

/// Scalar promotion of loop-carried memory (LLVM's LICM `promoteLoopAccessesToScalars`): a field
/// of the pointee of a `noalias` pointer parameter (`&mut Self`) that a loop loads and stores
/// each iteration lives in a register for the whole loop: loaded once in the preheader, kept in a
/// fresh vreg, stored back on every edge that leaves the loop.
///
/// Legality, as LLVM decides it:
/// * the pointer is `noalias` and not captured before or in the loop (`isNotCapturedBeforeOrInLoop`):
///   no pointer that is not based on it (derived from it by moves and address arithmetic, or returned
///   by a call that was given one) reaches its pointee, and it is never stored as a value, in a block
///   the loop's header can be reached from; so nothing in the loop but accesses through the parameter
///   itself can touch the field. A block the header cannot be reached from runs after the loop's last
///   iteration on its path, the write-backs on the loop's exits before it: a live split body's patched
///   path (patched.rs: entered only by the fast half's exits, never back) gives the closure's pointers
///   to its guards' slow calls, and counted, they kept every loop of the fast half in memory (an
///   iterator fold's cursor and accumulator, 9% slower live than without the split). Such a loop is
///   promoted for its carried fields only (below). RELAX_OPT=-promotereach: a capture anywhere in the
///   function counts (A/B);
/// * every access in the loop through a pointer based on the parameter is a plain load or store
///   through the parameter, and every one overlapping the field has its exact offset and type;
/// * no atomic or fence in the loop but relaxed loads (a live session's patch guard reads its
///   flags so in every loop that took a patchable copy in) through pointers not based on the
///   parameter: a relaxed load orders no other memory, and nothing it reads reaches the field;
/// * calls are fine for a field that is only loaded when none is given a based-on pointer; a stored
///   field is written back before every call in the loop (the call may unwind, and an unwind must
///   find the memory current), which the call cannot read or write otherwise: it is given no
///   based-on pointer and none is captured. A by-value argument's private copy (`Func::owned`) needs
///   no write-back at a call when the loop has no Invoke (LLVM's `isNotVisibleOnUnwind`);
/// * the field is dereferenceable in the preheader (`Func::deref`), so loading it there is safe
///   even if the loop runs no iteration; the write-back on a path that never stored writes the
///   value it loaded, which no one can observe through a unique pointer.
/// Every noalias parameter of a loop is tried once (`&mut self` and a closure's `&mut`
/// capture, both carried: `try_fold`'s cursor and accumulator); RELAX_OPT=-promoteone: the first
/// promoted parameter ends the loop's turn (A/B).
/// Most fields promoted in one loop, and most write-back stores (exit targets and calls in the
/// loop, times stored fields), over all its parameters.
const PROMOTE_MAX_FIELDS: usize = 4;
const PROMOTE_MAX_WRITEBACKS: usize = 8;
// Across all borrowed slots of a loop: stores before calls/on exit and loads after a borrow.
const BORROW_SYNC_BUDGET: usize = 48;

pub fn promote_loop_memory(f: &mut Func) -> bool {
    promote_loop_memory_with_analysis(f, &mut FuncAnalysis::new())
}

/// Every change drops the cached analyses at once: what it leaves cached describes `f`.
pub fn promote_loop_memory_with_analysis(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    promote_loop_memory_for(f, a, std::env::consts::ARCH)
}

/// The Wasm AOT compiler runs on multiple host architectures. Use the
/// guest address width and avoid tuning the loop for the host's load pairs.
pub fn promote_wasm_loop_memory(f: &mut Func) -> bool {
    promote_loop_memory_for(f, &mut FuncAnalysis::new(), "wasm32")
}

fn promote_loop_memory_for(f: &mut Func, a: &mut FuncAnalysis, arch: &str) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    if forward_only(f) || (f.noalias.is_empty() && f.slots.is_empty()) {
        return false;
    }
    let mut local_tried = Vec::new();
    let mut borrow_sync = FxHashMap::default();
    let mut changed = !f.slots.is_empty() && promote_indexed_fields(f, arch, relax_backend::stats::opt_env_off);
    // The promoted loads and stores are register copies now: fold them into their readers
    // before anything else looks at the loop (a recurrence otherwise keeps a move per step).
    if changed {
        local_copy_prop(f);
    }
    // The forwarding copies can split an AArch64 store pair into two stores
    // and two FP moves on the hot path. Keep its paired loads/stores together.
    if arch == "x86_64" && share_indexed_slot_addresses(f) {
        local_copy_prop(f);
        forward_diamond_slots(f);
        changed = true;
    }
    if changed {
        a.invalidate_cfg();
    }
    let one = relax_backend::stats::opt_env_off("-promoteone");
    // per loop header: the parameters tried, and the fields and write-backs promoted so far
    let mut done: FxHashMap<u32, (Vec<VReg>, usize, usize)> = FxHashMap::default();
    loop {
        let (preds, loops) = a.preds_header_loops(f);
        let scan = (!loops.is_empty() && !f.slots.is_empty() && f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Call(..))))).then(|| slot_scan(f));
        let mut progressed = false;
        for (h, body) in loops {
            if *h == 0 || (one && done.contains_key(h)) {
                continue;
            }
            let st = done.entry(*h).or_default();
            if scan.as_ref().is_some_and(|sc| promote_borrowed_loop_slot(f, *h, body, preds, sc, &mut local_tried, borrow_sync.entry(*h).or_default()))
                || (!f.noalias.is_empty() && promote_in_loop(f, preds, *h, body, st)) {
                changed = true;
                progressed = true;
                break;
            }
        }
        if !progressed {
            break;
        }
        a.invalidate_cfg();
    }
    changed
}

/// A diamond can rebuild the same address for its store and both subsequent loads.
/// Use the pointer computed alongside the index so private-slot forwarding can
/// recognize the two paths. Only address arithmetic is shared.
fn share_indexed_slot_addresses(f: &mut Func) -> bool {
    if f.slots.is_empty() || !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(..))
        && b.insts.iter().any(|i| matches!(i, Inst::Store(..)))) {
        return false;
    }
    let mut defs = vec![None; f.vregs.len()];
    let mut seen = vec![false; f.vregs.len()];
    for p in &f.params { seen[p.0 as usize] = true; }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, inst) in b.insts.iter().enumerate() {
            for_defs(inst, |v| {
                let v = v.0 as usize;
                defs[v] = (!seen[v]).then_some((bi, k));
                seen[v] = true;
            });
        }
    }
    let mut leaders = FxHashMap::default();
    let mut other = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, inst) in b.insts.iter().enumerate() {
            let Inst::IBin(IOp::Add, ty, dst, a, z) = *inst else { continue };
            if ty.bits != 64 || defs[dst.0 as usize].is_none() { continue; }
            for (base, index) in [(a, z), (z, a)] {
                let (Some((sb, sk)), Some((ib, ik))) = (defs[base.0 as usize], defs[index.0 as usize]) else { continue };
                if sb != bi || sk >= k { continue; }
                let Inst::SlotAddr(_, slot) = b.insts[sk] else { continue };
                if ib == bi && ik < k {
                    // Every execution that changes the index recomputes this pointer.
                    leaders.entry((slot, index)).or_insert((bi, dst));
                } else if ib != bi {
                    other.push((bi, k, dst, (slot, index)));
                }
                break;
            }
        }
    }
    if leaders.is_empty() || other.is_empty() { return false; }
    let (pre, post, _) = dom_numbers(&idoms(f));
    let mut changed = false;
    for (b, k, dst, key) in other {
        if let Some(&(head, src)) = leaders.get(&key) {
            if pre[b] != u32::MAX && pre[head] < pre[b] && post[b] <= post[head]
                && (!f.nonnull.contains(&src) || f.nonnull.contains(&dst)) {
                f.blocks[b].insts[k] = Inst::Mov(dst, src);
                changed = true;
            }
        }
    }
    changed
}

// A mutable index can be initialized with a constant on the entry edge
// and checked on the backedge. Walk back to the last write or a proving
// edge on every path. A cycle without writes preserves the incoming bound.
fn guarded_index(f: &Func, preds: &[Vec<u32>], x: VReg, (b, k): (usize, usize)) -> Option<u64> {
    let written = |i: &Inst| {
        let mut writes = false;
        for_defs(i, |d| writes |= x == d);
        writes
    };
    if f.blocks[b].insts[..k].iter().any(written) { return None; }
    let mut pending = vec![b];
    let mut seen = vec![false; f.blocks.len()];
    let mut bound = None;
    while let Some(b) = pending.pop() {
        if std::mem::replace(&mut seen[b], true) { continue; }
        if b == 0 || preds[b].is_empty() { return None; }
        for &p in &preds[b] {
            let from = &f.blocks[p as usize];
            if let (Term::Branch(c, yes, no), Some(&Inst::ICmpI(cc, false, d, y, n))) = (&from.term, from.insts.last()) {
                let copy = matches!(from.insts.as_slice(), [.., Inst::Mov(dst, src), _] if *dst == x && *src == y);
                if yes != no && *c == d && d != x && (x == y || copy) {
                    let hi = match (cc, *yes as usize == b) {
                        (Cond::Lt, true) | (Cond::Ge, false) => (n as u64).checked_sub(1),
                        (Cond::Le, true) | (Cond::Gt, false) => Some(n as u64),
                        _ => None,
                    };
                    if let Some(hi) = hi {
                        bound = bound.max(Some(hi));
                        continue;
                    }
                }
            }
            match from.insts.iter().rev().find(|i| written(i)) {
                Some(Inst::Iconst(_, n)) => bound = bound.max(Some(*n as u64)),
                Some(_) => return None,
                None => pending.push(p as usize),
            }
        }
    }
    bound
}

/// Promote fields addressed by an outer loop's bounded index into a private array.
/// Slot taint alone is insufficient: a mutable register can hold an unrelated
/// pointer on a different edge. Require a single definition of the actual base,
/// and prove the entire access in bounds before speculating a preheader load.
fn promote_indexed_fields(f: &mut Func, arch: &str, disabled: impl Fn(&str) -> bool) -> bool {
    let arm64 = arch == "aarch64";
    let wasm32 = arch == "wasm32";
    let pointer_bits = if wasm32 { 32 } else { 64 };
    if arch != "x86_64" && !wasm32 && (!arm64 || disabled("-a64promoteidx")) { return false; }
    if !f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::IBinI(IOp::Shl, _, _, _, 1..=6))) { return false; }
    let (preds, loops) = natural_loops(f);
    if loops.is_empty() { return false; }
    let nv = f.vregs.len();
    let mut defs = vec![None; nv];
    let mut seen = vec![false; nv];
    for p in &f.params { seen[p.0 as usize] = true; }
    for (b, block) in f.blocks.iter().enumerate() {
        for (k, i) in block.insts.iter().enumerate() {
            for_defs(i, |v| {
                let v = v.0 as usize;
                defs[v] = (!seen[v]).then_some((b, k));
                seen[v] = true;
            });
        }
    }
    let def = |v: VReg| defs[v.0 as usize].map(|(b,k)| &f.blocks[b].insts[k]);
    let slot = |v| match def(v)? { Inst::SlotAddr(_, s) => Some(*s), _ => None };
    // At a copy of the outer counter, its unique incoming edge may have
    // checked the old value. No definition between compare and copy is allowed.
    let upper = |v: VReg| -> Option<u64> {
        let (b,k) = defs[v.0 as usize]?;
        match f.blocks[b].insts[k] {
            Inst::Iconst(_, n) => Some(n as u64),
            Inst::IBinI(IOp::And, ty, _, _, mask) if ty.bits == pointer_bits => Some(mask as u64),
            Inst::Mov(_, src) if b != 0 && preds[b].len() == 1 => {
                let from = &f.blocks[preds[b][0] as usize];
                let Term::Branch(c, yes, no) = from.term else { return None };
                let Inst::ICmpI(cc, false, d, x, n) = *from.insts.last()? else { return None };
                if yes == no || d != c || d == src || x != src { return None; }
                let mut modified = false;
                for i in &f.blocks[b].insts[..k] { for_defs(i, |d| modified |= d == src); }
                if modified { return None; }
                match (cc, yes as usize == b) {
                    (Cond::Lt, true) | (Cond::Ge, false) => (n as u64).checked_sub(1),
                    (Cond::Le, true) | (Cond::Gt, false) => Some(n as u64),
                    _ => None,
                }
            }
            _ => None,
        }
    };
    let mut bases = vec![None; nv]; // (slot, largest byte offset, dynamic)
    let mut has_indexed_base = false;
    for (v, base) in bases.iter_mut().enumerate() {
        let r = VReg(v as u32);
        if let Some(s) = slot(r) { *base = Some((s, 0, false)); continue; }
        let Some(Inst::IBin(IOp::Add, ty, _, a, b)) = def(r) else { continue };
        if ty.bits != pointer_bits { continue; }
        for (p, i) in [(*a, *b), (*b, *a)] {
            let Some(s) = slot(p) else { continue };
            let Some(Inst::IBinI(IOp::Shl, ty, _, x, sh @ 1..=6)) = def(i) else { continue };
            if ty.bits != pointer_bits { continue; }
            let high = upper(*x).or_else(|| {
                if !wasm32 { return None; }
                guarded_index(f, &preds, *x, defs[i.0 as usize]?)
            });
            if let Some(max) = high.and_then(|hi| hi.checked_mul(1 << sh)) {
                *base = Some((s, max, true));
                has_indexed_base = true;
            }
        }
    }
    if !has_indexed_base { return false; }
    let Some((_, private)) = crate::vectorize::private_slots(f) else { return false };
    let (pre, post, _) = dom_numbers(&idoms(f));
    let dominates = |b: usize, h: usize| pre[b] <= pre[h] && post[h] <= post[b];
    let mut changed = false;
    for (h, body) in &loops {
        if *h == 0 || loops.iter().any(|(other, _)| h != other && body[*other as usize]) { continue; }
        let blocks: Vec<_> = (0..body.len()).filter(|&b| body[b]).collect();
        let outside: Vec<_> = f.blocks.iter().enumerate().filter(|(b, block)| !body.get(*b).copied().unwrap_or(false) && block.term.succs().any(|s| s == *h)).map(|(b, _)| b as u32).collect();
        if outside.is_empty() || outside.iter().any(|&b| !matches!(f.blocks[b as usize].term, Term::Jump(_) | Term::Branch(..))) { continue; }
        let mut accesses = Vec::new();
        let mut exits = Vec::new();
        let mut safe = true;
        for &bi in &blocks {
            let b = &f.blocks[bi];
            if !matches!(b.term, Term::Jump(_) | Term::Branch(..)) { safe = false; break; }
            for e in b.term.succs() {
                if e as usize >= body.len() { safe = false; break; }
                if !body[e as usize] && !exits.contains(&e) { exits.push(e); }
            }
            for i in &b.insts {
                match *i {
                    Inst::Load(m, _, p, off) | Inst::Store(m, p, off, _) => {
                        let Some((s, max, _)) = bases[p.0 as usize] else { safe = false; break };
                        let end = i64::from(off) + i64::from(mem_size(m));
                        if off < 0 || max.checked_add(end as u64).is_none_or(|n| n > u64::from(f.slots[s as usize].size))
                            || !private[s as usize] { safe = false; break; }
                        let write = matches!(i, Inst::Store(..));
                        if !accesses.contains(&(s, p, off, m, write)) {
                            if accesses.len() >= PROMOTE_MAX_FIELDS * 4 { safe = false; break; }
                            accesses.push((s, p, off, m, write));
                        }
                    }
                    Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..) | Inst::VMaskLoad(..) |
                    Inst::StorageDead(..) => { safe = false; break; }
                    _ if is_mem_effect(i) => { safe = false; break; }
                    _ => {}
                }
            }
            if !safe { break; }
        }
        if !safe || exits.is_empty() || (arm64 && exits.len() > 2) { continue; }
        let (mut ints, mut floats) = (0, 0);
        if arm64 {
            let mut used = FxHashSet::default();
            let mut terms = Vec::new();
            for &bi in &blocks {
                for i in &f.blocks[bi].insts {
                    for_defs(i, |v| { used.insert(v); });
                    for_uses(i, |v| { used.insert(v); });
                }
                term_uses(&f.blocks[bi].term, &mut terms);
                used.extend(terms.iter().copied());
            }
            ints = used.iter().filter(|v| f.vregs[v.0 as usize] == Cls::I).count();
            floats = used.len() - ints;
        }
        let mut fields = Vec::new();
        for &(s, p, off, m, write) in &accesses {
            if !write || !accesses.contains(&(s, p, off, m, false)) { continue; }
            if arm64 && !matches!(m, Mem::F32 | Mem::F64 | Mem::Int(8, _)) { continue; }
            let Some((_, _, true)) = bases[p.0 as usize] else { continue };
            let (b,_) = defs[p.0 as usize].unwrap();
            let end = i64::from(off) + i64::from(mem_size(m));
            if body[b] || !dominates(b, *h as usize) { continue; }
            if accesses.iter().any(|&(other, q, o, t, _)| other == s &&
                (p != q || (off != o || m != t) && i64::from(o) < end && i64::from(off) < i64::from(o) + i64::from(mem_size(t)))) { continue; }
            if fields.len() == PROMOTE_MAX_FIELDS || (fields.len() + 1) * exits.len() > PROMOTE_MAX_WRITEBACKS { break; }
            let cls = match m { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
            if arm64 {
                let next_ints = ints + usize::from(cls == Cls::I);
                let next_floats = floats + usize::from(cls != Cls::I);
                if next_ints > 16 || next_floats > 20 { continue; }
                (ints, floats) = (next_ints, next_floats);
            }
            fields.push((p, off, m, f.vreg(cls)));
        }
        if fields.is_empty() { continue; }
        let edge = |f: &mut Func, target, insts: Vec<Inst>| {
            let pos = f.blocks[target as usize].term_pos;
            let b = f.blocks.len() as u32;
            f.blocks.push(Block { pos: vec![pos; insts.len()], insts, term: Term::Jump(target), term_pos: pos, count: -1.0 });
            b
        };
        let init = edge(f, *h, fields.iter().map(|&(p, o, m, r)| Inst::Load(m, r, p, o)).collect());
        for b in outside { retarget(&mut f.blocks[b as usize].term, *h, init); }
        let nuse = copy_use_counts(f);
        for &b in &blocks {
            let mut k = 0;
            while k < f.blocks[b].insts.len() {
                let i = f.blocks[b].insts[k].clone();
                k += 1;
                let (Inst::Store(m, p, o, _) | Inst::Load(m, _, p, o)) = i else { continue };
                let Some(&(_, _, _, r)) = fields.iter().find(|x| (x.0, x.1, x.2) == (p, o, m)) else { continue };
                let at = k - 1;
                f.blocks[b].insts[at] = match i {
                    Inst::Load(_, d, ..) => Inst::Mov(d, r),
                    Inst::Store(Mem::Int(w, signed), _, _, v) if w < 8 =>
                        Inst::Conv(Conv::IntToInt(IntTy { bits: w * 8, signed }), r, v),
                    Inst::Store(_, _, _, v) => {
                        // The stored value's only reader was this store and the instruction in
                        // front of it computes it without reading the field: it writes the field's
                        // register itself, no copy on the recurrence.
                        let direct = at > 0 && v != r && nuse[v.0 as usize] == 1 && f.vregs[v.0 as usize] == f.vregs[r.0 as usize] && {
                            let prev = &f.blocks[b].insts[at - 1];
                            let (mut defs, mut only, mut reads) = (0, true, false);
                            for_defs(prev, |d| { defs += 1; only &= d == v; });
                            for_uses(prev, |u| reads |= u == r || u == v);
                            defs == 1 && only && !reads
                        };
                        if direct {
                            let block = &mut f.blocks[b];
                            block.insts[at - 1].vregs_mut(|x| if *x == v { *x = r; });
                            block.insts.remove(at);
                            if at < block.pos.len() { block.pos.remove(at); }
                            k -= 1;
                            continue;
                        }
                        Inst::Mov(r, v)
                    }
                    _ => unreachable!(),
                };
            }
        }
        for t in exits {
            let out = edge(f, t, fields.iter().map(|&(p, o, m, r)| Inst::Store(m, p, o, r)).collect());
            for &b in &blocks { retarget(&mut f.blocks[b].term, t, out); }
        }
        changed = true;
    }
    changed
}

/// Promote the scalar fields of a frame object borrowed by a conditional call. A private
/// frame address needs no noalias parameter. SlotScan accounts for its other names; an
/// opaque use or a capturing call that can reach the loop disqualifies the whole object.
fn promote_borrowed_loop_slot(f: &mut Func, h: u32, body: &[bool], preds: &[Vec<u32>], scan: &SlotScan, tried: &mut Vec<(u32, usize)>, sync_used: &mut usize) -> bool {
    let inside = |b: u32| body[b as usize];
    for (slot, calls) in scan.call_args.iter().enumerate() {
        if calls.is_empty() || scan.esc_other[slot] || tried.contains(&(h, slot))
            || !calls.iter().any(|&(b, _, _)| body[b]) { continue; }
        tried.push((h, slot));
        let mut reaches = vec![false; body.len()];
        let mut work = vec![h];
        while let Some(b) = work.pop() {
            if !std::mem::replace(&mut reaches[b as usize], true) { work.extend(&preds[b as usize]); }
        }
        if calls.iter().any(|&(b, i, k)| {
            let Inst::Call(c, _, _) = &f.blocks[b].insts[i] else { unreachable!() };
            reaches[b] && !f.nocapture.iter().any(|x| x.0 == *c && x.1 == k && !x.2)
                && !sroa_nocapture(c, k as usize)
        }) { continue; }

        // Require an actual loop back edge reachable without a borrow. A borrow on every
        // iteration would only exchange the original loads and stores for synchronization.
        let mut borrows = vec![false; body.len()];
        for &(b, _, _) in calls { borrows[b] = true; }
        let mut seen = vec![false; body.len()];
        let mut work = vec![h];
        let mut bypass = false;
        while let Some(b) = work.pop() {
            if borrows[b as usize] || std::mem::replace(&mut seen[b as usize], true) { continue; }
            for s in f.blocks[b as usize].term.succs().filter(|&s| inside(s)) {
                if s == h { bypass = true; } else { work.push(s); }
            }
        }
        if !bypass { continue; }

        let belongs = |r: VReg| scan.vs[r.0 as usize].0 == slot as u32;
        let cell = |base: VReg, off: i32| -> Option<i32> {
            if !belongs(base) { return None; }
            i32::try_from(scan.vs[base.0 as usize].1.checked_add(i64::from(off))?).ok()
        };
        // (offset, type, read, written). Reject type punning, overlapping accesses, and
        // any indexed/vector/bulk access through the frame address inside this loop.
        let mut fields: Vec<(i32, Mem, bool, bool)> = Vec::new();
        let mut flush_sites = 0;
        let mut reload_sites = 0;
        let mut exit_targets = FxHashSet::default();
        let mut hot_write = false;
        let mut safe = !f.blocks.iter().flat_map(|b| &b.insts).any(|i|
            matches!(i, Inst::IBinI(IOp::Add, it, _, base, _) if it.bits != 64 && belongs(*base)));
        for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, _)| body[*bi]) {
            if matches!(b.term, Term::Invoke(_, u) if inside(u))
                || !matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::Invoke(..)) { safe = false; break; }
            let invoke = matches!(b.term, Term::Invoke(..));
            if !invoke { exit_targets.extend(b.term.succs().filter(|&t| !inside(t))); }
            for (ii, i) in b.insts.iter().enumerate() {
                let invoking = invoke && ii + 1 == b.insts.len();
                let borrow = matches!(i, Inst::Call(_, args, _) if args.iter().any(|&v| belongs(v)));
                flush_sites += usize::from(borrow || invoking);
                reload_sites += usize::from(borrow && (!invoking || matches!(b.term, Term::Invoke(n, _) if inside(n))));

                match *i {
                    Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) if belongs(base) => {
                        let Some(off) = cell(base, off) else { safe = false; break };
                        let end = i64::from(off) + i64::from(mem_size(m));
                        if off < 0 || end > i64::from(f.slots[slot].size) { safe = false; break; }
                        let load = matches!(i, Inst::Load(..));
                        hot_write |= !load && seen[bi];
                        if let Some(x) = fields.iter_mut().find(|x| x.0 == off && x.1 == m) {
                            x.2 |= load;
                            x.3 |= !load;
                        } else {
                            if fields.iter().any(|x| i64::from(x.0) < end && i64::from(off) < i64::from(x.0) + i64::from(mem_size(x.1))) {
                                safe = false; break;
                            }
                            fields.push((off, m, load, !load));
                        }
                    }
                    Inst::Mov(..) | Inst::SlotAddr(..) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..) | Inst::Call(..) => {}
                    _ => for_uses(i, |v| safe &= !belongs(v)),
                }
            }
            if !safe { break; }
        }
        if !safe || !hot_write || !fields.iter().any(|x| x.2 && x.3) || fields.len() > PROMOTE_MAX_FIELDS { continue; }
        fields.retain(|x| x.2);
        let outside: Vec<_> = preds[h as usize].iter().filter(|&&b| !inside(b)).copied().collect();
        if outside.is_empty() { continue; }
        let written = fields.iter().filter(|x| x.3).count();
        let sync = written * (flush_sites + exit_targets.len()) + fields.len() * reload_sites;
        if sync > BORROW_SYNC_BUDGET - *sync_used { continue; }
        *sync_used += sync;
        let base = f.vreg(Cls::I);
        let cells: Vec<_> = fields.iter().map(|&(off, m, _, written)| {
            let cls = match m { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
            (off, m, f.vreg(cls), written)
        }).collect();
        let reload = || cells.iter().map(|&(off, m, r, _)| Inst::Load(m, r, base, off));
        let flush = || cells.iter().filter(|c| c.3).map(|&(off, m, r, _)| Inst::Store(m, base, off, r));
        let edge = |f: &mut Func, target: u32, insts: Vec<Inst>, pos| {
            let b = f.blocks.len() as u32;
            f.blocks.push(Block { pos: vec![pos; insts.len()], insts, term: Term::Jump(target), term_pos: pos, count: -1.0 });
            b
        };
        let init = std::iter::once(Inst::SlotAddr(base, slot as u32)).chain(reload()).collect();
        let pre = edge(f, h, init, f.blocks[h as usize].term_pos);
        for b in outside { retarget(&mut f.blocks[b as usize].term, h, pre); }
        let mut exits = Vec::new();
        for bi in 0..body.len() {
            if !body[bi] { continue; }
            let b = &mut f.blocks[bi];
            let invoke = matches!(b.term, Term::Invoke(..));
            let len = b.insts.len();
            let mut invoke_borrows = false;
            for (ix, (mut i, pos)) in std::mem::take(&mut b.insts).into_iter().zip(std::mem::take(&mut b.pos)).enumerate() {
                let borrow = matches!(&i, Inst::Call(_, a, _) if a.iter().any(|&r| belongs(r)));
                let invokes = invoke && ix + 1 == len;
                if borrow || invokes {
                    for st in flush() { b.insts.push(st); b.pos.push(pos); }
                }
                if let Inst::Load(m, _, ptr, off) | Inst::Store(m, ptr, off, _) = i {
                    if let Some(c) = cell(ptr, off).and_then(|off| cells.iter().find(|c| c.0 == off && c.1 == m)) {
                        i = match i {
                            Inst::Load(_, d, ..) => Inst::Mov(d, c.2),
                            Inst::Store(Mem::Int(w, signed), _, _, s) if w < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: w * 8, signed }), c.2, s),
                            Inst::Store(_, _, _, s) => Inst::Mov(c.2, s),
                            _ => unreachable!(),
                        };
                    }
                }
                b.insts.push(i); b.pos.push(pos);
                if borrow && !invokes { for ld in reload() { b.insts.push(ld); b.pos.push(pos); } }
                invoke_borrows |= invokes && borrow;
            }
            let pos = b.term_pos;
            if let Term::Invoke(normal, _) = b.term {
                // The unwind pad sees the callee's final memory (including partial writes).
                // The normal edge reloads only when it returns to the promoted region.
                if invoke_borrows && inside(normal) {
                    let x = edge(f, normal, reload().collect(), pos);
                    if let Term::Invoke(n, _) = &mut f.blocks[bi].term { *n = x; }
                }
                continue;
            }
            for t in f.blocks[bi].term.succs().collect::<Vec<_>>() {
                if inside(t) { continue; }
                let x = match exits.iter().find(|(target, _)| *target == t) {
                    Some(&(_, x)) => x,
                    None => { let x = edge(f, t, flush().collect(), pos); exits.push((t, x)); x }
                };
                retarget(&mut f.blocks[bi].term, t, x);
            }
        }
        return true;
    }
    false
}

fn promote_in_loop(f: &mut Func, preds: &[Vec<u32>], h: u32, body: &[bool], (tried, n_fields, n_writebacks): &mut (Vec<VReg>, usize, usize)) -> bool {
    let n = f.blocks.len();
    let nv = f.vregs.len();
    // vregs with one definition, the parameters among them
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // anything in the loop that stops every promotion, and what stops only stored fields
    let mut atomic_or_fence = false;
    let mut calls = 0usize;
    let mut has_invoke = false;
    for bi in 0..n {
        if !body[bi] {
            continue;
        }
        has_invoke |= matches!(f.blocks[bi].term, Term::Invoke(..));
        for i in &f.blocks[bi].insts {
            match i {
                // RELAX_OPT=-promoterelaxed: any atomic stops the promotion (bisection)
                Inst::AtomicLoad(_, AtomOrd::Relaxed, ..) if !relax_backend::stats::opt_env_off("-promoterelaxed") => {}
                Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) | Inst::FpEnv(..) => atomic_or_fence = true,
                Inst::Call(..) => calls += 1,
                _ => {}
            }
        }
    }
    if atomic_or_fence {
        return false;
    }
    // the blocks the header can be reached from: the loop, and what may run before an iteration of it
    let every = relax_backend::stats::opt_env_off("-promotereach");
    let mut before = vec![every; n];
    before[h as usize] = true;
    let mut work = if every { Vec::new() } else { vec![h] };
    while let Some(x) = work.pop() {
        for &q in &preds[x as usize] {
            if !std::mem::replace(&mut before[q as usize], true) {
                work.push(q);
            }
        }
    }
    let mut did = false;
    for pi in 0..f.noalias.len() {
        let p = f.noalias[pi];
        if tried.contains(&p) {
            continue;
        }
        tried.push(p);
        // defined once, as a parameter
        if ndef[p.0 as usize] != 1 || !f.params.contains(&p) {
            continue;
        }
        // RELAX_OPT=-owned: by-value argument copies as any noalias param (bisection)
        let owned = f.owned.contains(&p) && !relax_backend::stats::opt_env_off("-owned");
        // the vregs based on p: moves and arithmetic on one, and call results when a based-on
        // pointer went into the call
        let mut based = vec![false; nv];
        based[p.0 as usize] = true;
        let mut grew = true;
        while grew {
            grew = false;
            for b in &f.blocks {
                for i in &b.insts {
                    if matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::AtomicLoad(..)) {
                        continue;
                    }
                    let mut any = false;
                    for_uses(i, |u| any |= based[u.0 as usize]);
                    if any {
                        for_defs(i, |d| {
                            if !based[d.0 as usize] {
                                based[d.0 as usize] = true;
                                grew = true;
                            }
                        });
                    }
                }
            }
        }
        // captured (stored as a value, or given to a call that may keep or return it) before or in
        // the loop: no promotion; only after it (`late`): carried fields only, below
        let (mut captured, mut late) = (false, false);
        for (b, &bf) in f.blocks.iter().zip(&before) {
            let mut c = false;
            for i in &b.insts {
                match i {
                    Inst::Store(_, _, _, src) | Inst::StoreX(_, _, _, _, _, src) | Inst::VStore(_, _, src) | Inst::AtomicStore(_, _, _, src) => c |= based[src.0 as usize],
                    Inst::AtomicRmw(_, _, _, _, _, src) => c |= based[src.0 as usize],
                    Inst::AtomicCas(_, _, _, _, _, e, nw) | Inst::VMaskStore(_, _, e, _, nw) => c |= based[e.0 as usize] || based[nw.0 as usize],
                    Inst::Call(cl, args, _) => {
                        c |= args.iter().enumerate().any(|(k, a)| based[a.0 as usize] && !sroa_nocapture(cl, k));
                        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = cl {
                            c |= based[v.0 as usize];
                        }
                    }
                    _ => {}
                }
            }
            if let Term::Ret(vs) = &b.term {
                c |= vs.iter().any(|v| based[v.0 as usize]);
            }
            if bf {
                captured |= c;
            } else {
                late |= c;
            }
        }
        if captured {
            continue;
        }
        // the accesses through p in the loop, and whether anything else based on p is used there
        let mut fields: Vec<(i32, Mem, bool, bool, u32)> = Vec::new(); // offset, type, loaded, stored, accesses
        let mut bad = false;
        for bi in 0..n {
            if !body[bi] {
                continue;
            }
            for i in &f.blocks[bi].insts {
                match i {
                    Inst::Load(m, _, base, off) if *base == p => {
                        match fields.iter_mut().find(|x| x.0 == *off && x.1 == *m) {
                            Some(x) => {
                                x.2 = true;
                                x.4 += 1;
                            }
                            None => fields.push((*off, *m, true, false, 1)),
                        }
                    }
                    Inst::Store(m, base, off, _) if *base == p => {
                        match fields.iter_mut().find(|x| x.0 == *off && x.1 == *m) {
                            Some(x) => {
                                x.3 = true;
                                x.4 += 1;
                            }
                            None => fields.push((*off, *m, false, true, 1)),
                        }
                    }
                    Inst::Call(_, args, _) => bad |= args.iter().any(|a| based[a.0 as usize]),
                    // any other dereference of a based-on pointer (a relaxed atomic load of the
                    // field too: it is a read the register would not answer)
                    Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) | Inst::VGather(_, base, _) | Inst::VTbl(_, base, _, _) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) | Inst::AtomicLoad(_, _, _, base) => bad |= based[base.0 as usize],
                    Inst::Copy(d, s, _) => bad |= based[d.0 as usize] || based[s.0 as usize],
                    _ => {}
                }
            }
        }
        if bad {
            continue;
        }
        // a field is promoted when nothing else in the loop overlaps its bytes
        let size = |m: Mem| mem_size(m);
        let mut take: Vec<(i32, Mem, bool, bool, u32)> = Vec::new();
        for x in &fields {
            let clash = fields.iter().any(|y| !(y.0 == x.0 && y.1 == x.1) && y.0 < x.0 + size(x.1) && x.0 < y.0 + size(y.1));
            if clash {
                continue;
            }
            // dereferenceable in the preheader
            if !f.deref.iter().any(|(q, sz)| *q == p && x.0 >= 0 && (x.0 as i64 + size(x.1) as i64) <= *sz as i64) {
                continue;
            }
            take.push(*x);
        }
        // profitability: a loop is worth it for a field it both loads and stores (the carried state:
        // a cursor index, a bit buffer); load-only fields come along, write-only ones are left
        // Load-only fields alone are LLVM LICM's invariant-load hoisting: a Vec's pointer and length
        // read through `&mut self` in a loop that writes only through the heap pointer (vorbis
        // `self.spectra[i] *= self.curves[i]` reloaded both headers every iteration).
        // RELAX_OPT=-promoteld: carried fields only. So for a parameter captured after the loop
        // (`late`): an invariant load is on no iteration's chain, and its register held over the loop
        // cost more where the loop was short of them (a recursive layout pass's child loop: its
        // vector's pointer and length hoisted, the loop's other values spilled, 5% slower).
        if !take.iter().any(|x| x.2 && x.3) && (late || relax_backend::stats::opt_env_off("-promoteld") || !take.iter().any(|x| x.2)) {
            continue;
        }
        take.retain(|x| x.2);
        // the busiest few fields only (every promoted field is a register held across
        // the loop), and stored fields only when the write-backs on the loop's exits stay few
        take.sort_by(|a, b| b.4.cmp(&a.4));
        take.truncate(PROMOTE_MAX_FIELDS.saturating_sub(*n_fields));
        let mut exit_targets: Vec<u32> = Vec::new();
        for bi in 0..n {
            if body[bi] {
                for t in f.blocks[bi].term.succs() {
                    if !body[t as usize] && !exit_targets.contains(&t) {
                        exit_targets.push(t);
                    }
                }
            }
        }
        // a by-value argument's private copy (Func::owned) needs no write-back on an exit that
        // never returns (a bounds-check panic: it unwinds out of the function or aborts) and whose
        // code never looks at the copy: nobody reads it after
        if owned {
            let quiet_dead_end = |t: u32| -> bool {
                let mut seen = vec![false; n];
                let mut work = vec![t];
                while let Some(x) = work.pop() {
                    let x = x as usize;
                    if seen[x] {
                        continue;
                    }
                    seen[x] = true;
                    let blk = &f.blocks[x];
                    if matches!(blk.term, Term::Ret(..)) || body[x] {
                        return false;
                    }
                    let mut touches = false;
                    for i in &blk.insts {
                        for_uses(i, |u| touches |= based[u.0 as usize]);
                    }
                    if touches {
                        return false;
                    }
                    work.extend(blk.term.succs());
                }
                true
            };
            exit_targets.retain(|&t| !quiet_dead_end(t));
        }
        // a stored field is written back before each call in the loop (an unwind finds it current);
        // the private copy of a by-value argument (Func::owned) needs none when every call is plain:
        // an unwind leaves this function at once and nobody reads the copy after (an Invoke's
        // cleanup might)
        let call_writebacks = if owned && !has_invoke { 0 } else { calls };
        let mut stored_n = 0;
        let wb_before = *n_writebacks;
        take.retain(|x| {
            if x.3 {
                stored_n += 1;
                wb_before + (exit_targets.len() + call_writebacks) * stored_n <= PROMOTE_MAX_WRITEBACKS
            } else {
                true
            }
        });
        if take.is_empty() {
            continue;
        }
        let writebacks = (exit_targets.len() + call_writebacks) * take.iter().filter(|x| x.3).count();
        // a preheader: all edges into the header from outside the loop go through one jump block
        let outside: Vec<u32> = preds[h as usize].iter().copied().filter(|q| !body[*q as usize]).collect();
        if outside.is_empty() {
            continue;
        }
        let pre = f.blocks.len() as u32;
        let hp = f.blocks[h as usize].insts.first().map(|_| f.blocks[h as usize].pos[0]).unwrap_or(f.blocks[h as usize].term_pos);
        f.blocks.push(Block { insts: Vec::new(), pos: Vec::new(), term: Term::Jump(h), term_pos: hp, count: -1.0 });
        for &o in &outside {
            let t = &mut f.blocks[o as usize].term;
            retarget(t, h, pre);
        }
        // the new vregs, their initial loads, the rewritten accesses
        let mut regs: Vec<VReg> = Vec::new();
        for x in &take {
            let cls = match x.1 {
                Mem::Int(..) => Cls::I,
                Mem::F32 => Cls::F32,
                Mem::F64 => Cls::F64,
            };
            let r = f.vreg(cls);
            regs.push(r);
            f.blocks[pre as usize].insts.push(Inst::Load(x.1, r, p, x.0));
            f.blocks[pre as usize].pos.push(hp);
        }
        for bi in 0..n {
            if !body[bi] {
                continue;
            }
            for k in 0..f.blocks[bi].insts.len() {
                let rewrite = match &f.blocks[bi].insts[k] {
                    Inst::Load(m, d, base, off) if *base == p => take.iter().position(|x| x.0 == *off && x.1 == *m).map(|t| Inst::Mov(*d, regs[t])),
                    Inst::Store(m, base, off, src) if *base == p => take.iter().position(|x| x.0 == *off && x.1 == *m).map(|t| match m {
                        Mem::Int(w, signed) if *w < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: *w * 8, signed: *signed }), regs[t], *src),
                        _ => Inst::Mov(regs[t], *src),
                    }),
                    _ => None,
                };
                if let Some(i) = rewrite {
                    f.blocks[bi].insts[k] = i;
                }
            }
        }
        // write-back of the stored fields on every edge out of the loop: one block per distinct
        // target (LoopSimplify's dedicated exits), the loop's edges to it redirected; and before
        // every call in the loop
        let stored: Vec<usize> = (0..take.len()).filter(|t| take[*t].3).collect();
        if !stored.is_empty() && call_writebacks > 0 {
            for bi in 0..n {
                if !body[bi] || !f.blocks[bi].insts.iter().any(|i| matches!(i, Inst::Call(..))) {
                    continue;
                }
                let blk = &mut f.blocks[bi];
                let (insts, pos) = (std::mem::take(&mut blk.insts), std::mem::take(&mut blk.pos));
                for (i, at) in insts.into_iter().zip(pos) {
                    if matches!(i, Inst::Call(..)) {
                        for &k in &stored {
                            blk.insts.push(Inst::Store(take[k].1, p, take[k].0, regs[k]));
                            blk.pos.push(at);
                        }
                    }
                    blk.insts.push(i);
                    blk.pos.push(at);
                }
            }
        }
        if !stored.is_empty() {
            for &t in &exit_targets {
                let x = f.blocks.len() as u32;
                let tp = f.blocks.iter().enumerate().find(|(bi, b)| body[*bi] && b.term.succs().any(|s| s == t)).map(|(_, b)| b.term_pos).unwrap_or(0);
                let ins: Vec<Inst> = stored.iter().map(|&k| Inst::Store(take[k].1, p, take[k].0, regs[k])).collect();
                let np = ins.len();
                f.blocks.push(Block { insts: ins, pos: vec![tp; np], term: Term::Jump(t), term_pos: tp, count: -1.0 });
                for bi in 0..n {
                    if body[bi] {
                        retarget(&mut f.blocks[bi].term, t, x);
                    }
                }
            }
        }
        did = true;
        *n_fields += take.len();
        *n_writebacks += writebacks;
        // the loop's structure changed (new blocks): the caller recomputes before the next
        // parameter
        break;
    }
    did
}

/// Redirects every edge of `term` to `from` to `to`.
fn retarget(term: &mut Term, from: u32, to: u32) {
    match term {
        Term::Jump(t) if *t == from => *t = to,
        Term::Branch(_, a, b) => {
            if *a == from {
                *a = to;
            }
            if *b == from {
                *b = to;
            }
        }
        Term::Invoke(a, b) => {
            if *a == from {
                *a = to;
            }
            if *b == from {
                *b = to;
            }
        }
        _ => {}
    }
}

/// Post-increment pointers share one register: an iterator step `p = x; t = p + K; x = t`
/// (or `t = x + K`, the same value there)
/// (slice::Iter::next inlined into a loop: the element pointer p and the advanced cursor x) keeps
/// p alive next to x for the element's field accesses, so every step copied the cursor (`mov p, x;
/// add x, K`). Those accesses read x instead -- at offset `off - K` after the step (x = p + K
/// there), unchanged before it -- when x has no other definition on any path from the step to
/// them; p then dies and the step becomes `x = x + K` (`add x, K`, no copy). Only when every use
/// of p is a load / store base with a constant offset (or the step's add itself).
pub fn fold_post_increments(f: &mut Func) -> bool {
    if !f.blocks.iter().any(|b| b.insts.len() >= 3
        && b.insts.iter().filter(|i| matches!(i, Inst::Mov(..))).take(2).count() == 2) { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 2;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            i.for_uses_defs(|u| nuse[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    // candidates: (block, i0 = Mov(p, x), i1 = Add(t, p, K), i2 = Mov(x, t))
    let mut cands: Vec<(usize, usize, usize, usize, VReg, VReg, VReg, i64)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (i0, inst) in b.insts.iter().enumerate() {
            let Inst::Mov(p, x) = *inst else { continue };
            if p == x || ndef[p.0 as usize] != 1 || ndef[x.0 as usize] < 2 || f.vregs[p.0 as usize] != Cls::I {
                continue;
            }
            // the add of p and the move back into x, with no other write of p or x before them
            let mut add: Option<(usize, VReg, i64)> = None;
            let mut back: Option<usize> = None;
            for (k, j) in b.insts.iter().enumerate().skip(i0 + 1) {
                let mut hit = false;
                for_defs(j, |d| hit |= d == x || d == p);
                match *j {
                    Inst::IBinI(IOp::Add, it, t, a, kk) if (a == p || a == x) && add.is_none() && it.bits == 64 && ndef[t.0 as usize] == 1 && nuse[t.0 as usize] == 1 && t != x => {
                        add = Some((k, t, kk));
                        continue;
                    }
                    Inst::Mov(d, s2) if d == x && add.is_some_and(|a| a.1 == s2) => {
                        back = Some(k);
                        break;
                    }
                    _ => {}
                }
                if hit {
                    break;
                }
            }
            if let (Some((i1, t, k)), Some(i2)) = (add, back) {
                cands.push((bi, i0, i1, i2, p, x, t, k));
            }
        }
    }
    if cands.is_empty() {
        return false;
    }
    let idom = idoms(f);
    let dominates = |a: usize, b: usize| -> bool {
        let mut y = b as u32;
        for _ in 0..100000 {
            if y as usize == a {
                return true;
            }
            let q = idom[y as usize];
            if q == u32::MAX || q == y {
                return false;
            }
            y = q;
        }
        false
    };
    let mut dead: Vec<(usize, usize)> = Vec::new();
    for (m, i0, i1, i2, p, x, _t, k) in cands {
        // p's uses: (block, inst, case-2 = after the step)
        let mut uses: Vec<(usize, usize, bool)> = Vec::new();
        let mut ok = true;
        'scan: for (bi, b) in f.blocks.iter().enumerate() {
            term_uses(&b.term, &mut tu);
            if tu.contains(&p) {
                ok = false;
                break;
            }
            for (ii, i) in b.insts.iter().enumerate() {
                let mut reads = false;
                for_uses(i, |u| reads |= u == p);
                if !reads {
                    continue;
                }
                if bi == m && ii == i1 {
                    continue;
                }
                let base_only = match *i {
                    Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) => base == p,
                    Inst::Store(_, base, _, v) | Inst::VStore(base, _, v) => base == p && v != p,
                    _ => false,
                };
                if !base_only {
                    ok = false;
                    break 'scan;
                }
                let after = if bi == m {
                    if ii <= i0 {
                        ok = false;
                        break 'scan;
                    }
                    ii > i2
                } else {
                    if !dominates(m, bi) {
                        ok = false;
                        break 'scan;
                    }
                    true
                };
                if after {
                    let off = match *i {
                        Inst::Load(_, _, _, o) | Inst::VLoad(_, _, o) | Inst::Store(_, _, o, _) | Inst::VStore(_, o, _) => o as i64,
                        _ => unreachable!(),
                    };
                    if i32::try_from(off - k).is_err() {
                        ok = false;
                        break 'scan;
                    }
                }
                uses.push((bi, ii, after));
            }
        }
        if !ok || uses.is_empty() {
            continue;
        }
        // x written elsewhere: that value must not reach a use after the step
        let mut ev: Vec<(u32, u32, u8)> = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            for (ii, i) in b.insts.iter().enumerate() {
                let mut w = false;
                for_defs(i, |d| w |= d == x);
                if w && !(bi == m && ii == i2) {
                    ev.push((bi as u32, ii as u32, 1));
                }
            }
        }
        ev.push((m as u32, i2 as u32, 3));
        for &(bi, ii, after) in &uses {
            if after {
                ev.push((bi as u32, ii as u32, 2));
            }
        }
        ev.sort_unstable();
        let scan = |bk: u32, from: u32, mut dirty: bool| -> Option<bool> {
            let lo = ev.partition_point(|e| (e.0, e.1) < (bk, from));
            for e in &ev[lo..] {
                if e.0 != bk {
                    break;
                }
                match e.2 {
                    1 => dirty = true,
                    2 if dirty => return None,
                    3 => dirty = false,
                    _ => {}
                }
            }
            Some(dirty)
        };
        let mut seen = vec![false; nb];
        let mut work: Vec<u32> = Vec::new();
        for e in ev.iter().filter(|e| e.2 == 1) {
            match scan(e.0, e.1 + 1, true) {
                None => ok = false,
                Some(true) => work.push(e.0),
                Some(false) => {}
            }
        }
        while ok {
            let Some(bx) = work.pop() else { break };
            for s in f.blocks[bx as usize].term.succs() {
                if seen[s as usize] {
                    continue;
                }
                seen[s as usize] = true;
                match scan(s, 0, true) {
                    None => ok = false,
                    Some(true) => work.push(s),
                    Some(false) => {}
                }
            }
        }
        if !ok {
            continue;
        }
        for (bi, ii, after) in uses {
            let d = if after { -k } else { 0 };
            match &mut f.blocks[bi].insts[ii] {
                Inst::Load(_, _, base, o) | Inst::VLoad(_, base, o) | Inst::Store(_, base, o, _) | Inst::VStore(base, o, _) => {
                    *base = x;
                    *o = (*o as i64 + d) as i32;
                }
                _ => unreachable!(),
            }
        }
        // the step in place where x took t: x = x + K (t had no other reader); p = x and the
        // add into t have no reader left
        let Inst::IBinI(_, it, ..) = f.blocks[m].insts[i1] else { unreachable!() };
        f.blocks[m].insts[i2] = Inst::IBinI(IOp::Add, it, x, x, k);
        dead.push((m, i0));
        dead.push((m, i1));
    }
    dead.sort_unstable_by(|a, b| b.cmp(a));
    for &(m, i0) in &dead {
        f.blocks[m].insts.remove(i0);
        if i0 < f.blocks[m].pos.len() {
            f.blocks[m].pos.remove(i0);
        }
    }
    !dead.is_empty()
}

// A copy is a necessary input to each whole-slot forwarding pass. Many
// bodies still have stack slots after scalar promotion but no copies.
fn has_copy(f: &Func) -> bool {
    f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Copy(..))))
}

/// Copy forwarding between stack slots: a slot whose one write is a whole-slot `Copy` from
/// another slot, both never escaping, reads the source slot instead when no write to the
/// source can come between the copy and a read (moves of a big value through inlined
/// calls: `Option<T>` unwrapped, passed and returned as copy chains of one 272-byte value).
/// A source may also be a single call's result buffer. Disjoint destination writes keep
/// their slot: only reads wholly within the copied prefix are redirected in that case.
/// Returns whether any copy went.
pub fn forward_slot_copies(f: &mut Func) -> bool {
    forward_slot_copies_with_scan(f, None)
}

pub fn forward_slot_copies_with_scan(f: &mut Func, mut initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    let ns = f.slots.len();
    if ns < 2 || (initial_scan.is_none() && !has_copy(f)) {
        return false;
    }
    let mut any = false;
    // a chain resolves one link per round
    for _round in 0..8 {
        let fresh;
        let SlotScan { vs, esc, writes, rd_end, whole, ret_call, dynamic, accesses, .. } = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        if !whole.iter().flatten().any(|&(_, _, s)| !esc[s as usize] || ret_call[s as usize].is_some()) {
            break;
        }
        let sl = |v: VReg| vs[v.0 as usize].0;
        const NONE: u32 = u32::MAX;
        // slots read at runtime offsets too (an array iterator's `data[start]`): only loads /
        // copies out through `slot + i`; their reads are events like the others
        let dynr = if *dynamic { dyn_read_slots(f, vs) } else { vec![None; ns] };
        let mut relevant = vec![false; ns];
        for (b, &candidate) in whole.iter().enumerate() {
            let Some((_, _, a)) = candidate else { continue };
            if (esc[b] && dynr[b].is_none()) || (esc[a as usize] && ret_call[a as usize].is_none()) {
                continue;
            }
            relevant[b] = true;
            relevant[a as usize] = true;
        }
        if !relevant.iter().any(|&x| x) { break; }
        // Constant byte extent of an access; indexed accesses cannot be split safely.
        let extent = |vregs: &[Cls], i: &Inst, write: bool| -> Option<(i64, i64)> {
            let (base, off, n) = match (i, write) {
                (Inst::Load(m, _, base, off), false) | (Inst::Store(m, base, off, _), true) => (*base, *off as i64, mem_size(*m) as i64),
                (Inst::VLoad(v, base, off), false) | (Inst::VStore(base, off, v), true) => (*base, *off as i64, vec_bytes(vregs, *v)),
                (Inst::Copy(d, s, n), _) => (if write { *d } else { *s }, 0, *n as i64),
                _ => return None,
            };
            let start = vs[base.0 as usize].1.checked_add(off)?;
            Some((start, start.checked_add(n)?))
        };
        // reads / writes of each slot in program order: (block, inst, write)
        let mut ev: Vec<Vec<(u32, u32, bool)>> = vec![Vec::new(); ns];
        for (s2, reads) in dynr.iter().enumerate() {
            if !relevant[s2] { continue; }
            if let Some(reads) = reads {
                for &(bi, ii) in reads {
                    ev[s2].push((bi, ii, false));
                }
            }
        }
        for &(bi, ii) in accesses {
            let i = &f.blocks[bi as usize].insts[ii as usize];
            let (r, w) = match i {
                Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::StoreX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskStore(base, ..) => (NONE, sl(*base)),
                Inst::Copy(d, s2, _) => (sl(*s2), sl(*d)),
                Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::LoadX(_, _, base, ..) | Inst::VLoadX(_, base, ..) | Inst::VMaskLoad(_, base, ..) => (sl(*base), NONE),
                _ => continue,
            };
            if r != NONE && relevant[r as usize] {
                ev[r as usize].push((bi, ii, false));
            }
            if w != NONE && relevant[w as usize] {
                ev[w as usize].push((bi, ii, true));
            }
        }
        for (s, call) in ret_call.iter().enumerate() {
            if !relevant[s] { continue; }
            if let Some((bi, ii)) = *call {
                ev[s].push((bi as u32, ii as u32, true));
            }
        }
        // one candidate per source slot per round (a copy of A into B and C both forwarded
        // keeps the analysis of A's writes simple)
        let mut used = vec![false; ns];
        let mut repl = Vec::new();
        let nb = f.blocks.len();
        let mut seen = vec![0u32; nb];
        let mut reads_entry = vec![0u32; nb];
        let mut stamp = 0u32;
        let mut evs: Vec<(u32, u32, u8)> = Vec::new();
        let mut work: Vec<u32> = Vec::new();
        for b in 0..ns {
            // a destination read at runtime offsets qualifies when the copy fills all of it (a
            // read outside the slot is undefined behaviour, so every read sees copied bytes)
            let dyn_ok = |n: u32| dynr[b].is_some() && n >= f.slots[b].size;
            let (cb, ci, a) = match whole[b] {
                Some(w) if !esc[b] || matches!(f.blocks[w.0].insts[w.1], Inst::Copy(_, _, n) if dyn_ok(n)) => w,
                _ => continue,
            };
            if (esc[a as usize] && ret_call[a as usize].is_none()) || used[a as usize] || used[b] {
                continue;
            }
            let Inst::Copy(_, src, n) = f.blocks[cb].insts[ci] else { unreachable!() };
            let src_off = vs[src.0 as usize].1;
            let partial = writes[b] != 1;
            // runtime-offset reads have no constant extent: no partial forwarding with them
            if partial && dynr[b].is_some() {
                continue;
            }
            if !partial && rd_end[b] > n as i64 && !dyn_ok(n) {
                continue;
            }
            // the events that matter, per block in order: A written (1), B read (2), the copy (3)
            evs.clear();
            for &(eb, ei, w) in &ev[a as usize] {
                if w && !(eb as usize == cb && ei as usize == ci) {
                    evs.push((eb, ei, 1));
                }
            }
            let nwrites = evs.len();
            let mut ok = true;
            for &(eb, ei, w) in &ev[b] {
                if partial {
                    if w && eb as usize == cb && ei as usize == ci {
                        continue;
                    }
                    let Some((start, end)) = extent(&f.vregs, &f.blocks[eb as usize].insts[ei as usize], w) else {
                        ok = false;
                        break;
                    };
                    if start >= n as i64 || end <= 0 {
                        continue;
                    }
                    if w || start < 0 || end > n as i64 {
                        ok = false;
                        break;
                    }
                }
                if !w {
                    evs.push((eb, ei, 2));
                }
            }
            if !ok {
                continue;
            }
            // With no writes or no overlapping reads, no path can carry
            // a changed source to a read of the destination.
            if nwrites == 0 || nwrites == evs.len() {
                used[a as usize] = true;
                used[b] = true;
                repl.push((b as u32, a, cb, ci, partial.then_some(n), src_off));
                continue;
            }
            evs.push((cb as u32, ci as u32, 3));
            evs.sort_unstable();
            // Scan each block once, even when A is built field by field.
            // Writes that survive the copy seed the search. An incoming
            // change can reach only reads before the copy in its block.
            stamp += 1;
            work.clear();
            for block in evs.chunk_by(|x, y| x.0 == y.0) {
                let bk = block[0].0;
                let mut dirty = false;
                let mut copied = false;
                for e in block {
                    match e.2 {
                        1 => dirty = true,
                        2 if dirty => { ok = false; break; }
                        2 if !copied => reads_entry[bk as usize] = stamp,
                        3 => { dirty = false; copied = true; }
                        _ => {}
                    }
                }
                if !ok { break; }
                if dirty { work.push(bk); }
            }
            while ok {
                let Some(x) = work.pop() else { break };
                for sx in f.blocks[x as usize].term.succs() {
                    if seen[sx as usize] == stamp {
                        continue;
                    }
                    seen[sx as usize] = stamp;
                    if reads_entry[sx as usize] == stamp {
                        ok = false;
                        break;
                    }
                    if sx as usize != cb { work.push(sx); }
                }
            }
            if ok {
                used[a as usize] = true;
                used[b] = true;
                repl.push((b as u32, a, cb, ci, partial.then_some(n), src_off));
            }
        }
        if repl.is_empty() {
            break;
        }
        let mut to = vec![(NONE, None, 0); ns];
        for &(b, a, _, _, prefix, off) in &repl {
            to[b as usize] = (a, prefix, off);
        }
        let mut dels: Vec<(usize, usize)> = repl.iter().map(|r| (r.2, r.3)).collect();
        dels.sort_unstable_by(|x, y| y.cmp(x));
        for (cb, ci) in dels {
            f.blocks[cb].insts.remove(ci);
            if ci < f.blocks[cb].pos.len() {
                f.blocks[cb].pos.remove(ci);
            }
        }
        for blk in f.blocks.iter_mut() {
            for i in blk.insts.iter_mut() {
                if let Inst::SlotAddr(_, s) = i {
                    if let (a, None, 0) = to[*s as usize] {
                        if a != NONE {
                            *s = a;
                        }
                    }
                }
            }
        }
        for d in &mut f.dbg {
            if let DbgLoc::Slot(slot, off) = &mut d.loc {
                if let Some(&(a, None, src_off)) = to.get(*slot as usize) {
                    if a != NONE {
                        if let Ok(sum) = i32::try_from(i64::from(*off) + src_off) {
                            *slot = a;
                            *off = sum;
                        } else {
                            *slot = NONE;
                        }
                    }
                }
            }
        }
        if repl.iter().any(|r| r.4.is_some() || r.5 != 0) {
            for bi in 0..nb {
                let insts = std::mem::take(&mut f.blocks[bi].insts);
                let pos = std::mem::take(&mut f.blocks[bi].pos);
                for (ii, mut i) in insts.into_iter().enumerate() {
                    // Rebase the root once. All derived addresses, including indexed reads,
                    // then carry the payload offset without changing their own displacement.
                    if let Inst::SlotAddr(d, b) = i {
                        if let (a, None, src_off) = to[b as usize] {
                            if src_off != 0 {
                                let root = f.vreg(Cls::I);
                                f.blocks[bi].insts.push(Inst::SlotAddr(root, a));
                                if let Some(&p) = pos.get(ii) { f.blocks[bi].pos.push(p); }
                                i = Inst::IBinI(IOp::Add, U64, d, root, src_off);
                            }
                        }
                    }
                    let range = extent(&f.vregs, &i, false);
                    let base = match &mut i {
                        Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::Copy(_, base, _) => Some(base),
                        _ => None,
                    };
                    if let Some(base) = base {
                        let (s, off) = vs[base.0 as usize];
                        if s != NONE {
                            if let (a, Some(n), src_off) = to[s as usize] {
                                if range.is_some_and(|(start, end)| start >= 0 && end <= n as i64) {
                                    let t = f.vreg(Cls::I);
                                    f.blocks[bi].insts.push(Inst::SlotAddr(t, a));
                                    if let Some(&p) = pos.get(ii) { f.blocks[bi].pos.push(p); }
                                    *base = t;
                                    let off = src_off.wrapping_add(off);
                                    if off != 0 {
                                        let t2 = f.vreg(Cls::I);
                                        f.blocks[bi].insts.push(Inst::IBinI(IOp::Add, U64, t2, t, off));
                                        if let Some(&p) = pos.get(ii) { f.blocks[bi].pos.push(p); }
                                        *base = t2;
                                    }
                                }
                            }
                        }
                    }
                    f.blocks[bi].insts.push(i);
                    if let Some(&p) = pos.get(ii) { f.blocks[bi].pos.push(p); }
                }
            }
        }
        any = true;
    }
    any
}

/// Copies of a value the same block just stored into a temporary: `Copy(d, t, n)` out of a
/// non-escaping slot whose copied bytes the stores in front of it (same block) cover exactly
/// becomes those stores' values stored at `d` (a value built in a temporary and moved into
/// place: `[SimplexVertex::default(); 4]`, `vs[i] = Vertex { .. }`, a struct literal assigned
/// to a field). The bytes are no longer read back through memory -- each 16-byte piece of the
/// copy, read behind the narrower stores that just wrote it, failed store forwarding -- and the
/// temporary's stores are left for dead_slot_stores. At most 16 stores per copy; a store
/// reaching outside the copied bytes, an indexed or unknown write of the temporary, a value
/// redefined before the copy, or a byte not stored in the block keeps the copy.
pub fn stores_for_copies(f: &mut Func) -> bool {
    stores_for_copies_limited(f, 4096, 16, false, None)
}

fn stores_for_copies_limited(f: &mut Func, max_bytes: u32, max_stores: usize, sole_read: bool, scan: Option<&SlotScan>) -> bool {
    if f.slots.is_empty() || !has_copy(f) {
        return false;
    }
    let owned;
    let SlotScan { vs, esc, reads, .. } = match scan {
        Some(scan) => scan,
        None => { owned = slot_scan(f); &owned }
    };
    const NONE: u32 = u32::MAX;
    let sl = |v: VReg| vs[v.0 as usize].0;
    let mut any = false;
    for bi in 0..f.blocks.len() {
        let mut ii = 0;
        while ii < f.blocks[bi].insts.len() {
            let Inst::Copy(d, t, n) = f.blocks[bi].insts[ii] else { ii += 1; continue };
            let ts = sl(t);
            // For size, the original stores must die with the copy.
            if ts == NONE || esc[ts as usize] || sl(d) == ts || n == 0 || n > max_bytes
                || sole_read && reads[ts as usize] != 1 {
                ii += 1;
                continue;
            }
            let (lo, hi) = (vs[t.0 as usize].1, vs[t.0 as usize].1 + n as i64);
            // backwards from the copy: the latest store of every copied byte
            let mut covered = vec![false; n as usize];
            let mut left = n as usize;
            let mut taken: Vec<(i64, Inst)> = Vec::new();
            let mut defs: Vec<VReg> = Vec::new();
            let mut ok = false;
            for j in (0..ii).rev() {
                let i = &f.blocks[bi].insts[j];
                let st = match *i {
                    Inst::Store(m, base, off, v) if sl(base) == ts => Some((vs[base.0 as usize].1 + off as i64, mem_size(m) as i64, v)),
                    Inst::VStore(base, off, v) if sl(base) == ts => Some((vs[base.0 as usize].1 + off as i64, vec_bytes(&f.vregs, v), v)),
                    Inst::StoreX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskStore(base, ..) if sl(base) == ts => break,
                    Inst::Copy(d2, _, _) if sl(d2) == ts => break,
                    _ => None,
                };
                if let Some((a, sz, v)) = st {
                    let b = a + sz;
                    if b <= lo || a >= hi {
                        // outside the copied bytes
                    } else if a < lo || b > hi {
                        break;
                    } else {
                        let r = (a - lo) as usize..(b - lo) as usize;
                        let fresh = covered[r.clone()].iter().filter(|c| !**c).count();
                        if fresh == r.len() {
                            if defs.contains(&v) || taken.len() == max_stores {
                                break;
                            }
                            let rel = (a - lo) as i32;
                            let ni = match *i {
                                Inst::Store(m, ..) => Inst::Store(m, d, rel, v),
                                _ => Inst::VStore(d, rel, v),
                            };
                            taken.push((a, ni));
                            covered[r].iter_mut().for_each(|c| *c = true);
                            left -= fresh;
                            if left == 0 {
                                ok = true;
                                break;
                            }
                        } else if fresh != 0 {
                            // partly overwritten by a later store
                            break;
                        }
                    }
                }
                for_defs(i, |x| defs.push(x));
            }
            if !ok {
                ii += 1;
                continue;
            }
            taken.sort_by_key(|x| x.0);
            let k = taken.len();
            let pos = f.blocks[bi].pos.get(ii).copied();
            let blk = &mut f.blocks[bi];
            blk.insts.splice(ii..ii + 1, taken.into_iter().map(|x| x.1));
            if let Some(p) = pos {
                blk.pos.splice(ii..ii + 1, std::iter::repeat(p).take(k));
            }
            ii += k;
            any = true;
        }
    }
    any
}

/// Wide integer accesses of a stack slot that other accesses of the slot cut: a pair of
/// `u32` fields stored one by one and moved as one `u64` (or `u16` halves of a `u32`) makes
/// the slot's overlapping cells unpromotable (sroa: one cell per offset and size) and, left in
/// memory, the wide load fails store forwarding behind the narrow stores. A load of `S` bytes
/// becomes two loads of `S/2` joined with a shift and an or, a store becomes two stores of the
/// value and of the value shifted down, when an access of the same non-escaping slot lies
/// inside one half. Repeats on the halves. Returns whether anything was split.
pub fn split_wide_slot_accesses(f: &mut Func) -> bool {
    split_wide_slot_accesses_with_scan(f, None)
}

pub fn split_wide_slot_accesses_with_scan(f: &mut Func, mut initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    const NONE: u32 = u32::MAX;
    let mut any = false;
    for _round in 0..3 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        let ns = f.slots.len();
        // per slot: the (offset, size) of every direct access; slots touched any other way
        // (vector or indexed accesses) are left alone
        let mut acc: Vec<Vec<(i64, i64)>> = vec![Vec::new(); ns];
        let mut odd = sc.esc.clone();
        let at = |v: VReg| sc.vs[v.0 as usize];
        let mut mixed = false;
        for &(bi, ii) in &sc.accesses {
            let i = &f.blocks[bi as usize].insts[ii as usize];
            match i {
                Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => {
                    let (sl, o) = at(*base);
                    if !odd[sl as usize] {
                        let list = &mut acc[sl as usize];
                        let width = mem_size(*m) as i64;
                        mixed |= list.first().is_some_and(|&(_, w)| w != width);
                        list.push((o + *off as i64, width));
                    }
                }
                Inst::VLoad(_, base, _) | Inst::VStore(base, ..) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) => {
                    odd[at(*base).0 as usize] = true;
                }
                _ => {}
            }
        }
        if !mixed { break; }
        // is a wide access (offset, size) of this slot cut by another access inside one half?
        let cut = |sl: usize, o: i64, n: i64| -> bool {
            let h = n / 2;
            acc[sl].iter().any(|&(ao, an)| an < n && ao >= o && ao + an <= o + n && (ao + an <= o + h || ao >= o + h))
        };
        let mut changed = false;
        for ops in sc.accesses.chunk_by(|x, y| x.0 == y.0) {
            let bi = ops[0].0 as usize;
            let wide = |i: &Inst| -> bool {
                let (m, base, off) = match i {
                    Inst::Load(m @ Mem::Int(4 | 8, false), _, base, off) | Inst::Store(m @ Mem::Int(4 | 8, _), base, off, _) => (*m, *base, *off),
                    _ => return false,
                };
                let (sl, o) = at(base);
                sl != NONE && !odd[sl as usize] && cut(sl as usize, o + off as i64, mem_size(m) as i64)
            };
            if !ops.iter().any(|&(_, k)| wide(&f.blocks[bi].insts[k as usize])) {
                continue;
            }
            let old = std::mem::take(&mut f.blocks[bi].insts);
            let oldp = std::mem::take(&mut f.blocks[bi].pos);
            let keep_pos = oldp.len() == old.len();
            let mut ins = Vec::with_capacity(old.len() + 8);
            let mut pos = Vec::with_capacity(old.len() + 8);
            for (k, i) in old.into_iter().enumerate() {
                let p = if keep_pos { oldp[k] } else { 0 };
                if !wide(&i) {
                    ins.push(i);
                    pos.push(p);
                    continue;
                }
                match i {
                    Inst::Load(Mem::Int(n, _), d, base, off) => {
                        let h = n / 2;
                        let (lo, hi, up) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                        ins.push(Inst::Load(Mem::Int(h, false), lo, base, off));
                        ins.push(Inst::Load(Mem::Int(h, false), hi, base, off + h as i32));
                        ins.push(Inst::IBinI(IOp::Shl, U64, up, hi, h as i64 * 8));
                        ins.push(Inst::IBin(IOp::Or, U64, d, lo, up));
                        pos.extend([p; 4]);
                    }
                    Inst::Store(Mem::Int(n, _), base, off, v) => {
                        let h = n / 2;
                        let up = f.vreg(Cls::I);
                        ins.push(Inst::Store(Mem::Int(h, false), base, off, v));
                        ins.push(Inst::IBinI(IOp::Shr, U64, up, v, h as i64 * 8));
                        ins.push(Inst::Store(Mem::Int(h, false), base, off + h as i32, up));
                        pos.extend([p; 3]);
                    }
                    _ => unreachable!(),
                }
            }
            f.blocks[bi].insts = ins;
            f.blocks[bi].pos = if keep_pos { pos } else { Vec::new() };
            changed = true;
        }
        if !changed {
            break;
        }
        any = true;
    }
    any
}

/// Replace a private, read-only stack copy of immutable data with the data's address.
/// Follow arbitrary indexed address arithmetic, not just constant field offsets. Only a
/// single whole-slot initializer is allowed; it must dominate every memory read. All other
/// uses (including calls, pointer comparisons, volatile/atomic accesses and stores through
/// derived pointers) reject the slot. Thus neither its identity nor its contents can escape.
/// The source extent is vouched for by the embedder, so aliasing calls/writes cannot change
/// it, even when the object's bytes cannot be scalar-folded (pointers, unions or padding).
pub fn forward_const_slots(f: &mut Func, ro: Option<RoReader>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    let Some(ro) = ro else { return false };
    if f.slots.is_empty() || !has_copy(f)
        || !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Addr(..)))) {
        return false;
    }
    const NONE: u32 = u32::MAX;
    let nv = f.vregs.len();
    let ns = f.slots.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params { ndef[p.0 as usize] += 1; }
    // A copy must read an Addr through a chain of moves and literal
    // offsets. Resolve that small graph before tracking stack addresses
    // and their variable offsets, which most bodies do not need here.
    let mut sym = vec![None; nv];
    let mut slots = Vec::new();
    let mut derived = Vec::new();
    let mut copies = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_defs(i, |v| ndef[v.0 as usize] += 1);
            match *i {
                Inst::Addr(d, s) => sym[d.0 as usize] = Some(s),
                Inst::SlotAddr(d, s) => slots.push((d, s)),
                Inst::Mov(..) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..)
                | Inst::IBin(IOp::Add | IOp::Sub, IntTy { bits: 64, .. }, ..) => derived.push(i),
                Inst::Copy(d, src, n) => copies.push((bi, ii, d, src, n)),
                _ => {}
            }
        }
    }
    if slots.is_empty() { return false; }
    for (s, &n) in sym.iter_mut().zip(&ndef) {
        if n != 1 { *s = None; }
    }
    loop {
        let mut grew = false;
        for &i in &derived {
            let (d, a, k) = match *i {
                Inst::Mov(d, a) => (d, a, 0),
                Inst::IBinI(_, _, d, a, k) => (d, a, k),
                _ => continue,
            };
            let di = d.0 as usize;
            if ndef[di] == 1 && sym[di].is_none() {
                if let Some(s) = sym[a.0 as usize] {
                    sym[di] = Some(s.plus(k));
                    grew = true;
                }
            }
        }
        if !grew { break; }
    }
    if !copies.iter().any(|&(_, _, _, src, _)| sym[src.0 as usize].is_some()) { return false; }
    // Slot roots include pointers with runtime offsets. Exact offsets are
    // needed only for the initializer. Reassigned pointers may escape.
    let mut root = vec![NONE; nv];
    let mut offset = vec![None; nv];
    let mut bad = vec![false; ns];
    for (d, s) in slots {
        let di = d.0 as usize;
        if ndef[di] == 1 {
            root[di] = s;
            offset[di] = Some(0i64);
        } else {
            bad[s as usize] = true;
        }
    }
    loop {
        let mut grew = false;
        for &i in &derived {
            let (d, a, off) = match *i {
                Inst::Mov(d, a) => (d, a, Some(0)),
                Inst::IBinI(_, _, d, a, k) => (d, a, Some(k)),
                Inst::IBin(_, _, d, a, b) if root[b.0 as usize] == NONE => (d, a, None),
                Inst::IBin(IOp::Add, _, d, a, b) if root[a.0 as usize] == NONE => (d, b, None),
                _ => continue,
            };
            let (di, ai) = (d.0 as usize, a.0 as usize);
            if ndef[di] == 1 && root[di] == NONE && root[ai] != NONE {
                root[di] = root[ai];
                offset[di] = offset[ai].zip(off).and_then(|(a, b)| a.checked_add(b));
                grew = true;
            }
        }
        if !grew { break; }
    }
    let mut init = vec![None; ns];
    for (bi, ii, d, src, n) in copies {
        let s = root[d.0 as usize];
        if s == NONE { continue; }
        let si = s as usize;
        if init[si].is_some() { bad[si] = true; }
        if offset[d.0 as usize] == Some(0) && n == f.slots[si].size {
            if let Some(src) = sym[src.0 as usize] {
                if matches!(ro.read(src, 0), RoRead::Range(len) if len >= n as u64) {
                    init[si] = Some((bi, ii, src));
                }
            }
        }
    }
    if init.iter().enumerate().all(|(s, x)| x.is_none() || bad[s]) {
        return false;
    }
    let (pre, post, _) = dom_numbers(&idoms(f));
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_uses(i, |v| {
                let s = root[v.0 as usize];
                if s == NONE {
                    return;
                }
                let si = s as usize;
                let Some((cb, ci, _)) = init[si] else {
                    return;
                };
                let read = match *i {
                    Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::VGather(_, base, _) | Inst::VTbl(_, base, _, _) | Inst::VMaskLoad(_, base, ..) => v == base,
                    Inst::LoadX(_, _, base, idx, ..) => v == base && v != idx,
                    Inst::Copy(d, src, _) => v == src && v != d,
                    _ => false,
                };
                if read {
                    if pre[bi] == u32::MAX || pre[cb] == u32::MAX || pre[cb] > pre[bi] || post[bi] > post[cb] || (bi == cb && ii <= ci) {
                        bad[si] = true;
                    }
                    return;
                }
                let derived = match *i {
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, a, _) => v == a && root[d.0 as usize] == s && ndef[d.0 as usize] == 1,
                    Inst::IBin(op @ (IOp::Add | IOp::Sub), IntTy { bits: 64, .. }, d, a, b) => {
                        root[d.0 as usize] == s && ndef[d.0 as usize] == 1 && ((v == a && root[b.0 as usize] == NONE) || (op == IOp::Add && v == b && root[a.0 as usize] == NONE))
                    }
                    _ => false,
                };
                if !derived && !(bi == cb && ii == ci && matches!(i, Inst::Copy(d, _, _) if *d == v)) {
                    bad[si] = true;
                }
            });
        }
        term_uses(&b.term, &mut tu);
        for v in &tu {
            if root[v.0 as usize] != NONE {
                bad[root[v.0 as usize] as usize] = true;
            }
        }
    }
    let mut changed = false;
    for (bi, b) in f.blocks.iter_mut().enumerate() {
        let has_pos = b.pos.len() == b.insts.len();
        let mut removed = Vec::new();
        for (ii, i) in b.insts.iter_mut().enumerate() {
            if let Inst::SlotAddr(d, s) = *i {
                if let Some((_, _, src)) = init[s as usize].filter(|_| !bad[s as usize]) {
                    *i = Inst::Addr(d, src);
                    changed = true;
                }
            } else if let Inst::Copy(d, _, _) = *i {
                let s = root[d.0 as usize];
                if s != NONE && !bad[s as usize] && init[s as usize].is_some_and(|(cb, ci, _)| cb == bi && ci == ii) {
                    removed.push(ii);
                }
            }
        }
        for ii in removed.into_iter().rev() {
            b.insts.remove(ii);
            if has_pos {
                b.pos.remove(ii);
            }
        }
    }
    changed
}

/// Store-to-load forwarding through stack slots, within a block: a load from a slot that a
/// store earlier in the block wrote (same bytes) takes the stored value; one that a copy
/// into the slot covers reads the copy's source instead, and the search goes on from there
/// (rustc / LLVM GVN forward through memcpy). An `Option<u16>` built in one slot, copied
/// into the match result's slot and read back field by field becomes the u16 load from the
/// font data and the tag constant (store-forwarding stalls of byte copies followed by a
/// halfword load were most of shape's GPOS lookup). Then slots nothing reads any more lose
/// their writes. Returns whether anything changed.
pub fn forward_slot_loads(f: &mut Func) -> bool {
    forward_slot_loads_with_scan(f, None)
}

pub fn forward_slot_loads_with_scan(f: &mut Func, initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    const NONE: u32 = u32::MAX;
    const WALK: usize = 96;
    if f.slots.is_empty() || initial_scan.is_none() && !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::VLoad(..)))) {
        return false;
    }
    let fresh;
    let sc = match initial_scan {
        Some(sc) => sc,
        None => { fresh = slot_scan(f); &fresh }
    };
    if sc.accesses.is_empty() {
        return false;
    }
    let vs = &sc.vs;
    let esc = &sc.esc;
    // where an access goes: a slot and its byte offset, or another pointer
    #[derive(Clone, Copy)]
    struct At {
        ptr: VReg,
        off: i64,
        slot: u32,
        soff: i64,
    }
    let at = |p: VReg, off: i64| -> At {
        let (s, o) = vs[p.0 as usize];
        At {
            ptr: p,
            off,
            slot: s,
            soff: if s != NONE { o + off } else { 0 },
        }
    };
    // may instruction `i` write bytes [a.soff, +k) of `a` (or alias it at all, off a slot)?
    let may_write = |vregs: &[Cls], i: &Inst, a: &At, k: i64| -> bool {
        let tgt = |b: VReg, off: i64, n: i64| -> bool {
            let (s, o) = vs[b.0 as usize];
            if s != NONE && s == a.slot {
                // the same slot at known offsets: the bytes decide, escaped or not (an array
                // also read at a runtime index: its element stores, then the reads of
                // elements 0 and 1, each behind the stores of the others)
                return o + off < a.soff + k && a.soff < o + off + n;
            }
            if a.slot != NONE && !esc[a.slot as usize] {
                // a non-escaping slot: only its own address writes it
                return s == a.slot && o + off < a.soff + k && a.soff < o + off + n;
            }
            if s != NONE && !esc[s as usize] {
                // a write to a non-escaping slot never touches other memory
                return a.slot == s && o + off < a.soff + k && a.soff < o + off + n;
            }
            true
        };
        match i {
            Inst::Store(m, b, off, _) => tgt(*b, *off as i64, mem_size(*m) as i64),
            Inst::VStore(b, off, v) | Inst::VMaskStore(b, off, v, ..) => tgt(*b, *off as i64, vec_bytes(vregs, *v)),
            Inst::Copy(d, _, n) => tgt(*d, 0, *n as i64),
            // (a runtime index may reach below its base too)
            Inst::StoreX(_, b, ..) => tgt(*b, i64::MIN / 4, i64::MAX / 2) || vs[b.0 as usize].0 == NONE,
            _ if is_mem_effect(i) => !(a.slot != NONE && !esc[a.slot as usize]),
            _ => false,
        }
    };
    let mut changed = false;
    let mut ins: Vec<(usize, Inst, Inst)> = Vec::new();
    let mut last_write = vec![(usize::MAX, 0); f.slots.len()];
    let mut reads = None;
    let mut rescan = false;
    for ops in sc.accesses.chunk_by(|x, y| x.0 == y.0) {
        let bi = ops[0].0 as usize;
        for &(_, li) in ops {
            let li = li as usize;
            let (m, d, base, off) = match f.blocks[bi].insts[li] {
                Inst::Load(m, d, base, off) => (m, d, base, off),
                Inst::VLoad(d, base, off) => (SROA_V128, d, base, off),
                Inst::Store(_, p, ..) | Inst::VStore(p, ..) | Inst::Copy(p, ..) => {
                    let s = vs[p.0 as usize].0;
                    if s != NONE { last_write[s as usize] = (bi, li); }
                    continue;
                }
                _ => continue,
            };
            // Only a store or copy to this slot can satisfy a load. Keep
            // the full alias check between a possible source and the load.
            let (block, write) = last_write[vs[base.0 as usize].0 as usize];
            if block != bi || li - write > WALK {
                continue;
            }
            let k = if m == SROA_V128 { vec_bytes(&f.vregs, d) } else { mem_size(m) as i64 };
            let mut cur = at(base, off as i64);
            let mut moved = false;
            let mut value: Option<VReg> = None;
            let lo = li.saturating_sub(WALK);
            let mut j = li;
            while j > lo {
                j -= 1;
                let i = &f.blocks[bi].insts[j];
                // the write that made these bytes
                let src = match i {
                    // (a vector store of the load's class: the same bytes)
                    Inst::VStore(b2, off2, v) if m == SROA_V128 && f.vregs[v.0 as usize] == f.vregs[d.0 as usize] && vs[b2.0 as usize].0 == cur.slot && vs[b2.0 as usize].1 + *off2 as i64 == cur.soff => {
                        Some(Err(*v))
                    }
                    Inst::Store(m2, b2, off2, v)
                        if m != SROA_V128 && vs[b2.0 as usize].0 == cur.slot && vs[b2.0 as usize].1 + *off2 as i64 == cur.soff && mem_size(*m2) as i64 == k =>
                    {
                        let same = match (m, *m2) {
                            (Mem::Int(..), Mem::Int(..)) | (Mem::F32, Mem::F32) | (Mem::F64, Mem::F64) => true,
                            _ => false,
                        };
                        if same {
                            Some(Err(*v))
                        } else {
                            None
                        }
                    }
                    Inst::Copy(d2, s2, n2) if vs[d2.0 as usize].0 == cur.slot => {
                        let od = vs[d2.0 as usize].1;
                        if od <= cur.soff && cur.soff + k <= od + *n2 as i64 {
                            Some(Ok(at(*s2, cur.soff - od)))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                match src {
                    Some(Err(v)) => {
                        // the stored value, unless redefined before the load
                        let mut later = false;
                        for x in &f.blocks[bi].insts[j + 1..li] {
                            for_defs(x, |y| later |= y == v);
                        }
                        if !later {
                            value = Some(v);
                        }
                        break;
                    }
                    Some(Ok(nat)) => {
                        // the copy's source, unless it changes (memory or pointer) before the load
                        let mut bad = false;
                        for x in &f.blocks[bi].insts[j + 1..li] {
                            if nat.slot == NONE {
                                for_defs(x, |y| bad |= y == nat.ptr);
                            }
                            bad |= may_write(&f.vregs, x, &nat, k);
                        }
                        if bad {
                            break;
                        }
                        cur = nat;
                        moved = true;
                        // Plain memory can be the final source of a copy,
                        // but no earlier slot write can satisfy it.
                        if cur.slot == NONE { break; }
                    }
                    None => {
                        if may_write(&f.vregs, i, &cur, k) {
                            break;
                        }
                    }
                }
            }
            if value.is_none() && !moved { continue; }
            // Replacing a load preserves its definition. A forwarded
            // slot address, however, may add derived roots and escapes.
            // Otherwise only this read changes, and a fresh SlotAddr
            // below has no uses beyond its immediately following load.
            rescan |= value.is_some_and(|v| vs[v.0 as usize].0 != NONE);
            if !rescan {
                let counts = reads.get_or_insert_with(|| sc.reads.clone());
                counts[vs[base.0 as usize].0 as usize] -= 1;
                if value.is_none() && cur.slot != NONE { counts[cur.slot as usize] += 1; }
            }
            changed = true;
            if let Some(v) = value {
                let ni = match m {
                    Mem::Int(n, signed) if m != SROA_V128 && n < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed }), d, v),
                    _ => Inst::Mov(d, v),
                };
                f.blocks[bi].insts[li] = ni;
            } else {
                if cur.slot != NONE {
                    // the slot's address afresh, right before the load
                    let a = f.vreg(Cls::I);
                    ins.push((
                        li,
                        Inst::SlotAddr(a, cur.slot),
                        if m == SROA_V128 {
                            Inst::VLoad(d, a, cur.soff as i32)
                        } else {
                            Inst::Load(m, d, a, cur.soff as i32)
                        },
                    ));
                } else {
                    f.blocks[bi].insts[li] = if m == SROA_V128 {
                        Inst::VLoad(d, cur.ptr, cur.off as i32)
                    } else {
                        Inst::Load(m, d, cur.ptr, cur.off as i32)
                    };
                }
            }
        }
        if !ins.is_empty() {
            let blk = &mut f.blocks[bi];
            let has_pos = blk.pos.len() == blk.insts.len();
            for (li, sa, ld) in ins.drain(..).rev() {
                blk.insts[li] = ld;
                blk.insts.insert(li, sa);
                if has_pos {
                    let p = blk.pos[li];
                    blk.pos.insert(li, p);
                }
            }
        }
    }
    if !changed {
        return false;
    }
    // Writes to slots nothing reads. Inserts can shift access indices
    // within a block, but cannot create writes or change their blocks.
    // A caller-supplied scan may omit calls in terminal blocks.
    rescan |= initial_scan.is_some() && f.blocks.iter().any(|b|
        matches!(b.term, Term::Unreachable) && b.insts.iter().any(|i| matches!(i, Inst::Call(..))));
    let fresh;
    let (sc, reads) = if rescan {
        fresh = slot_scan(f);
        (&fresh, &fresh.reads)
    } else {
        (sc, reads.as_ref().unwrap())
    };
    if !reads.iter().enumerate().any(|(s, &n)| n == 0 && !sc.esc[s] && sc.writes[s] > 0) { return true; }
    let shifted = f.vregs.len() != sc.vs.len();
    let dead = |v: VReg| {
        let s = sc.vs[v.0 as usize].0;
        s != NONE && !sc.esc[s as usize] && reads[s as usize] == 0
    };
    for ops in sc.accesses.chunk_by(|x, y| x.0 == y.0) {
        let b = &mut f.blocks[ops[0].0 as usize];
        let has_pos = b.pos.len() == b.insts.len();
        let dead_store = |i: &Inst| match i {
            Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::Copy(base, ..) => dead(*base),
            _ => false,
        };
        let drop_stores = if shifted { b.insts.iter().any(dead_store) } else { ops.iter().any(|&(_, k)| dead_store(&b.insts[k as usize])) };
        if !drop_stores { continue; }
        let (mut src, mut dst) = (0, 0);
        let pos = &mut b.pos;
        b.insts.retain(|i| {
            let keep = !dead_store(i);
            if keep && has_pos {
                pos[dst] = pos[src];
                dst += 1;
            }
            src += 1;
            keep
        });
        if has_pos { pos.truncate(dst); }
    }
    true
}

/// Vregs defined once, as a parameter or by moves and constant offsets of one (pointers into
/// memory that existed before this frame did).
/// The vregs holding addresses into slot `s` (its SlotAddr and moves / adds of it, constant or
/// variable offsets), when every use of them is the address of a load, store or copy or makes
/// another such address: None when the address leaks (stored, passed, returned, compared, ...).
fn slot_derived(f: &Func, s: u32) -> Option<Vec<bool>> {
    let nv = f.vregs.len();
    let mut der = vec![false; nv];
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::SlotAddr(d, s2) = i {
                if *s2 == s {
                    der[d.0 as usize] = true;
                }
            }
        }
    }
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, a, b2) = match *i {
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) => (d, a, None),
                    Inst::IBin(IOp::Add, _, d, a, b2) => (d, a, Some(b2)),
                    _ => continue,
                };
                let from = der[a.0 as usize] || b2.map_or(false, |x| der[x.0 as usize]);
                if from && !der[d.0 as usize] {
                    der[d.0 as usize] = true;
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            let ok = match *i {
                Inst::Mov(..) | Inst::IBinI(IOp::Add | IOp::Sub, ..) => true,
                Inst::IBin(IOp::Add, _, _, a, b2) => !(der[a.0 as usize] && der[b2.0 as usize]),
                Inst::Load(..) | Inst::VLoad(..) => true,
                Inst::LoadX(_, _, _, x, _, _) | Inst::VLoadX(_, _, x, _, _) => !der[x.0 as usize],
                Inst::Store(_, _, _, v) | Inst::VStore(_, _, v) => !der[v.0 as usize],
                Inst::StoreX(_, _, x, _, _, v) | Inst::VStoreX(_, x, _, _, v) => !der[x.0 as usize] && !der[v.0 as usize],
                Inst::Copy(..) | Inst::SlotAddr(..) => true,
                _ => {
                    let mut bad = false;
                    for_uses(i, |u| bad |= der[u.0 as usize]);
                    !bad
                }
            };
            if !ok {
                return None;
            }
        }
        tu.clear();
        relax_backend::regalloc::term_uses(&b.term, &mut tu);
        if tu.iter().any(|v| der[v.0 as usize]) {
            return None;
        }
    }
    Some(der)
}

fn param_based_vregs(f: &Func) -> Vec<bool> {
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
    let mut pb = vec![false; nv];
    for p in &f.params {
        if ndef[p.0 as usize] == 1 && f.vregs[p.0 as usize] == Cls::I {
            pb[p.0 as usize] = true;
        }
    }
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, a) = match *i {
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) => (d, a),
                    _ => continue,
                };
                if pb[a.0 as usize] && !pb[d.0 as usize] && ndef[d.0 as usize] == 1 {
                    pb[d.0 as usize] = true;
                    grew = true;
                }
            }
        }
        if !grew {
            return pb;
        }
    }
}

/// Destination forwarding of slot copies: a slot B whose only read is one whole copy into
/// another slot C (at some offset), with every write of B in the copy's block before it and
/// nothing touching those bytes of C in between, is built in C directly: B's address becomes
/// C's (plus the offset) and the copy goes (LLVM memcpyopt's destination side: a value built
/// in a temporary then moved into the variable or the enclosing aggregate -- `Some(x)` /
/// `Ok((a, b))` assembled then copied into the match result). Returns whether any went.
pub fn forward_slot_dests(f: &mut Func) -> bool {
    forward_slot_dests_with_scan(f, None)
}

pub fn forward_slot_dests_with_scan(f: &mut Func, mut initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    if f.slots.len() < 2 || (initial_scan.is_none() && !has_copy(f)) { return false; }
    const NONE: u32 = u32::MAX;
    let mut any = false;
    for _round in 0..8 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        let vs = &sc.vs;
        let ns = f.slots.len();
        let sl = |v: VReg| vs[v.0 as usize].0;
        if !sc.copies.iter().any(|&(bi, ii)| {
            let Inst::Copy(d, src, n) = f.blocks[bi].insts[ii] else { unreachable!() };
            let (bs, cs) = (sl(src), sl(d));
            cs != NONE && bs != cs && !sc.esc[bs as usize] && sc.reads[bs as usize] == 1
                && vs[src.0 as usize].1 == 0 && n == f.slots[bs as usize].size
        }) { break; }
        // per slot: the block and index range of its accesses (first, last), or many blocks
        let mut span: Vec<Option<(usize, usize, usize)>> = vec![None; ns];
        let mut multi_blk = vec![false; ns];
        let mut the_copy: Vec<Option<(usize, usize, u32, i64, u32)>> = vec![None; ns];
        for &(bi, ii) in &sc.accesses {
            let (bi, ii) = (bi as usize, ii as usize);
            let i = &f.blocks[bi].insts[ii];
            let mut touch = |v: VReg, ii: usize| {
                let s = sl(v);
                if s == NONE {
                    return;
                }
                match &mut span[s as usize] {
                    None => span[s as usize] = Some((bi, ii, ii)),
                    Some(x) => {
                        if x.0 != bi {
                            multi_blk[s as usize] = true;
                        } else {
                            x.2 = ii;
                        }
                    }
                }
            };
            match i {
                Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::LoadX(_, _, base, ..) | Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::StoreX(_, base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) => touch(*base, ii),
                Inst::Copy(d, s2, n) => {
                    touch(*d, ii);
                    touch(*s2, ii);
                    let (bs, cs) = (sl(*s2), sl(*d));
                    if bs != NONE && cs != NONE && bs != cs && vs[s2.0 as usize].1 == 0 && *n == f.slots[bs as usize].size {
                        the_copy[bs as usize] = Some((bi, ii, cs, vs[d.0 as usize].1, *n));
                    }
                }
                _ => {}
            }
        }
        let mut used = vec![false; ns];
        let mut param_based: Option<Vec<bool>> = None;
        // (B, C, offset, block, copy index)
        let mut repl: Vec<(u32, u32, i64, usize, usize)> = Vec::new();
        for b in 0..ns {
            let Some((cb, ci, c, o, n)) = the_copy[b] else { continue };
            if sc.esc[b] || multi_blk[b] || sc.reads[b] != 1 || used[b] || used[c as usize] {
                continue;
            }
            let Some((sb, first, last)) = span[b] else { continue };
            if sb != cb || last != ci || o < 0 || o + n as i64 > f.slots[c as usize].size as i64 {
                continue;
            }
            // C's address escapes (a by-value argument's copy handed to the calls of an inlined
            // loop, a closure's environment): then B's writes may land in C early only when nothing
            // from B's first access to the copy can see C through another pointer -- no call, copy
            // or atomic, and every other memory access through a slot or a pointer based on a
            // parameter (made before this frame's slots existed: it never points into them)
            if sc.esc[c as usize] && relax_backend::stats::opt_env_off("-fwdesc") {
                continue;
            }
            // C "escapes" only through address arithmetic slot_scan does not follow (a variable
            // index: `simd_body.v.x.get(lane)` in a loop) and never leaks to memory, a call or a
            // return: no other pointer can see it, only the derived addresses (checked below)
            let derived = if sc.esc[c as usize] { slot_derived(f, c) } else { None };
            if sc.esc[c as usize] && derived.is_none() {
                let pb = param_based.get_or_insert_with(|| param_based_vregs(f));
                let unseen = f.blocks[cb].insts[first..ci].iter().all(|i| match i {
                    Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) => sl(*base) != NONE || pb[base.0 as usize],
                    i => !relax_backend::passes::is_mem_effect(i),
                });
                if !unseen {
                    continue;
                }
            }
            // nothing touches C's bytes [o, o+n) from B's first access up to the copy
            let mut clash = false;
            for i in &f.blocks[cb].insts[first..ci] {
                let hit = |v: VReg, off: i64, k: i64| -> bool {
                    let (s, so) = vs[v.0 as usize];
                    s == c && so + off < o + n as i64 && o < so + off + k
                };
                // an access through a derived address of unknown offset may touch any byte of C
                let unknown = |v: VReg| derived.as_ref().map_or(false, |dv| dv[v.0 as usize] && vs[v.0 as usize].0 != c);
                clash |= match i {
                    Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) | Inst::VLoadX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) if unknown(*base) => true,
                    Inst::Copy(d, s2, _) if unknown(*d) || unknown(*s2) => true,
                    Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => hit(*base, *off as i64, mem_size(*m) as i64),
                    Inst::VLoad(v, base, off) | Inst::VStore(base, off, v) | Inst::VMaskLoad(v, base, off, ..) | Inst::VMaskStore(base, off, v, ..) => hit(*base, *off as i64, vec_bytes(&f.vregs, *v)),
                    Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) => sl(*base) == c,
                    Inst::Copy(d, s2, k) => hit(*d, 0, *k as i64) || hit(*s2, 0, *k as i64),
                    _ => false,
                };
            }
            if clash {
                continue;
            }
            used[b] = true;
            used[c as usize] = true;
            repl.push((b as u32, c, o, cb, ci));
        }
        if repl.is_empty() {
            break;
        }
        let mut to: Vec<Option<(u32, i64)>> = vec![None; ns];
        for &(b, c, o, ..) in &repl {
            to[b as usize] = Some((c, o));
        }
        let mut dels: Vec<(usize, usize)> = repl.iter().map(|r| (r.3, r.4)).collect();
        dels.sort_unstable_by(|x, y| y.cmp(x));
        for (cb, ci) in dels {
            f.blocks[cb].insts.remove(ci);
            if ci < f.blocks[cb].pos.len() {
                f.blocks[cb].pos.remove(ci);
            }
        }
        for bi in 0..f.blocks.len() {
            let mut k = 0;
            while k < f.blocks[bi].insts.len() {
                if let Inst::SlotAddr(d, s) = f.blocks[bi].insts[k] {
                    if let Some((c, o)) = to[s as usize] {
                        if o == 0 {
                            f.blocks[bi].insts[k] = Inst::SlotAddr(d, c);
                        } else {
                            let t = f.vreg(Cls::I);
                            f.blocks[bi].insts[k] = Inst::SlotAddr(t, c);
                            f.blocks[bi].insts.insert(k + 1, Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, d, t, o));
                            if f.blocks[bi].pos.len() + 1 == f.blocks[bi].insts.len() {
                                let p = f.blocks[bi].pos[k];
                                f.blocks[bi].pos.insert(k + 1, p);
                            }
                            k += 1;
                        }
                    }
                }
                k += 1;
            }
        }
        any = true;
    }
    any
}

/// Stack slot sharing ("stack coloring"), as the backends lay out the frame (`slot_layout`):
/// slots whose lifetimes cannot overlap share storage. Lowering gives every temporary, call
/// result buffer and by-value argument copy a slot of its own, and inlining gives each inlined
/// body its own slots, so without sharing a frame is the sum of them all (a large app's recursive
/// type parser: 8 KB per parse_type frame, rustc 0.5 KB; Amp: 0.9 MB O3 frames on 2 MB kernel
/// worker stacks; rustc's stack colouring overlaps them). A slot's lifetime is approximated by
/// the blocks between its accesses: live where some access can reach and some access can be
/// reached (both along CFG edges, unwind edges included). An access is any instruction or
/// terminator using a value derived from the slot's address (address arithmetic, moves,
/// selects, and call results when a call takes it). A slot whose address is stored to memory,
/// returned, or handed to a call that may keep it (see `slot_sets`) keeps the whole function.
/// Slots below `min` bytes are left alone. Returns, per slot, the slot whose storage it uses
/// (itself when it keeps its own); None when nothing shares.
pub fn slot_colors(f: &Func, min: u32) -> Option<Vec<u32>> {
    let addressed = relax_backend::rir::used_slots(f);
    slot_colors_used(f, min, &addressed)
}

/// Destination forwarding of big slots, across blocks and through address arithmetic: a slot
/// B that is only written (stores and copies into it, through any index) and then copied whole
/// into slot C is built in C directly, when no access to B can follow the copy and nothing
/// touches C's bytes (including through an escaped pointer) after building B until the
/// copy, including on paths that bypass it. `Big { a: [0; 40000], n: 1 }` then
/// `Box::new`: the array filled in a loop, copied into the struct, the struct copied into the
/// argument -- three 160 KB slots became one. Returns whether any went.
pub fn forward_slot_dests_x(options: &relax_session::Options, f: &mut Func, min: u32) -> bool {
    forward_slot_dests_x_with_scan(options, f, min, None)
}

pub fn forward_slot_dests_x_with_scan(options: &relax_session::Options, f: &mut Func, min: u32, mut initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    if opt_off(options, "-fwd") || !f.slots.iter().any(|s| s.size >= min) || (initial_scan.is_none() && !has_copy(f)) {
        return false;
    }
    const NONE: u32 = u32::MAX;
    const MULTI: u32 = u32::MAX - 1;
    // the caller's result buffer as a destination (no slot of ours: noalias + nocapture)
    const SRET: u32 = u32::MAX - 2;
    let mut any = false;
    for _round in 0..8 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        // The source must name one whole slot at offset zero, and the
        // destination another slot or a derived result-buffer address.
        if !sc.copies.iter().any(|&(bi, ii)| {
            let Inst::Copy(d, src, n) = f.blocks[bi].insts[ii] else { unreachable!() };
            let (s, off) = sc.vs[src.0 as usize];
            n >= min && off == 0 && n == f.slots[s as usize].size
                && (f.sret.is_some() || sc.vs[d.0 as usize].0 != NONE && sc.vs[d.0 as usize].0 != s)
        }) { break; }
        let Some((der, indirect)) = slot_origins(f, f.sret) else { return any };
        let mut esc = indirect.clone();
        slot_escapes(f, &der, |s, _, _| esc[s] = true);
        let mut esc_pts = None;
        let ns = f.slots.len();
        // Track the result like one extra slot. Its known offsets prove
        // destinations, but any possible alias can overwrite those bytes.
        let result = |v: VReg| der[v.0 as usize] == ns as u32;
        let nb = f.blocks.len();
        // values that are the result buffer plus a constant (single definitions)
        let mut sret_off: Vec<Option<i64>> = Vec::new();
        if let Some(p) = f.sret {
            sret_off.resize(f.vregs.len(), None);
            let mut ndef = vec![0u32; f.vregs.len()];
            for pp in &f.params {
                ndef[pp.0 as usize] += 1;
            }
            for b in &f.blocks {
                for i in &b.insts {
                    for_defs(i, |d| ndef[d.0 as usize] += 1);
                }
            }
            if ndef[p.0 as usize] == 1 {
                sret_off[p.0 as usize] = Some(0);
                let mut grew = true;
                while grew {
                    grew = false;
                    for b in &f.blocks {
                        for i in &b.insts {
                            let (d, s, k) = match i {
                                Inst::Mov(d, s) => (*d, *s, 0),
                                Inst::IBinI(IOp::Add, t, d, s, k) if t.bits == 64 => (*d, *s, *k),
                                _ => continue,
                            };
                            if let Some(off) = sret_off[s.0 as usize].and_then(|o| o.checked_add(k)) {
                                if ndef[d.0 as usize] == 1 && sret_off[d.0 as usize].is_none() {
                                    sret_off[d.0 as usize] = Some(off);
                                    grew = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        // any use of the result buffer (other than as a forwarding destination) is an access to it
        let uses_sret = |i: &Inst| -> bool {
            if matches!(i, Inst::Mov(..) | Inst::IBinI(IOp::Add, ..)) {
                let mut d_s = false;
                for_defs(i, |d| d_s |= sret_off[d.0 as usize].is_some());
                if d_s {
                    return false;
                }
            }
            let mut x = false;
            for_uses(i, |v| x |= result(v));
            x
        };
        let mut sret_blocks = Vec::new();
        let mut tu0 = Vec::new();
        if f.sret.is_some() {
            for b in &f.blocks {
                let access = b.insts.iter().any(|i| uses_sret(i));
                term_uses(&b.term, &mut tu0);
                sret_blocks.push(access || tu0.iter().copied().any(result));
            }
        }
        let ds = |v: VReg| if result(v) { NONE } else { der[v.0 as usize] };
        let one = |v: VReg| {
            let d = ds(v);
            if d == NONE || d == MULTI {
                NONE
            } else {
                d
            }
        };
        // per slot: blocks touching it; whether anything but writes and the one whole copy out
        // of it uses it (a read); the whole copy out of it
        let mut acc: Vec<Vec<u32>> = vec![Vec::new(); ns];
        let mut read: Vec<bool> = vec![false; ns];
        let mut out: Vec<Option<(usize, usize, u32, i64, u32)>> = vec![None; ns];
        let mut nout: Vec<u32> = vec![0; ns];
        // A possible slot origin does not exclude other pointers reaching
        // a select or a join. Only definite slot bases rule out an alias.
        let unknown = |v: VReg| sc.vs[v.0 as usize].0 == NONE;
        let unknown_access = |i: &Inst| match i {
            Inst::Load(_, _, base, _) | Inst::LoadX(_, _, base, ..) | Inst::Store(_, base, ..) | Inst::StoreX(_, base, ..)
                | Inst::VLoad(_, base, _) | Inst::VLoadX(_, base, ..) | Inst::VStore(base, ..) | Inst::VStoreX(base, ..)
                | Inst::VGather(_, base, _) | Inst::VTbl(_, base, ..) => unknown(*base),
            Inst::Copy(d, src, _) => unknown(*d) || unknown(*src),
            _ => is_mem_effect(i),
        };
        let mut unknown_mem: Vec<bool> = vec![false; nb];
        let mut touched = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            for (ii, i) in b.insts.iter().enumerate() {
                // Computing an address is no access to the slot.
                if matches!(i, Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBin(IOp::Add, ..) | Inst::IBinI(IOp::Add, ..) | Inst::IBinI(IOp::Shl, ..)) { continue; }
                touched.clear();
                for_uses(i, |v| {
                    let d = one(v);
                    if d != NONE {
                        if acc[d as usize].last() != Some(&(bi as u32)) {
                            acc[d as usize].push(bi as u32);
                        }
                        touched.push(d);
                    }
                });
                unknown_mem[bi] |= unknown_access(i);
                match i {
                    Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) => {
                        let dv = one(*v);
                        if dv != NONE {
                            read[dv as usize] = true;
                        }
                        if let Inst::StoreX(_, _, x, ..) = i {
                            let dx = one(*x);
                            if dx != NONE {
                                read[dx as usize] = true;
                            }
                        }
                    }
                    Inst::VStore(..) => {}
                    // The caller's result buffer may place the bytes at a
                    // packed offset. Atomic accesses require alignment.
                    Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) => {
                        for &t in &touched { nout[t as usize] += 2; }
                    }
                    Inst::Copy(d, s2, n) => {
                        let (bs, cs) = (one(*s2), one(*d));
                        if bs != NONE {
                            let (ss, so) = sc.vs[s2.0 as usize];
                            if cs != NONE && bs != cs && ss == bs && so == 0 && *n == f.slots[bs as usize].size && sc.vs[d.0 as usize].0 == cs {
                                out[bs as usize] = Some((bi, ii, cs, sc.vs[d.0 as usize].1, *n));
                                nout[bs as usize] += 1;
                            } else if cs == NONE && ss == bs && so == 0 && *n == f.slots[bs as usize].size && f.sret.is_some() && sret_off[d.0 as usize].is_some() {
                                out[bs as usize] = Some((bi, ii, SRET, sret_off[d.0 as usize].unwrap(), *n));
                                nout[bs as usize] += 1;
                            } else {
                                read[bs as usize] = true;
                                nout[bs as usize] += 2;
                            }
                        }
                    }
                    _ => {
                        // a call's result buffer (first argument of a callee returning in memory)
                        // at a slot's start is only written by the call
                        let mut wonly = NONE;
                        if let Inst::Call(Callee::Fn(id), args, _) = i {
                            if let Some(a0) = args.first() {
                                let d = one(*a0);
                                if d != NONE && f.sret_callees.contains(id) && sc.vs[a0.0 as usize] == (d, 0) && !args[1..].iter().any(|x| one(*x) == d) {
                                    wonly = d;
                                }
                            }
                        }
                        // loads through it, calls taking it, compares...: a read
                        for &t in &touched {
                            if t != wonly {
                                read[t as usize] = true;
                            }
                        }
                    }
                }
            }
        }
        if !out.iter().enumerate().any(|(s, a)| a.is_some() && nout[s] == 1 && !esc[s] && f.slots[s].size >= min) {
            break;
        }
        // terminators using a slot address: a read
        let mut tu = Vec::new();
        for b in &f.blocks {
            term_uses(&b.term, &mut tu);
            for v in &tu {
                let d = ds(*v);
                if d != NONE && d != MULTI {
                    read[d as usize] = true;
                }
            }
        }
        let mut preds: Vec<Vec<u32>> = vec![Vec::new(); nb];
        let mut forward = true;
        for (bi, b) in f.blocks.iter().enumerate() {
            for s in b.term.succs() {
                forward &= s as usize > bi;
                preds[s as usize].push(bi as u32);
            }
        }
        let mut used = vec![false; ns];
        // one slot into the result buffer per round: sret_blocks / uses_sret describe the
        // buffer's accesses before this round, so a second slot moved into it in the same round
        // is not checked against the first one's live range (png's decode_into_inner: two
        // results built on overlapping paths, one freed the other's Vec)
        let mut sret_taken = f.sret.is_some() && esc[ns];
        let mut repl: Vec<(u32, u32, i64, usize, usize)> = Vec::new();
        let mut st: Vec<u32> = Vec::new();
        let mut from_b = Vec::new();
        let mut to_cb = Vec::new();
        // blocks a path from an access of the result buffer reaches (sret_blocks is fixed for
        // the round): built for the first candidate that needs it
        let mut after_sret: Option<Vec<bool>> = None;
        for b in 0..ns {
            let Some((cb, ci, c, o, n)) = out[b] else { continue };
            let to_sret = c == SRET;
            if to_sret && sret_taken {
                continue;
            }
            // reads of B before the copy are fine when B moves into the result buffer: nothing
            // else names that buffer, so it holds exactly what B would (a cleanup pad dropping a
            // field of the half-built value reads it there -- rustc builds into sret the same way)
            if f.slots[b].size < min || esc[b] || (read[b] && !to_sret) || nout[b] != 1 || used[b] || o < 0 {
                continue;
            }
            if o % i64::from(f.slots[b].align.max(1)) != 0 { continue; }
            if !to_sret && (used[c as usize] || o > i64::from(f.slots[c as usize].size) - i64::from(n)) {
                continue;
            }
            let uses_slot = |i: &Inst, t: u32| -> bool {
                if matches!(i, Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBin(IOp::Add, ..) | Inst::IBinI(IOp::Add, ..) | Inst::IBinI(IOp::Shl, ..)) {
                    return false;
                }
                let mut x = false;
                for_uses(i, |v| x |= one(v) == t);
                x
            };
            // the copy is B's last access
            if f.blocks[cb].insts[ci + 1..].iter().any(|i| uses_slot(i, b as u32)) {
                continue;
            }
            // The access lists are sorted by block number and include the copy.
            // In a forward CFG, successors strictly follow that block.
            if !forward || acc[b].last().copied() != Some(cb as u32) {
                from_b.clear();
                from_b.resize(nb, false);
                st.extend(f.blocks[cb].term.succs());
                while let Some(x) = st.pop() {
                    if !from_b[x as usize] {
                        from_b[x as usize] = true;
                        st.extend(f.blocks[x as usize].term.succs());
                    }
                }
                if acc[b].iter().any(|&x| from_b[x as usize]) { continue; }
            }
            // B's live region before the copy
            // The copy cannot be on a cycle (it would reach its own access).
            // When all accesses are here the region contains this block alone.
            let local = acc[b].len() == 1;
            // (an indirectly exposed C escapes early on any path: c_esc needs no closure)
            if (to_sret && !local) || (!to_sret && esc[c as usize] && !indirect[c as usize]) {
                // B is live wherever a path leads from one of its accesses to another one (not only
                // to the copy): a read of B on a path that never reaches the copy still needs B's
                // bytes. `Result<&T, E>::cloned` (O3, by-value self moved into the result
                // buffer for the Err path's copy): the Ok path read the &T from self after the
                // inlined T::clone had written the Ok payload over it.
                to_cb.clear();
                to_cb.resize(nb, false);
                for &x in &acc[b] {
                    if !to_cb[x as usize] {
                        to_cb[x as usize] = true;
                        st.push(x);
                    }
                }
                while let Some(x) = st.pop() {
                    for &p in &preds[x as usize] {
                        if !to_cb[p as usize] {
                            to_cb[p as usize] = true;
                            st.push(p);
                        }
                    }
                }
            }
            // Writing B directly into C changes C even on paths that bypass
            // the copy. Follow them through joins until the copy kills the
            // difference. The result buffer has a separate exit check below.
            if !local {
                from_b.clear();
                from_b.resize(nb, false);
                for &x in &acc[b] {
                    from_b[x as usize] = true;
                    st.push(x);
                }
                while let Some(x) = st.pop() {
                    if x as usize == cb { continue; }
                    for s in f.blocks[x as usize].term.succs() {
                        if (!to_sret || to_cb[s as usize]) && !from_b[s as usize] {
                            from_b[s as usize] = true;
                            st.push(s);
                        }
                    }
                }
            }
            // An earlier escape can expose C through another pointer. The copy
            // block cannot be revisited, so later escapes in it do not count.
            let c_esc = !to_sret && esc[c as usize] && (indirect[c as usize]
                || esc_pts.get_or_insert_with(|| {
                    let mut points = vec![Vec::new(); esc.len()];
                    slot_escapes(f, &der, |s, bi, ii| points[s].push((bi, ii)));
                    points
                })[c as usize].iter().any(|&(pb, pi)| if pb == cb { pi < ci } else { to_cb[pb] }));
            let live = |x: usize| x != cb && from_b[x];
            let mut clash = !local && if to_sret {
                sret_blocks.iter().enumerate().any(|(x, &access)| access && live(x))
            } else {
                acc[c as usize].iter().any(|&x| live(x as usize))
                    || (c_esc && unknown_mem.iter().enumerate().any(|(x, &unknown)| unknown && live(x)))
            };
            if !clash && to_sret {
                // the result buffer: nothing in cb before the copy may touch it
                clash = f.blocks[cb].insts[..ci].iter().any(|i| uses_sret(i));
            }
            if !clash && to_sret && !local {
                // B's bytes become the buffer's: an access of B that can follow an access of the
                // buffer and leave the function without passing the copy would hand the caller
                // B's half-built bytes over what that access put there (block granularity)
                let after_sret = after_sret.get_or_insert_with(|| {
                    let mut seen = vec![false; nb];
                    for x in 0..nb {
                        if sret_blocks[x] && !seen[x] {
                            seen[x] = true;
                            st.push(x as u32);
                        }
                    }
                    while let Some(x) = st.pop() {
                        for s2 in f.blocks[x as usize].term.succs() {
                            if !seen[s2 as usize] {
                                seen[s2 as usize] = true;
                                st.push(s2);
                            }
                        }
                    }
                    seen
                });
                // blocks with a path to a function exit that does not pass cb
                let mut exits = vec![false; nb];
                for x in 0..nb {
                    if x != cb && f.blocks[x].term.succs().next().is_none() {
                        exits[x] = true;
                        st.push(x as u32);
                    }
                }
                while let Some(x) = st.pop() {
                    for &p in &preds[x as usize] {
                        if p as usize != cb && !exits[p as usize] {
                            exits[p as usize] = true;
                            st.push(p);
                        }
                    }
                }
                clash = acc[b].iter().any(|&x| x as usize != cb && after_sret[x as usize] && exits[x as usize]);
            }
            if !clash && !to_sret {
                // in cb, from the block start (B may be live there) to the copy
                for i in &f.blocks[cb].insts[..ci] {
                    if uses_slot(i, c) || (c_esc && unknown_access(i)) {
                        clash = true;
                        break;
                    }
                }
            }
            if clash {
                continue;
            }
            used[b] = true;
            if !to_sret {
                used[c as usize] = true;
            }
            sret_taken |= to_sret;
            repl.push((b as u32, c, o, cb, ci));
        }
        if repl.is_empty() {
            break;
        }
        let mut to: Vec<Option<(u32, i64)>> = vec![None; ns];
        for &(b, c, o, ..) in &repl {
            to[b as usize] = Some((c, o));
            if c != SRET {
                let al = f.slots[b as usize].align.max(f.slots[c as usize].align);
                f.slots[c as usize].align = al;
                // A call writing the prefix cannot kill the untouched tail.
                let source = &f.slots[b as usize];
                if !sc.call_args[b as usize].is_empty() && (!source.ret || source.size != f.slots[c as usize].size) {
                    f.slots[c as usize].ret = false;
                }
            }
        }
        let sret = f.sret;
        let mut dels: Vec<(usize, usize)> = repl.iter().map(|r| (r.3, r.4)).collect();
        dels.sort_unstable_by(|x, y| y.cmp(x));
        for (cb, ci) in dels {
            f.blocks[cb].insts.remove(ci);
            if ci < f.blocks[cb].pos.len() {
                f.blocks[cb].pos.remove(ci);
            }
        }
        for bi in 0..f.blocks.len() {
            let mut k = 0;
            while k < f.blocks[bi].insts.len() {
                if let Inst::SlotAddr(d, s) = f.blocks[bi].insts[k] {
                    if let Some((c, o)) = to[s as usize] {
                        if c == SRET {
                            let p = sret.unwrap();
                            f.blocks[bi].insts[k] = if o == 0 { Inst::Mov(d, p) } else { Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, d, p, o) };
                        } else if o == 0 {
                            f.blocks[bi].insts[k] = Inst::SlotAddr(d, c);
                        } else {
                            let t = f.vreg(Cls::I);
                            f.blocks[bi].insts[k] = Inst::SlotAddr(t, c);
                            f.blocks[bi].insts.insert(k + 1, Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, d, t, o));
                            if f.blocks[bi].pos.len() + 1 == f.blocks[bi].insts.len() {
                                let p = f.blocks[bi].pos[k];
                                f.blocks[bi].pos.insert(k + 1, p);
                            }
                            k += 1;
                        }
                    }
                }
                k += 1;
            }
        }
        any = true;
    }
    any
}

/// Drops slots no SlotAddr refers to any more (forwarding and colouring leave them behind;
/// codegen lays out every slot of the function) and renumbers the rest. Returns bytes freed.
pub fn compact_slots(f: &mut Func) -> u64 {
    let ns = f.slots.len();
    if ns == 0 { return 0; }
    let mut used = vec![false; ns];
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::SlotAddr(_, s) = i {
                used[*s as usize] = true;
            }
        }
    }
    if used.iter().all(|u| *u) {
        return 0;
    }
    let mut map = vec![u32::MAX; ns];
    let mut next = 0;
    let mut s = 0;
    let mut freed = 0u64;
    f.slots.retain(|slot| {
        let keep = used[s];
        if keep {
            map[s] = next;
            next += 1;
        } else {
            freed += slot.size as u64;
        }
        s += 1;
        keep
    });
    for b in f.blocks.iter_mut() {
        for i in b.insts.iter_mut() {
            if let Inst::SlotAddr(_, s) = i {
                *s = map[*s as usize];
            }
        }
    }
    f.dbg_map_slots(&|s| map.get(s as usize).copied().filter(|x| *x != u32::MAX));
    freed
}

/// Places where an address may outlive its direct uses. A callee can
/// retain an argument through another pointer even if it returns nothing.
/// An indirect result buffer is private to the call.
fn slot_escapes(f: &Func, der: &[u32], mut escape: impl FnMut(usize, usize, usize)) {
    let mut visit = |v: VReg, bi, ii| {
        let s = der[v.0 as usize];
        if s < u32::MAX - 1 { escape(s as usize, bi, ii); }
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match i {
                Inst::Call(c, args, _) => {
                    let sret = matches!(c, Callee::Fn(id) if f.sret_callees.contains(id));
                    for &arg in args.iter().skip(usize::from(sret)) {
                        visit(arg, bi, ii);
                    }
                }
                Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v)
                    | Inst::VStoreX(_, _, _, _, v) | Inst::AtomicStore(_, _, _, v)
                    | Inst::AtomicRmw(_, _, _, _, _, v) => visit(*v, bi, ii),
                Inst::AtomicCas(_, _, _, _, _, e, n) | Inst::VMaskStore(_, _, e, _, n) => {
                    visit(*e, bi, ii);
                    visit(*n, bi, ii);
                }
                _ => {}
            }
        }
        if let Term::Ret(values) = &b.term {
            for &v in values { visit(v, bi, b.insts.len()); }
        }
    }
}

/// Values derived from stack slot addresses: `der[v]` = the slot v points into (u32::MAX none,
/// u32::MAX - 1 several), through moves, address arithmetic (any index), selects and call
/// results of calls taking it; `esc[s]`: s's address is stored, passed, returned, a
/// parameter, or mixed with another slot's. None when the fixpoint does not settle.
pub(crate) fn slot_derivation(f: &Func) -> Option<(Vec<u32>, Vec<bool>)> {
    let (der, mut esc) = slot_origins(f, None)?;
    slot_escapes(f, &der, |s, _, _| esc[s] = true);
    Some((der, esc))
}

/// Keep ambiguous origins separate from escapes at particular instructions.
/// A register can name different slots on different incoming paths, even
/// when neither definition has a register operand.
fn slot_origins(f: &Func, result: Option<VReg>) -> Option<(Vec<u32>, Vec<bool>)> {
    const NONE: u32 = u32::MAX;
    const MULTI: u32 = u32::MAX - 1;
    let ns = f.slots.len();
    let nv = f.vregs.len();
    let mut der: Vec<u32> = vec![NONE; nv];
    let mut esc = vec![false; ns + usize::from(result.is_some())];
    if let Some(p) = result { der[p.0 as usize] = ns as u32; }
    let join = |a: u32, b: u32, esc: &mut Vec<bool>| -> u32 {
        if a == NONE || a == b {
            return b;
        }
        if b == NONE {
            return a;
        }
        if a != MULTI {
            esc[a as usize] = true;
        }
        if b != MULTI {
            esc[b as usize] = true;
        }
        MULTI
    };
    // A changed definition needs another sweep only when an earlier
    // derivation read it. Keep the final round's conservative bailout.
    let mut changed = true;
    let mut rounds = 0;
    let mut read = vec![false; nv];
    while changed && rounds < 16 {
        changed = false;
        if rounds != 0 { read.fill(false); }
        rounds += 1;
        for b in &f.blocks {
            for i in &b.insts {
                let src = match i {
                    Inst::SlotAddr(_, s) => *s,
                    Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VMaskLoad(..) | Inst::AtomicLoad(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) | Inst::VConst(..) => NONE,
                    // stores, copies: no result (their operands are not joined)
                    _ => {
                        let mut has_def = false;
                        for_defs(i, |_| has_def = true);
                        if !has_def {
                            continue;
                        }
                        let mut s = NONE;
                        for_uses(i, |v| {
                            read[v.0 as usize] = true;
                            let d = der[v.0 as usize];
                            if d != NONE {
                                s = join(s, d, &mut esc);
                            }
                        });
                        s
                    }
                };
                if src == NONE {
                    continue;
                }
                for_defs(i, |d| {
                    let old = der[d.0 as usize];
                    let new = join(old, src, &mut esc);
                    if new != old {
                        der[d.0 as usize] = new;
                        changed |= read[d.0 as usize] || rounds == 16;
                    }
                });
            }
        }
    }
    if changed {
        // no fixpoint in the bound
        return None;
    }
    for &p in &f.params {
        if Some(p) != result {
            if let Some(e) = esc.get_mut(der[p.0 as usize] as usize) { *e = true; }
        }
    }
    Some((der, esc))
}

/// Sinks a pure single-definition, single-use arithmetic result into the block that uses it when
/// that block's only predecessor is the defining block: `t = j - 1` computed at a loop's top for
/// the step `j = t` at its bottom moves next to the step, where the allocator gives t and j one
/// register (`sub r, 1` instead of `lea t, [j - 1] ... mov j, t`, the value no longer live across
/// the loop body). The operands must not be redefined after the definition in its block nor
/// before the use in the using block, and the defining block's terminator must not read the
/// result. Returns whether anything moved.
/// A load whose value only one successor's region reads moves to that successor's start (O3,
/// after the loop passes): the scan loop `for input in inputs { let offset = input.offset; if
/// input.id == uniform { .. offset .. } }` loaded `offset` every iteration in the loop header,
/// where rustc loads it only on the matching path. The successor has the block as its only
/// predecessor and dominates every use; nothing after the load in its block writes memory or
/// redefines its operands, so the moved load reads the same value.
pub fn sink_loads_to_successor(f: &mut Func) -> bool {
    sink_loads_to_successor_with_analysis(f, &mut FuncAnalysis::new())
}

/// The loads move between blocks: instructions only.
pub fn sink_loads_to_successor_with_analysis(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    let changed = sink_loads_to_successor_in(f, a);
    a.apply_if(changed, PassMut::InstsOnly)
}

fn sink_loads_to_successor_in(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(_, t, e) if t != e)
        && b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::LoadX(..)))) { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    let mut npred = vec![0u32; nb];
    for b in &f.blocks {
        for s in b.term.succs() { npred[s as usize] += 1; }
    }
    let dom = a.dom(f);
    let (pre, post) = (&dom.pre, &dom.post);
    // A dominator subtree contains all uses iff it covers both extremes
    // of their DFS intervals. An unreachable use precludes sinking.
    let mut bounds = vec![(u32::MAX, 0u32); nv];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut read = |u: VReg| {
            let (lo, hi) = &mut bounds[u.0 as usize];
            *lo = (*lo).min(pre[bi]);
            *hi = (*hi).max(if pre[bi] == u32::MAX { u32::MAX } else { post[bi] });
        };
        for i in &b.insts {
            i.for_uses_defs(&mut read, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&b.term, &mut tu);
        for &u in &tu { read(u); }
    }
    let mut later = vec![usize::MAX; nv];
    let mut local = vec![usize::MAX; nv];
    let mut changed = false;
    let mut arrivals: Vec<Vec<(Inst, u64)>> = vec![Vec::new(); nb];
    for bi in 0..nb {
        let Term::Branch(_, t, e) = f.blocks[bi].term else { continue };
        if t == e {
            continue;
        }
        let b = &f.blocks[bi];
        if !b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::LoadX(..))) { continue; }
        // A definition can also be used in its own block on a cycle.
        for i in &b.insts { i.for_uses(|u| local[u.0 as usize] = bi); }
        if let Term::Branch(c, ..) = b.term { local[c.0 as usize] = bi; }
        let mut remove = Vec::new();
        for (k, i) in b.insts.iter().enumerate().rev() {
            if is_mem_effect(i) { break; }
            let cand = match *i {
                Inst::Load(_, d, base, _) => Some((d, [base, base])),
                Inst::LoadX(_, d, base, idx, _, _) => Some((d, [base, idx])),
                _ => None,
            };
            if let Some((d, ops)) = cand {
                let dv = d.0 as usize;
                let (lo, hi) = bounds[dv];
                if ndef[dv] == 1 && local[dv] != bi && lo != u32::MAX && hi != u32::MAX
                    && !ops.iter().any(|v| later[v.0 as usize] == bi) {
                    if let Some(s) = [t as usize, e as usize].into_iter().find(|&s|
                        s != bi && npred[s] == 1 && pre[s] <= lo && hi <= post[s]) {
                        remove.push((k, s));
                    }
                }
            }
            i.for_defs(|x| later[x.0 as usize] = bi);
        }
        for &(k, s) in &remove {
            let i = f.blocks[bi].insts.remove(k);
            let p = f.blocks[bi].pos.remove(k);
            arrivals[s].push((i, p));
            changed = true;
        }
    }
    for (b, incoming) in f.blocks.iter_mut().zip(arrivals) {
        if !incoming.is_empty() {
            // (collected backwards per source block: reversed back into program order)
            let (insts, pos): (Vec<_>, Vec<_>) = incoming.into_iter().rev().unzip();
            b.insts.splice(0..0, insts);
            b.pos.splice(0..0, pos);
        }
    }
    changed
}

/// The entry test of a rotated loop over a slice, `begin == begin + (end - start) * 4` (a
/// cell's items `&items[at[c] as usize..at[c + 1] as usize]`, the iterator's cursor against its
/// end), compares the two indices instead: `end == start`. The difference of two values of at
/// most 32 bits never wraps to zero when scaled, so the pointers are equal exactly when the
/// indices are. The pointer arithmetic, then read only on the non-empty edge, moves onto it (a
/// block of its own in front of the loop): rustc builds the slice pointers only for a non-empty
/// cell. Runs after rotate_loops (the guard is the old header, entered from one block).
/// RELAX_OPT=-emptytest. Returns whether anything changed.
pub fn fold_empty_tests(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-emptytest") {
        return false;
    }
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(..))
        && b.insts.iter().any(|i| matches!(i, Inst::ICmp(Cond::Eq | Cond::Ne, ..)))) { return false; }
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
    let mut def1: FxHashMap<u32, Inst> = FxHashMap::default();
    for b in &f.blocks {
        for i in &b.insts {
            if matches!(i, Inst::IBin(IOp::Add | IOp::Sub, ..) | Inst::IBinI(IOp::And | IOp::Shl, ..)
                | Inst::Load(..) | Inst::LoadX(..) | Inst::Conv(Conv::IntToInt(_), ..) | Inst::Iconst(..)) {
                for_defs(i, |d| {
                    if ndef[d.0 as usize] == 1 { def1.insert(d.0, i.clone()); }
                });
            }
        }
    }
    let mut npred = vec![0u32; f.blocks.len()];
    let mut pred1 = vec![u32::MAX; f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.succs() {
            npred[s as usize] += 1;
            pred1[s as usize] = bi as u32;
        }
    }
    let mut changed = false;
    let mut added = false;
    let nb0 = f.blocks.len();
    for g in 0..nb0 {
        let Term::Branch(cv, t, e) = f.blocks[g].term else { continue };
        if t == e {
            continue;
        }
        let Some(ci) = f.blocks[g].insts.iter().rposition(|i| {
            let mut d = false;
            for_defs(i, |x| d |= x == cv);
            d
        }) else {
            continue;
        };
        let Inst::ICmp(cond @ (Cond::Eq | Cond::Ne), _, _, x, y) = f.blocks[g].insts[ci] else { continue };
        // the entry block: the guard's one predecessor, jumping to it
        let p = pred1[g];
        let chain_p = npred[g] == 1 && p != u32::MAX && p as usize != g && matches!(f.blocks[p as usize].term, Term::Jump(_));
        // a value's single-definition source at the compare, through moves in the guard and
        // the entry block
        let resolve = |v: VReg| -> Option<VReg> {
            let (mut v, mut blk, mut at) = (v, g, ci);
            for _ in 0..64 {
                let mut found = None;
                for j in (0..at).rev() {
                    let mut d = false;
                    for_defs(&f.blocks[blk].insts[j], |x| d |= x == v);
                    if d {
                        found = Some(j);
                        break;
                    }
                }
                match found {
                    Some(j) => match f.blocks[blk].insts[j] {
                        Inst::Mov(_, w) => {
                            v = w;
                            at = j;
                        }
                        _ => return (ndef[v.0 as usize] == 1).then_some(v),
                    },
                    None if blk == g && chain_p => {
                        blk = p as usize;
                        at = f.blocks[blk].insts.len();
                    }
                    None => return (ndef[v.0 as usize] == 1).then_some(v),
                }
            }
            None
        };
        let (Some(xr), Some(yr)) = (resolve(x), resolve(y)) else { continue };
        // one side is the other plus a difference
        let diff = |a: VReg, b: VReg| -> Option<VReg> {
            match def1.get(&b.0) {
                Some(&Inst::IBin(IOp::Add, it, _, l, r)) if it.bits == 64 => {
                    if l == a {
                        Some(r)
                    } else if r == a {
                        Some(l)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        let Some(dv) = diff(xr, yr).or_else(|| diff(yr, xr)) else { continue };
        // bits a value is zero-extended from (64: unknown)
        let zext = |v: VReg| -> u32 {
            match def1.get(&v.0) {
                Some(&Inst::Load(Mem::Int(n, false), ..)) | Some(&Inst::LoadX(Mem::Int(n, false), ..)) => n as u32 * 8,
                Some(&Inst::Conv(Conv::IntToInt(IntTy { bits, signed: false }), ..)) => bits as u32,
                Some(&Inst::IBinI(IOp::And, _, _, _, k)) if k >= 0 => 64 - (k as u64).leading_zeros(),
                Some(&Inst::Iconst(_, k)) if k >= 0 => 64 - (k as u64).leading_zeros(),
                _ => 64,
            }
        };
        // the difference unscaled: `d << s` is zero exactly when d is, for d of at most 33 bits
        // signed (a difference of two 32-bit values) and s <= 31
        let (mut lhs, mut rhs) = (dv, None);
        if let Some(&Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, d, s)) = def1.get(&dv.0) {
            let small = match def1.get(&d.0) {
                Some(&Inst::IBin(IOp::Sub, _, _, a, b)) => zext(a).max(zext(b)) + 1,
                _ => zext(d),
            };
            if (1..=31).contains(&s) && small + s as u32 <= 64 {
                lhs = d;
            }
        }
        // (a narrower difference is zero for other indices too; an index defined again after the
        // subtraction no longer is the one subtracted)
        if let Some(&Inst::IBin(IOp::Sub, IntTy { bits: 64, .. }, _, a, b)) = def1.get(&lhs.0) {
            if ndef[a.0 as usize] == 1 && ndef[b.0 as usize] == 1 {
                lhs = a;
                rhs = Some(b);
            }
        }
        if lhs == dv && rhs.is_none() {
            // nothing gained over the pointers
            continue;
        }
        f.blocks[g].insts[ci] = match rhs {
            Some(b) => Inst::ICmp(cond, false, cv, lhs, b),
            None => Inst::ICmpI(cond, false, cv, lhs, 0),
        };
        changed = true;
        // the arithmetic only the other edge reads moves onto it
        added |= sink_to_edge(f, g, if chain_p { Some(p as usize) } else { None });
    }
    // an edge block follows its guard (the non-empty path falls through)
    if added {
        relax_backend::passes::relayout(f);
    }
    changed
}

/// Moves the pure instructions of guard `g` (and of its entry block `p`) whose results only one of
/// its two successors reads to that edge: a block of their own in front of the successor (or its
/// start when `g` is its only predecessor). Returns whether a block was added.
fn sink_to_edge(f: &mut Func, g: usize, p: Option<usize>) -> bool {
    let Term::Branch(_, t, e) = f.blocks[g].term else { return false };
    // whether `v` is read on a path from block `s`'s start before a definition
    let live_at = |f: &Func, v: VReg, s: u32| -> bool {
        let mut seen = vec![false; f.blocks.len()];
        let mut work = vec![s];
        let mut tu = Vec::new();
        while let Some(b) = work.pop() {
            if std::mem::replace(&mut seen[b as usize], true) {
                continue;
            }
            let blk = &f.blocks[b as usize];
            let mut killed = false;
            for i in &blk.insts {
                let mut used = false;
                for_uses(i, |u| used |= u == v);
                if used {
                    return true;
                }
                for_defs(i, |d| killed |= d == v);
                if killed {
                    break;
                }
            }
            if killed {
                continue;
            }
            term_uses(&blk.term, &mut tu);
            if tu.contains(&v) {
                return true;
            }
            work.extend(blk.term.succs());
        }
        false
    };
    let pure = |i: &Inst| -> Option<(VReg, Vec<VReg>)> {
        match *i {
            Inst::Mov(d, a) => Some((d, vec![a])),
            Inst::IBinI(op, _, d, a, _) if !matches!(op, IOp::Div | IOp::Rem) => Some((d, vec![a])),
            Inst::IBin(op, _, d, a, b) if !matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) => Some((d, vec![a, b])),
            _ => None,
        }
    };
    for (to, other) in [(t, e), (e, t)] {
        // backwards over g, then p: what stays reads `needed`, defines `later`
        let mut tu = Vec::new();
        term_uses(&f.blocks[g].term, &mut tu);
        let mut needed: Vec<VReg> = tu.clone();
        let mut later: Vec<VReg> = Vec::new();
        let mut moved: Vec<(usize, usize)> = Vec::new();
        for blk in std::iter::once(g).chain(p) {
            for k in (0..f.blocks[blk].insts.len()).rev() {
                let i = &f.blocks[blk].insts[k];
                if let Some((d, ops)) = pure(i) {
                    let ok = !needed.contains(&d)
                        && !later.contains(&d)
                        && !ops.contains(&d)
                        && !ops.iter().any(|o| later.contains(o))
                        && !live_at(f, d, other);
                    if ok {
                        moved.push((blk, k));
                        continue;
                    }
                }
                for_uses(i, |u| needed.push(u));
                for_defs(i, |x| later.push(x));
            }
        }
        // only arithmetic that reads a value of the blocks (not a lone copy) is worth a block
        if !moved.iter().any(|&(b, k)| !matches!(f.blocks[b].insts[k], Inst::Mov(..))) {
            continue;
        }
        // program order: p's before g's, each block's ascending
        moved.sort_by_key(|&(b, k)| (b != p.unwrap_or(usize::MAX), k));
        let mut insts = Vec::new();
        let mut pos = Vec::new();
        for &(b, k) in &moved {
            insts.push(f.blocks[b].insts[k].clone());
            pos.push(f.blocks[b].pos.get(k).copied().unwrap_or(f.blocks[b].term_pos));
        }
        for &(b, k) in moved.iter().rev() {
            f.blocks[b].insts.remove(k);
            if k < f.blocks[b].pos.len() {
                f.blocks[b].pos.remove(k);
            }
        }
        let preds_to = f.blocks.iter().filter(|b| b.term.succs().any(|s| s == to)).count();
        if preds_to == 1 {
            let tb = &mut f.blocks[to as usize];
            tb.insts.splice(0..0, insts);
            tb.pos.splice(0..0, pos);
            return false;
        }
        let nb = f.blocks.len() as u32;
        let (term_pos, count) = (f.blocks[g].term_pos, f.blocks[to as usize].count);
        f.blocks.push(Block { insts, pos, term: Term::Jump(to), term_pos, count });
        retarget(&mut f.blocks[g].term, to, nb);
        return true;
    }
    false
}

pub fn sink_single_uses(f: &mut Func) -> bool {
    if f.blocks.len() < 2 { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    let mut use_blk = vec![u32::MAX; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            i.for_uses_defs(|u| {
                nuse[u.0 as usize] += 1;
                use_blk[u.0 as usize] = bi as u32;
            }, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
            use_blk[u.0 as usize] = u32::MAX - 1;
        }
    }
    let mut npred = vec![0u32; nb];
    let mut pred1 = vec![u32::MAX; nb];
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.succs() {
            npred[s as usize] += 1;
            pred1[s as usize] = bi as u32;
        }
    }
    let mut changed = false;
    for bi in 0..nb {
        let mut k = 0;
        while k < f.blocks[bi].insts.len() {
            let (d, ops) = match f.blocks[bi].insts[k] {
                Inst::IBinI(op, _, d, a, _) if !matches!(op, IOp::Div | IOp::Rem) => (d, [a, a]),
                Inst::IBin(op, _, d, a, b) if !matches!(op, IOp::Div | IOp::Rem | IOp::MulHi) => (d, [a, b]),
                _ => {
                    k += 1;
                    continue;
                }
            };
            let dv = d.0 as usize;
            let ub = use_blk[dv];
            if ndef[dv] != 1 || nuse[dv] != 1 || ub as usize >= nb || ub as usize == bi || npred[ub as usize] != 1 || pred1[ub as usize] != bi as u32 || ops.contains(&d) {
                k += 1;
                continue;
            }
            // operands not redefined after the def here
            let mut ok = true;
            for j in k + 1..f.blocks[bi].insts.len() {
                for_defs(&f.blocks[bi].insts[j], |x| ok &= !ops.contains(&x));
            }
            // ... nor before the use there
            let ubk = ub as usize;
            let mut at = None;
            for (j, ins) in f.blocks[ubk].insts.iter().enumerate() {
                let mut used = false;
                for_uses(ins, |u| used |= u == d);
                if used {
                    at = Some(j);
                    break;
                }
                for_defs(ins, |x| ok &= !ops.contains(&x));
            }
            let Some(at) = at else {
                k += 1;
                continue;
            };
            if !ok {
                k += 1;
                continue;
            }
            let p = f.blocks[bi].pos.remove(k);
            let i = f.blocks[bi].insts.remove(k);
            f.blocks[ubk].insts.insert(at, i);
            f.blocks[ubk].pos.insert(at, p);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const T64: IntTy = IntTy { bits: 64, signed: false };
    const S64: IntTy = IntTy { bits: 64, signed: true };

    pub(super) fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
        f.blocks[b as usize].pos = vec![0; insts.len()];
        f.blocks[b as usize].insts = insts;
        f.blocks[b as usize].term = term;
    }

    #[test]
    fn slot_transfer_preserves_live_bytes_across_word_boundaries() {
        let bits = [0x8102_4080_1267_985a, 0x4f03_1ee2_1a71_17fa, 0, u64::MAX, 1, 13];
        for dst in [0, 3, 63, 64, 127] {
            for src in [0, 1, 63, 64, 120] {
                for n in [0, 1, 13, 63, 64, 65, 98, 256] {
                    let mut expected = bits;
                    slot_clear(&mut expected, dst, dst + n);
                    for x in 0..n {
                        if slot_any(&bits, dst + x, dst + x + 1) {
                            slot_set(&mut expected, src + x, src + x + 1);
                        }
                    }
                    let mut got = bits;
                    slot_transfer_copy(&mut got, dst, src, n);
                    assert_eq!(got, expected, "dst={dst} src={src} n={n}");
                }
            }
        }
    }

    #[test]
    fn demanded_bits_follow_uses_before_definitions_in_block_order() {
        for wide in [false, true] {
            let mut f = Func::new("mask".into(), 0);
            let [x, m, d, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(x);
            f.rets.push(Cls::I);
            for _ in 0..3 { f.block(); }
            fill(&mut f, 0, vec![Inst::IBinI(IOp::And, T64, m, x, 255)], Term::Jump(2));
            fill(&mut f, 1, vec![if wide { Inst::Mov(r, d) } else { Inst::IBinI(IOp::And, T64, r, d, 127) }], Term::Ret(vec![r]));
            fill(&mut f, 2, vec![Inst::Mov(d, m)], Term::Jump(1));
            f.verify().unwrap();
            drop_undemanded_masks(&Default::default(), &mut f);
            assert_eq!(matches!(f.blocks[0].insts[0], Inst::Mov(..)), !wide);
        }
    }

    #[test]
    fn inline_cycle_check_matches_loop_depths() {
        let mut f = Func::new("loop".into(), 0);
        let p = f.vreg(Cls::I);
        f.params.push(p);
        for _ in 0..5 { f.block(); }
        fill(&mut f, 0, vec![], Term::Branch(p, 1, 2));
        fill(&mut f, 1, vec![], Term::Jump(3));
        fill(&mut f, 2, vec![], Term::Jump(1));
        fill(&mut f, 4, vec![], Term::Jump(4)); // unreachable
        for term in [Term::Ret(vec![]), Term::Jump(3), Term::Jump(2), Term::Jump(1)] {
            f.blocks[3].term = term;
            let depths = relax_backend::regalloc::loop_depths(&f, &reachable(&f));
            assert_eq!(has_back_edge(&f), depths.iter().any(|&d| d != 0));
        }
    }

    #[test]
    fn inline_metadata_keeps_cold_recursion_specific_to_the_slot() {
        let mut f = Func::new("shared".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c);
        for _ in 0..3 { f.block(); }
        fill(&mut f, 0, vec![], Term::Branch(c, 1, 2));
        fill(&mut f, 1, vec![], Term::Ret(vec![]));
        fill(&mut f, 2, vec![Inst::Call(Callee::Fn(7), vec![c], vec![])], Term::Unreachable);
        let meta = CalleeMeta::new(&f);
        let opts = relax_session::Options::default();
        for id in [8, 7, 8] {
            let site = meta.site(&f, id);
            assert_eq!(site.leaf, callee_shape(&f, id).0);
            assert_eq!(site.calls, inline_call_count(&f));
            assert_eq!(meta.inst_count, inline_inst_count(&f));
            assert_eq!(meta.blocks, inline_block_count(&f));
            let rule = site_rule(&opts, &f, id, 1, 0, 0, false, false, false, false, 0, 0, false, &InlineLimits::tier1(), &meta);
            assert_eq!(rule.is_some(), id != 7);
        }
    }

    #[test]
    fn inline_specialization_materializes_only_edits() {
        let f = body1(2, &|f, p| {
            let d = f.vreg(Cls::I);
            (vec![Inst::IBinI(IOp::Add, T64, d, p[1], 3)], vec![d])
        });
        assert!(specialize_for_args(&f, &[Some(10), None]).is_none());
        let g = specialize_for_args(&f, &[None, Some(10)]).unwrap();
        g.verify().unwrap();
        assert!(matches!(g.blocks[0].insts[..], [Inst::Iconst(_, 13)]));
        assert!(matches!(f.blocks[0].insts[..], [Inst::IBinI(..)]));
    }

    #[test]
    fn inline_decision_parity_on_chain_and_guards() {
        let options = relax_session::Options::default();
        let mut caller = Func::new("caller".into(), 0);
        let (addr, ver, hit, again) = (caller.vreg(Cls::I), caller.vreg(Cls::I), caller.vreg(Cls::I), caller.vreg(Cls::I));
        caller.params.push(again);
        caller.copy_ver = Some((Sym::new(1), 7));
        caller.patched_path = true;
        for _ in 0..4 { caller.block(); }
        // A wait before the exit keeps the patched loop reachable after exit sharing.
        fill(&mut caller, 0, vec![Inst::Call(Callee::Host(Sym::new(9)), vec![], vec![]),
            Inst::Addr(addr, Sym::new(1)), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, ver, addr),
            Inst::ICmpI(Cond::Eq, false, hit, ver, 7)], Term::Branch(hit, 1, 2));
        let pos = |id: u32| (10 + u64::from(id)) | match id { 2 => POS_GUARD, 7 | 8 => POS_PATCHED, _ => 0 };
        for (bi, ids) in [(1, &[1, 6, 2, 0, 3, 5, 4][..]), (2, &[7, 8][..])] {
            fill(&mut caller, bi, ids.iter().map(|&id| Inst::Call(Callee::Fn(id), vec![], vec![])).collect(), Term::Branch(again, bi, 3));
            caller.blocks[bi as usize].pos = ids.iter().copied().map(pos).collect();
        }
        caller.guard_calls.push((pos(2), 2));
        fill(&mut caller, 3, vec![], Term::Ret(vec![]));
        caller.verify().unwrap();

        let leaf = body1(0, &|_, _| (vec![], vec![]));
        let raw = body1(0, &|f, _| (vec![Inst::Iconst(f.vreg(Cls::I), 1)], vec![]));
        let wrong = body1(1, &|_, p| (vec![Inst::Mov(p[0], p[0])], vec![]));
        let get = |id| {
            let (f, attrs) = match id {
                1 | 2 => (&leaf, ATTR_CHAIN),
                0 => (&raw, ATTR_CHAIN),
                4 | 5 => (&wrong, 0),
                6 | 8 => (&leaf, 0),
                7 => (&raw, 0),
                _ => return None,
            };
            Some((f as *const Func, attrs))
        };
        // Reproduce the baseline RIR from the two accepted splices, including their
        // inline contexts and caller continuations, independently of queue ordering.
        let mut expected = caller.clone();
        let cont = expected.blocks.len();
        inline_site(&mut expected, 1, 0, &leaf, &[], &[], &|_| false, true);
        inline_site(&mut expected, cont, 0, &leaf, &[], &[], &|_| false, true);
        share_copy_ver_reads(&options, &mut expected);
        let baseline = [(0, WHY_RECURSIVE), (2, WHY_GUARD), (3, WHY_NO_BODY), (7, WHY_PATCHED_PATH), (8, WHY_PATCHED_PATH)];
        for mode in [None, Some(InlineStats::remarks()), Some(InlineStats::default())] {
            let mut stats = mode;
            let mut f = caller.clone();
            let prepared = |id| {
                assert!(!baseline.iter().any(|&(c, _)| c == id), "prepared structurally rejected callee {id}");
                None
            };
            let took = inline_calls_ordered(&options, &mut f, 0, &get, &prepared, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, stats.as_mut());
            assert_eq!(took, [(1, RULE_COST), (6, RULE_COST)]);
            assert_eq!(f.dump(), expected.dump());
            assert!(f.same_body_mapped(&mut |c| c, &expected, &mut |c| c));
            f.verify().unwrap();
            let Some(mut stats) = stats else { continue };
            let mut totals = InlineStats { remarks_only: stats.remarks_only, growth_before: Some(6),
                inlined: 2, hot_inlined: 2, ..Default::default() };
            totals.rules[RULE_COST] = 2;
            if !stats.remarks_only {
                totals.growth_after = 4;
                totals.hot_left = 6;
                for (id, why, sz) in [(0, 2, 1), (3, 1, 0), (4, 4, 1), (5, 4, 1), (7, 3, 1), (8, 3, 0)] {
                    totals.reject(if id == 3 { "fn#3".into() } else { leaf.name.clone() }, why, Some(sz));
                }
            }
            let remarks = std::mem::take(&mut stats.remarks);
            assert_eq!(stats, totals);
            let mut structural = Vec::new();
            let mut ordinary = Vec::new();
            for r in remarks {
                if matches!(r.why, WHY_GUARD | WHY_PATCHED_PATH | WHY_NO_BODY | WHY_RECURSIVE) {
                    assert_eq!((r.a, r.b), (0, 0));
                    structural.push((r.pos, r.callee, r.why, r.hot));
                } else { ordinary.push(r); }
            }
            let arity = |id| SiteRemark { pos: pos(id), callee: id, why: WHY_ARITY, hot: true, size: 1, a: 0, b: 0 };
            assert_eq!(ordinary, [arity(5), arity(4)]);
            structural.sort_unstable();
            let mut baseline_set = baseline.map(|(id, why)| (pos(id), id, why, true));
            baseline_set.sort_unstable();
            assert_eq!(structural, baseline_set);
            let mut surviving = Vec::new();
            let patched = crate::patched::exit_cover(&options, &f).0;
            let depths = relax_backend::regalloc::loop_depths(&f, &reachable(&f));
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, inst) in b.insts.iter().enumerate() {
                    let Inst::Call(Callee::Fn(id), ..) = inst else { continue };
                    let why = if f.guard_call(bi, ii) { WHY_GUARD } else if patched[bi] { WHY_PATCHED_PATH }
                        else if get(*id).is_none() { WHY_NO_BODY } else if *id == 0 { WHY_RECURSIVE } else { continue };
                    surviving.push((b.pos[ii], *id, why, depths[bi] != 0));
                }
            }
            surviving.sort_unstable();
            assert_eq!(structural, surviving, "one remark per surviving structural rejection");
        }
    }

    #[test]
    fn loop_chain_memoizes_closed_cycles() {
        let adapter = |calls: &[u32]| body1(0, &|_, _| {
            (calls.iter().map(|&c| Inst::Call(Callee::Fn(c), vec![], vec![])).collect(), vec![])
        });
        let mut kernel = body1(1, &|_, _| (vec![], vec![]));
        kernel.block();
        kernel.blocks[0].term = Term::Branch(kernel.params[0], 0, 1);
        kernel.blocks[1].term = Term::Ret(vec![]);
        // 0 <-> 1 reaches the loop in 2. DFS sees the cycle before the loop.
        // 3 <-> 4 is closed and neither node can reach a loop.
        let bodies = [adapter(&[2, 1]), adapter(&[0]), kernel, adapter(&[4]), adapter(&[3])];
        let get = |id: u32| Some((&bodies[id as usize] as *const Func, ATTR_CHAIN));
        let (mut memo, mut metas) = (FxHashMap::default(), CalleeMetas::default());
        assert!(loop_chain(0, &get, &mut memo, &mut metas));
        assert!(loop_chain(1, &get, &mut memo, &mut metas), "the unfinished branch reaches 2 through 0");
        assert!(!loop_chain(3, &get, &mut memo, &mut metas));
        assert!(!loop_chain(4, &|_| panic!("closed component was searched again"), &mut memo, &mut metas));
    }

    #[test]
    fn ancestry_tree_blocks_recursive_cycle() {
        let mut tree = AncestryTree::new(1, 1);
        tree.push_child(0, 2, 1, 4);
        tree.push_child(2, 3, 4, 7);
        for b in 5..7 {
            assert_eq!((tree.owner(b), tree.depth(b)), (3, 2));
            assert!([1, 2, 3].iter().all(|&id| tree.contains(b, id)));
            assert!(!tree.contains(b, 4));
        }
        assert_eq!((tree.owner(1), tree.depth(1)), (1, 0));
        assert_eq!((tree.owner(4), tree.depth(4)), (2, 1));
        assert!(!tree.contains(4, 3), "the continuation may call its former callee again");
    }

    #[test]
    fn arg_slot_tracker_matches_release_arg_copies() {
        // Return both an interior pointer into the argument and an address of a
        // cloned arg slot. Only the latter stays active after the first splice.
        let callee = body1(1, &|f, ps| {
            let sl = f.slot(16, 8);
            f.slots[sl as usize].arg = true;
            let (inner, local) = (f.vreg(Cls::I), f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Add, T64, inner, ps[0], 8), Inst::SlotAddr(local, sl)], vec![inner, local])
        });
        let sink = body1(3, &|_, _| (vec![], vec![]));
        for active in [true, false] {
            let mut f = Func::new("caller".into(), 0);
            let sl = f.slot(24, 8);
            let other = f.slot(8, 8);
            f.slots[sl as usize].arg = active;
            f.slots[other as usize].arg = active;
            let [addr, copy, arg, p, q, d, other_addr, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.block();
            f.block();
            fill(&mut f, 0, vec![Inst::SlotAddr(addr, sl), Inst::Mov(copy, addr),
                Inst::IBinI(IOp::Or, T64, arg, copy, 0), Inst::Call(Callee::Fn(1), vec![arg], vec![p, q])], Term::Jump(1));
            // An IBin is outside the oracle's transfer function, even for Add.
            fill(&mut f, 1, vec![Inst::IBinI(IOp::Add, T64, d, q, 8), Inst::SlotAddr(other_addr, other),
                Inst::IBin(IOp::Add, T64, sum, other_addr, d), Inst::Call(Callee::Fn(2), vec![p, d, sum], vec![])], Term::Ret(vec![]));
            let mut oracle = f.clone();
            let mut st = ArgSlotTracker::new(&f);
            let flags = |f: &Func| f.slots.iter().map(|s| s.arg).collect::<Vec<_>>();
            inline_site(&mut oracle, 0, 3, &callee, &[arg], &[p, q], &|_| false, true);
            inline_site_with_tracker(&mut f, 0, 3, &callee, &[arg], &[p, q], &|_| false, true, Some(&mut st));
            assert_eq!(flags(&f), flags(&oracle));
            assert_eq!(flags(&f), [false, active, true]);
            assert_eq!(st.live_slot(&f, d), 2, "the returned slot reaches an existing downstream block");
            assert_eq!(st.live_slot(&f, p), u32::MAX, "released slot tags cannot propagate");
            inline_site(&mut oracle, 1, 3, &sink, &[p, d, sum], &[], &|_| false, true);
            inline_site_with_tracker(&mut f, 1, 3, &sink, &[p, d, sum], &[], &|_| false, true, Some(&mut st));
            assert_eq!(flags(&f), flags(&oracle));
            assert_eq!(flags(&f), [false, active, false]);
            assert_eq!(st.active_arg_slots, u32::from(active));
            f.verify().unwrap();
        }
    }

    /// A one-block body of `params` integer parameters: `make` gives its instructions and what
    /// it returns.
    fn body1(params: usize, make: &dyn Fn(&mut Func, &[VReg]) -> (Vec<Inst>, Vec<VReg>)) -> Func {
        let mut f = Func::new("summarized".into(), 0);
        let ps: Vec<VReg> = (0..params).map(|_| f.vreg(Cls::I)).collect();
        f.params = ps.clone();
        let b0 = f.block();
        let (insts, ret) = make(&mut f, &ps);
        f.rets = ret.iter().map(|v| f.vregs[v.0 as usize]).collect();
        fill(&mut f, b0, insts, Term::Ret(ret));
        f.verify().unwrap();
        f
    }

    fn summary(f: &Func) -> IpSummary {
        summarize_body(f, &|_| IpSummary::UNKNOWN, &|_| IpSummary::UNKNOWN, &|_| false)
    }

    #[test]
    fn nocapture_checks_local_escapes_before_calling_out() {
        let f = body1(65, &|f, p| {
            let (ptr, val) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let word = Mem::Int(8, false);
            (vec![
                Inst::Call(Callee::Fn(7), vec![p[0], p[2], p[63]], vec![]),
                Inst::IBinI(IOp::Add, T64, ptr, p[0], 8),
                Inst::Call(Callee::Fn(7), vec![ptr, p[2], p[63]], vec![]),
                Inst::Sel(val, p[1], p[2], p[3]),
                Inst::Store(word, p[1], 0, val),
                Inst::AtomicStore(word, AtomOrd::Relaxed, p[1], p[4]),
                Inst::Call(Callee::Indirect(p[5]), vec![], vec![]),
                Inst::Call(Callee::Fn(8), vec![p[64]], vec![]),
            ], vec![p[63]])
        });
        let (escaped, calls) = params_nocapture_local(&f);
        assert_eq!(escaped, (1 << 63) | 0b111100);
        assert_eq!(calls, [(0, Callee::Fn(7), 0)]);
        for k in 0..64 {
            let local = escaped & (1 << k) == 0;
            assert_eq!(param_nocapture(&f, k, &|_, _| true), local);
            assert_eq!(param_nocapture(&f, k, &|_, _| false), local && !calls.iter().any(|e| e.0 == k));
        }
        for k in [2, 3, 4, 5, 63] {
            assert!(!param_nocapture(&f, k, &|_, _| panic!("escaped parameter {k}")));
        }
        let count = std::cell::Cell::new(0);
        assert!(param_nocapture(&f, 0, &|c, j| {
            count.set(count.get() + 1);
            c == &Callee::Fn(7) && j == 0
        }));
        assert_eq!(count.get(), 1);
        assert!(!param_nocapture(&f, 64, &|_, _| false));
        assert!(param_nocapture(&f, 64, &|c, j| c == &Callee::Fn(8) && j == 0));
        assert!(!param_nocapture(&f, 65, &|_, _| true));
    }

    #[test]
    fn extent_query_defers_calls_and_follows_returned_pointers() {
        let mut f = body1(2, &|f, p| {
            let x = f.vreg(Cls::I);
            (vec![
                Inst::Call(Callee::Fn(7), vec![p[0]], vec![x]),
                Inst::Call(Callee::Fn(7), vec![p[0]], vec![]),
                Inst::Store(Mem::Int(8, false), p[1], 0, p[0]),
            ], vec![])
        });
        assert_eq!(param_escape(&f, 0, &|_, _| panic!("local escape")), None);
        let Inst::Call(_, _, ref rets) = f.blocks[0].insts[0] else { unreachable!() };
        let x = rets[0];
        f.blocks[0].insts[2] = Inst::Store(Mem::Int(8, false), f.params[1], 0, x);
        let count = std::cell::Cell::new(0);
        assert_eq!(param_escape(&f, 0, &|_, _| {
            count.set(count.get() + 1);
            Some((true, None))
        }), None);
        assert_eq!(count.get(), 1);
        assert_eq!(param_escape(&f, 0, &|_, _| Some((false, None))), Some((false, None)));
    }

    #[test]
    fn nocapture_unions_origins_across_definitions_and_guarded_calls() {
        let mut f = body1(3, &|f, p| {
            let x = f.vreg(Cls::I);
            (vec![
                Inst::Mov(x, p[0]),
                Inst::Call(Callee::Fn(7), vec![x], vec![]),
                Inst::Mov(x, p[1]),
                Inst::Call(Callee::Fn(7), vec![x], vec![]),
            ], vec![])
        });
        let check = |f: &Func, mask| summarize_body(f,
            &|_| IpSummary { nocapture_mask: mask, ..IpSummary::UNKNOWN },
            &|_| IpSummary::UNKNOWN, &|_| true).nocapture_mask;
        assert_eq!(check(&f, 0), 0b100);
        assert_eq!(check(&f, 1), 0b111);
        f.guard_calls.push((0, 7));
        assert_eq!(check(&f, 1), 0b100);
        assert!(!param_nocapture(&f, 1, &|_, _| true));
    }

    #[test]
    fn summarize_body_classifies_pure_readonly_atomic_and_trapping() {
        // Why: the passes move, merge and remove calls on a callee's summary alone, so each flag
        // must be cleared by everything that breaks it: memory other than the body's own frame,
        // atomics, loops, traps, unwinding, and a result written to the caller's buffer.
        const ALL: u16 = IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN | IP_SPECULATABLE;
        // arithmetic over a value kept in the body's own stack slot
        let f = body1(1, &|f, p| {
            let (a, y, z) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let s = f.slot(8, 8);
            (vec![Inst::SlotAddr(a, s), Inst::Store(Mem::Int(8, false), a, 0, p[0]), Inst::Load(Mem::Int(8, false), y, a, 0), Inst::IBinI(IOp::Add, T64, z, y, 1)], vec![z])
        });
        assert_eq!(summary(&f).flags, ALL, "frame-only arithmetic");
        // the same access past the slot's end is not the body's own memory
        let f = body1(1, &|f, p| {
            let (a, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let s = f.slot(8, 8);
            (vec![Inst::SlotAddr(a, s), Inst::Store(Mem::Int(8, false), a, 8, p[0]), Inst::Load(Mem::Int(8, false), y, a, 0)], vec![y])
        });
        assert_eq!(summary(&f).flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN, "a store past the slot");
        // a load through a pointer parameter
        let f = body1(1, &|f, p| {
            let v = f.vreg(Cls::I);
            (vec![Inst::Load(Mem::Int(8, false), v, p[0], 0)], vec![v])
        });
        let s = summary(&f);
        assert_eq!(s.flags, IP_VALID | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN, "a load from a parameter");
        assert_eq!(s.nocapture_mask, 1, "the pointer is only a load base");
        // a store through it
        let f = body1(2, &|_, p| (vec![Inst::Store(Mem::Int(8, false), p[0], 0, p[1])], vec![]));
        let s = summary(&f);
        assert_eq!(s.flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN, "a store through a parameter");
        assert_eq!(s.nocapture_mask, 1, "the base is not kept; the stored value is");
        for i in [
            |d: VReg, p: VReg| Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Acquire, d, p),
            |d: VReg, p: VReg| Inst::VStoreX(p, p, 0, 0, d),
            |d: VReg, _: VReg| Inst::TlsAddr(d, Sym::new(3)),
        ] {
            let f = body1(1, &|f, p| {
                let d = f.vreg(Cls::I);
                let x = i(d, p[0]);
                let d = if matches!(x, Inst::VStoreX(..)) { f.vregs[d.0 as usize] = Cls::V128; None } else { Some(d) };
                (vec![x], d.into_iter().collect())
            });
            let s = summary(&f);
            let tls = matches!(f.blocks[0].insts[0], Inst::TlsAddr(..));
            assert_eq!(s.flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN | if tls { IP_READONLY } else { 0 }, "{:?}", f.blocks[0].insts[0]);
        }
        let f = body1(0, &|_, _| (vec![Inst::Coverage { word: 0, mask: 1, disabled: Sym::new(4) }], vec![]));
        assert_eq!(summary(&f).flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN, "a coverage probe is an effect");
        // a side-effect-free loop: it may never return
        let mut f = Func::new("spin".into(), 0);
        let (x, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![x];
        f.rets = vec![Cls::I];
        let (b0, b1, b2) = (f.block(), f.block(), f.block());
        fill(&mut f, b0, vec![], Term::Jump(b1));
        fill(&mut f, b1, vec![Inst::ICmpI(Cond::Lt, false, c, x, 5)], Term::Branch(c, b1, b2));
        fill(&mut f, b2, vec![], Term::Ret(vec![x]));
        f.verify().unwrap();
        assert_eq!(summary(&f).flags, IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND, "a loop");
        // divisions: by a parameter, and by constants
        let div = |make: &dyn Fn(VReg, VReg, VReg) -> Inst| {
            summary(&body1(2, &|f, p| {
                let d = f.vreg(Cls::I);
                (vec![make(d, p[0], p[1])], vec![d])
            }))
            .flags
        };
        const NOSPEC: u16 = ALL & !IP_SPECULATABLE;
        assert_eq!(div(&|d, x, y| Inst::IBin(IOp::Div, T64, d, x, y)), NOSPEC, "a division by a parameter may trap");
        assert_eq!(div(&|d, x, _| Inst::IBinI(IOp::Rem, T64, d, x, 0)), NOSPEC, "by zero");
        assert_eq!(div(&|d, x, _| Inst::IBinI(IOp::Div, S64, d, x, -1)), NOSPEC, "signed MIN / -1 traps");
        assert_eq!(div(&|d, x, _| Inst::IBinI(IOp::Div, S64, d, x, 3)), ALL, "a signed division by 3 cannot");
        assert_eq!(div(&|d, x, _| Inst::IBinI(IOp::Div, T64, d, x, -1)), ALL, "nor an unsigned one by u64::MAX");
        let konst_div = body1(1, &|f, p| {
            let (k, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
            (vec![Inst::Iconst(k, 7), Inst::IBin(IOp::Rem, S64, d, p[0], k)], vec![d])
        });
        assert_eq!(summary(&konst_div).flags, ALL, "a divisor register that holds a constant");
        // the source's own word (`RelaxHints::PURE`) over a body that stores and may panic
        let mut f = body1(2, &|_, p| (vec![Inst::Store(Mem::Int(8, false), p[0], 0, p[1]), Inst::Call(Callee::Fn(9), vec![], vec![])], vec![]));
        assert_eq!(summary(&f).flags, IP_VALID, "unhinted: a store and an unknown call");
        f.hints = relax_base::hints::RelaxHints::PURE;
        assert_eq!(summary(&f).flags, IP_VALID | IP_PURE | IP_READONLY | IP_WILLRETURN, "the hint gives pure, readonly and willreturn; the panic still unwinds, so nothing speculates it");
        // a result returned in memory is written to the caller's buffer, hint or not
        f.sret = Some(f.params[0]);
        assert_eq!(summary(&f).flags, IP_VALID | IP_WILLRETURN, "an sret body is never pure or readonly");
        // calls: the callee's summary carries over, a guarded copy's slow call is unknown
        let caller = |c: Callee| body1(1, &|f, p| {
            let r = f.vreg(Cls::F64);
            (vec![Inst::Call(c.clone(), vec![p[0]], vec![r])], vec![])
        });
        let sub = |id: u32| if id == 3 { IpSummary { flags: ALL, ..IpSummary::UNKNOWN } } else { IpSummary::UNKNOWN };
        let with = |f: &Func| summarize_body(f, &sub, &|_| IpSummary::UNKNOWN, &|id| id == 3).flags;
        let mut f = caller(Callee::Fn(3));
        assert_eq!(with(&f), ALL, "only a speculatable callee");
        f.guard_calls = vec![(0, 3)];
        assert_eq!(with(&f), IP_VALID | IP_NOUNWIND, "the slow call of a guarded copy");
        assert_eq!(with(&caller(Callee::Fn(4))), IP_VALID, "an unknown callee that may unwind");
        let sig = |math: bool| Box::new(CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false))], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math });
        assert_eq!(with(&caller(Callee::CHost(Sym::new(5), sig(true)))), ALL, "a libm math function");
        assert_eq!(with(&caller(Callee::CHost(Sym::new(5), sig(false)))), IP_VALID | IP_NOUNWIND, "any other C function");
        assert_eq!(with(&caller(Callee::Indirect(VReg(0)))), IP_VALID, "a call through a pointer");
    }

    #[test]
    fn summarize_body_unreachable_and_resume_are_not_speculatable_or_willreturn() {
        use relax_base::hints::RelaxHints;
        use relax_backend::passes::{dce, licm};

        const TRAP: u16 = IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND;
        let mut trap = Func::new("trap".into(), 7);
        let entry = trap.block();
        fill(&mut trap, entry, vec![], Term::Unreachable);
        for rets in [vec![], vec![Cls::I]] {
            trap.rets = rets;
            for hints in [RelaxHints::default(), RelaxHints::PURE] {
                trap.hints = hints;
                assert_eq!(summary(&trap).flags, TRAP, "no reachable return, even with a pure hint");
            }
        }
        let leaf = summary(&trap);
        let mut wrapper = Func::new("wrapper".into(), 8);
        wrapper.rets = vec![Cls::I];
        let entry = wrapper.block();
        fill(&mut wrapper, entry, vec![Inst::Call(Callee::Fn(7), vec![], vec![])], Term::Unreachable);
        let wrapper_summary = |f: &Func| summarize_body(f, &|id| { assert_eq!(id, 7); leaf }, &|_| IpSummary::UNKNOWN, &|id| id == 7);
        let wrapped = wrapper_summary(&wrapper);
        assert_eq!(wrapped.flags, TRAP, "closure calling the trap");
        wrapper.rets.clear();
        wrapper.blocks[entry as usize].term = Term::Ret(vec![]);
        assert_eq!(wrapper_summary(&wrapper).flags, TRAP, "the callee alone prevents speculation and deletion");

        let mut f = body1(1, &|_, p| (vec![], vec![p[0]]));
        let p = f.params[0];
        let (ret, cold) = (f.block(), f.block());
        fill(&mut f, cold, vec![], Term::Unreachable);
        fill(&mut f, ret, vec![], Term::Ret(vec![p]));
        let dead = summary(&f);
        assert!(dead.is_willreturn() && dead.is_speculatable(), "dead trap after return: {dead:?}");
        f.blocks[0].term = Term::Branch(p, ret, cold);
        assert_eq!(summary(&f).flags, TRAP, "conditional trap");
        f.hints = RelaxHints::PURE;
        assert_eq!(summary(&f).flags, TRAP | IP_WILLRETURN, "the hint cannot make the trap speculatable");
        f.hints = RelaxHints::default();
        f.blocks[cold as usize].term = Term::Resume;
        assert_eq!(summary(&f).flags, TRAP & !IP_NOUNWIND, "the other path resumes unwinding");

        // An invariant call with an unused result, executed only on the loop's cold edge.
        let mut f = Func::new("loop".into(), 9);
        let (again, v) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(again);
        let (pre, header, cold, exit) = (f.block(), f.block(), f.block(), f.block());
        fill(&mut f, pre, vec![], Term::Jump(header));
        fill(&mut f, header, vec![], Term::Branch(again, cold, exit));
        fill(&mut f, cold, vec![Inst::Call(Callee::Fn(8), vec![], vec![v])], Term::Jump(header));
        fill(&mut f, exit, vec![], Term::Ret(vec![]));
        f.call_summaries.push((8, wrapped));
        f.verify().unwrap();
        let has_call = |f: &Func, b: u32| f.blocks[b as usize].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(8), ..)));
        licm(&relax_session::Options::default(), &mut f);
        assert!(!has_call(&f, pre) && has_call(&f, cold), "LICM must keep the trap conditional");
        dce(&mut f);
        assert!(has_call(&f, cold), "DCE must keep the call even though its result is unused");

        for (cls, size, fits) in [(Cls::V128, 16, true), (Cls::V256, 16, false), (Cls::V256, 32, true), (Cls::V512, 32, false), (Cls::V512, 64, true)] {
            for store in [false, true] {
                let mut f = Func::new("vector_access".into(), 0);
                let (addr, v) = (f.vreg(Cls::I), f.vreg(cls));
                let slot = f.slot(size, 16);
                let entry = f.block();
                let access = if store {
                    f.params.push(v);
                    Inst::VStore(addr, 0, v)
                } else {
                    Inst::VLoad(v, addr, 0)
                };
                fill(&mut f, entry, vec![Inst::SlotAddr(addr, slot), access], Term::Ret(vec![]));
                let s = summary(&f);
                assert_eq!((s.is_pure(), s.is_readonly(), s.is_speculatable()), (fits, fits || !store, fits), "{cls:?}, {size} bytes, store={store}");
            }
        }
    }

    #[test]
    fn summarize_body_return_range_and_nonnull() {
        // Why: a caller drops a bounds check or a null test on what the summary says of the
        // callee's result, so the range must cover every return and the non-null fact must hold
        // of every definition of every returned value.
        let rr = |f: &Func| {
            let s = summary(f);
            (s.return_range(), s.is_nonnull_ret())
        };
        let f = body1(1, &|f, p| {
            let c = f.vreg(Cls::I);
            (vec![Inst::ICmpI(Cond::Lt, false, c, p[0], 5)], vec![c])
        });
        assert_eq!(rr(&f), (Some((1, 0, 1)), false), "a bool");
        let f = body1(1, &|f, p| {
            let (m, r) = (f.vreg(Cls::I), f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::And, T64, m, p[0], 15), Inst::Mov(r, m)], vec![r])
        });
        assert_eq!(rr(&f), (Some((1, 0, 15)), false), "`x & 15`, through a copy");
        let f = body1(1, &|_, p| (vec![], vec![p[0]]));
        assert_eq!(rr(&f), (None, false), "a parameter returned as it came");
        // a right shift by a constant below the type's width bounds the result; the backends mask
        // an immediate count to the width, so `u32 >> 32` is the value as it came
        let shr = |it: IntTy, k: i64| {
            rr(&body1(1, &|f, p| {
                let r = f.vreg(Cls::I);
                (vec![Inst::IBinI(IOp::Shr, it, r, p[0], k)], vec![r])
            }))
            .0
        };
        let t32 = IntTy { bits: 32, signed: false };
        assert_eq!(shr(t32, 31), Some((1, 0, 1)), "`u32 >> 31`");
        assert_eq!(shr(t32, 32), None, "`u32 >> 32` is not zero");
        assert_eq!(shr(t32, 40), None, "nor a larger count");
        assert_eq!(shr(T64, 63), Some((1, 0, 1)), "`u64 >> 63`");
        assert_eq!(shr(IntTy { bits: 8, signed: false }, 8), None, "`u8 >> 8`");
        // two returns: the range is their union, non-null only when both are
        let two = |a: i64, b: i64| {
            let mut f = Func::new("two".into(), 0);
            let (x, ra, rb) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params = vec![x];
            f.rets = vec![Cls::I];
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            fill(&mut f, b0, vec![], Term::Branch(x, b1, b2));
            fill(&mut f, b1, vec![Inst::Iconst(ra, a)], Term::Ret(vec![ra]));
            fill(&mut f, b2, vec![Inst::Iconst(rb, b)], Term::Ret(vec![rb]));
            f.verify().unwrap();
            rr(&f)
        };
        assert_eq!(two(3, 300), (Some((2, 3, 300)), true), "3 or 300");
        assert_eq!(two(0, 1), (Some((1, 0, 1)), false), "0 or 1: bounded, and maybe null");
        assert_eq!(two(1, -1), (Some((8, 1, u64::MAX)), true), "1 or -1: the register's whole value counts");
        // a vreg with two definitions: one of them unbounded
        let f = body1(1, &|f, p| {
            let r = f.vreg(Cls::I);
            (vec![Inst::Iconst(r, 4), Inst::IBin(IOp::Add, T64, r, r, p[0])], vec![r])
        });
        assert_eq!(rr(&f), (None, false), "one unbounded definition leaves the value unknown");
        // addresses, and loads lowering marked
        let f = body1(0, &|f, _| {
            let a = f.vreg(Cls::I);
            let s = f.slot(8, 8);
            (vec![Inst::SlotAddr(a, s)], vec![a])
        });
        assert_eq!(rr(&f), (None, true), "a slot's address");
        let load = |bytes: u8, nonnull: bool, ranged: Option<(u64, u64)>| {
            let mut f = body1(1, &|f, p| {
                let d = f.vreg(Cls::I);
                (vec![Inst::Load(Mem::Int(bytes, false), d, p[0], 0)], vec![d])
            });
            let d = VReg(1);
            if nonnull {
                f.nonnull = vec![d];
            }
            f.ranged = ranged.map(|(lo, hi)| (d, bytes, lo, hi)).into_iter().collect();
            rr(&f)
        };
        assert_eq!(load(8, true, None), (None, true), "a load of a field that cannot be null");
        assert_eq!(load(8, false, None), (None, false), "any other pointer-sized load");
        assert_eq!(load(4, false, Some((0, 0x10FFFF))), (Some((4, 0, 0x10FFFF)), false), "a char");
        assert_eq!(load(1, false, None), (Some((1, 0, 255)), false), "a byte");
        // a callee's result carries its facts; a guarded copy's slow call carries none
        let sub = |id: u32| if id == 3 { IpSummary { flags: IP_VALID | IP_NONNULL_RET | IP_HAS_RANGE, ret_bytes: 1, ret_lo: 1, ret_hi: 9, ..IpSummary::UNKNOWN } } else { IpSummary::UNKNOWN };
        let mut f = body1(0, &|f, _| {
            let r = f.vreg(Cls::I);
            (vec![Inst::Call(Callee::Fn(3), vec![], vec![r])], vec![r])
        });
        let s = summarize_body(&f, &sub, &|_| IpSummary::UNKNOWN, &|_| true);
        assert_eq!((s.return_range(), s.is_nonnull_ret()), (Some((1, 1, 9)), true), "the callee's own result");
        f.guard_calls = vec![(0, 3)];
        let s = summarize_body(&f, &sub, &|_| IpSummary::UNKNOWN, &|_| true);
        assert_eq!((s.return_range(), s.is_nonnull_ret()), (None, false), "a patched body's result");
        // an sret body has no result to speak of
        let mut f = body1(1, &|f, p| {
            let c = f.vreg(Cls::I);
            (vec![Inst::ICmpI(Cond::Lt, false, c, p[0], 5)], vec![c])
        });
        f.sret = Some(f.params[0]);
        assert_eq!(rr(&f), (None, false), "sret");
        // inlining a body merges its summaries into the host's, sorted, by `IpSummary::meet`
        let a = IpSummary { flags: IP_VALID | IP_PURE | IP_READONLY | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b11, ret_lo: 2, ret_hi: 5, ..IpSummary::UNKNOWN };
        let b = IpSummary { flags: IP_VALID | IP_READONLY | IP_NOUNWIND | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b10, ret_lo: 4, ret_hi: 9, ..IpSummary::UNKNOWN };
        assert_eq!(a.meet(b), IpSummary { flags: IP_VALID | IP_READONLY | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b10, ret_lo: 2, ret_hi: 9, ..IpSummary::UNKNOWN });
        assert_eq!(a.meet(IpSummary { ret_bytes: 2, ..b }).return_range(), None, "ranges of two widths: none");
        let callee = {
            let mut c = body1(1, &|f, p| {
                let r = f.vreg(Cls::I);
                (vec![Inst::Call(Callee::Fn(2), vec![p[0]], vec![r])], vec![r])
            });
            c.call_summaries = vec![(2, b), (7, a)];
            c
        };
        let mut host = body1(1, &|f, p| {
            let r = f.vreg(Cls::I);
            (vec![Inst::Call(Callee::Fn(1), vec![p[0]], vec![r])], vec![r])
        });
        host.call_summaries = vec![(2, a), (9, a)];
        inline_site(&mut host, 0, 0, &callee, &[VReg(0)], &[VReg(1)], &|_| false, true);
        host.verify().unwrap();
        assert_eq!(host.call_summaries, vec![(2, a.meet(b)), (7, a), (9, a)]);
    }

    fn slot_copy_fixture(ret: bool) -> (Func, [VReg; 5]) {
        let mut f = Func::new("slot_copy".into(), 0);
        let (sa, sb) = (f.slot(16, 8), f.slot(24, 8));
        f.slots[sa as usize].ret = ret;
        let regs = std::array::from_fn(|_| f.vreg(Cls::I));
        let [a, b, k, x, y] = regs;
        f.params.push(k);
        f.rets = vec![Cls::I, Cls::I];
        f.block();
        f.blocks[0].insts = vec![
            Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb),
            if ret { Inst::Call(Callee::Fn(7), vec![a], vec![]) } else { Inst::Store(Mem::Int(8, false), a, 0, k) },
            Inst::Copy(b, a, 16),
            Inst::Load(Mem::Int(8, false), x, b, 0), Inst::Load(Mem::Int(8, false), y, b, 8),
        ];
        f.blocks[0].term = Term::Ret(vec![x, y]);
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        (f, regs)
    }

    #[test]
    fn size_forwards_four_stores_only_for_a_single_read() {
        let (mut f, [a, b, k, x, _]) = slot_copy_fixture(false);
        f.blocks[0].insts.splice(2..3, (0..4).map(|i| Inst::Store(Mem::Int(4, false), a, i * 4, k)));
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        let mut shared = f.clone();
        shared.blocks[0].insts.push(Inst::Load(Mem::Int(4, false), x, a, 0));
        shared.blocks[0].pos.push(0);
        assert!(!stores_for_copies_limited(&mut shared, 16, 4, true, None));
        assert!(!stores_for_copies_limited(&mut f, 16, 3, true, None));
        assert!(stores_for_copies_limited(&mut f, 16, 4, true, None));
        assert!(dead_slot_stores(&mut f));
        let insts = &f.blocks[0].insts;
        assert_eq!(insts.len(), f.blocks[0].pos.len());
        assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Store(_, d, ..) if *d == b)).count(), 4);
        assert!(!insts.iter().any(|i| matches!(i, Inst::Store(_, d, ..) if *d == a)));
    }

    #[test]
    fn dead_slot_stores_refresh_backedges_and_keep_cross_word_reads() {
        let mut f = Func::new("loop_store".into(), 0);
        let s = f.slot(128, 8);
        let [base, cond, x] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(cond);
        f.rets.push(Cls::I);
        for _ in 0..5 { f.block(); }
        let m = Mem::Int(8, false);
        f.blocks[0].insts = vec![Inst::SlotAddr(base, s), Inst::Store(m, base, 60, cond)];
        f.blocks[0].pos = vec![1, 2];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Load(m, x, base, 60)];
        f.blocks[1].pos = vec![3];
        f.blocks[1].term = Term::Branch(cond, 2, 3);
        f.blocks[2].insts = vec![
            Inst::Store(m, base, 60, cond), Inst::Store(m, base, 60, x),
            Inst::Store(m, base, 12, x), Inst::Store(m, base, 80, x),
        ];
        f.blocks[2].pos = vec![4, 5, 6, 7];
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret(vec![x]);
        f.blocks[4].insts = vec![Inst::Store(m, base, 60, cond)];
        f.blocks[4].pos = vec![8];
        f.blocks[4].term = Term::Jump(4);
        assert!(dead_slot_stores(&mut f));
        assert_eq!(f.blocks[0].pos, [1, 2]);
        assert_eq!(f.blocks[2].pos, [5]);
        assert!(matches!(f.blocks[2].insts[..], [Inst::Store(_, _, 60, v)] if v == x));
        assert_eq!(f.blocks[4].pos, [8]);
        assert!(!dead_slot_stores(&mut f));
    }

    #[test]
    fn slot_chunk_masks_match_byte_ranges() {
        for a in [0, 1, 31, 63, 64, 65, 127, 128, 191, 192] {
            for b in a..=192 {
                let mut words = [0; 3];
                slot_set(&mut words, a, b);
                assert_eq!(slot_any(&words, a, b), a < b);
                for i in 0..192 {
                    assert_eq!(words[i / 64] >> (i % 64) & 1 != 0, (a..b).contains(&i));
                }
                slot_clear(&mut words, a, b);
                assert_eq!(words, [0; 3]);
            }
        }
    }

    #[test]
    fn slot_cleanup_shared_scan_and_feature_mask_match_legacy() {
        use FuncFeatureMask as Mask;
        let opts = relax_session::Options::default();
        for ret in [false, true] {
            let (mut f, [a, _, k, _, _]) = slot_copy_fixture(ret);
            let expected = Mask::HAS_SLOTS | Mask::HAS_SLOT_COPY | if ret { Mask::HAS_CALL } else { 0 };
            assert_eq!(Mask::scan(&f).0, expected);
            let mut plain = f.clone();
            let mut scan = None;
            macro_rules! compare {
                ($pass:ident, $cached:ident $(, $before:expr)? ; $($after:expr),*) => {{
                    let view = scan.get_or_insert_with(|| slot_scan(&f));
                    let changed = $cached($($before,)? &mut f, $($after,)* Some(view));
                    assert_eq!(changed, $pass($($before,)? &mut plain $(, $after)*), stringify!($pass));
                    assert_eq!(f.dump(), plain.dump(), stringify!($pass));
                    if changed { scan = None; }
                }};
            }
            compare!(dead_slot_stores, dead_slot_stores_with_scan;);
            compare!(forward_slot_dests, forward_slot_dests_with_scan;);
            compare!(forward_slot_dests_x, forward_slot_dests_x_with_scan, &opts; 32);
            compare!(coalesce_slot_copies, coalesce_slot_copies_with_scan; true);
            compare!(split_wide_slot_accesses, split_wide_slot_accesses_with_scan;);
            compare!(sroa_post_inline, sroa_post_inline_with_scan;);
            compare!(forward_slot_copies, forward_slot_copies_with_scan;);
            compare!(forward_slot_loads, forward_slot_loads_with_scan;);
            drop(scan);
            simplify_fold_dce(&mut f, None, true);
            simplify_fold_dce(&mut plain, None, true);
            assert_eq!(f.dump(), plain.dump());
            f.verify().unwrap();

            let (mut f, _) = slot_copy_fixture(ret);
            let fp = f.vreg(Cls::F32);
            let vec = f.vreg(Cls::V128);
            f.blocks[0].insts.extend([
                Inst::Fconst(fp, 0, false), Inst::VSplat(vec, fp), Inst::Iconst(k, 2),
                Inst::Store(Mem::Int(4, false), a, 0, k),
            ]);
            f.blocks[0].term = Term::Jump(0);
            assert_eq!(Mask::scan(&f).0, expected | Mask::HAS_LOOP | Mask::HAS_FLOAT | Mask::HAS_VEC
                | Mask::HAS_BYTE_STORE | Mask::HAS_MULTI_DEF);
        }
    }

    #[test]
    fn slot_copies_forward_private_and_single_call_result_slots() {
        for ret in [false, true] {
            let (mut f, [a, b, _, _, _]) = slot_copy_fixture(ret);
            let scan = slot_scan(&f);
            assert_eq!(scan.esc[0], ret); // other slot passes still see the call escape
            assert_eq!(scan.ret_call[0], ret.then_some((0, 2)));
            let mut expected = f.blocks[0].insts.clone();
            expected.remove(3);
            expected[1] = Inst::SlotAddr(b, 0);
            assert!(forward_slot_copies(&mut f));
            assert_eq!(f.blocks[0].insts, expected);
            let scan = slot_scan(&f);
            assert_eq!(scan.vs[a.0 as usize], (0, 0));
            assert_eq!(scan.vs[b.0 as usize], (0, 0));
            assert!(f.blocks[0].insts.iter().filter_map(|i| match i {
                Inst::Load(_, _, base, _) => Some(scan.vs[base.0 as usize].0),
                _ => None,
            }).all(|s| s == 0));
            assert_eq!(f.blocks[0].insts.len(), f.blocks[0].pos.len());
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_keep_a_result_passed_to_two_calls() {
        let (mut f, [a, _, _, _, _]) = slot_copy_fixture(true);
        // Two calls before the copy: this must reject even though neither dirties a read.
        f.blocks[0].insts.insert(3, Inst::Call(Callee::Fn(8), vec![a], vec![]));
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        let before = f.blocks[0].insts.clone();
        assert!(!forward_slot_copies(&mut f));
        assert_eq!(f.blocks[0].insts, before);
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_forward_only_the_prefix_with_a_tail_store() {
        let (mut f, [a, b, k, x, y]) = slot_copy_fixture(false);
        f.blocks[0].insts.insert(4, Inst::Store(Mem::Int(8, false), b, 16, k));
        f.blocks[0].insts[6] = Inst::Load(Mem::Int(8, false), y, b, 16);
        // A source write after the forwarded read must not block the remaining tail read.
        f.blocks[0].insts.insert(6, Inst::Store(Mem::Int(8, false), a, 0, k));
        f.blocks[0].pos = (0..f.blocks[0].insts.len() as u64).collect();
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[b.0 as usize], (1, 0));
        for (i, &pos) in f.blocks[0].insts.iter().zip(&f.blocks[0].pos) {
            match i {
                Inst::Load(_, d, base, off) if *d == x => {
                    assert_eq!((scan.vs[base.0 as usize], *off, pos), ((0, 0), 0, 5));
                }
                Inst::Load(_, d, base, off) if *d == y => {
                    assert_eq!((scan.vs[base.0 as usize], *off, pos), ((1, 0), 16, 7));
                }
                Inst::SlotAddr(_, 0) if pos != 0 => assert_eq!(pos, 5),
                Inst::Store(_, base, 16, _) => assert_eq!(scan.vs[base.0 as usize], (1, 0)),
                Inst::Copy(..) => panic!("prefix copy survived"),
                _ => {}
            }
        }
        assert_eq!(f.blocks[0].insts.len(), f.blocks[0].pos.len());
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_keep_an_overwritten_prefix() {
        let (mut f, [_, b, k, _, _]) = slot_copy_fixture(false);
        f.blocks[0].insts.insert(4, Inst::Store(Mem::Int(8, false), b, 8, k));
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        let before = f.blocks[0].insts.clone();
        assert!(!forward_slot_copies(&mut f));
        assert_eq!(f.blocks[0].insts, before);
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_require_a_refresh_on_dirty_backedges() {
        for bypass in [false, true] {
            let (mut f, [a, _, k, x, y]) = slot_copy_fixture(false);
            for _ in 0..4 { f.block(); }
            let reads = f.blocks[0].insts.split_off(4);
            let copy = f.blocks[0].insts.pop().unwrap();
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts.push(copy);
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].insts = reads;
            f.blocks[2].term = Term::Jump(3);
            f.blocks[3].insts = vec![Inst::Store(Mem::Int(8, false), a, 0, k), Inst::Store(Mem::Int(8, false), a, 8, k)];
            f.blocks[3].term = Term::Branch(k, if bypass { 2 } else { 1 }, 4);
            f.blocks[4].term = Term::Ret(vec![x, y]);
            for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
            f.verify().unwrap();
            assert_eq!(forward_slot_copies(&mut f), !bypass);
            assert_eq!(f.blocks[1].insts.is_empty(), !bypass);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_load_read_counts_handle_inserted_addresses_and_terminal_escapes() {
        let (mut f, [a, b, k, x, _]) = slot_copy_fixture(false);
        f.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), b, 0, k));
        f.blocks[0].pos = (0..7).collect();
        let mut terminal = f.clone();
        let sc = slot_scan(&f);
        assert!(forward_slot_loads_with_scan(&mut f, Some(&sc)));
        assert!(f.blocks[0].insts.contains(&Inst::Mov(x, k)));
        assert!(f.blocks[0].insts.contains(&Inst::Store(Mem::Int(8, false), a, 0, k)));
        assert_eq!(f.blocks[0].pos, [0, 1, 2, 4, 5, 5]);
        assert_eq!(slot_scan(&f).reads, [1, 0]);
        f.verify().unwrap();

        terminal.blocks[0].insts.push(Inst::Call(Callee::Fn(7), vec![b], vec![]));
        terminal.blocks[0].pos.push(7);
        terminal.blocks[0].term = Term::Unreachable;
        let sc = slot_scan_inner(&terminal, true);
        assert!(forward_slot_loads_with_scan(&mut terminal, Some(&sc)));
        assert!(terminal.blocks[0].insts.contains(&Inst::Store(Mem::Int(8, false), b, 0, k)));
        terminal.verify().unwrap();
    }

    #[test]
    fn forwarded_slot_loads_respect_local_walk_and_plain_sources() {
        for gap in [95, 96] {
            let (mut f, [a, _, k, x, y]) = slot_copy_fixture(false);
            f.blocks[0].insts.truncate(3);
            f.blocks[0].insts.extend((0..gap).map(|_| Inst::Iconst(y, 0)));
            f.blocks[0].insts.push(Inst::Load(Mem::Int(8, false), x, a, 0));
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            assert_eq!(forward_slot_loads(&mut f), gap == 95);
            assert_eq!(f.blocks[0].insts.last() == Some(&Inst::Mov(x, k)), gap == 95);
            f.verify().unwrap();
        }
        for redefine in [false, true] {
            let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
            f.blocks[0].insts[3] = Inst::Copy(b, k, 16);
            if redefine { f.blocks[0].insts.insert(4, Inst::Iconst(k, 0)); }
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            assert_eq!(forward_slot_loads(&mut f), !redefine);
            assert_eq!(f.blocks[0].insts.contains(&Inst::Load(Mem::Int(8, false), x, k, 0)), !redefine);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_keep_reads_after_a_source_write() {
        for ret in [false, true] {
            for partial in [false, true] {
                let (mut f, [a, b, k, _, _]) = slot_copy_fixture(ret);
                if ret {
                    // Move the sole result-buffer call between the copy and the read.
                    f.blocks[0].insts.swap(2, 3);
                } else {
                    f.blocks[0].insts.insert(4, Inst::Store(Mem::Int(8, false), a, 0, k));
                }
                if partial { f.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), b, 16, k)); }
                f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
                let before = f.blocks[0].insts.clone();
                assert!(!forward_slot_copies(&mut f));
                assert_eq!(f.blocks[0].insts, before);
                f.verify().unwrap();
            }
        }
    }

    #[test]
    fn slot_copies_keep_noncall_escapes_and_unmarked_call_buffers() {
        for escape in 0..4 {
            let (mut f, [a, _, k, _, _]) = slot_copy_fixture(true);
            match escape {
                0 => f.slots[0].ret = false,
                1 => f.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), k, 0, a)),
                2 => {
                    let cmp = f.vreg(Cls::I);
                    f.blocks[0].insts.push(Inst::ICmpI(Cond::Eq, false, cmp, a, 0));
                }
                _ => f.blocks[0].term = Term::Ret(vec![a, k]),
            }
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            let before = f.blocks[0].insts.clone();
            assert!(!forward_slot_copies(&mut f));
            assert_eq!(f.blocks[0].insts, before);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_keep_straddling_and_indexed_accesses() {
        for access in 0..4 {
            let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
            f.blocks[0].insts.insert(4, Inst::Store(Mem::Int(8, false), b, 16, k));
            match access {
                0 => f.blocks[0].insts[5] = Inst::Load(Mem::Int(8, false), x, b, 12),
                1 => f.blocks[0].insts[5] = Inst::LoadX(Mem::Int(8, false), x, b, k, 0, 16),
                2 => f.blocks[0].insts[4] = Inst::StoreX(Mem::Int(8, false), b, k, 0, 16, k),
                _ => f.blocks[0].insts.push(Inst::Copy(k, b, 24)),
            }
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            let before = f.blocks[0].insts.clone();
            assert!(!forward_slot_copies(&mut f));
            assert_eq!(f.blocks[0].insts, before);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_forward_derived_vector_and_copy_reads_with_a_tail_copy() {
        let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
        let (field, tail, vector) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128));
        f.blocks[0].insts.splice(4..5, [
            Inst::IBinI(IOp::Add, U64, tail, b, 16), Inst::Copy(tail, k, 8),
            Inst::IBinI(IOp::Add, U64, field, b, 8), Inst::Load(Mem::Int(8, false), x, field, 0),
            Inst::VLoad(vector, b, 0), Inst::Copy(k, field, 8),
        ]);
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[b.0 as usize], (1, 0));
        assert_eq!(scan.vs[tail.0 as usize], (1, 16));
        for i in &f.blocks[0].insts {
            match i {
                Inst::Load(_, d, base, 0) if *d == x => assert_eq!(scan.vs[base.0 as usize], (0, 8)),
                Inst::VLoad(_, base, 0) => assert_eq!(scan.vs[base.0 as usize], (0, 0)),
                Inst::Copy(d, src, 8) if *d == k => assert_eq!(scan.vs[src.0 as usize], (0, 8)),
                Inst::Copy(d, src, 8) => assert_eq!((*d, *src), (tail, k)),
                Inst::Copy(..) => panic!("prefix copy survived"),
                _ => {}
            }
        }
        assert_eq!(f.blocks[0].insts.len(), f.blocks[0].pos.len());
        f.verify().unwrap();
    }

    #[test]
    fn dests_x_moves_one_slot_per_round_into_the_result_buffer() {
        // two results built side by side, each returned on its own path: only one may be built
        // in the caller's buffer, or the second's stores overwrite the first's
        let mut f = Func::new("two_results".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, c]);
        f.sret = Some(p);
        let (s0, s1) = (f.slot(32, 8), f.slot(32, 8));
        let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks[0].insts = vec![
            Inst::SlotAddr(v[0], s0), Inst::SlotAddr(v[1], s1), Inst::Iconst(v[2], 1), Inst::Iconst(v[3], 2),
            Inst::Store(Mem::Int(8, false), v[0], 0, v[2]), Inst::Store(Mem::Int(8, false), v[1], 0, v[3]),
        ];
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].insts = vec![Inst::SlotAddr(v[4], s0), Inst::Copy(p, v[4], 32)];
        f.blocks[1].term = Term::Ret(vec![]);
        f.blocks[2].insts = vec![Inst::SlotAddr(v[5], s1), Inst::Copy(p, v[5], 32)];
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32));
        let left = f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::SlotAddr(..))).count();
        assert!(left >= 1, "both slots were moved into the result buffer");
    }

    /// `let s = format!(..); for w in s.split(' ') {..}`: the call's result buffer B is copied into
    /// the variable C, whose address escapes only after the copy (a call result derived from it is
    /// stored): B is built in C. With C's address stored before B's call, the call may see C
    /// through that pointer: B stays.
    fn dests_x_escape_fixture(escape_first: bool) -> Func {
        let mut f = Func::new("escape_after".into(), 0);
        let (q, g) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([q, g]);
        let (b, c) = (f.slot(12, 4), f.slot(12, 4));
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        f.block();
        f.sret_callees.push(7);
        let mut insts = vec![Inst::SlotAddr(v[0], b), Inst::SlotAddr(v[1], c)];
        if escape_first {
            insts.push(Inst::Store(Mem::Int(8, false), g, 0, v[1]));
        }
        insts.extend([
            Inst::Call(Callee::Fn(7), vec![v[0], q], vec![]),
            Inst::Copy(v[1], v[0], 12),
            Inst::Call(Callee::Fn(8), vec![v[1]], vec![v[2]]),
            Inst::Store(Mem::Int(8, false), g, 8, v[2]),
            Inst::Call(Callee::Fn(9), vec![v[1]], vec![]),
        ]);
        f.blocks[0].insts = insts;
        f.blocks[0].term = Term::Ret(vec![]);
        for bl in &mut f.blocks { bl.pos = vec![0; bl.insts.len()]; }
        f.verify().unwrap();
        f
    }

    #[test]
    fn dests_x_builds_in_a_variable_whose_address_escapes_after_the_copy() {
        let mut f = dests_x_escape_fixture(false);
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
        assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Copy(..))), "{}", f.dump());
        let mut f = dests_x_escape_fixture(true);
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), "built in a variable a pointer already names:\n{}", f.dump());
    }

    #[test]
    fn dests_x_preserves_whole_result_writes_only_at_full_size() {
        for size in [12, 24] {
            let mut f = dests_x_escape_fixture(false);
            f.slots[0].ret = true;
            f.slots[1].ret = true;
            f.slots[1].size = size;
            assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
            assert_eq!(f.slots[1].ret, size == 12);
            f.verify().unwrap();
        }
    }

    #[test]
    fn dests_x_checks_intervening_destination_accesses() {
        for clash in [false, true] {
            let mut f = dests_x_escape_fixture(false);
            let mid = f.block();
            let end = f.block();
            let rest = f.blocks[0].insts.split_off(3);
            f.blocks[0].term = Term::Jump(mid);
            if clash {
                let Inst::Copy(dst, ..) = rest[0] else { unreachable!() };
                let value = f.vreg(Cls::I);
                f.blocks[mid as usize].insts.push(Inst::Load(Mem::Int(4, false), value, dst, 0));
            }
            f.blocks[mid as usize].term = Term::Jump(end);
            f.blocks[end as usize].insts = rest;
            f.blocks[end as usize].term = Term::Ret(vec![]);
            for bl in &mut f.blocks { bl.pos = vec![0; bl.insts.len()]; }
            f.verify().unwrap();
            assert_eq!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), !clash);
            f.verify().unwrap();
        }
    }

    #[test]
    fn dests_x_preserves_the_fallback_when_a_branch_bypasses_the_copy() {
        for bypass in [false, true] {
            let mut f = Func::new("conditional_copy".into(), 0);
            let (cond, old, new) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.extend([cond, old, new]);
            f.rets.push(Cls::I);
            let (src, dst, result) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let (a, b) = (f.slot(8, 8), f.slot(8, 8));
            let m = Mem::Int(8, false);
            for _ in 0..5 { f.block(); }
            f.blocks[0].insts = vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)];
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)];
            f.blocks[1].term = Term::Branch(cond, 2, 3);
            f.blocks[2].insts = vec![Inst::Copy(dst, src, 8)];
            f.blocks[2].term = Term::Jump(4);
            f.blocks[3].term = Term::Jump(if bypass { 4 } else { 2 });
            f.blocks[4].insts = vec![Inst::Load(m, result, dst, 0)];
            f.blocks[4].term = Term::Ret(vec![result]);
            for block in &mut f.blocks { block.pos = vec![0; block.insts.len()]; }
            f.verify().unwrap();
            let original = f.dump();
            assert_eq!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), !bypass);
            if bypass {
                assert_eq!(f.dump(), original);
            } else {
                assert!(f.blocks[2].insts.is_empty());
                assert!(matches!(f.blocks[1].insts[0], Inst::SlotAddr(_, slot) if slot == b));
            }
            f.verify().unwrap();
        }
    }

    #[test]
    fn dests_x_keeps_a_destination_visible_through_an_alias_on_a_bypass() {
        for retained in [false, true] {
            let mut f = Func::new("aliased_fallback".into(), 0);
            let (out, cond, old, new) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.extend([out, cond, old, new]);
            f.rets.push(Cls::I);
            let (src, dst, alias, result) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let (a, b) = (f.slot(8, 8), f.slot(8, 8));
            let m = Mem::Int(8, false);
            for _ in 0..4 { f.block(); }
            f.blocks[0].insts = vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)];
            if retained {
                f.blocks[0].insts.extend([
                    Inst::Call(Callee::Fn(7), vec![dst, out], vec![]),
                    Inst::Load(m, alias, out, 0),
                ]);
            } else {
                let (q, other) = (f.vreg(Cls::I), f.vreg(Cls::I));
                let c = f.slot(8, 8);
                f.blocks[0].insts.extend([
                    Inst::SlotAddr(other, c), Inst::Store(m, other, 0, new),
                    Inst::Store(m, out, 0, dst), Inst::Load(m, q, out, 0),
                    Inst::Sel(alias, cond, other, q),
                ]);
            }
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)];
            f.blocks[1].term = Term::Branch(cond, 2, 3);
            f.blocks[2].insts = vec![Inst::Copy(dst, src, 8)];
            f.blocks[2].term = Term::Jump(3);
            f.blocks[3].insts = vec![Inst::Load(m, result, alias, 0)];
            f.blocks[3].term = Term::Ret(vec![result]);
            for block in &mut f.blocks { block.pos = vec![0; block.insts.len()]; }
            f.verify().unwrap();
            assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), "retained={retained}");
        }
    }

    #[test]
    fn dests_x_keeps_mixed_slot_definitions_visible_before_a_late_escape() {
        let mut f = Func::new("mixed_origins".into(), 0);
        let [cond, old, new, out, src, dst, alias, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.extend([cond, old, new, out]);
        f.rets.push(Cls::I);
        let (a, b, c) = (f.slot(8, 8), f.slot(8, 8), f.slot(8, 8));
        let m = Mem::Int(8, false);
        for _ in 0..6 { f.block(); }
        f.blocks[0].insts = vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)];
        f.blocks[0].term = Term::Branch(cond, 1, 2);
        f.blocks[1].insts = vec![Inst::SlotAddr(alias, c), Inst::Store(m, alias, 0, new)];
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].insts = vec![Inst::SlotAddr(alias, b)];
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].insts = vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)];
        f.blocks[3].term = Term::Branch(cond, 4, 5);
        f.blocks[4].insts = vec![Inst::Copy(dst, src, 8), Inst::Store(m, out, 0, dst)];
        f.blocks[4].term = Term::Jump(5);
        f.blocks[5].insts = vec![Inst::Load(m, result, alias, 0)];
        f.blocks[5].term = Term::Ret(vec![result]);
        for block in &mut f.blocks { block.pos = vec![0; block.insts.len()]; }
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn dests_x_checks_computed_result_aliases_before_the_copy() {
        let mut f = Func::new("computed_result".into(), 0);
        let [p, off, old, new, alias, src] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.extend([p, off, old, new]);
        f.sret = Some(p);
        let a = f.slot(16, 8);
        let m = Mem::Int(8, false);
        f.block();
        f.block();
        f.blocks[0].insts = vec![Inst::IBin(IOp::Add, U64, alias, p, off)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![
            Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new), Inst::Store(m, src, 8, new),
            Inst::Store(m, alias, 0, old), Inst::Copy(p, src, 16),
        ];
        f.blocks[1].term = Term::Ret(vec![]);
        for block in &mut f.blocks { block.pos = vec![0; block.insts.len()]; }
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 16));
    }

    #[test]
    fn dests_x_keeps_the_alignment_of_atomic_accesses() {
        let mut f = Func::new("atomic_local".into(), 0);
        let [p, value, src] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.extend([p, value]);
        f.sret = Some(p);
        let a = f.slot(8, 8);
        f.block();
        f.blocks[0].insts = vec![
            Inst::SlotAddr(src, a),
            Inst::AtomicStore(Mem::Int(8, false), AtomOrd::Relaxed, src, value),
            Inst::Copy(p, src, 8),
        ];
        f.blocks[0].pos = vec![0; 3];
        f.blocks[0].term = Term::Ret(vec![]);
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn dests_x_keeps_a_retained_source_out_of_the_result_buffer() {
        let mut f = Func::new("retained_source".into(), 0);
        let (p, out, value) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, out, value]);
        f.sret = Some(p);
        let (src, alias) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let a = f.slot(8, 8);
        let m = Mem::Int(8, false);
        f.block();
        f.blocks[0].insts = vec![
            Inst::SlotAddr(src, a), Inst::Store(m, src, 0, value),
            Inst::Call(Callee::Fn(7), vec![src, out], vec![]),
            Inst::Copy(p, src, 8),
            Inst::Load(m, alias, out, 0),
            Inst::Store(m, alias, 0, out),
        ];
        f.blocks[0].term = Term::Ret(vec![]);
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn dests_x_keeps_local_copy_in_a_cycle() {
        let mut f = dests_x_escape_fixture(false);
        let tail = f.block();
        f.blocks[0].term = Term::Jump(tail);
        f.blocks[tail as usize].term = Term::Jump(0);
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn slot_derivations_follow_backward_references_up_to_the_existing_limit() {
        let chain = |len: usize| {
            let mut f = Func::new("backward_slots".into(), 0);
            let slot = f.slot(8, 8);
            let values: Vec<_> = (0..len).map(|_| f.vreg(Cls::I)).collect();
            let entry = f.block();
            for _ in &values { f.block(); }
            f.blocks[entry as usize].term = Term::Jump(len as u32);
            for i in 0..len {
                let b = &mut f.blocks[len - i];
                b.insts.push(if i == 0 { Inst::SlotAddr(values[0], slot) } else { Inst::Mov(values[i], values[i - 1]) });
                b.pos.push(0);
                b.term = if i + 1 == len { Term::Ret(vec![]) } else { Term::Jump((len - i - 1) as u32) };
            }
            slot_derivation(&f)
        };
        assert_eq!(chain(15).unwrap().0, [0; 15]);
        assert!(chain(16).is_none());
    }

    #[test]
    fn dests_x_keeps_a_slot_read_after_result_writes_out_of_the_result_buffer() {
        // Result<&T, E>::cloned: self (by value, in a slot) is copied whole into the result
        // buffer on the Err path; the Ok path reads the &T from self after writing the Ok
        // payload over the bytes self would occupy there
        let mut f = Func::new("cloned".into(), 0);
        let (p, src, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, src, c]);
        f.sret = Some(p);
        let s = f.slot(72, 8);
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks[0].insts = vec![Inst::SlotAddr(v[0], s), Inst::Copy(v[0], src, 72)];
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].insts = vec![
            Inst::SlotAddr(v[1], s), Inst::Load(Mem::Int(8, false), v[2], v[1], 8),
            Inst::Iconst(v[3], 0), Inst::Store(Mem::Int(8, false), p, 0, v[3]),
            // the payload store lands where self's byte 8.. would be (out + 8 + 8)
            Inst::Store(Mem::Int(8, false), p, 16, v[2]),
            Inst::Load(Mem::Int(8, false), v[4], v[1], 8), Inst::Store(Mem::Int(8, false), p, 24, v[4]),
        ];
        f.blocks[1].term = Term::Ret(vec![]);
        f.blocks[2].insts = vec![
            Inst::IBinI(IOp::Add, U64, v[6], p, 8), Inst::SlotAddr(v[7], s), Inst::Copy(v[6], v[7], 72),
            Inst::Iconst(v[5], 1), Inst::Store(Mem::Int(8, false), p, 0, v[5]),
        ];
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32), "self was moved into the result buffer");
    }

    #[test]
    fn dests_x_moves_a_slot_into_the_result_buffer_when_no_other_path_reads_it() {
        // the same shape without the Ok path's reads of self: building self in place is fine
        let mut f = Func::new("err_only".into(), 0);
        let (p, src, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, src, c]);
        f.sret = Some(p);
        let s = f.slot(72, 8);
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks[0].insts = vec![Inst::SlotAddr(v[0], s), Inst::Copy(v[0], src, 72)];
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].insts = vec![Inst::Iconst(v[3], 0), Inst::Store(Mem::Int(8, false), p, 0, v[3])];
        f.blocks[1].term = Term::Ret(vec![]);
        f.blocks[2].insts = vec![
            Inst::IBinI(IOp::Add, U64, v[6], p, 8), Inst::SlotAddr(v[7], s), Inst::Copy(v[6], v[7], 72),
            Inst::Iconst(v[5], 1), Inst::Store(Mem::Int(8, false), p, 0, v[5]),
        ];
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
        f.verify().unwrap();
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32));
    }

    #[test]
    fn dests_x_keeps_a_slot_written_after_a_result_write_on_an_exit_path_out_of_the_result_buffer() {
        // the buffer is written in full (Err), then B is written on a path that returns that
        // Err without copying B: B built in the buffer would overwrite the returned bytes
        let mut f = Func::new("err_then_build".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, c]);
        f.sret = Some(p);
        let s = f.slot(32, 8);
        let v: Vec<VReg> = (0..4).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..4 { f.block(); }
        f.blocks[0].insts = vec![Inst::Iconst(v[0], 7), Inst::Store(Mem::Int(8, false), p, 8, v[0])];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::SlotAddr(v[1], s), Inst::Iconst(v[2], 9), Inst::Store(Mem::Int(8, false), v[1], 0, v[2])];
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks[2].insts = vec![Inst::SlotAddr(v[3], s), Inst::Copy(p, v[3], 32)];
        f.blocks[2].term = Term::Ret(vec![]);
        f.blocks[3].insts = vec![];
        f.blocks[3].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32), "B was built over the returned result");
    }

    #[test]
    fn split_wide_access_cut_by_narrow_stores_lets_sroa_promote() {
        // a pair of u32 stored one by one and moved as one u64
        let mut f = Func::new("pair".into(), 0);
        let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([a, b]);
        let s = f.slot(8, 8);
        let (p, w, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.block();
        f.blocks[0].insts = vec![
            Inst::SlotAddr(p, s),
            Inst::Store(Mem::Int(4, false), p, 0, a),
            Inst::Store(Mem::Int(4, false), p, 4, b),
            Inst::Load(Mem::Int(8, false), w, p, 0),
            Inst::IBinI(IOp::Add, U64, d, w, 1),
        ];
        f.blocks[0].term = Term::Ret(vec![d]);
        f.rets = vec![Cls::I];
        f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
        assert!(split_wide_slot_accesses(&mut f));
        f.verify().unwrap();
        assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Load(Mem::Int(8, _), ..))));
        assert_eq!(f.blocks[0].insts.len(), f.blocks[0].pos.len());
        assert!(sroa(&mut f));
        assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))), "pair stayed in memory");
    }

    fn sroa_fixture(size: u32) -> (Func, VReg) {
        let mut f = Func::new("sroa".into(), 0);
        let base = f.vreg(Cls::I);
        let sl = f.slot(size, 8);
        f.block();
        f.blocks[0].insts.push(Inst::SlotAddr(base, sl));
        f.blocks[0].term = Term::Ret(vec![]);
        (f, base)
    }

    fn sroa_prepare(f: &mut Func) {
        for b in &mut f.blocks {
            b.pos = vec![123; b.insts.len()];
            b.term_pos = 123;
        }
        f.verify().unwrap();
    }

    fn sroa_promote(f: &mut Func) {
        sroa_prepare(f);
        let mut stats = SroaStats { candidates: f.slots.len(), ..SroaStats::default() };
        assert!(sroa_inner(f, Some(&mut stats), true));
        assert_eq!(stats.candidates, 1);
        assert_eq!(stats.promoted, 1);
        assert_eq!(stats.rejects, [0; 7]);
        // The normal cleanup removes the now-unused slot address and its derivations.
        dce(f);
        f.verify().unwrap();
        for b in &f.blocks {
            assert_eq!(b.insts.len(), b.pos.len());
            assert!(b.pos.iter().all(|&p| p == 123));
            assert!(!b.insts.iter().any(|i| matches!(i, Inst::SlotAddr(..) | Inst::Copy(..))));
        }
    }

    fn sroa_rejects(f: &mut Func, why: SroaReject) {
        sroa_prepare(f);
        let before = f.dump();
        let mut stats = SroaStats { candidates: f.slots.len(), ..SroaStats::default() };
        assert!(!sroa_inner(f, Some(&mut stats), true));
        assert_eq!(f.dump(), before);
        assert_eq!(stats.candidates, 1);
        assert_eq!(stats.promoted, 0);
        assert_eq!(stats.rejects[why as usize], 1);
        assert_eq!(stats.rejects.iter().sum::<usize>(), 1);
    }

    #[test]
    fn sroa_escape_checks_later_uses_and_back_edges() {
        for later in ["none", "same block", "successor", "back edge", "second call"] {
            let (mut f, base) = sroa_fixture(8);
            let value = f.vreg(Cls::I);
            let word = Mem::Int(8, false);
            f.block();
            f.block();
            f.blocks[0].insts.extend([Inst::Iconst(value, 9), Inst::Store(word, base, 0, value)]);
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts.push(Inst::Call(Callee::Fn(1), vec![base, base], vec![]));
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].term = Term::Ret(vec![]);
            match later {
                "none" => {
                    sroa_prepare(&mut f);
                    assert!(sroa(&mut f));
                    f.verify().unwrap();
                    // Repeated arguments at one last use need only a single flush.
                    assert!(matches!(f.blocks[1].insts.as_slice(), [Inst::Store(..), Inst::Call(..)]));
                    continue;
                }
                "same block" => f.blocks[1].insts.push(Inst::Store(word, base, 0, value)),
                "successor" => f.blocks[2].insts.push(Inst::Store(word, base, 0, value)),
                "back edge" => f.blocks[2].term = Term::Jump(1),
                "second call" => f.blocks[2].insts.push(Inst::Call(Callee::Fn(2), vec![base], vec![])),
                _ => unreachable!(),
            }
            sroa_rejects(&mut f, SroaReject::Escape);
        }
    }

    #[test]
    fn sroa_guarded_result_reloads_both_invoke_edges() {
        for ret in [false, true] {
            let (mut f, base) = sroa_fixture(8);
            let [value, result] = std::array::from_fn(|_| f.vreg(Cls::I));
            let word = Mem::Int(8, false);
            f.slots[0].ret = ret;
            f.guard_calls.push((123, 1));
            f.sret_callees.push(1);
            f.params.push(value);
            f.rets.push(Cls::I);
            f.block();
            f.block();
            f.blocks[0].insts.extend([Inst::Store(word, base, 0, value), Inst::Call(Callee::Fn(1), vec![base], vec![])]);
            f.blocks[0].term = Term::Invoke(1, 2);
            f.blocks[1].insts.push(Inst::Load(word, result, base, 0));
            f.blocks[1].term = Term::Ret(vec![result]);
            f.blocks[2].term = Term::Resume;
            sroa_prepare(&mut f);
            assert!(sroa(&mut f));
            f.verify().unwrap();
            assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), usize::from(!ret));
            let Term::Invoke(n, u) = f.blocks[0].term else { panic!() };
            for (edge, target) in [(n, 1), (u, 2)] {
                let b = &f.blocks[edge as usize];
                assert!(matches!(b.insts.as_slice(), [Inst::Load(..)]));
                assert!(matches!(b.term, Term::Jump(t) if t == target));
            }
        }
    }

    fn sroa_copy_fixture(size: u32, fields: &[(i32, Mem)]) -> (Func, VReg, VReg) {
        let (mut f, base) = sroa_fixture(size);
        let src = f.vreg(Cls::I);
        let dst = f.vreg(Cls::I);
        f.params.extend([src, dst]);
        f.blocks[0].insts.push(Inst::Copy(base, src, size));
        let mut rets = Vec::new();
        for &(off, m) in fields {
            let cls = match m { Mem::F32 => Cls::F32, Mem::F64 => Cls::F64, _ => Cls::I };
            let r = f.vreg(cls);
            f.rets.push(cls);
            rets.push(r);
            f.blocks[0].insts.push(Inst::Load(m, r, base, off));
        }
        f.blocks[0].insts.push(Inst::Copy(dst, base, size));
        f.blocks[0].term = Term::Ret(rets);
        (f, src, dst)
    }

    #[test]
    fn sroa_option_float_and_integer_payload_subfields_promote() {
        let (mut f, base) = sroa_fixture(16);
        let cond = f.vreg(Cls::I);
        let value = f.vreg(Cls::F64);
        let bits = f.vreg(Cls::I);
        f.params.extend([cond, value, bits]);
        let tag = f.vreg(Cls::I);
        let payload = f.vreg(Cls::F64);
        let high = f.vreg(Cls::I);
        f.rets.extend([Cls::I, Cls::F64, Cls::I]);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Branch(cond, 1, 2);
        f.blocks[1].insts = vec![Inst::Iconst(tag, 1), Inst::Store(Mem::Int(1, false), base, 0, tag), Inst::Store(Mem::F64, base, 8, value)];
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].insts = vec![
            Inst::Iconst(tag, 0), Inst::Store(Mem::Int(1, false), base, 0, tag),
            Inst::Store(Mem::Int(8, false), base, 8, bits),
            // Also exercise a partial variant write and a signed read at a nonzero offset.
            Inst::Iconst(high, -1), Inst::Store(Mem::Int(1, true), base, 15, high),
        ];
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].insts = vec![Inst::Load(Mem::Int(1, false), tag, base, 0), Inst::Load(Mem::F64, payload, base, 8), Inst::Load(Mem::Int(1, true), high, base, 15)];
        f.blocks[3].term = Term::Ret(vec![tag, payload, high]);
        // the payload word is one 8-byte cell: the f64 its bits, the byte at 15 a part of it
        sroa_promote(&mut f);
        assert!(!f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(f.blocks[3].insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::BitsToF(true), d, _) if d == payload)));
        assert!(f.blocks[3].insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::IntToInt(t), d, _) if d == high && t == IntTy { bits: 8, signed: true })));
    }

    #[test]
    fn sroa_u32_read_as_two_u16_halves_promotes() {
        let (mut f, base) = sroa_fixture(4);
        let value = f.vreg(Cls::I);
        let low = f.vreg(Cls::I);
        let high = f.vreg(Cls::I);
        f.params.push(value);
        f.rets.extend([Cls::I, Cls::I]);
        f.blocks[0].insts.extend([
            Inst::Store(Mem::Int(4, false), base, 0, value),
            Inst::Load(Mem::Int(2, false), low, base, 0), Inst::Load(Mem::Int(2, false), high, base, 2),
        ]);
        f.blocks[0].term = Term::Ret(vec![low, high]);
        // one 4-byte cell; the high half is the cell shifted down 16 bits, narrowed
        sroa_promote(&mut f);
        assert_ne!(f.used_features & IrFeature::SroaSubCell.bit(), 0);
        let insts = &f.blocks[0].insts;
        assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Shr, _, _, _, 16))));
    }

    #[test]
    fn sroa_signed_and_unsigned_loads_share_a_cell() {
        for n in [1, 2, 4, 8] {
            let (mut f, base) = sroa_fixture(n as u32);
            let value = f.vreg(Cls::I);
            let signed = f.vreg(Cls::I);
            let unsigned = f.vreg(Cls::I);
            f.params.push(value);
            f.rets.extend([Cls::I, Cls::I]);
            f.blocks[0].insts.extend([
                Inst::Store(Mem::Int(n, true), base, 0, value),
                Inst::Load(Mem::Int(n, true), signed, base, 0), Inst::Load(Mem::Int(n, false), unsigned, base, 0),
            ]);
            f.blocks[0].term = Term::Ret(vec![signed, unsigned]);
            sroa_promote(&mut f);
            let insts = &f.blocks[0].insts;
            assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
            assert!(insts.iter().any(|i| matches!(*i, Inst::Mov(_, v) if v == value)));
            if n < 8 {
                for (d, sg) in [(signed, true), (unsigned, false)] {
                    assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::IntToInt(t), r, _) if r == d && t == (IntTy { bits: n * 8, signed: sg }))));
                }
            }
        }
    }

    #[test]
    fn sroa_f32_subfield_promotes() {
        let (mut f, base) = sroa_fixture(8);
        let bits = f.vreg(Cls::I);
        let value = f.vreg(Cls::F32);
        let result = f.vreg(Cls::F32);
        let whole = f.vreg(Cls::I);
        f.params.extend([bits, value]);
        f.rets.extend([Cls::F32, Cls::I]);
        f.blocks[0].insts.extend([
            Inst::Store(Mem::Int(8, false), base, 0, bits), Inst::Store(Mem::F32, base, 4, value),
            Inst::Load(Mem::F32, result, base, 4), Inst::Load(Mem::Int(8, false), whole, base, 0),
        ]);
        f.blocks[0].term = Term::Ret(vec![result, whole]);
        // the f32 at 4 is the high half of the 8-byte cell: written as a masked merge of its bits
        sroa_promote(&mut f);
        let insts = &f.blocks[0].insts;
        assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(insts.iter().any(|i| matches!(i, Inst::Conv(Conv::FToBits(false), ..))));
        assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::BitsToF(false), d, _) if d == result)));
    }

    #[test]
    fn sroa_union_over_eight_bytes_stays_in_memory() {
        let (mut f, base) = sroa_fixture(16);
        let value = f.vreg(Cls::I);
        f.params.push(value);
        // The middle access connects two otherwise disjoint payload words.
        for off in [0, 4, 8] {
            f.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), base, off, value));
        }
        sroa_rejects(&mut f, SroaReject::Overlap);
    }

    #[test]
    fn sroa_float_and_integer_kinds_share_a_cell() {
        for (m, n, cls) in [(Mem::F32, 4, Cls::F32), (Mem::F64, 8, Cls::F64)] {
            // Pure kind mixes need no alignment restriction.
            for off in [0, 1] {
                let (mut f, base) = sroa_fixture(off as u32 + n as u32);
                let value = f.vreg(cls);
                let bits = f.vreg(Cls::I);
                let float = f.vreg(cls);
                f.params.push(value);
                f.rets.extend([Cls::I, cls]);
                f.blocks[0].insts.extend([
                    Inst::Store(m, base, off, value),
                    Inst::Load(Mem::Int(n, false), bits, base, off), Inst::Load(m, float, base, off),
                ]);
                f.blocks[0].term = Term::Ret(vec![bits, float]);
                sroa_promote(&mut f);
                let insts = &f.blocks[0].insts;
                assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..) | Inst::IBin(..) | Inst::IBinI(..))));
                let wide = m == Mem::F64;
                let cell = insts.iter().find_map(|i| match *i {
                    Inst::Conv(Conv::FToBits(w), d, v) if w == wide && v == value => Some(d), _ => None,
                }).unwrap();
                assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::BitsToF(w), d, r) if w == wide && d == float && r == cell)));
                if n < 8 {
                    assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::IntToInt(U32), d, r) if d == bits && r == cell)));
                } else {
                    assert!(insts.iter().any(|i| matches!(*i, Inst::Mov(d, r) if d == bits && r == cell)));
                }
            }
        }
    }

    #[test]
    fn sroa_sret_copy_in_and_out_preserves_all_three_words() {
        let (mut f, src, dst) = sroa_copy_fixture(24, &[(8, Mem::Int(8, false))]);
        sroa_promote(&mut f);
        let loads: Vec<_> = f.blocks[0].insts.iter().filter_map(|i| match *i { Inst::Load(m, r, b, o) => Some((m, r, b, o)), _ => None }).collect();
        let stores: Vec<_> = f.blocks[0].insts.iter().filter_map(|i| match *i { Inst::Store(m, b, o, r) => Some((m, r, b, o)), _ => None }).collect();
        assert_eq!(loads.len(), 3);
        assert_eq!(stores.len(), 3);
        for (k, (load, store)) in loads.iter().zip(&stores).enumerate() {
            assert_eq!(*load, (Mem::Int(8, false), load.1, src, k as i32 * 8));
            assert_eq!(*store, (Mem::Int(8, false), load.1, dst, k as i32 * 8));
        }
    }

    #[test]
    fn sroa_tiles_unnamed_bytes_with_aligned_integer_cells() {
        for size in [3, 7, 15, 64] {
            let (mut f, src, dst) = sroa_copy_fixture(size, &[]);
            sroa_promote(&mut f);
            let mut end = 0;
            for inst in &f.blocks[0].insts {
                if let Inst::Load(Mem::Int(n, false), r, b, off) = *inst {
                    assert_eq!(b, src);
                    assert_eq!(off, end);
                    assert_eq!(off % n as i32, 0);
                    let mut expected = 8;
                    while end % expected != 0 || end + expected > size as i32 { expected /= 2; }
                    assert_eq!(n as i32, expected);
                    assert!(f.blocks[0].insts.iter().any(|i| matches!(*i, Inst::Store(Mem::Int(w, false), p, o, v) if (w, p, o, v) == (n, dst, off, r))));
                    end += n as i32;
                }
            }
            assert_eq!(end, size as i32);
        }
    }

    #[test]
    fn sroa_bytewise_copy_in_out_group_stays_in_memory() {
        // 16 one-byte fields copied in and out: tiling would turn each 16-byte copy into 16
        // byte loads or stores
        let fields: Vec<(i32, Mem)> = (0..16).map(|o| (o, Mem::Int(1, false))).collect();
        let (mut f, _, _) = sroa_copy_fixture(16, &fields);
        sroa_rejects(&mut f, SroaReject::CopyCells);
    }

    #[test]
    fn sroa_copy_in_out_range_and_tiled_cell_limits() {
        let (mut large, _, _) = sroa_copy_fixture(65, &[(8, Mem::Int(8, false))]);
        sroa_rejects(&mut large, SroaReject::CopyInOut);
        // Eight named half-words and eight gap half-words (64 bytes) fit the raised budget;
        // sixteen 2-byte fields with 2-byte gaps (32 cells) do not.
        for count in [8, 16] {
            let step = 64 / count;
            let fields: Vec<_> = (0..count).map(|i| (i * step, Mem::Int(if count == 8 { 4 } else { 2 }, false))).collect();
            let (mut f, _, _) = sroa_copy_fixture(64, &fields);
            if count == 8 {
                sroa_promote(&mut f);
                assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 16);
            } else {
                sroa_rejects(&mut f, SroaReject::CopyCells);
            }
        }
    }

    #[test]
    fn sroa_gap_cells_respect_overlapping_copy_endpoints() {
        let (mut f, base) = sroa_fixture(16);
        let src = f.vreg(Cls::I);
        let dst = f.vreg(Cls::I);
        let part = f.vreg(Cls::I);
        f.params.extend([src, dst]);
        f.blocks[0].insts.extend([
            Inst::IBinI(IOp::Add, U64, part, base, 3),
            Inst::Copy(base, src, 16), Inst::Copy(part, src, 5), Inst::Copy(dst, base, 16),
        ]);
        sroa_promote(&mut f);
        let stores: Vec<_> = f.blocks[0].insts.iter().filter_map(|i| match *i {
            Inst::Store(m, b, o, _) if b == dst => Some((o, m)), _ => None,
        }).collect();
        assert_eq!(stores, vec![(0, Mem::Int(2, false)), (2, Mem::Int(1, false)), (3, Mem::Int(1, false)), (4, Mem::Int(4, false)), (8, Mem::Int(8, false))]);
        assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Load(..))).count(), 7);
    }

    #[test]
    fn sroa_copy_chain_preserves_signed_offsets() {
        let (mut f, a) = sroa_fixture(8);
        let [b, c, d, b8, d16, value, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [sb, sc, sd] = [f.slot(16, 8), f.slot(8, 8), f.slot(24, 8)];
        let word = Mem::Int(8, false);
        f.params.push(value);
        f.rets.push(Cls::I);
        // The first three copies form a -> b -> c -> d with deltas +8, -8, +16.
        // The final copy requires a and d + 16 to agree after compression.
        f.blocks[0].insts.extend([
            Inst::SlotAddr(b, sb), Inst::SlotAddr(c, sc), Inst::SlotAddr(d, sd),
            Inst::IBinI(IOp::Add, U64, b8, b, 8), Inst::IBinI(IOp::Add, U64, d16, d, 16),
            Inst::Store(word, b, 8, value), Inst::Store(word, c, 0, value), Inst::Store(word, d, 16, value),
            Inst::Copy(a, b8, 8), Inst::Copy(b8, c, 8), Inst::Copy(c, d16, 8),
            Inst::Copy(a, d16, 8), Inst::Load(word, result, a, 0),
        ]);
        f.blocks[0].term = Term::Ret(vec![result]);
        sroa_promote(&mut f);
        assert!(f.blocks[0].insts.iter().all(|i| matches!(i, Inst::Mov(..))));
    }

    #[test]
    fn sroa_copy_in_out_group_with_offset_members() {
        for n in [4, 8] {
            let (mut f, base) = sroa_fixture(24);
            let other = f.vreg(Cls::I);
            let part = f.vreg(Cls::I);
            let sl = f.slot(32, 8);
            let src = f.vreg(Cls::I);
            let dst = f.vreg(Cls::I);
            let word = f.vreg(Cls::I);
            let float = f.vreg(Cls::F64);
            f.params.extend([src, dst]);
            f.rets.extend([Cls::I, Cls::F64]);
            f.blocks[0].insts.extend([
                Inst::SlotAddr(other, sl), Inst::IBinI(IOp::Add, U64, part, other, 8),
                Inst::Copy(base, src, 24), Inst::Load(Mem::Int(n, true), word, base, 8),
                Inst::Copy(part, base, 24), Inst::Load(Mem::F64, float, other, 16), Inst::Copy(dst, part, 24),
            ]);
            f.blocks[0].term = Term::Ret(vec![word, float]);
            // n == 4: the word at 8 is a part (its low half) of the cell the f64 reads whole
            sroa_promote(&mut f);
            let insts = &f.blocks[0].insts;
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Load(Mem::Int(8, false), ..))).count(), 3);
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Store(Mem::Int(8, false), ..))).count(), 3);
            assert!(insts.iter().any(|i| matches!(i, Inst::Conv(Conv::BitsToF(true), ..))));
            if n == 8 {
                assert!(insts.iter().any(|i| matches!(*i, Inst::Mov(d, _) if d == word)));
            } else {
                assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::IntToInt(t), d, _) if d == word && t == IntTy { bits: 32, signed: true })));
            }
        }
    }

    #[test]
    fn sroa_partial_access_or_copy_cut_stays_in_memory() {
        for (m, off, why) in [(Mem::Int(2, false), 2, SroaReject::CopyCut), (Mem::Int(8, true), 0, SroaReject::CopyCut)] {
            let (mut f, base) = sroa_fixture(8);
            let dst = f.vreg(Cls::I);
            let value = f.vreg(Cls::I);
            let result = f.vreg(Cls::I);
            f.params.extend([dst, value]);
            f.rets.push(Cls::I);
            f.blocks[0].insts.extend([
                Inst::Store(Mem::Int(8, false), base, 0, value), Inst::Load(m, result, base, off), Inst::Copy(dst, base, 4),
            ]);
            f.blocks[0].term = Term::Ret(vec![result]);
            sroa_rejects(&mut f, why);
        }
    }

    #[test]
    fn sroa_copied_group_counts_only_pure_cells_once() {
        for (m, field_off) in [(Mem::Int(2, false), 2), (Mem::Int(8, true), 0)] {
            let (mut f, base) = sroa_fixture(64);
            let other = f.vreg(Cls::I);
            let sl = f.slot(64, 8);
            let value = f.vreg(Cls::I);
            let dst = f.vreg(Cls::I);
            f.params.extend([value, dst]);
            f.blocks[0].insts.push(Inst::SlotAddr(other, sl));
            for off in (0..64).step_by(8) {
                f.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), base, off, value));
            }
            f.blocks[0].insts.push(Inst::Copy(other, base, 64));
            let mut rets = Vec::new();
            for off in (0..64).step_by(8) {
                let r = f.vreg(Cls::I);
                f.rets.push(Cls::I);
                rets.push(r);
                f.blocks[0].insts.push(Inst::Load(m, r, other, off + field_off));
            }
            f.blocks[0].insts.push(Inst::Copy(dst, other, 64));
            f.blocks[0].term = Term::Ret(rets);
            // field_off 2: each load is a part of its word's cell (a shift and a narrowing)
            sroa_promote(&mut f);
            assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Store(Mem::Int(8, false), ..))).count(), 8);
            assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Load(..))));
        }
    }

    #[test]
    fn sroa_size_mix_at_group_members_slot_boundary_stays_in_memory() {
        let (mut f, base) = sroa_fixture(12);
        let other = f.vreg(Cls::I);
        let sl = f.slot(16, 8);
        let value = f.vreg(Cls::I);
        let result = f.vreg(Cls::I);
        f.params.push(value);
        f.rets.push(Cls::I);
        f.blocks[0].insts.extend([
            Inst::SlotAddr(other, sl), Inst::Store(Mem::Int(8, false), other, 8, value),
            Inst::Copy(base, other, 4), Inst::Load(Mem::Int(4, false), result, base, 8),
        ]);
        f.blocks[0].term = Term::Ret(vec![result]);
        sroa_rejects(&mut f, SroaReject::KindMix);
    }

    fn indexed_field_loop(word: Mem) -> (Func, VReg, VReg) {
        let (mut f, slot) = sroa_fixture(64);
        let [index, other, run, stop, masked, bytes, base] = std::array::from_fn(|_| f.vreg(Cls::I));
        let cls = match word { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
        let [x, y] = std::array::from_fn(|_| f.vreg(cls));
        f.params.extend([index, other, run, stop]);
        for _ in 0..4 { f.block(); }
        f.blocks[0].insts.extend([
            Inst::IBinI(IOp::And, U64, masked, index, 3),
            Inst::IBinI(IOp::Shl, U64, bytes, masked, 4),
            Inst::IBin(IOp::Add, U64, base, slot, bytes),
        ]);
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts.extend([Inst::Load(word, x, base, 0), Inst::Load(word, y, base, 8),
            Inst::Store(word, base, 8, x), Inst::Store(word, base, 0, y)]);
        f.blocks[1].term = Term::Branch(stop, 3, 2);
        f.blocks[2].term = Term::Branch(run, 1, 4);
        for b in [3,4] { f.blocks[b].term = Term::Ret(vec![]); }
        sroa_prepare(&mut f);
        (f, slot, base)
    }

    #[test]
    fn wasm_indexed_fields_require_a_bound_on_every_incoming_edge() {
        let (mut f, slot, base) = indexed_field_loop(Mem::F64);
        let [index, next, bytes, test] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.blocks[0].insts.truncate(1);
        f.blocks[0].insts.push(Inst::Iconst(index, 0));
        let row = f.block();
        f.blocks[0].term = Term::Jump(row);
        f.blocks[row as usize].insts.extend([
            Inst::IBinI(IOp::Shl, U32, bytes, index, 4),
            Inst::IBin(IOp::Add, U32, base, slot, bytes),
        ]);
        f.blocks[row as usize].term = Term::Jump(1);
        f.blocks[3].insts.extend([
            Inst::IBinI(IOp::Add, U32, next, index, 1),
            Inst::Mov(index, next),
            Inst::ICmpI(Cond::Lt, false, test, next, 4),
        ]);
        f.blocks[3].term = Term::Branch(test, row, 4);
        for case in 0..4 {
            let mut g = f.clone();
            match case {
                0 => g.blocks[0].insts[1] = Inst::Iconst(index, 4),
                1 => g.blocks[3].insts[2] = Inst::ICmpI(Cond::Le, false, test, next, 4),
                2 => g.blocks[3].insts.insert(2, Inst::Mov(index, g.params[0])),
                _ => g.blocks[3].term = Term::Branch(test, row, row),
            }
            sroa_prepare(&mut g);
            assert!(!promote_indexed_fields(&mut g, "wasm32", |_| false), "case {case}");
        }
        sroa_prepare(&mut f);
        assert!(promote_indexed_fields(&mut f, "wasm32", |_| false));
        assert!(f.blocks[1].insts.iter().all(|i| matches!(i, Inst::Mov(..))));
        f.verify().unwrap();
    }

    #[test]
    fn indexed_field_aliases_and_exits() {
        let word = Mem::Int(8, false);
        let (mut f, slot, base) = indexed_field_loop(word);
        let other = f.params[1];
        let Inst::IBinI(_, _, masked, ..) = f.blocks[0].insts[1] else { unreachable!() };
        let Inst::Load(_, x, ..) = f.blocks[1].insts[0] else { unreachable!() };
        for reject in 0..4 {
            let mut g = f.clone();
            match reject {
                0 => g.blocks[2].insts.push(Inst::StoreX(word, slot, other, 3, 0, x)),
                1 => g.blocks[3].insts.push(Inst::Call(Callee::Host(Sym { id: 1, off: 0 }), vec![slot], vec![])),
                2 => g.blocks[2].insts.push(Inst::Store(word, base, 4, x)),
                _ => g.blocks[0].insts[1] = Inst::Mov(masked, other), // no upper bound
            }
            sroa_prepare(&mut g);
            assert!(!promote_indexed_fields(&mut g, "x86_64", |_| false), "unsafe case {reject}");
        }
        assert!(promote_indexed_fields(&mut f, "x86_64", |_| false));
        assert!(f.blocks[1].insts.iter().all(|i| matches!(i, Inst::Mov(..))));
        for exit in [3,4] {
            let wb = f.blocks.iter().find(|b| matches!(b.term, Term::Jump(t) if t == exit)).unwrap();
            assert_eq!(wb.insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 2);
        }
        f.verify().unwrap();
    }

    #[test]
    fn arm64_indexed_field_headroom_counts_each_class_and_each_promoted_field() {
        for (m, extra, room) in [(Mem::Int(8, false), 10, 1), (Mem::F64, 17, 1), (Mem::F32, 18, 0)] {
            let (mut f, _, _) = indexed_field_loop(m);
            for k in 0..extra {
                let i = match m {
                    // The loop already references five integers (including its two branches),
                    // or two floating-point registers. Vectors use the same FP register bank.
                    Mem::Int(..) => Inst::Iconst(f.vreg(Cls::I), k),
                    _ => Inst::VConst(f.vreg(Cls::V128), k as u32),
                };
                f.blocks[2].insts.push(i);
            }
            sroa_prepare(&mut f);
            let mut x86 = f.clone();
            assert!(promote_indexed_fields(&mut x86, "x86_64", |_| false));
            assert!(x86.blocks[1].insts.iter().all(|i| matches!(i, Inst::Mov(..))));
            assert_eq!(promote_indexed_fields(&mut f, "aarch64", |_| false), room != 0);
            assert_eq!(f.blocks[1].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 2 - room);
            f.verify().unwrap();
        }
    }

    #[test]
    fn arm64_indexed_field_width_exit_cap_and_rollback() {
        for (m, extra_exit, rollback, arm_promotes) in [
            (Mem::F64, false, false, true), (Mem::F32, false, false, true), (Mem::Int(8, true), false, false, true),
            (Mem::Int(4, false), false, false, false), (Mem::Int(1, true), false, false, false),
            (Mem::F64, true, false, false), (Mem::F64, false, true, false),
        ] {
            let (mut f, _, _) = indexed_field_loop(m);
            if extra_exit {
                let last = f.block();
                let exit = f.block();
                f.blocks[2].term = Term::Branch(f.params[0], last, exit);
                f.blocks[last as usize].term = Term::Branch(f.params[2], 1, 4);
                f.blocks[exit as usize].term = Term::Ret(vec![]);
            }
            let mut opts = relax_session::Options::default();
            opts.opt = if rollback { vec!["-a64promoteidx".into()] } else { Vec::new() };
            let disabled = |token: &str| opt_off(&opts, token);
            assert!(promote_indexed_fields(&mut f.clone(), "x86_64", disabled));
            assert_eq!(promote_indexed_fields(&mut f, "aarch64", disabled), arm_promotes, "{m:?}, exits={}, rollback={rollback}", if extra_exit { 3 } else { 2 });
            f.verify().unwrap();
        }
    }

    /// A loop's carried field through a `&mut` parameter lives in a register when the pointer is
    /// captured only after the loop (a block the header cannot be reached from: a live split body's
    /// patched path, its guards' slow calls given the closure's pointers), and stays in memory when the
    /// capture may run before an iteration
    #[test]
    fn a_capture_after_the_loop_leaves_its_carried_field_promoted() {
        // the loop loads [p], and with `store` stores it back + 1; a call is given p in `capture_in`
        let carried = |capture_in: Option<usize>, store: bool| {
            let mut f = Func::new("carried".into(), 0);
            let (p, c, x, y) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.extend([p, c]);
            f.noalias.push(p);
            f.deref.push((p, 8));
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = vec![Inst::Load(Mem::Int(8, false), x, p, 0), Inst::IBinI(IOp::Add, U64, y, x, 1)];
            if store {
                f.blocks[1].insts.push(Inst::Store(Mem::Int(8, false), p, 0, y));
            }
            f.blocks[1].term = Term::Branch(c, 1, 2);
            f.blocks[2].term = Term::Ret(vec![]);
            if let Some(b) = capture_in {
                f.blocks[b].insts.push(Inst::Call(Callee::Fn(7), vec![p], vec![]));
            }
            for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
            f.verify().unwrap();
            f
        };
        let mut f = carried(Some(2), true);
        assert!(promote_loop_memory(&mut f), "a capture after the loop stopped the promotion");
        f.verify().unwrap();
        assert!(!f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))), "the field stayed in memory: {:?}", f.blocks[1].insts);
        let back = f.blocks.iter().position(|b| b.insts.iter().any(|i| matches!(i, Inst::Store(Mem::Int(8, false), _, 0, _))) && b.term == Term::Jump(2));
        assert!(back.is_some(), "no write-back before the block that captures it");
        let mut f = carried(Some(0), true);
        assert!(!promote_loop_memory(&mut f), "captured before the loop, it was promoted");
        // an invariant field: hoisted when nothing captures p, kept in memory when p is captured
        // after the loop (carried fields only there)
        let mut f = carried(None, false);
        assert!(promote_loop_memory(&mut f), "an invariant field of an uncaptured parameter was not hoisted");
        let mut f = carried(Some(2), false);
        assert!(!promote_loop_memory(&mut f), "captured after the loop, its invariant field was hoisted");
    }

    #[test]
    fn private_field_borrow_reloads_only_on_normal_return() {
        let mut f = Func::new("borrowed".into(), 0);
        let (p, cond, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let slot = f.slot(8, 8);
        let m = Mem::Int(8, false);
        let callee = Callee::Fn(7);
        f.params.push(cond);
        for _ in 0..6 { f.block(); }
        f.blocks[0].insts = vec![Inst::SlotAddr(p, slot), Inst::Store(m, p, 0, cond)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Load(m, x, p, 0), Inst::IBinI(IOp::Add, U64, x, x, 1), Inst::Store(m, p, 0, x)];
        f.blocks[1].term = Term::Branch(cond, 2, 3);
        f.blocks[2].insts = vec![Inst::Call(callee.clone(), vec![p], vec![])];
        f.blocks[2].term = Term::Invoke(3, 5);
        f.blocks[3].term = Term::Branch(cond, 1, 4);
        f.blocks[4].term = Term::Ret(vec![]);
        f.blocks[5].term = Term::Resume;
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        assert!(!promote_loop_memory(&mut f), "opaque borrow could keep an alias");
        f.nocapture.push((callee.clone(), 0, false, None));

        // Two slots that each fit individually must share one loop budget.
        let mut two = f.clone();
        let second = two.slot(8, 8);
        let q = two.vreg(Cls::I);
        two.blocks[0].insts.extend([Inst::SlotAddr(q, second), Inst::Store(m, q, 0, cond)]);
        two.blocks[1].insts.extend([Inst::Load(m, x, q, 0), Inst::Store(m, q, 0, cond)]);
        two.nocapture.push((callee.clone(), 1, false, None));
        let call = Inst::Call(callee.clone(), vec![p, q], vec![]);
        two.blocks[2].insts = vec![call; 12];
        for b in &mut two.blocks { b.pos.resize(b.insts.len(), 0); }
        assert!(promote_loop_memory(&mut two));
        two.verify().unwrap();
        assert_eq!(two.blocks[1].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), 1);

        let mut many = f.clone();
        many.blocks[2].insts = vec![Inst::Call(callee, vec![p], vec![]); 25];
        many.blocks[2].pos.resize(25, 0);
        assert!(!promote_loop_memory(&mut many));
        assert!(promote_loop_memory(&mut f));
        f.verify().unwrap();
        assert!(!f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(matches!(&f.blocks[2].insts[..], [Inst::Store(..), Inst::Call(..)]));
        let Term::Invoke(normal, 5) = f.blocks[2].term else { panic!("unwind must see memory as the callee left it") };
        assert!(matches!(&f.blocks[normal as usize].insts[..], [Inst::Load(..)]));
        assert!(!promote_loop_memory(&mut f), "materializations must not themselves get promoted");
    }

}

#[cfg(test)]
mod instcombine_tests {
    use super::*;
    use relax_backend::bitops::ext;

    const I8: IntTy = IntTy { bits: 8, signed: true };

    fn fixture(params: u32, regs: u32, blocks: u32) -> Func {
        let mut f = Func::new("instcombine".into(), 0);
        for _ in 0..regs { f.vreg(Cls::I); }
        f.params = (0..params).map(VReg).collect();
        f.rets = vec![Cls::I];
        for _ in 0..blocks { f.block(); }
        f
    }

    fn positions(f: &mut Func) {
        for b in &mut f.blocks { b.pos = vec![123; b.insts.len()]; }
    }

    fn check(f: &Func) {
        f.verify().unwrap();
        for b in &f.blocks {
            assert_eq!(b.insts.len(), b.pos.len());
            assert!(b.pos.iter().all(|&p| p == 123));
        }
    }

    fn simplify_ic(f: &mut Func, ic: bool) {
        let mut options = relax_session::Options::default();
        options.opt = vec!["-thread".into(), "-ifconv".into()];
        if !ic { options.opt.push("-ic".into()); }
        simplify(&options, f, None, true, false);
        check(f);
    }

    // Interpret the integer-only fixtures to check values as well as instruction shapes.
    fn eval(f: &Func, args: &[i64]) -> i64 {
        let mut values = vec![0; f.vregs.len()];
        for (&p, &x) in f.params.iter().zip(args) { values[p.0 as usize] = x; }
        let mut bi = 0;
        for _ in 0..64 {
            for i in &f.blocks[bi].insts {
                let get = |v: VReg| values[v.0 as usize];
                let (d, value) = match *i {
                    Inst::Iconst(d, x) => (d, x),
                    Inst::Mov(d, x) => (d, get(x)),
                    Inst::Conv(Conv::IntToInt(t), d, x) => (d, ext(get(x), t)),
                    Inst::IBinI(op, t, d, x, k) => (d, fold_ibin(op, t, get(x), k).unwrap()),
                    Inst::ICmpI(c, signed, d, x, k) => (d, cmp_i(c, signed, get(x), k) as i64),
                    Inst::Sel(d, c, x, y) => (d, get(if get(c) != 0 { x } else { y })),
                    _ => panic!("unsupported fixture instruction: {i:?}"),
                };
                values[d.0 as usize] = value;
            }
            match &f.blocks[bi].term {
                Term::Jump(b) => bi = *b as usize,
                Term::Branch(c, t, e) => bi = if values[c.0 as usize] != 0 { *t } else { *e } as usize,
                Term::Ret(v) => return values[v[0].0 as usize],
                _ => panic!("fixture did not return"),
            }
        }
        panic!("fixture did not terminate");
    }

    /// A pointer cell stepped around a loop: `p = leaf; p = (p + step) - 4 or leaf; p != 0`.
    /// `marked`: lowering's in-bounds marks on the step's results.
    fn stepped_pointer(marked: [bool; 2]) -> (Func, VReg) {
        let mut f = fixture(3, 9, 3);
        let [base, step, cond, leaf, p, next, back, selected, result] = std::array::from_fn::<_, 9, _>(|i| VReg(i as u32));
        f.nonnull.push(leaf);
        f.nonnull.extend([next, back].into_iter().zip(marked).filter_map(|(v, m)| m.then_some(v)));
        f.blocks[0].insts = vec![Inst::Load(Mem::Int(8, false), leaf, base, 0), Inst::Mov(p, leaf)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![
            Inst::IBin(IOp::Add, U64, next, p, step),
            Inst::IBinI(IOp::Add, U64, back, next, -4),
            Inst::Sel(selected, cond, back, leaf),
            Inst::Mov(p, selected),
            Inst::ICmpI(Cond::Ne, false, result, p, 0),
        ];
        f.blocks[1].term = Term::Branch(cond, 1, 2);
        f.blocks[2].term = Term::Ret(vec![result]);
        positions(&mut f);
        (f, result)
    }

    #[test]
    fn indexed_slot_forwarding_keeps_clobbered_addresses_and_values() {
        for (changed_index, aliased) in [(false, false), (true, false), (false, true)] {
            let mut f = Func::new("indexed_field".into(), 0);
            let slot = f.slot(16, 8);
            let [arg, condition, index, base, p, again, q, result] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.extend([arg, condition]);
            f.rets.push(Cls::I);
            for _ in 0..3 { f.block(); }
            let mem = Mem::Int(8, false);
            f.blocks[0].insts = vec![
                Inst::IBinI(IOp::And, U64, index, arg, 8), Inst::SlotAddr(base, slot),
                Inst::IBin(IOp::Add, U64, p, base, index), Inst::Store(mem, p, 0, arg),
            ];
            f.blocks[0].term = Term::Branch(condition, 1, 2);
            if changed_index { f.blocks[1].insts.push(Inst::Iconst(index, 0)); }
            if aliased {
                f.blocks[1].insts.push(Inst::Store(Mem::Int(1, false), p, 0, condition));
            }
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].insts = vec![Inst::SlotAddr(again, slot), Inst::IBin(IOp::Add, U64, q, again, index), Inst::Load(mem, result, q, 0)];
            f.blocks[2].term = Term::Ret(vec![result]);
            positions(&mut f);
            f.verify().unwrap();
            assert_eq!(share_indexed_slot_addresses(&mut f), !changed_index);
            local_copy_prop(&mut f);
            assert_eq!(forward_diamond_slots(&mut f), !changed_index && !aliased);
            f.verify().unwrap();
        }
    }

    #[test]
    fn nonnull_loop_carried_pointer_arithmetic() {
        let (mut f, result) = stepped_pointer([true, true]);
        assert!(fold_nonnull(&mut f));
        assert_eq!(f.blocks[1].insts.last(), Some(&Inst::Iconst(result, 1)));
        check(&f);
    }

    /// Only in-bounds offsets keep a pointer non-null: one unmarked step (`wrapping_add`, an
    /// integer add) may reach 0, and so may a marked result with a second definition.
    #[test]
    fn nonnull_unmarked_pointer_arithmetic_stays_unknown() {
        for marked in [[false, false], [true, false], [false, true]] {
            let (mut f, _) = stepped_pointer(marked);
            assert!(!fold_nonnull(&mut f), "marks {marked:?}");
            assert!(matches!(f.blocks[1].insts.last(), Some(Inst::ICmpI(..))), "marks {marked:?}");
            check(&f);
        }
        let (mut f, _) = stepped_pointer([true, true]);
        let (step, next) = (VReg(1), VReg(5));
        f.blocks[0].insts.push(Inst::Mov(next, step));
        f.blocks[0].pos.push(123);
        assert!(!fold_nonnull(&mut f), "a second definition of a marked result");
        check(&f);
    }

    #[test]
    fn integer_add_and_nullable_def_stay_unknown() {
        for marked in [false, true] {
            let mut f = fixture(1, 4, 1);
            let (base, p, sum, result) = (VReg(0), VReg(1), VReg(2), VReg(3));
            f.blocks[0].insts = if marked {
                f.nonnull.push(p);
                vec![Inst::Load(Mem::Int(8, false), p, base, 0), Inst::Iconst(p, 0)]
            } else {
                vec![Inst::Iconst(p, 7)]
            };
            f.blocks[0].insts.extend([Inst::IBinI(IOp::Add, U64, sum, p, 4), Inst::ICmpI(Cond::Ne, false, result, sum, 0)]);
            f.blocks[0].term = Term::Ret(vec![result]);
            positions(&mut f);
            assert!(!fold_nonnull(&mut f));
            assert!(matches!(f.blocks[0].insts.last(), Some(Inst::ICmpI(..))));
            check(&f);
        }
    }

    #[test]
    fn nonnull_reaches_fixpoint_past_sixteen_sweeps() {
        let mut f = fixture(0, 23, 23);
        f.blocks[0].insts = vec![Inst::Iconst(VReg(0), 0)];
        f.blocks[0].term = Term::Jump(21);
        for v in 1..=21 {
            let bi = 22 - v;
            f.blocks[bi].insts = vec![Inst::Mov(VReg(v as u32), VReg(v as u32 - 1))];
            f.blocks[bi].term = Term::Jump(if bi == 1 { 22 } else { bi as u32 - 1 });
        }
        f.blocks[22].insts = vec![Inst::ICmpI(Cond::Ne, false, VReg(22), VReg(21), 0)];
        f.blocks[22].term = Term::Ret(vec![VReg(22)]);
        positions(&mut f);
        assert!(!fold_nonnull(&mut f));
        check(&f);
    }

    #[test]
    fn nonnull_address_leaves_and_switch() {
        for leaf in [Inst::SlotAddr(VReg(0), 0), Inst::Addr(VReg(0), Sym::new(0)), Inst::FnAddr(VReg(0), 0)] {
            for ic in [false, true] {
                let mut f = fixture(0, 3, 1);
                f.slot(8, 8);
                // an in-bounds offset of the address, as lowering marks one
                f.nonnull.push(VReg(1));
                f.blocks[0].insts = vec![leaf.clone(), Inst::IBinI(IOp::Add, U64, VReg(1), VReg(0), -4), Inst::ICmpI(Cond::Eq, false, VReg(2), VReg(1), 0)];
                f.blocks[0].term = Term::Ret(vec![VReg(2)]);
                positions(&mut f);
                simplify_ic(&mut f, ic);
                assert_eq!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::ICmpI(..))), !ic);
                if ic { assert_eq!(eval(&f, &[]), 0); }
            }
        }
    }

    /// `((a < 5 ? k1 : k2) & m) cc k`: the select-tree compare fold narrows through a low mask of
    /// any width (`n % 2 == 0` is `n & 1`, one bit) and folds to what the unfolded code computes:
    /// the masked arms zero-extended also under a signed compare (`(7 & 7) <s 4` is false), and a
    /// mask with a gap (5, 0x50) not read as the low bits up to its top one.
    #[test]
    fn low_mask_compare_of_a_constant_select() {
        let conds = [(Cond::Eq, false), (Cond::Ne, false), (Cond::Gt, false), (Cond::Lt, true), (Cond::Gt, true), (Cond::Le, true), (Cond::Ge, true)];
        for (k1, k2) in [(130, 131), (0x1c2, 0x101), (7, 2), (0x5f, 0x20)] {
            for m in [1, 3, 5, 7, 0x3f, 0x50, 0xff, 0x7ff] {
                for (cc, signed) in conds {
                    for k in [-1, 0, 1, 2, 3, 4] {
                        let mut f = fixture(1, 7, 1);
                        let [a, c, x1, x2, sel, low, d] = std::array::from_fn::<_, 7, _>(|i| VReg(i as u32));
                        f.blocks[0].insts = vec![
                            Inst::ICmpI(Cond::Lt, false, c, a, 5),
                            Inst::Iconst(x1, k1),
                            Inst::Iconst(x2, k2),
                            Inst::Sel(sel, c, x1, x2),
                            Inst::IBinI(IOp::And, U64, low, sel, m),
                            Inst::ICmpI(cc, signed, d, low, k),
                        ];
                        f.blocks[0].term = Term::Ret(vec![d]);
                        positions(&mut f);
                        simplify_ic(&mut f, true);
                        for (arg, kv) in [(0, k1), (9, k2)] {
                            assert_eq!(eval(&f, &[arg]), cmp_i(cc, signed, kv & m, k) as i64, "({k1:#x} or {k2:#x}) & {m:#x} {cc:?} signed {signed} {k}, the {kv:#x} arm: {:?}", f.blocks[0].insts);
                        }
                    }
                }
            }
        }
    }

    fn phi_fixture(narrow: bool, cc: Cond, signed: bool, k: i64) -> Func {
        let mut f = fixture(2, 5, 4);
        f.blocks[0].term = Term::Branch(VReg(0), 1, 2);
        f.blocks[1].insts = vec![Inst::Iconst(VReg(2), 255)];
        f.blocks[2].insts = vec![Inst::Iconst(VReg(2), 1)];
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].term = Term::Jump(3);
        if narrow { f.blocks[3].insts.push(Inst::Conv(Conv::IntToInt(I8), VReg(3), VReg(2))); }
        f.blocks[3].insts.push(Inst::ICmpI(cc, signed, VReg(4), if narrow { VReg(3) } else { VReg(2) }, k));
        f.blocks[3].term = Term::Ret(vec![VReg(4)]);
        positions(&mut f);
        f
    }

    #[test]
    fn compares_constant_phis_with_narrowing_and_switch() {
        for narrow in [false, true] {
            for signed in [false, true] {
                for cc in [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge] {
                    for ic in [false, true] {
                        let mut f = phi_fixture(narrow, cc, signed, 1);
                        let expected = [eval(&f, &[0, 0]), eval(&f, &[1, 0])];
                        simplify_ic(&mut f, ic);
                        assert_eq!([eval(&f, &[0, 0]), eval(&f, &[1, 0])], expected);
                        assert_eq!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::ICmpI(..))), !ic);
                    }
                }
            }
        }
    }

    fn ordering_loop_fixture(narrow: bool) -> Func {
        let mut f = fixture(2, 8, 8);
        let [choice, count, ordering, narrowed, result, again, less, equal] = std::array::from_fn::<_, 8, _>(|i| VReg(i as u32));
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmpI(Cond::Lt, true, less, choice, 0)];
        f.blocks[1].term = Term::Branch(less, 2, 3);
        f.blocks[2].insts = vec![Inst::Iconst(ordering, if narrow { 255 } else { -1 })];
        f.blocks[2].term = Term::Jump(6);
        f.blocks[3].insts = vec![Inst::ICmpI(Cond::Eq, true, equal, choice, 0)];
        f.blocks[3].term = Term::Branch(equal, 4, 5);
        f.blocks[4].insts = vec![Inst::Iconst(ordering, 0)];
        f.blocks[4].term = Term::Jump(6);
        f.blocks[5].insts = vec![Inst::Iconst(ordering, 1)];
        f.blocks[5].term = Term::Jump(6);
        if narrow { f.blocks[6].insts.push(Inst::Conv(Conv::IntToInt(I8), narrowed, ordering)); }
        f.blocks[6].insts.extend([
            Inst::ICmpI(Cond::Eq, true, result, if narrow { narrowed } else { ordering }, 1),
            Inst::IBinI(IOp::Xor, U64, choice, choice, 1),
            Inst::IBinI(IOp::Sub, U64, count, count, 1),
            Inst::ICmpI(Cond::Ne, false, again, count, 0),
        ]);
        f.blocks[6].term = Term::Branch(again, 1, 7);
        f.blocks[7].term = Term::Ret(vec![result]);
        positions(&mut f);
        f
    }

    fn has_ordering_compare(f: &Func) -> bool {
        f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::ICmpI(Cond::Eq, true, _, _, 1)))
    }

    #[test]
    fn per_iteration_ordering_phi_still_folds() {
        for narrow in [false, true] {
            for ic in [false, true] {
                let mut f = ordering_loop_fixture(narrow);
                let args: Vec<_> = [-1, 0, 1].into_iter().flat_map(|choice| (1..=3).map(move |n| [choice, n])).collect();
                let expected: Vec<_> = args.iter().map(|a| eval(&f, a)).collect();
                simplify_ic(&mut f, ic);
                assert_eq!(has_ordering_compare(&f), !ic);
                assert_eq!(args.iter().map(|a| eval(&f, a)).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn loop_carried_constant_phi_is_not_folded() {
        for narrow in [false, true] {
            let mut f = fixture(1, 5, 4);
            let [count, value, result, again, narrowed] = std::array::from_fn::<_, 5, _>(|i| VReg(i as u32));
            f.blocks[0].insts = vec![Inst::Iconst(value, 255)];
            f.blocks[0].term = Term::Jump(1);
            if narrow { f.blocks[1].insts.push(Inst::Conv(Conv::IntToInt(I8), narrowed, value)); }
            f.blocks[1].insts.extend([
                Inst::ICmpI(Cond::Eq, true, result, if narrow { narrowed } else { value }, 1),
                Inst::IBinI(IOp::Sub, U64, count, count, 1),
                Inst::ICmpI(Cond::Ne, false, again, count, 0),
            ]);
            f.blocks[1].term = Term::Branch(again, 2, 3);
            f.blocks[2].insts = vec![Inst::Iconst(value, 1)];
            f.blocks[2].term = Term::Jump(1);
            f.blocks[3].term = Term::Ret(vec![result]);
            positions(&mut f);
            let nv = f.vregs.len();
            let expected: Vec<_> = (1..=3).map(|n| eval(&f, &[n])).collect();
            simplify_ic(&mut f, true);
            assert!(has_ordering_compare(&f));
            assert!(f.vregs.len() <= nv, "a loop-carried phi must not gain a boolean shadow");
            assert_eq!((1..=3).map(|n| eval(&f, &[n])).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn phi_header_latch_and_bypass_definitions_are_not_folded() {
        for case in 0..3 {
            let mut f = ordering_loop_fixture(false);
            match case {
                0 => f.blocks[1].insts.insert(0, Inst::Iconst(VReg(2), -1)),
                1 => f.blocks[6].insts.push(Inst::Iconst(VReg(2), 1)),
                // Same loop depth, but the definition can return to the header
                // without executing the compare.
                _ => f.blocks[2].term = Term::Branch(VReg(0), 1, 6),
            }
            positions(&mut f);
            let expected: Vec<_> = (1..=3).map(|n| eval(&f, &[0, n])).collect();
            simplify_ic(&mut f, true);
            assert!(has_ordering_compare(&f));
            assert_eq!((1..=3).map(|n| eval(&f, &[0, n])).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn phi_copy_of_a_loop_carried_value_is_not_folded() {
        let mut f = ordering_loop_fixture(false);
        let carried = f.vreg(Cls::I);
        f.blocks[0].insts.push(Inst::Iconst(carried, 255));
        for b in [2, 4, 5] { f.blocks[b].insts[0] = Inst::Mov(VReg(2), carried); }
        f.blocks[6].insts.push(Inst::Iconst(carried, 1));
        positions(&mut f);
        let expected: Vec<_> = (1..=3).map(|n| eval(&f, &[0, n])).collect();
        simplify_ic(&mut f, true);
        assert!(has_ordering_compare(&f));
        assert_eq!((1..=3).map(|n| eval(&f, &[0, n])).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn phi_with_nonconstant_definition_is_untouched() {
        let mut f = phi_fixture(false, Cond::Eq, false, 1);
        f.blocks[2].insts[0] = Inst::IBinI(IOp::Or, U64, VReg(2), VReg(1), 2);
        simplify_ic(&mut f, true);
        assert!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::ICmpI(..))));
        assert_eq!(eval(&f, &[0, 1]), 0);
    }

    #[test]
    fn phi_copies_and_narrowing_capture_the_old_value() {
        for narrow in [false, true] {
            let mut f = phi_fixture(false, Cond::Eq, true, 1);
            f.blocks[3].insts = vec![
                if narrow { Inst::Conv(Conv::IntToInt(I8), VReg(3), VReg(2)) } else { Inst::Mov(VReg(3), VReg(2)) },
                Inst::Iconst(VReg(2), 1),
                Inst::ICmpI(Cond::Eq, true, VReg(4), VReg(3), 1),
            ];
            if !narrow {
                // Make the copied value a multi-def phi too, with its last definition
                // still reading the original phi before it is overwritten.
                f.blocks[3].insts.insert(0, Inst::Iconst(VReg(3), -1));
            }
            positions(&mut f);
            simplify_ic(&mut f, true);
            assert_eq!(eval(&f, &[0, 0]), 1);
            assert_eq!(eval(&f, &[1, 0]), 0);
            assert!(!f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::ICmpI(..))));
        }
    }

    #[test]
    fn phi_copy_depth_is_bounded() {
        let mut f = fixture(0, 6, 1);
        f.blocks[0].insts.push(Inst::Iconst(VReg(0), 1));
        for v in 1..6 { f.blocks[0].insts.push(Inst::Mov(VReg(v), VReg(v - 1))); }
        f.blocks[0].term = Term::Ret(vec![VReg(5)]);
        positions(&mut f);
        let defs: Vec<_> = (0..6).map(|ii| vec![(0, ii)]).collect();
        assert!(const_phi(&f, &defs, &[1; 6], VReg(4), 0));
        assert!(!const_phi(&f, &defs, &[1; 6], VReg(5), 0));
        check(&f);
    }

    fn conv_fixture(types: &[IntTy]) -> Func {
        let mut f = fixture(1, types.len() as u32 + 1, 1);
        for (i, &t) in types.iter().enumerate() {
            f.blocks[0].insts.push(Inst::Conv(Conv::IntToInt(t), VReg(i as u32 + 1), VReg(i as u32)));
        }
        f.blocks[0].term = Term::Ret(vec![VReg(types.len() as u32)]);
        positions(&mut f);
        f
    }

    #[test]
    fn conversion_chains_and_switch() {
        for types in [&[I32, I32, I32][..], &[I32, I8][..], &[I32, U32][..]] {
            for ic in [false, true] {
                let mut f = conv_fixture(types);
                let expected: Vec<_> = [-1, 0, 255, 256, i64::MAX].iter().map(|&x| eval(&f, &[x])).collect();
                simplify_ic(&mut f, ic);
                assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Conv(..))).count(), if ic { 1 } else { types.len() });
                assert_eq!([-1, 0, 255, 256, i64::MAX].iter().map(|&x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn widening_conversion_and_reassigned_source_are_preserved() {
        let mut f = conv_fixture(&[I8, I32]);
        simplify_ic(&mut f, true);
        assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Conv(..))).count(), 2);
        assert_eq!(eval(&f, &[255]), -1);

        let mut f = conv_fixture(&[I32, I8]);
        f.blocks[0].insts.insert(1, Inst::Iconst(VReg(0), 0));
        positions(&mut f);
        simplify_ic(&mut f, true);
        assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Conv(..))).count(), 2);
        assert_eq!(eval(&f, &[258]), 2);
    }

    fn niche_fixture(op: IOp, cc: Cond, mask: i64) -> Func {
        let mut f = fixture(1, 4, 1);
        f.blocks[0].insts = vec![
            Inst::IBinI(op, U64, VReg(1), VReg(0), if op == IOp::Add { -3 } else { 3 }),
            Inst::IBinI(IOp::And, U64, VReg(2), VReg(1), mask),
            Inst::ICmpI(cc, false, VReg(3), VReg(2), 0),
        ];
        f.blocks[0].term = Term::Ret(vec![VReg(3)]);
        positions(&mut f);
        f
    }

    #[test]
    fn niche_compares_and_switch() {
        for op in [IOp::Add, IOp::Sub] {
            for cc in [Cond::Eq, Cond::Ne] {
                for ic in [false, true] {
                    let mut f = niche_fixture(op, cc, 7);
                    simplify_ic(&mut f, ic);
                    assert!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::ICmpI(c, _, _, _, k) if *c == cc && *k == if ic { 3 } else { 0 })));
                    assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Add | IOp::Sub, ..))), !ic);
                    for x in -16..16 {
                        assert_eq!(eval(&f, &[x]), (((x - 3) & 7 == 0) == (cc == Cond::Eq)) as i64);
                    }
                }
            }
        }
    }

    #[test]
    fn niche_non_low_mask_and_multiple_definitions_are_preserved() {
        for multi in [false, true] {
            let mut f = niche_fixture(IOp::Add, Cond::Eq, if multi { 7 } else { 5 });
            if multi { f.blocks[0].insts.insert(1, Inst::IBinI(IOp::Add, U64, VReg(1), VReg(0), -5)); }
            positions(&mut f);
            let expected: Vec<_> = (0..8).map(|x| eval(&f, &[x])).collect();
            simplify_ic(&mut f, true);
            assert!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, ..))));
            assert_eq!((0..8).map(|x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn niche_captures_source_before_reassignment() {
        let mut f = niche_fixture(IOp::Add, Cond::Eq, 7);
        f.blocks[0].insts.insert(1, Inst::Iconst(VReg(0), 0));
        positions(&mut f);
        simplify_ic(&mut f, true);
        assert_eq!(eval(&f, &[3]), 1);
        assert_eq!(eval(&f, &[4]), 0);
    }

    #[test]
    fn niche_signed_mask_and_truncating_subtraction() {
        for mask in [255, 511] {
            let mut f = niche_fixture(IOp::Add, Cond::Eq, mask);
            f.blocks[0].insts[0] = Inst::IBinI(IOp::Add, I8, VReg(1), VReg(0), -255);
            f.blocks[0].insts[1] = Inst::IBinI(IOp::And, if mask == 255 { I8 } else { U64 }, VReg(2), VReg(1), mask);
            let expected: Vec<_> = [-1, 0, 1, 255, 256, 511].iter().map(|&x| eval(&f, &[x])).collect();
            simplify_ic(&mut f, true);
            assert_eq!([-1, 0, 1, 255, 256, 511].iter().map(|&x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
            assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, ..))), mask == 511);
        }
    }

    fn sink_fixture(load: bool) -> Func {
        let mut f = fixture(3, 4, 3);
        f.blocks[0].insts = vec![if load { Inst::Load(Mem::Int(8, false), VReg(3), VReg(1), 8) } else { Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 4) }];
        f.blocks[0].term = Term::Branch(VReg(0), 1, 2);
        f.blocks[1].term = Term::Ret(vec![VReg(3)]);
        f.blocks[2].term = Term::Ret(vec![VReg(2)]);
        positions(&mut f);
        f
    }

    #[test]
    fn sinks_loads_and_alu_to_the_using_successor() {
        for load in [false, true] {
            let mut f = sink_fixture(load);
            let inst = f.blocks[0].insts[0].clone();
            assert!(sink_to_successor(&mut f));
            assert!(f.blocks[0].insts.is_empty());
            assert_eq!(f.blocks[1].insts, vec![inst]);
            assert!(f.blocks[2].insts.is_empty());
            check(&f);
        }
    }

    #[test]
    fn sinking_leaves_copies_in_place() {
        // an iterator `next`'s element copy before its guard: once inlined into a loop the
        // guard block must keep it (or threading rotates the loop away from loops.rs's shape)
        let mut f = sink_fixture(false);
        f.blocks[0].insts = vec![Inst::Mov(VReg(3), VReg(2))];
        positions(&mut f);
        assert!(!sink_to_successor(&mut f));
        assert_eq!(f.blocks[0].insts, vec![Inst::Mov(VReg(3), VReg(2))]);
        check(&f);
    }

    #[test]
    fn sinking_leaves_loop_header_loads_and_alu_in_place() {
        for load in [false, true] {
            let mut f = fixture(3, 4, 4);
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = sink_fixture(load).blocks[0].insts.clone();
            f.blocks[1].term = Term::Branch(VReg(0), 2, 3);
            f.blocks[2].insts = vec![Inst::Store(Mem::Int(8, false), VReg(1), 0, VReg(3))];
            f.blocks[2].term = Term::Jump(1);
            f.blocks[3].term = Term::Ret(vec![VReg(2)]);
            positions(&mut f);
            let before = f.dump();
            assert!(!sink_to_successor(&mut f));
            assert_eq!(f.dump(), before);
            check(&f);
        }
    }

    #[test]
    fn sinking_does_not_cross_loop_depths() {
        for nested in [false, true] {
            let mut f = fixture(3, 4, 6);
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].term = Term::Branch(VReg(0), 2, 5);
            f.blocks[2].term = Term::Jump(3);
            f.blocks[3].insts = vec![Inst::Load(Mem::Int(8, false), VReg(3), VReg(1), 0)];
            f.blocks[3].term = Term::Branch(VReg(0), if nested { 2 } else { 1 }, 4);
            f.blocks[4].insts = vec![Inst::Store(Mem::Int(8, false), VReg(1), 0, VReg(3))];
            f.blocks[4].term = if nested { Term::Jump(1) } else { Term::Ret(vec![VReg(2)]) };
            f.blocks[5].term = Term::Ret(vec![VReg(2)]);
            positions(&mut f);
            let depth = relax_backend::regalloc::loop_depths(&f, &reachable(&f));
            assert_eq!((depth[3], depth[4]), if nested { (2, 1) } else { (1, 0) });
            let before = f.dump();
            assert!(!sink_to_successor(&mut f));
            assert_eq!(f.dump(), before);
            check(&f);
        }
    }

    #[test]
    fn byte_add_loop_still_vectorizes_after_sinking() {
        let mut f = fixture(4, 8, 5);
        let [a, b, out, count, x, y, sum, more] = std::array::from_fn::<_, 8, _>(|i| VReg(i as u32));
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Load(Mem::Int(1, false), x, a, 0), Inst::ICmpI(Cond::Ne, false, more, count, 0)];
        f.blocks[1].term = Term::Branch(more, 2, 4);
        f.blocks[1].term_pos = 123;
        f.blocks[2].insts = vec![Inst::Load(Mem::Int(1, false), y, b, 0)];
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].insts = vec![
            Inst::IBin(IOp::Add, IntTy { bits: 8, signed: false }, sum, x, y),
            Inst::Store(Mem::Int(1, false), out, 0, sum),
            Inst::IBinI(IOp::Add, U64, a, a, 1),
            Inst::IBinI(IOp::Add, U64, b, b, 1),
            Inst::IBinI(IOp::Add, U64, out, out, 1),
            Inst::IBinI(IOp::Sub, U64, count, count, 1),
        ];
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret(vec![count]);
        positions(&mut f);
        let header = f.blocks[1].insts.clone();
        assert!(sink_to_successor(&mut f));
        assert_eq!(f.blocks[1].insts, header);
        assert!(f.blocks[2].insts.is_empty()); // Same-depth body-to-body sinking remains enabled.
        assert!(crate::loops::vectorize_reductions(&relax_session::Options::default(), &mut f));
        let wide = &f.blocks.iter().find(|b| b.insts.iter().any(|i| matches!(i, Inst::VX(VX::Add(VW::B), ..)))).unwrap().insts;
        assert_eq!(wide.iter().filter(|i| matches!(i, Inst::VLoad(..))).count(), 2);
        assert_eq!(wide.iter().filter(|i| matches!(i, Inst::VStore(..))).count(), 1);
        check(&f);
    }

    #[test]
    fn store_call_copy_and_atomics_block_load_sinking() {
        for effect in [
            Inst::Store(Mem::Int(8, false), VReg(1), 8, VReg(2)),
            Inst::Call(Callee::Fn(0), vec![], vec![]),
            Inst::Copy(VReg(1), VReg(2), 8),
            Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Acquire, VReg(4), VReg(1)),
            Inst::AtomicStore(Mem::Int(8, false), AtomOrd::SeqCst, VReg(1), VReg(2)),
            Inst::Fence(AtomOrd::SeqCst, false),
        ] {
            let mut f = sink_fixture(true);
            f.vreg(Cls::I);
            f.blocks[0].insts.push(effect);
            positions(&mut f);
            let before = f.dump();
            assert!(!sink_to_successor(&mut f));
            assert_eq!(f.dump(), before);
            check(&f);
        }
    }

    #[test]
    fn extra_uses_predecessors_and_redefinitions_block_sinking() {
        for case in 0..4 {
            let mut f = sink_fixture(true);
            match case {
                0 => f.blocks[2].term = Term::Ret(vec![VReg(3)]),
                1 => f.blocks[2].term = Term::Jump(1),
                2 => f.blocks[0].insts.push(Inst::Mov(VReg(1), VReg(2))),
                _ => f.blocks[1].insts.push(Inst::Iconst(VReg(3), 1)),
            }
            positions(&mut f);
            let before = f.dump();
            assert!(!sink_to_successor(&mut f));
            assert_eq!(f.dump(), before);
            check(&f);
        }
    }

    #[test]
    fn sinking_does_not_cascade_within_one_pass() {
        let mut f = fixture(2, 4, 4);
        f.blocks[0].insts = vec![Inst::IBinI(IOp::Add, U64, VReg(2), VReg(1), 4)];
        f.blocks[0].term = Term::Branch(VReg(0), 1, 3);
        f.blocks[1].insts = vec![Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 8)];
        f.blocks[1].term = Term::Jump(2);
        f.blocks[2].term = Term::Ret(vec![VReg(3)]);
        f.blocks[3].term = Term::Ret(vec![VReg(1)]);
        positions(&mut f);
        assert!(sink_to_successor(&mut f));
        assert_eq!(f.blocks[1].insts, vec![Inst::IBinI(IOp::Add, U64, VReg(2), VReg(1), 4)]);
        assert_eq!(f.blocks[2].insts, vec![Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 8)]);
        assert_eq!(eval(&f, &[1, 7]), 19);
        check(&f);
    }

    #[test]
    fn sinking_switch() {
        for ic in [false, true] {
            let mut f = sink_fixture(true);
            simplify_ic(&mut f, ic);
            assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::Load(..))), !ic);
            assert_eq!(f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Load(..))), ic);
        }
    }
}

#[cfg(test)]
mod narrow_store_tests {
    use super::*;

    fn fixture(m: Mem, loads: bool) -> (Func, VReg, VReg, VReg) {
        let mut f = Func::new("narrow_stores".into(), 0);
        let p = f.vreg(Cls::I);
        f.params.push(p);
        let b = f.vreg(Cls::I);
        let d = f.vreg(match m { Mem::F32 => Cls::F32, Mem::F64 => Cls::F64, _ => Cls::I });
        f.rets.push(f.vregs[d.0 as usize]);
        let sl = f.slot(16, 8);
        f.block();
        f.blocks[0].insts.push(Inst::SlotAddr(b, sl));
        let n = mem_size(m);
        let mut values = Vec::new();
        for i in 0..n {
            let v = f.vreg(Cls::I);
            values.push(v);
            f.blocks[0].insts.push(if loads { Inst::Load(Mem::Int(1, false), v, p, 12 + i) } else { Inst::Iconst(v, -1 - i as i64) });
        }
        for i in (0..n).rev() {
            f.blocks[0].insts.push(Inst::Store(Mem::Int(1, false), b, 2 + i, values[i as usize]));
        }
        f.blocks[0].insts.push(Inst::Load(m, d, b, 2));
        f.blocks[0].pos = vec![123; f.blocks[0].insts.len()];
        f.blocks[0].term = Term::Ret(vec![d]);
        (f, p, b, d)
    }

    fn check(f: &Func) {
        f.verify().unwrap();
        for b in &f.blocks {
            assert_eq!(b.insts.len(), b.pos.len());
            assert!(b.pos.iter().all(|&p| p == 123));
        }
    }

    #[test]
    fn forwards_byte_loads() {
        for m in [Mem::Int(2, true), Mem::Int(4, false), Mem::Int(8, false), Mem::F32, Mem::F64] {
            let (mut f, p, _, d) = fixture(m, true);
            assert!(forward_narrow_stores(&mut f));
            assert!(matches!(f.blocks[0].insts.last(), Some(Inst::Load(mm, dd, pp, 12)) if (*mm, *dd, *pp) == (m, d, p)));
            assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Store(..))).count(), mem_size(m) as usize);
            check(&f);
        }
    }

    #[test]
    fn call_blocks_forwarding() {
        let (mut f, _, _, _) = fixture(Mem::Int(4, false), true);
        let at = f.blocks[0].insts.len() - 1;
        f.blocks[0].insts.insert(at, Inst::Call(Callee::Fn(0), vec![], vec![]));
        f.blocks[0].pos.insert(at, 123);
        let before = f.dump();
        assert!(!forward_narrow_stores(&mut f));
        assert_eq!(f.dump(), before);
        check(&f);
    }

    #[test]
    fn assembles_values_and_extends_result() {
        for m in [Mem::Int(2, true), Mem::Int(4, false), Mem::Int(8, true), Mem::F32, Mem::F64] {
            let (mut f, _, _, d) = fixture(m, false);
            assert!(forward_narrow_stores(&mut f));
            let mut known = vec![None; f.vregs.len()];
            for inst in &f.blocks[0].insts {
                match *inst {
                    Inst::Iconst(v, x) => known[v.0 as usize] = Some(K::I(x)),
                    Inst::Conv(c, v, a) => known[v.0 as usize] = fold_conv(c, known[a.0 as usize].unwrap()),
                    Inst::IBinI(IOp::Shl, t, v, a, k) => {
                        let Some(K::I(x)) = known[a.0 as usize] else { panic!() };
                        known[v.0 as usize] = Some(K::I(extend_const(x << k, t)));
                    }
                    Inst::IBin(IOp::Or, t, v, a, b) => {
                        let (Some(K::I(x)), Some(K::I(y))) = (known[a.0 as usize], known[b.0 as usize]) else { panic!() };
                        known[v.0 as usize] = Some(K::I(extend_const(x | y, t)));
                    }
                    _ => {}
                }
            }
            let bits = (0..mem_size(m)).fold(0u64, |v, i| v | ((255 - i as u64) << (8 * i))) as i64;
            match (m, known[d.0 as usize].unwrap()) {
                (Mem::Int(n, signed), K::I(x)) => assert_eq!(x, extend_const(bits, IntTy { bits: n * 8, signed })),
                (Mem::F32, K::F(x, false)) => assert_eq!(x, bits as u32 as u64),
                (Mem::F64, K::F(x, true)) => assert_eq!(x, bits as u64),
                _ => panic!("wrong result kind"),
            }
            assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::IBin(IOp::Or, ..))).count(), mem_size(m) as usize - 1);
            check(&f);
        }
    }

    #[test]
    fn forwards_from_single_predecessor_chain() {
        let (mut f, p, _, d) = fixture(Mem::Int(4, false), true);
        let tail = f.blocks[0].insts.split_off(5);
        f.blocks[0].pos.truncate(5);
        f.block();
        f.blocks[1].pos = vec![123; tail.len()];
        f.blocks[1].insts = tail;
        f.blocks[1].term = Term::Ret(vec![d]);
        f.blocks[0].term = Term::Branch(p, 1, 1);
        assert!(forward_narrow_stores(&mut f));
        assert!(matches!(f.blocks[1].insts.last(), Some(Inst::Load(Mem::Int(4, false), _, pp, 12)) if *pp == p));
        check(&f);
    }

    #[test]
    fn same_slot_and_outside_store_use_assembly() {
        for same_slot in [false, true] {
            let (mut f, p, b, _) = fixture(Mem::Int(4, false), true);
            if same_slot {
                f.params.clear();
                f.blocks[0].insts.insert(1, Inst::IBinI(IOp::Add, U64, p, b, 10));
                f.blocks[0].pos.insert(1, 123);
            } else {
                let at = f.blocks[0].insts.len() - 1;
                f.blocks[0].insts.insert(at, Inst::Store(Mem::Int(4, false), b, 8, p));
                f.blocks[0].pos.insert(at, 123);
            }
            assert!(forward_narrow_stores(&mut f));
            assert!(matches!(f.blocks[0].insts.last(), Some(Inst::Conv(..))));
            check(&f);
        }
    }

    #[test]
    fn redefined_value_or_base_blocks_forwarding() {
        for redefine_base in [false, true] {
            let (mut f, _, b, _) = fixture(Mem::Int(4, false), false);
            let v = if redefine_base { b } else {
                let Inst::Store(_, _, _, v) = f.blocks[0].insts[5] else { panic!() };
                v
            };
            let at = f.blocks[0].insts.len() - 1;
            f.blocks[0].insts.insert(at, Inst::Iconst(v, 0));
            f.blocks[0].pos.insert(at, 123);
            assert!(!forward_narrow_stores(&mut f));
            check(&f);
        }
    }
}

#[cfg(test)]
mod inline_priority_tests {
    use super::tests::fill;
    use super::*;

    fn callee(size: usize) -> Func {
        let mut f = Func::new("callee".into(), 0);
        let v = f.vreg(Cls::I);
        f.block();
        // Real work: the cost model deliberately does not charge constants.
        f.blocks[0].insts = vec![Inst::IBinI(IOp::Add, I64, v, v, 1); size];
        if size != 0 { f.blocks[0].insts[0] = Inst::Iconst(v, 1); }
        f.blocks[0].pos = vec![0; size];
        f.blocks[0].term = Term::Ret(vec![]);
        f
    }

    fn caller() -> Func {
        let mut f = Func::new("caller".into(), 0);
        let cond = f.vreg(Cls::I);
        f.params.push(cond);
        for _ in 0..3 { f.block(); }
        f.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
        f.blocks[0].pos = vec![0];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
        f.blocks[1].pos = vec![0];
        f.blocks[1].term = Term::Branch(cond, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        f
    }

    fn one_call(id: u32) -> Func {
        let mut f = callee(0);
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(id), vec![], vec![]));
        f.blocks[0].pos.push(0);
        f
    }

    fn two_calls(a: u32, b: u32) -> Func {
        let mut f = one_call(a);
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(b), vec![], vec![]));
        f.blocks[0].pos.push(0);
        f
    }

    #[test]
    fn inline_context_limit_keeps_the_call_and_its_source_position() {
        let mut leaf = callee(1);
        leaf.inl.push((27, 35));
        leaf.inl_slots.push(3);
        leaf.blocks[0].pos[0] = pos_with_ctx(35, 1);
        let get = |_: u32| Some((&leaf as *const Func, ATTR_ALWAYS));
        for lim in [InlineLimits::baseline(), InlineLimits::tier1()] {
            let mut f = two_calls(1, 2);
            f.blocks[0].pos = vec![9, 17];
            let n = POS_CTX_LOST as usize - 3;
            f.inl.resize(n, (1, 2));
            f.inl_slots.resize(n, 4);
            f.inl_digest.resize(n, None);
            f.inl_waits.resize(n, false);
            let took = inline_calls(&Default::default(), &mut f, 0, &get, &|_| false, &lim);
            assert_eq!(took.len(), 1);
            assert_eq!(f.inl.len(), n + 2);
            assert!(f.blocks.iter().any(|b| b.pos.contains(&pos_with_ctx(35, POS_CTX_LOST - 1))));
            assert!(f.blocks.iter().any(|b| b.insts.iter().zip(&b.pos).any(|(i, p)|
                matches!(i, Inst::Call(Callee::Fn(_), ..)) && [9, 17].contains(p))));
            f.verify().unwrap();
        }
    }

    #[test]
    fn size_inline_limits_apply_even_to_hot_hinted_calls() {
        let options = relax_session::Options::default();
        let bodies = [callee(1), callee(12)];
        let get = |id: u32| Some((&bodies[id as usize - 1] as *const Func, ATTR_ALWAYS));
        let lim = InlineLimits::tier1();
        let mut legacy = caller();
        let expected = inline_calls(&options, &mut legacy, 0, &get, &|_| false, &lim);
        assert_eq!(expected.len(), 2);
        assert_eq!(OptObjective::default(), OptObjective::Speed);
        for objective in [OptObjective::Speed, OptObjective::SizeRaw, OptObjective::SizeCompressed] {
            let mut f = caller();
            let sites = inline_calls_ordered_with_objective(&options, &mut f, 0, &get, &|_| {
                assert_eq!(objective, OptObjective::Speed);
                None
            }, &|_, _| false, &|_| false, &lim, None, None, objective);
            match objective {
                OptObjective::Speed => {
                    assert_eq!(sites, expected);
                    assert!(f.same_body_mapped(&mut |v| v, &legacy, &mut |v| v));
                }
                OptObjective::SizeRaw => assert_eq!(sites, [(1, RULE_TINY)]),
                OptObjective::SizeCompressed | OptObjective::SizeWasm => assert!(sites.is_empty()),
            }
            f.verify().unwrap();
        }
    }

    #[test]
    fn inline_calls_hop1_blocks_mutual_recursion_and_two_hop() {
        // Both wrappers are direct candidates. B either calls A or goes on to a leaf.
        for nested in [1, 3] {
            let bodies = [one_call(2), one_call(nested), callee(1)];
            let get = |id: u32| Some((&bodies[id as usize - 1] as *const Func, 0));
            let mut f = two_calls(1, 2);
            let sites = inline_calls_hop1(&Default::default(), &mut f, 0, &get, &|_| false, &InlineLimits::baseline_leaf());
            let ids: Vec<_> = sites.into_iter().map(|(id, _)| id).collect();
            if nested == 1 {
                assert_eq!(ids, [1, 2], "mutually recursive wrappers can only inline at direct sites");
            } else {
                assert_eq!(ids, [1, 2, 3], "only the direct copy of B may inline its leaf");
            }
            f.verify().unwrap();
        }
    }

    #[test]
    fn inline_calls_hop1_inlines_two_leaf_calls_in_same_wrapper() {
        let bodies = [two_calls(3, 4), one_call(3), callee(1), callee(1)];
        let get = |id: u32| Some((&bodies[id as usize - 1] as *const Func, 0));
        let mut f = two_calls(1, 2);
        let sites = inline_calls_hop1(&Default::default(), &mut f, 0, &get, &|_| false, &InlineLimits::baseline_leaf());
        let mut ids: Vec<_> = sites.into_iter().map(|(id, _)| id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 3, 4]);
        assert!(!f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::Call(..)))));
        f.verify().unwrap();
    }

    fn cheap_callee(size: usize) -> Func {
        let mut f = callee(size);
        f.blocks[0].insts.fill(Inst::Iconst(VReg(0), 1));
        f
    }

    /// Every call of a long straight-line block inlined: the function's buffers stay linear in its
    /// size (each split hands the rest of the block on; copied out, the pieces held N^2/4 slots)
    #[test]
    fn straight_line_sites_keep_buffers_linear() {
        let options = &relax_session::Options::default();
        let c = cheap_callee(1);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut f = Func::new("caller".into(), 0);
        let v = f.vreg(Cls::I);
        f.block();
        for _ in 0..2000 {
            f.blocks[0].insts.extend([Inst::Iconst(v, 1), Inst::Call(Callee::Fn(1), vec![], vec![])]);
            f.blocks[0].pos.extend([0, 0]);
        }
        f.blocks[0].term = Term::Ret(vec![]);
        let took = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None);
        assert_eq!(took.len(), 2000, "every site is inlined");
        f.verify().unwrap();
        let len: usize = f.blocks.iter().map(|b| b.insts.len()).sum();
        let held: usize = f.blocks.iter().map(|b| b.insts.capacity() + b.pos.capacity()).sum();
        assert!(held <= 8 * len, "{held} instruction and position slots held for {len} instructions");
    }

    #[test]
    fn hot_loop_wins_and_tier0_keeps_program_order() {
        let options = &relax_session::Options::default();
        let c = callee(30);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut lim = InlineLimits::tier1();
        lim.budget = 30;
        let mut f = caller();
        assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &lim), vec![(2, RULE_SMALL_LEAF)]);
        f.verify().unwrap();
        let mut lim = InlineLimits::tier0(options);
        lim.budget = 30;
        let mut f = caller();
        assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &lim), vec![(1, RULE_SMALL_LEAF)]);
        f.verify().unwrap();
    }

    /// A bounded (precompiled) pass spends its room on the hot loop's call before a cold forwarding
    /// chain that exposes a loop (a setup path's `Iterator::all`): the chain only orders sites of
    /// one frequency
    #[test]
    fn bounded_room_goes_to_the_hot_loop_before_a_cold_chain() {
        let options = &relax_session::Options::default();
        let mut chain = Func::new("chain".into(), 0);
        let v = chain.vreg(Cls::I);
        for _ in 0..3 { chain.block(); }
        chain.blocks[0].insts = vec![Inst::Iconst(v, 1)];
        chain.blocks[0].term = Term::Jump(1);
        chain.blocks[1].insts = vec![Inst::IBinI(IOp::Add, I64, v, v, 1); 6];
        chain.blocks[1].term = Term::Branch(v, 1, 2);
        chain.blocks[2].term = Term::Ret(vec![]);
        for b in &mut chain.blocks { b.pos = vec![0; b.insts.len()]; }
        let leaf = callee(30);
        let get = |id: u32| match id {
            1 => Some((&chain as *const Func, ATTR_HINT | ATTR_CHAIN)),
            2 => Some((&leaf as *const Func, 0)),
            _ => None,
        };
        let run = |bounds| {
            let mut lim = InlineLimits::tier1();
            lim.bounds = bounds;
            let mut f = caller();
            let ids: Vec<u32> = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None).into_iter().map(|s| s.0).collect();
            f.verify().unwrap();
            ids
        };
        let mut both = run(None);
        both.sort_unstable();
        assert_eq!(both, [1, 2], "unbounded, both sites inline");
        // room for the leaf (30 instructions and its return) alone
        let insts = inst_count(&caller()) + 31;
        assert_eq!(run(Some(InlineBounds { depth: 3, insts, dense: false })), [2]);
    }

    #[test]
    fn net_cost_and_frequency_priority() {
        let options = &relax_session::Options::default();
        let c = callee(30);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut lim = InlineLimits::tier1();
        lim.budget = 27;
        let mut f = caller();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[1.0, 0.5, 0.0]), None), vec![(1, RULE_SMALL_LEAF)]);
        lim.budget = 54;
        let mut f = caller();
        assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &lim).len(), 2);
        f.verify().unwrap();
    }

    /// `caller` with both calls in its loop (bottom-up bodies serve sites in loops)
    fn caller_in_loop() -> Func {
        let mut f = caller();
        f.blocks[0].insts.clear();
        f.blocks[0].pos.clear();
        f.blocks[1].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![]), Inst::Call(Callee::Fn(2), vec![], vec![])];
        f.blocks[1].pos = vec![0, 0];
        f
    }

    #[test]
    fn priced_body_decides_and_inlined_body_moves() {
        // bottom-up O3: the optimised body prices the site, the inlined-only body is inlined
        let options = &relax_session::Options::default();
        let (raw, opt) = (callee(400), callee(30));
        let get = |_: u32| Some((&raw as *const Func, 0));
        let mut f = caller_in_loop();
        let n = inline_inst_count(&f);
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| Some((&raw as *const Func, &opt as *const Func)), &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), 2);
        assert!(inline_inst_count(&f) > n + 2 * 390);
        f.verify().unwrap();
        // outside a loop the snapshot body decides (here: too big), inside one the bottom-up body
        let mut f = caller();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| Some((&raw as *const Func, &opt as *const Func)), &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None), vec![(2, RULE_SMALL_LEAF)]);
        // refused bottom-up (priced too big), the snapshot body decides: here too big as well
        let mut f = caller_in_loop();
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| Some((&opt as *const Func, &raw as *const Func)), &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).is_empty());
        // ... and here small enough: the snapshot body moves
        let get = |_: u32| Some((&opt as *const Func, 0));
        let mut f = caller_in_loop();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| Some((&raw as *const Func, &raw as *const Func)), &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), 2);
        assert!(inline_inst_count(&f) < n + 2 * 40);
    }

    #[test]
    fn inline_cold_unwind_pad_chain_skips_inlining() {
        let options = &relax_session::Options::default();
        let drop_helper = callee(6);
        let dealloc_helper = callee(6);
        let get = |id: u32| match id {
            2 => Some((&drop_helper as *const Func, ATTR_HINT)),
            3 => Some((&dealloc_helper as *const Func, ATTR_HINT)),
            _ => None,
        };
        let build = || {
            let mut f = Func::new("caller_unwind".into(), 0);
            for _ in 0..4 { f.block(); }
            f.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
            f.blocks[0].pos = vec![0];
            f.blocks[0].term = Term::Invoke(1, 2);
            f.blocks[1].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
            f.blocks[1].pos = vec![0];
            f.blocks[1].term = Term::Ret(vec![]);
            f.blocks[2].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
            f.blocks[2].pos = vec![0];
            f.blocks[2].term = Term::Jump(3);
            f.blocks[3].insts = vec![Inst::Call(Callee::Fn(3), vec![], vec![])];
            f.blocks[3].pos = vec![0];
            f.blocks[3].term = Term::Resume;
            f
        };
        // Tier 1 (inline_calls_ordered): ok inlines drop_helper, neither pad1 nor pad2 inlines.
        let mut f = build();
        let took = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None);
        f.verify().unwrap();
        assert_eq!(took.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![2]);
        assert!(!f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(2), ..))));
        assert!(f.blocks[2].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(2), ..))));
        assert!(f.blocks[3].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(3), ..))));

        // Tier 0 (inline_calls_inner): same cold-pad chain guard.
        let mut f0 = build();
        let took0 = inline_calls(options, &mut f0, 0, &get, &|_| false, &InlineLimits::tier0(options));
        f0.verify().unwrap();
        assert_eq!(took0.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![2]);
        assert!(f0.blocks[2].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(2), ..))));
        assert!(f0.blocks[3].insts.iter().any(|i| matches!(i, Inst::Call(Callee::Fn(3), ..))));
    }

    #[test]
    fn inline_nested_cold_site_respects_growth_limit() {
        let options = &relax_session::Options::default();
        let make_link = |next_id: Option<u32>| {
            let mut f = callee(if next_id.is_some() { 11 } else { 12 });
            if let Some(nid) = next_id {
                f.blocks[0].insts.push(Inst::Call(Callee::Fn(nid), vec![], vec![]));
                f.blocks[0].pos.push(0);
            }
            assert!(inline_inst_count(&f) <= INLINE_FREE_INSTS);
            f
        };
        let c1 = make_link(Some(2));
        let c2 = make_link(Some(3));
        let c3 = make_link(None);
        let get = |id: u32| match id {
            1 => Some((&c1 as *const Func, ATTR_HINT)),
            2 => Some((&c2 as *const Func, ATTR_HINT)),
            3 => Some((&c3 as *const Func, ATTR_HINT)),
            _ => None,
        };
        let mut lim = InlineLimits::tier1();
        lim.growth_limit = Some(20);

        // Non-hot, non-loop caller: depth 0 (c1) and depth 1 (c2) expand; depth 2 (c3) stops on growth_limit.
        let mut cold_caller = Func::new("cold_caller".into(), 0);
        cold_caller.block();
        cold_caller.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
        cold_caller.blocks[0].pos = vec![0];
        cold_caller.blocks[0].term = Term::Ret(vec![]);
        let took_cold = inline_calls_ordered(options, &mut cold_caller, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
        cold_caller.verify().unwrap();
        assert_eq!(took_cold.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![1, 2]);

        // Loop caller with identical growth_limit: all 3 expand because loop_sites[bi] is true.
        let mut loop_caller = Func::new("loop_caller".into(), 0);
        let cond = loop_caller.vreg(Cls::I);
        loop_caller.params.push(cond);
        for _ in 0..3 { loop_caller.block(); }
        loop_caller.blocks[0].term = Term::Jump(1);
        loop_caller.blocks[1].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
        loop_caller.blocks[1].pos = vec![0];
        loop_caller.blocks[1].term = Term::Branch(cond, 1, 2);
        loop_caller.blocks[2].term = Term::Ret(vec![]);
        let took_loop = inline_calls_ordered(options, &mut loop_caller, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
        loop_caller.verify().unwrap();
        assert_eq!(took_loop.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    /// `fn(len) { let mut i = 0; while i + 16 <= len { <work>; i += 16 } if len - i >= 8 { <tail> } }`
    fn counted_loop(work: usize) -> Func {
        let mut f = Func::new("counted".into(), 0);
        let len = f.vreg(Cls::I);
        f.params.push(len);
        let (i, t, c, r, c8, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..6 { f.block(); }
        let it = IntTy { bits: 64, signed: false };
        let mut set = |b: usize, insts: Vec<Inst>, term: Term| { f.blocks[b].pos = vec![0; insts.len()]; f.blocks[b].insts = insts; f.blocks[b].term = term; };
        set(0, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        set(1, vec![Inst::IBinI(IOp::Add, it, t, i, 16), Inst::ICmp(Cond::Le, false, c, t, len)], Term::Branch(c, 2, 3));
        let mut body: Vec<Inst> = (0..work).map(|_| Inst::IBin(IOp::Mul, it, x, x, len)).collect();
        body.push(Inst::IBinI(IOp::Add, it, i, i, 16));
        set(2, body, Term::Jump(1));
        set(3, vec![Inst::IBin(IOp::Sub, it, r, len, i), Inst::ICmpI(Cond::Ge, false, c8, r, 8)], Term::Branch(c8, 4, 5));
        let tail: Vec<Inst> = (0..work).map(|_| Inst::IBin(IOp::Xor, it, x, x, r)).collect();
        set(4, tail, Term::Ret(vec![]));
        set(5, vec![], Term::Ret(vec![]));
        f
    }

    #[test]
    fn constant_arguments_price_in_context() {
        let f = counted_loop(200);
        // len = 4: the loop and the 8-byte tail are dead
        let g = specialize_for_args(&f, &[Some(4)]).unwrap();
        g.verify().unwrap();
        assert!(inline_inst_count(&g) < 4, "{}", g.dump());
        // len = 8: the loop is dead, the tail runs
        let g = specialize_for_args(&f, &[Some(8)]).unwrap();
        assert!(inline_inst_count(&g) >= 200 && inline_inst_count(&g) < 206, "{}", g.dump());
        // len = 40: the loop runs, nothing decided (i is not a constant there)
        assert!(specialize_for_args(&f, &[Some(40)]).map_or(true, |g| inline_inst_count(&g) > 400));
        assert!(specialize_for_args(&f, &[None]).is_none());
        // a site passing len = 4 inlines the 400-instruction body, one passing a variable keeps the call
        let options = &relax_session::Options::default();
        let get = |_: u32| Some((&f as *const Func, 0));
        let site = |arg: Option<i64>| {
            let mut c = Func::new("caller".into(), 0);
            let a = c.vreg(Cls::I);
            c.block();
            c.blocks[0].insts = match arg { Some(k) => vec![Inst::Iconst(a, k)], None => vec![] };
            if arg.is_none() { c.params.push(a); }
            c.blocks[0].insts.push(Inst::Call(Callee::Fn(1), vec![a], vec![]));
            c.blocks[0].pos = vec![0; c.blocks[0].insts.len()];
            c.blocks[0].term = Term::Ret(vec![]);
            c
        };
        let mut c = site(Some(4));
        assert_eq!(inline_calls_ordered(options, &mut c, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), 1);
        c.verify().unwrap();
        let mut c = site(None);
        assert!(inline_calls_ordered(options, &mut c, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).is_empty());
    }

    #[test]
    fn a_patchable_callee_inlines_behind_its_patch_flag() {
        // a live session: after a call (a frame may wait in it for a patch) the copy runs while
        // the flag reads 0, else the site calls the slot; the slot call is never inlined again,
        // also not after its caller is inlined elsewhere (M46)
        let options = &relax_session::Options::default();
        let flag = Sym { id: 9, off: 16 };
        let mut leaf = callee(2);
        leaf.patch_flag = Some(flag);
        let mut mid = callee(0);
        mid.blocks[0].insts = vec![Inst::Call(Callee::Fn(3), vec![], vec![]), Inst::Call(Callee::Fn(1), vec![], vec![])];
        mid.blocks[0].pos = vec![4, 5];
        let get = |id: u32| (id == 1).then_some((&leaf as *const Func, ATTR_ALWAYS));
        assert_eq!(inline_calls(options, &mut mid, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
        mid.verify().unwrap();
        let b0 = &mid.blocks[0];
        assert!(matches!(b0.insts[..], [Inst::Call(Callee::Fn(3), _, _), Inst::Addr(_, s), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, _, _), Inst::ICmpI(Cond::Eq, false, _, _, 0)] if s == flag), "{}", mid.dump());
        let Term::Branch(_, fast, slow) = b0.term else { panic!("{}", mid.dump()) };
        assert_eq!(mid.blocks[fast as usize].insts.len(), 2);
        assert_eq!(mid.blocks[slow as usize].insts, vec![Inst::Call(Callee::Fn(1), vec![], vec![])]);
        assert_eq!(mid.blocks[slow as usize].term, Term::Jump(1));
        assert_eq!(mid.guard_calls, vec![(5 | POS_GUARD, 1)]);
        assert!(mid.unguarded_flags.is_empty());
        // the slot call stays a call
        assert!(inline_calls(options, &mut mid, 0, &get, &|_| false, &InlineLimits::tier1()).is_empty());
        // inlined into an outer fn: the guard comes along, its slot call stays a call there too
        let mut outer = callee(0);
        outer.blocks[0].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
        outer.blocks[0].pos = vec![7];
        let get = |id: u32| match id {
            1 => Some((&leaf as *const Func, ATTR_ALWAYS)),
            2 => Some((&mid as *const Func, ATTR_ALWAYS)),
            _ => None,
        };
        let took: Vec<u32> = inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).iter().map(|x| x.0).collect();
        assert_eq!(took, vec![2], "{}", outer.dump());
        outer.verify().unwrap();
        assert_eq!(outer.guard_calls.len(), 1);
        assert_eq!(outer.guard_calls[0].1, 1);
        let calls: Vec<u64> = outer.blocks.iter().flat_map(|b| b.insts.iter().zip(&b.pos)).filter(|(i, _)| matches!(i, Inst::Call(Callee::Fn(1), _, _))).map(|(_, p)| *p).collect();
        assert_eq!(calls, vec![outer.guard_calls[0].0]);
        let ordered = inline_calls_ordered(options, &mut outer, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None);
        assert!(ordered.is_empty());
    }

    #[test]
    fn a_patchable_copy_no_frame_can_wait_before_runs_unguarded() {
        // a live session: no call and no loop before the site, so no frame waits there for a
        // patch; the patch rebuilds the caller. The copy is the unpatched build's, its flag noted
        // for the guard of a copy of the caller elsewhere, which reads both flags.
        // The flags come in the copies' order however the run numbered their symbols (a run
        // numbers them as it interns them): a cached build and a fresh one name them alike.
        let options = &relax_session::Options::default();
        for (flag, mid_flag) in [(Sym { id: 9, off: 16 }, Sym { id: 9, off: 24 }), (Sym { id: 10, off: 16 }, Sym { id: 9, off: 16 })] {
            let mut leaf = callee(2);
            leaf.patch_flag = Some(flag);
            let mut mid = callee(0);
            mid.patch_flag = Some(mid_flag);
            mid.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
            mid.blocks[0].pos = vec![5];
            let get = |id: u32| (id == 1).then_some((&leaf as *const Func, ATTR_ALWAYS));
            assert_eq!(inline_calls(options, &mut mid, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
            mid.verify().unwrap();
            assert!(!mid.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Addr(..) | Inst::AtomicLoad(..) | Inst::Call(..))), "{}", mid.dump());
            assert!(mid.guard_calls.is_empty());
            assert_eq!(mid.unguarded_flags, vec![flag]);
            // the ordered inliner (O3) the same
            let mut mid3 = callee(0);
            mid3.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
            mid3.blocks[0].pos = vec![5];
            assert_eq!(inline_calls_ordered(options, &mut mid3, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), 1);
            mid3.verify().unwrap();
            assert!(mid3.guard_calls.is_empty() && mid3.unguarded_flags == vec![flag], "{}", mid3.dump());
            // in a loop: the copy of `mid` reads its flag and the one of its unguarded copy
            let get = |id: u32| match id {
                1 => Some((&leaf as *const Func, ATTR_ALWAYS)),
                2 => Some((&mid as *const Func, ATTR_ALWAYS)),
                _ => None,
            };
            let mut outer = caller_in_loop();
            outer.blocks[1].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
            outer.blocks[1].pos = vec![7];
            assert_eq!(inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
            outer.verify().unwrap();
            let read: Vec<Sym> = outer.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| match i { Inst::Addr(_, s) => Some(*s), _ => None }).collect();
            assert_eq!(read, vec![flag, mid_flag], "a guard reads the flags in the copies' order (flags {:?}): {}", (flag, mid_flag), outer.dump());
            assert!(outer.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::IBin(IOp::Or, ..))));
            assert_eq!(outer.guard_calls, vec![(7 | POS_GUARD, 2)]);
            assert!(outer.unguarded_flags.is_empty());
            // before the loop: unguarded as well, both flags noted
            let mut outer = caller();
            outer.blocks[0].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
            outer.blocks[1].insts.clear();
            outer.blocks[1].pos.clear();
            assert_eq!(inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
            outer.verify().unwrap();
            assert!(outer.guard_calls.is_empty(), "{}", outer.dump());
            assert_eq!(outer.unguarded_flags, vec![flag, mid_flag], "unguarded copies note their flags in the copies' order");
        }
    }

    #[test]
    fn a_host_reads_its_copy_version_before_the_flags() {
        // a live session's build that read its slot's copy version: a guard compares that one
        // word with the value first, and reads the flags (its copy's and those of the copies the
        // body inlined unguarded) in a block of its own only once the word moved. A site no frame
        // can wait before drops both blocks, as it drops a guard of flags alone.
        let options = &relax_session::Options::default();
        let (flag, mid_flag, word) = (Sym { id: 9, off: 16 }, Sym { id: 10, off: 16 }, Sym { id: 11, off: 24 });
        let mut leaf = callee(2);
        leaf.patch_flag = Some(flag);
        let mut mid = callee(0);
        mid.patch_flag = Some(mid_flag);
        mid.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
        mid.blocks[0].pos = vec![5];
        let get = |id: u32| (id == 1).then_some((&leaf as *const Func, ATTR_ALWAYS));
        assert_eq!(inline_calls(options, &mut mid, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
        assert_eq!(mid.unguarded_flags, vec![flag]);
        let get = |id: u32| match id {
            1 => Some((&leaf as *const Func, ATTR_ALWAYS)),
            2 => Some((&mid as *const Func, ATTR_ALWAYS)),
            _ => None,
        };
        // in a loop: the word, then the flags
        let mut outer = caller_in_loop();
        outer.copy_ver = Some((word, 3));
        outer.blocks[1].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
        outer.blocks[1].pos = vec![7];
        assert_eq!(inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
        outer.verify().unwrap();
        let b1 = &outer.blocks[1];
        assert!(matches!(b1.insts[..], [Inst::Addr(_, w), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, _, _), Inst::ICmpI(Cond::Eq, false, _, _, 3)] if w == word), "{}", outer.dump());
        let Term::Branch(_, fast, check) = b1.term else { panic!("{}", outer.dump()) };
        let cb = &outer.blocks[check as usize];
        let read: Vec<Sym> = cb.insts.iter().filter_map(|i| match i { Inst::Addr(_, s) => Some(*s), _ => None }).collect();
        assert_eq!(read, vec![flag, mid_flag], "{}", outer.dump());
        assert!(matches!(cb.insts.last(), Some(Inst::ICmpI(Cond::Eq, false, _, _, 0))), "{}", outer.dump());
        let Term::Branch(_, fast2, slow) = cb.term else { panic!("{}", outer.dump()) };
        assert_eq!(fast2, fast);
        assert_eq!(outer.blocks[slow as usize].insts, vec![Inst::Call(Callee::Fn(2), vec![], vec![])]);
        assert_eq!(outer.guard_calls, vec![(7 | POS_GUARD, 2)]);
        let words = outer.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::Addr(_, s) if *s == word)).count();
        assert_eq!(words, 1, "{}", outer.dump());
        // before the loop: unguarded, both blocks dropped, both flags noted
        let mut outer = caller();
        outer.copy_ver = Some((word, 3));
        outer.blocks[0].insts = vec![Inst::Call(Callee::Fn(2), vec![], vec![])];
        outer.blocks[1].insts.clear();
        outer.blocks[1].pos.clear();
        assert_eq!(inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
        outer.verify().unwrap();
        assert!(outer.guard_calls.is_empty(), "{}", outer.dump());
        assert!(!outer.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Addr(..) | Inst::AtomicLoad(..) | Inst::Call(..))), "{}", outer.dump());
        assert_eq!(outer.unguarded_flags, vec![flag, mid_flag]);
    }

    #[test]
    fn a_guarded_copy_prices_as_the_unpatched_body() {
        // a live session's guards (the copy version compare, the flag reads, the slow call) run
        // only after a patch: a caller prices a body that holds them as the body a run without
        // patches builds (a mesh's winding number: 301 instructions live, 180 without, and its
        // caller kept it a call), here, nested in another copy and invoked
        let options = &relax_session::Options::default();
        let (flag, mid_flag, word) = (Sym { id: 9, off: 16 }, Sym { id: 10, off: 16 }, Sym { id: 11, off: 24 });
        let plain = callee(2);
        let mut leaf = callee(2);
        leaf.patch_flag = Some(flag);
        let raw = |f: &Func| f.blocks.iter().map(|b| b.insts.len()).sum::<usize>();
        let priced = |f: &Func, id: u32| (inline_inst_count(f), callee_shape(f, id), rustc_inline_cost(f, id));
        // two copies in a loop: both stay guarded
        let mid = |leaf: &Func| {
            let mut mid = caller_in_loop();
            mid.copy_ver = Some((word, 3));
            mid.blocks[1].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![]), Inst::Call(Callee::Fn(1), vec![], vec![])];
            mid.blocks[1].pos = vec![5, 6];
            let get = |id: u32| (id == 1).then_some((leaf as *const Func, ATTR_ALWAYS));
            assert_eq!(inline_calls(options, &mut mid, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 2);
            mid.verify().unwrap();
            mid
        };
        let (mut live, test) = (mid(&leaf), mid(&plain));
        live.patch_flag = Some(mid_flag);
        assert_eq!(live.guard_calls.len(), 2, "{}", live.dump());
        assert!(test.guard_calls.is_empty() && test.guard_size == GuardSize::default());
        assert!(raw(&live) >= raw(&test) + 7 + 4, "{}", live.dump());
        assert_eq!(priced(&live, 2), priced(&test, 2));
        assert!(callee_shape(&live, 2).0, "a guard's slow call leaves a leaf a leaf");
        assert_eq!(inline_block_count(&live), inline_block_count(&test));
        assert_eq!(inline_rule(&live, 2, 0, 0, 0, &InlineLimits::tier1()), inline_rule(&test, 2, 0, 0, 0, &InlineLimits::tier1()));
        // copied into an outer loop: the copy's guards come along, the outer site adds its own
        let outer = |mid: &Func| {
            let mut outer = caller_in_loop();
            outer.copy_ver = Some((word, 4));
            outer.blocks[1].insts = vec![Inst::Call(Callee::Fn(2), vec![VReg(0)], vec![])];
            outer.blocks[1].pos = vec![7];
            let get = |id: u32| (id == 2).then_some((mid as *const Func, ATTR_ALWAYS));
            assert_eq!(inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
            outer.verify().unwrap();
            outer
        };
        let (o_live, o_test) = (outer(&live), outer(&test));
        assert_eq!(o_live.guard_calls.len(), 3, "{}", o_live.dump());
        assert_eq!(priced(&o_live, 3), priced(&o_test, 3), "{}", o_live.dump());
        assert_eq!(inline_block_count(&o_live), inline_block_count(&o_test));
        // invoked, before any wait: the outer guard goes, the copied slow calls get their pads
        let invoked = |mid: &Func| {
            let mut f = Func::new("invoked".into(), 0);
            let c = f.vreg(Cls::I);
            f.params.push(c);
            for _ in 0..3 { f.block(); }
            f.blocks[0].insts = vec![Inst::Call(Callee::Fn(2), vec![c], vec![])];
            f.blocks[0].pos = vec![7];
            f.blocks[0].term = Term::Invoke(1, 2);
            f.blocks[1].term = Term::Ret(vec![]);
            f.blocks[2].term = Term::Resume;
            let get = |id: u32| (id == 2).then_some((mid as *const Func, ATTR_ALWAYS));
            assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1()).len(), 1);
            f.verify().unwrap();
            f
        };
        let (i_live, i_test) = (invoked(&live), invoked(&test));
        assert_eq!(i_live.guard_calls.len(), 2, "{}", i_live.dump());
        assert_eq!(i_live.unguarded_flags, vec![mid_flag]);
        assert_eq!(inline_inst_count(&i_live), inline_inst_count(&i_test), "{}", i_live.dump());
        assert_eq!(rustc_inline_cost(&i_live, 3), rustc_inline_cost(&i_test, 3), "{}", i_live.dump());
    }

    #[test]
    fn guards_share_their_copy_version_read_until_a_wait() {
        // the copies of one loop iteration read their host's copy version once: the later sites
        // branch on the first one's compare (each still reads its own flags once the word moved);
        // after a call between two sites (a frame may wait in it) the next site reads it again
        let (flag, word) = (Sym { id: 9, off: 16 }, Sym { id: 11, off: 24 });
        let mut leaf = callee(2);
        leaf.patch_flag = Some(flag);
        let get = |id: u32| (id == 1).then_some((&leaf as *const Func, ATTR_ALWAYS));
        let build = |options: &relax_session::Options, calls: Vec<Inst>| {
            let mut f = caller_in_loop();
            f.copy_ver = Some((word, 3));
            f.blocks[1].pos = (0..calls.len() as u64).map(|p| 5 + p).collect();
            f.blocks[1].insts = calls;
            inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1());
            f.verify().unwrap();
            f
        };
        let leaf_call = || Inst::Call(Callee::Fn(1), vec![], vec![]);
        let loads = |f: &Func| f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::AtomicLoad(..))).count();
        let conds = |f: &Func| f.blocks.iter().filter_map(|b| match b.term { Term::Branch(c, t, e) if f.blocks[e as usize].insts.iter().any(|i| matches!(i, Inst::Addr(_, s) if *s == flag)) && t != e => Some(c), _ => None }).collect::<Vec<_>>();
        let options = &relax_session::Options::default();
        let f = build(options, vec![leaf_call(), leaf_call(), leaf_call()]);
        assert_eq!(f.guard_calls.len(), 3);
        assert_eq!(loads(&f), 1 + 3, "one word read, three flag reads: {}", f.dump());
        let c = conds(&f);
        assert!(c.len() == 3 && c.iter().all(|x| *x == c[0]), "{:?} {}", c, f.dump());
        let unshared = build(&relax_session::Options { opt: vec!["-guardshare".into()], ..Default::default() }, vec![leaf_call(), leaf_call(), leaf_call()]);
        assert_eq!(loads(&unshared), 3 + 3, "{}", unshared.dump());
        assert_eq!(inline_inst_count(&f), inline_inst_count(&unshared));
        // a call in between: the word is read again after it
        let mut f = build(options, vec![leaf_call(), Inst::Call(Callee::Fn(5), vec![], vec![]), leaf_call(), leaf_call()]);
        assert_eq!(loads(&f), 2 + 3, "{}", f.dump());
        let c = conds(&f);
        assert!(c.len() == 3 && c[0] != c[1] && c[1] == c[2], "{:?} {}", c, f.dump());
        // ... until the pipeline removes it (full unrolling removes a copy's constant loop so):
        // the pass after it shares the first read with both later sites, the third site's
        // branch included (it branched on the second's result)
        let size = f.guard_size;
        for b in &mut f.blocks {
            if let Some(k) = b.insts.iter().position(|i| matches!(i, Inst::Call(Callee::Fn(5), ..))) {
                b.insts.remove(k);
                b.pos.remove(k);
            }
        }
        share_copy_ver_reads(options, &mut f);
        f.verify().unwrap();
        assert_eq!(loads(&f), 1 + 3, "{}", f.dump());
        let c = conds(&f);
        assert!(c.len() == 3 && c.iter().all(|x| *x == c[0]), "{:?} {}", c, f.dump());
        assert!(f.guard_size.insts < size.insts, "{:?} -> {:?}", size, f.guard_size);
    }

    #[test]
    fn slow_call_can_invalidate_another_callees_clear_flag() {
        let (mut a, mut b) = (callee(2), callee(2));
        a.patch_flag = Some(Sym { id: 8, off: 16 });
        b.patch_flag = Some(Sym { id: 9, off: 16 });
        let get = |id| match id {
            1 => Some((&a as *const Func, ATTR_ALWAYS)),
            2 => Some((&b as *const Func, ATTR_ALWAYS)),
            _ => None,
        };
        for version in [None, Some((Sym { id: 11, off: 24 }, 3))] {
            let mut f = caller_in_loop();
            f.copy_ver = version;
            f.blocks[1].insts = [2, 1, 2].into_iter().map(|id| Inst::Call(Callee::Fn(id), vec![], vec![])).collect();
            f.blocks[1].pos = vec![5, 6, 7];
            inline_calls(&relax_session::Options::default(), &mut f, 0, &get, &|_| false, &InlineLimits::tier1());
            f.verify().unwrap();
            assert_eq!(f.guard_calls.len(), 3);
            // The common version, once disproved, stays disproved. The
            // second call to b still needs to read its own flag after a.
            let loads = f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::AtomicLoad(..))).count();
            assert_eq!(loads, 3 + usize::from(version.is_some()), "{}", f.dump());
        }
    }

    #[test]
    fn single_flag_guards_share_their_read_until_a_wait() {
        // a body with no copy version word (a precompiled one): each copy's guard reads the
        // callee's patch flag itself. The copies of one iteration read it once; the loop's back
        // edge and a call in between each start a stretch that reads it again
        let flag = Sym { id: 9, off: 16 };
        let mut leaf = callee(2);
        leaf.patch_flag = Some(flag);
        let get = |id: u32| (id == 1).then_some((&leaf as *const Func, ATTR_ALWAYS));
        let build = |options: &relax_session::Options, calls: Vec<Inst>| {
            let mut f = caller_in_loop();
            f.blocks[1].pos = (0..calls.len() as u64).map(|p| 5 + p).collect();
            f.blocks[1].insts = calls;
            inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1());
            f.verify().unwrap();
            f
        };
        let leaf_call = || Inst::Call(Callee::Fn(1), vec![], vec![]);
        let reads = |f: &Func| f.blocks.iter().enumerate().filter(|(_, b)| b.insts.iter().any(|i| matches!(i, Inst::AtomicLoad(..)))).map(|(k, _)| k).collect::<Vec<_>>();
        let repeats = |f: &Func, b: usize| {
            let mut seen = vec![false; f.blocks.len()];
            let mut work: Vec<u32> = f.blocks[b].term.succs().collect();
            while let Some(x) = work.pop() {
                if !std::mem::replace(&mut seen[x as usize], true) { work.extend(f.blocks[x as usize].term.succs()); }
            }
            seen[b]
        };
        let options = &relax_session::Options::default();
        let f = build(options, vec![leaf_call(), leaf_call(), leaf_call()]);
        assert_eq!(f.guard_calls.len(), 3);
        let at = reads(&f);
        assert!(at.len() == 1 && repeats(&f, at[0]), "one read per iteration, inside the loop: {}", f.dump());
        let unshared = build(&relax_session::Options { opt: vec!["-guardshare".into()], ..Default::default() }, vec![leaf_call(), leaf_call(), leaf_call()]);
        assert_eq!(reads(&unshared).len(), 3, "{}", unshared.dump());
        let f = build(options, vec![leaf_call(), Inst::Call(Callee::Fn(5), vec![], vec![]), leaf_call()]);
        assert_eq!(reads(&f).len(), 2, "a call in between: {}", f.dump());
    }

    /// The digest gate's contexts (gate.rs): an inline context records the digest of the body it
    /// took in and whether a frame can wait in that copy (it holds a call or a cycle), parallel to
    /// `inl_slots`, a nested inline's contexts included.
    #[test]
    fn inline_contexts_carry_their_bodies_digests_and_waits() {
        let options = &relax_session::Options::default();
        let digested = |mut f: Func| {
            f.digest = Some(std::sync::Arc::new(f.lowering_digest()));
            f
        };
        let leaf = digested(callee(2));
        // a call it keeps (9 is never inlined)
        let mut calls = callee(2);
        calls.blocks[0].insts[1] = Inst::Call(Callee::Fn(9), vec![], vec![]);
        let calls = digested(calls);
        // a loop: block 1 branches back to itself
        let mut looping = callee(2);
        looping.block();
        looping.block();
        looping.blocks[0].term = Term::Jump(1);
        looping.blocks[1].term = Term::Branch(VReg(0), 1, 2);
        looping.blocks[2].term = Term::Ret(vec![]);
        let looping = digested(looping);
        let mut middle = callee(3);
        middle.blocks[0].insts = vec![Inst::Call(Callee::Fn(7), vec![], vec![]), Inst::Call(Callee::Fn(8), vec![], vec![]), Inst::Call(Callee::Fn(6), vec![], vec![])];
        let mut middle = digested(middle);
        let get = |id: u32| match id {
            7 => Some((&leaf as *const Func, ATTR_ALWAYS)),
            8 => Some((&calls as *const Func, ATTR_ALWAYS)),
            6 => Some((&looping as *const Func, ATTR_ALWAYS)),
            _ => None,
        };
        inline_calls(options, &mut middle, 1, &get, &|_| false, &InlineLimits::tier1());
        let d = |f: &Func| f.digest.clone();
        assert_eq!(middle.inl_slots, vec![7, 8, 6], "{}", middle.dump());
        assert_eq!(middle.inl_digest, vec![d(&leaf), d(&calls), d(&looping)], "each context: the digest of the body it took in");
        assert_eq!(middle.inl_waits, vec![false, true, true], "a leaf's copy cannot wait; one holding a call or a loop can");
        let mut outer = callee(1);
        outer.blocks[0].insts[0] = Inst::Call(Callee::Fn(2), vec![], vec![]);
        let get = |id: u32| (id == 2).then_some((&middle as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(outer.inl_slots, vec![2, 7, 8, 6]);
        assert_eq!(outer.inl_digest, vec![d(&middle), d(&leaf), d(&calls), d(&looping)], "a nested inline keeps its contexts' digests");
        assert_eq!(outer.inl_waits, vec![true, false, true, true], "the middle copy holds the call and the loop it took in");
    }

    /// The digest gate's lowering digest (`Func::lowering_digest`): the body with its slots and
    /// symbols numbered by first occurrence (the session resolves them to identities), positions
    /// out, noalias facts one set whether withheld or not; a changed literal, callee or symbol
    /// offset is another body.
    #[test]
    fn lowering_digest_is_the_body_up_to_slot_and_symbol_numbers() {
        let body = |slots: [u32; 2], sym: u32, off: i64, lit: i64, pos: u64| {
            let mut f = Func::new("f".into(), 0);
            let v = f.vreg(Cls::I);
            f.block();
            f.blocks[0].insts = vec![
                Inst::Iconst(v, lit),
                Inst::Addr(v, relax_backend::rir::Sym { id: sym, off }),
                Inst::Call(Callee::Fn(slots[0]), vec![v], vec![]),
                Inst::Call(Callee::Fn(slots[1]), vec![], vec![]),
            ];
            f.blocks[0].pos = vec![pos; 4];
            f.blocks[0].term = Term::Ret(vec![]);
            f.noalias = vec![v];
            f
        };
        let a = body([5, 6], 3, 0, 1, 0).lowering_digest();
        assert_eq!((a.slots.clone(), a.syms.clone()), (vec![5, 6], vec![3]));
        let renumbered = body([9, 10], 11, 0, 1, 0).lowering_digest();
        assert_eq!(a.raw, renumbered.raw, "renumbered slots and symbols: the same body");
        assert_eq!((renumbered.slots, renumbered.syms), (vec![9, 10], vec![11]));
        assert_eq!(a, body([5, 6], 3, 0, 1, 77).lowering_digest(), "positions are out");
        let mut withheld = body([5, 6], 3, 0, 1, 0);
        withheld.withheld_noalias = std::mem::take(&mut withheld.noalias);
        assert_eq!(a, withheld.lowering_digest(), "withheld noalias facts (SPEC-V) are the same body");
        assert_ne!(a.raw, body([5, 6], 3, 0, 2, 0).lowering_digest().raw, "a changed literal");
        assert_ne!(a.raw, body([5, 5], 3, 0, 1, 0).lowering_digest().raw, "a changed callee: the second call names the first one's slot");
        assert_ne!(a.raw, body([5, 6], 3, 8, 1, 0).lowering_digest().raw, "a changed symbol offset");
    }

    #[test]
    fn inline_provenance_copies_exact_nested_instances() {
        let options = &relax_session::Options::default();
        let mut leaf = callee(1);
        leaf.used_features |= IrFeature::Int128.bit();
        let mut middle = callee(1);
        middle.blocks[0].insts[0] = Inst::Call(Callee::Fn(7), vec![], vec![]);
        let get = |id: u32| (id == 7).then_some((&leaf as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut middle, 1, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(middle.inl_slots, vec![7]);
        let mut outer = callee(1);
        outer.blocks[0].insts[0] = Inst::Call(Callee::Fn(2), vec![], vec![]);
        let get = |id: u32| (id == 2).then_some((&middle as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(outer.inl_slots, vec![2, 7]);
        assert_ne!(outer.used_features & IrFeature::Int128.bit(), 0);
        assert_eq!(outer.inl_slots.len(), outer.inl.len());
        // An older copied body keeps its provenance after its source changes.
        middle.inl_slots.clear();
        assert_eq!(outer.inl_slots, vec![2, 7]);
        let before = outer.clone();
        outer.fn_slots_mut(&mut |slot| *slot += 10);
        assert_eq!(outer.inl_slots, vec![12, 17]);
        assert!(before.same_body_mapped(&mut |slot| slot + 10, &outer, &mut |slot| slot));
    }

    #[test]
    fn hot_nonleaf_and_exposed_calls() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.blocks[0].insts[29] = Inst::Call(Callee::Fn(3), vec![], vec![]);
        let leaf = callee(25);
        let get = |id: u32| Some((if id == 3 { &leaf } else { &c } as *const Func, 0));
        let mut lim = InlineLimits::tier1();
        lim.budget = 49; // 30 - 3 + 25 - 3
        let mut f = caller();
        assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &lim), vec![(2, RULE_SMALL_LEAF), (3, RULE_SMALL_LEAF)]);
        f.verify().unwrap();
    }

    #[test]
    fn recursive_panic_and_arity_stay_calls() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.blocks[0].insts[0] = Inst::Call(Callee::Fn(2), vec![], vec![]);
        let mut f = caller();
        let get = |id: u32| (id == 2).then_some((&c as *const Func, ATTR_ALWAYS));
        assert!(inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1()).is_empty());
        c.blocks[0].insts[0] = Inst::Iconst(VReg(0), 1);
        c.blocks[0].term = Term::Unreachable;
        let get = |_: u32| Some((&c as *const Func, ATTR_ALWAYS));
        assert!(inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1()).is_empty());
        c.blocks[0].term = Term::Ret(vec![]);
        c.params.push(VReg(0));
        let get = |_: u32| Some((&c as *const Func, ATTR_ALWAYS));
        let mut stats = InlineStats::default();
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, Some(&mut stats)).is_empty());
        assert_eq!(stats.left, [0, 0, 0, 0, 2]);
    }

    #[test]
    fn smaller_callee_wins_at_equal_priority_and_stats_count_tail_once() {
        let options = &relax_session::Options::default();
        let big = callee(40);
        let small = callee(30);
        let get = |id: u32| Some((if id == 1 { &big } else { &small } as *const Func, 0));
        let mut f = caller();
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(2), vec![], vec![]));
        f.blocks[0].pos.push(0);
        f.blocks[1].insts.clear();
        f.blocks[1].pos.clear();
        let mut lim = InlineLimits::tier1();
        lim.budget = 27;
        let mut stats = InlineStats::default();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, Some(&mut stats)), vec![(2, RULE_SMALL_LEAF)]);
        assert_eq!(stats.inlined, 1);
        assert_eq!(stats.left, [0, 0, 0, 1, 0]);
        f.verify().unwrap();
    }

    #[test]
    fn call_arguments_and_returns_reduce_cost() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.params.push(VReg(0));
        c.rets.push(Cls::I);
        c.blocks[0].term = Term::Ret(vec![VReg(0)]);
        let mut f = caller();
        f.blocks[0].insts.clear();
        f.blocks[0].pos.clear();
        let result = f.vreg(Cls::I);
        f.blocks[1].insts[0] = Inst::Call(Callee::Fn(2), vec![VReg(0)], vec![result]);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut lim = InlineLimits::tier1();
        lim.budget = 25; // 30 - (one argument + one return + 3)
        assert_eq!(inline_calls(options, &mut f, 0, &get, &|_| false, &lim).len(), 1);
        f.verify().unwrap();
    }

    #[test]
    fn size_first_cold_sites_take_only_callees_that_do_not_grow_them() {
        let options = &relax_session::Options::default();
        let big = callee(30);
        let small = callee(3);
        // block 0 runs once and is not in a loop; block 1 is the loop
        let freqs = [0.01, 1.0, 0.0];
        let mut lim = InlineLimits::tier1();
        let get = |_: u32| Some((&big as *const Func, 0));
        let mut f = caller();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&freqs), None).len(), 2);
        lim.cold_tiny = true;
        let mut f = caller();
        let mut stats = InlineStats::default();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&freqs), Some(&mut stats)), vec![(2, RULE_SMALL_LEAF)]);
        assert!(stats.remarks.iter().any(|r| r.callee == 1 && r.why == WHY_COLD_SITE));
        f.verify().unwrap();
        // a callee within the free size still goes in at the cold site
        let get = |id: u32| Some((if id == 1 { &small } else { &big } as *const Func, 0));
        let mut f = caller();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&freqs), None).len(), 2);
        f.verify().unwrap();
    }

    #[test]
    fn only_sampled_hot_block_gets_hot_rule_in_all_loop_function() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.blocks[0].insts[29] = Inst::Call(Callee::Fn(99), vec![], vec![]);
        let get = |id: u32| (id != 99).then_some((&c as *const Func, 0));
        let mut f = caller();
        f.blocks[1].term = Term::Jump(2);
        f.blocks[2].insts = vec![Inst::Call(Callee::Fn(3), vec![], vec![])];
        f.blocks[2].pos = vec![0];
        f.blocks[2].term = Term::Jump(0);
        assert!(relax_backend::regalloc::loop_depths(&f, &reachable(&f)).iter().all(|d| *d >= 1));
        let mut stats = InlineStats::default();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.01, 1.0, 0.0]), Some(&mut stats)), vec![(2, RULE_SMALL_LEAF)]);
        assert_eq!(stats.hot_inlined, 1);
        assert_eq!(stats.hot_left, 1); // the exposed call inherits hotness
        assert_eq!(stats.growth_before, Some(3));
        assert_eq!(stats.growth_after, inline_inst_count(&f));
        f.verify().unwrap();
    }

    #[test]
    fn hot_threshold_and_small_loop_fallback() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.blocks[0].insts[29] = Inst::Call(Callee::Fn(99), vec![], vec![]);
        let get = |id: u32| (id != 99).then_some((&c as *const Func, 0));
        for (freq, expected) in [(0.049, 0), (HOT_FREQ, 1)] {
            let mut f = caller();
            assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.01, freq, 1.0]), None).len(), expected);
        }
        for (blocks, expected) in [(64, 1), (65, 0)] {
            let mut f = caller();
            while f.blocks.len() < blocks { f.block(); }
            assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), expected);
        }
    }

    #[test]
    fn unsampled_sites_only_allow_free_or_always() {
        let options = &relax_session::Options::default();
        for (size, attrs, expected) in [(30, 0, 0), (30, ATTR_HINT, 0), (30, ATTR_CHAIN, 0), (30, ATTR_ALWAYS, 2), (INLINE_FREE_INSTS, 0, 2)] {
            let c = callee(size);
            let get = |_: u32| Some((&c as *const Func, attrs));
            let mut f = caller();
            assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.0, 0.0, 1.0]), None).len(), expected);
            f.verify().unwrap();
        }
        // inline(always) still consumes the paid allowance.
        let c = callee(30);
        let get = |_: u32| Some((&c as *const Func, ATTR_ALWAYS));
        let mut lim = InlineLimits::tier1();
        lim.budget = 27;
        assert_eq!(inline_calls_ordered(options, &mut caller(), 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[0.0, 0.0, 1.0]), None).len(), 1);
    }

    #[test]
    fn actual_growth_stops_paid_inlining_before_net_budget_runs_out() {
        let options = &relax_session::Options::default();
        let c = callee(25);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut f = callee(0);
        f.blocks[0].insts = vec![Inst::Call(Callee::Fn(1), vec![], vec![]); 200];
        f.blocks[0].pos = vec![0; 200];
        let mut lim = InlineLimits::tier1_for(&f, true);
        lim.growth_limit = Some(4200);
        let mut stats = InlineStats::default();
        let inlined = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, Some(&mut stats));
        // Each inline grows by 24 instructions but costs only 22 budget units.
        assert_eq!(inlined.len(), 167);
        assert_eq!(inline_inst_count(&f), 4208);
        assert_eq!(stats.growth_after, 4208);
        assert_eq!(stats.left[3], 33);
        f.verify().unwrap();
    }

    #[test]
    fn growth_cap_survives_rounds_and_still_allows_free_sites() {
        let options = &relax_session::Options::default();
        let paid = callee(30);
        let free = callee(INLINE_FREE_INSTS);
        let get = |id: u32| Some((if id == 3 { &free } else { &paid } as *const Func, 0));
        let mut f = caller();
        let lim = InlineLimits::tier1_for(&f, true);
        assert_eq!(lim.growth_limit, Some(8002));
        // Model growth from the first round; the original ceiling must still apply.
        let v = f.vreg(Cls::I);
        f.blocks[0].insts.extend(vec![Inst::Iconst(v, 1); 8001]);
        f.blocks[0].pos.extend(vec![0; 8001]);
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(3), vec![], vec![]));
        f.blocks[0].pos.push(0);
        let mut stats = InlineStats::default();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, Some(&mut stats)).len(), 1);
        assert_eq!(stats.left[3], 2);
        assert_eq!(stats.growth_after, inline_inst_count(&f));
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, Some(&mut stats)).is_empty());
        f.verify().unwrap();
    }

    #[test]
    fn inline_bounds_include_free_and_forced_sites() {
        let options = &relax_session::Options::default();
        // Each wrapper has six instructions and its deleted call pays for three: it is charged
        // three, the leaf two.
        let wrapper = |id| {
            let mut f = callee(4);
            f.blocks[0].insts.push(Inst::Call(Callee::Fn(id), vec![], vec![]));
            f.blocks[0].pos.push(0);
            f
        };
        let wrappers = [wrapper(2), wrapper(3), wrapper(4), callee(4)];
        for attr in [0, ATTR_ALWAYS] {
            let get = |id: u32| Some((&wrappers[id as usize - 1] as *const Func, attr));
            for (depth, insts, expected) in [(3, 100, 3), (3, 8, 2), (3, 7, 1), (3, 4, 0), (4, 13, 4), (4, 12, 3)] {
                let mut f = one_call(1);
                let mut lim = InlineLimits::tier1();
                lim.bounds = Some(InlineBounds { depth, insts, dense: false });
                let copies = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
                assert_eq!(copies.len(), expected, "depth {depth} insts {insts} attr {attr}");
                assert!(inst_count(&f) <= insts + 3 * copies.len());
                f.verify().unwrap();
            }
        }
    }

    #[test]
    fn budget_does_not_scale_with_caller() {
        assert_eq!(InlineLimits::tier1_for(&callee(100), true).budget, 4000);
        assert_eq!(InlineLimits::tier1_for(&callee(16000), true).budget, 4000);
        assert_eq!(InlineLimits::tier1_for(&callee(30000), true).budget, 4000);
        assert_eq!(InlineLimits::tier1_for(&callee(16000), true).growth_limit, Some(64000));
    }

    #[test]
    fn rustc_cost_small_body_ignores_operands_and_unreachable_blocks() {
        let mut f = callee(3); // two arithmetic instructions
        let v = VReg(0);
        let fp = f.vreg(Cls::F64);
        let slot = f.slot(8, 8);
        f.blocks[0].insts.extend([
            Inst::Mov(v, v), Inst::Fconst(fp, 0, true), Inst::SlotAddr(v, slot),
            Inst::Addr(v, Sym { id: 0, off: 0 }), Inst::FnAddr(v, 9),
        ]);
        f.block();
        f.blocks[1].insts = vec![Inst::IBinI(IOp::Add, I64, v, v, 1); 100];
        f.blocks[1].term = Term::Resume; // dead: neither the instructions nor Resume cost
        assert_eq!(rustc_inline_cost(&f, 1), 10);
        assert_eq!(rustc_inline_threshold(&f, 0), 62);
        assert_eq!(rustc_inline_threshold(&f, ATTR_HINT), 125);
        assert_eq!(rustc_inline_threshold(&f, ATTR_ALWAYS), 125);
        f.block();
        f.block();
        assert_eq!(rustc_inline_threshold(&f, 0), 50);
        assert_eq!(rustc_inline_threshold(&f, ATTR_HINT), 100);
    }

    #[test]
    fn rustc_cost_single_call_bonus_requires_exactly_one_call() {
        let mut f = callee(2); // 5 for arithmetic
        f.blocks[0].insts.push(Inst::Call(Callee::Fn(9), vec![], vec![]));
        assert_eq!(rustc_inline_cost(&f, 1), 5); // 5 + 25 - 25
        f.blocks[0].insts.push(Inst::Call(Callee::Indirect(VReg(0)), vec![], vec![]));
        assert_eq!(rustc_inline_cost(&f, 1), 55); // 5 + 25 + 25; no bonus
    }

    #[test]
    fn rustc_cost_copy_cleanup_branch_and_unreachable() {
        let mut f = callee(1);
        let v = VReg(0);
        f.blocks[0].insts.push(Inst::Copy(v, v, INLINE_COPY_MAX as u32));
        assert_eq!(rustc_inline_cost(&f, 1), 5);
        f.blocks[0].insts.push(Inst::Copy(v, v, INLINE_COPY_MAX as u32 + 1));
        assert_eq!(rustc_inline_cost(&f, 1), 5); // one call-like copy gets the bonus
        f.blocks[0].insts.push(Inst::Call(Callee::Host(Sym { id: 0, off: 0 }), vec![], vec![]));
        f.block();
        f.block();
        f.blocks[0].term = Term::Invoke(1, 2);
        f.blocks[1].term = Term::Ret(vec![]);
        f.blocks[2].term = Term::Resume;
        assert_eq!(rustc_inline_cost(&f, 1), 150); // 5 + 25 + 25 + 50 + 45
        f.blocks[0].term = Term::Branch(v, 1, 2);
        f.blocks[2].term = Term::Unreachable;
        assert_eq!(rustc_inline_cost(&f, 1), 55); // 5 + 25 + 25 + 5 - 5
        f.blocks[0].insts.clear();
        assert_eq!(rustc_inline_cost(&f, 1), 0); // bonuses saturate at zero
    }

    #[test]
    fn unsampled_site_inlines_cost_model_callee_even_when_never_run() {
        let options = &relax_session::Options::default();
        let c = cheap_callee(30);
        for attrs in [0, ATTR_COLD] {
            let get = |id| (id == 1).then_some((&c as *const Func, attrs));
            let mut f = one_call(1);
            let mut lim = InlineLimits::tier1();
            lim.budget = 0;
            let mut stats = InlineStats::default();
            assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[0.0]), Some(&mut stats)), vec![(1, RULE_COST)]);
            assert_eq!(stats.rules[RULE_COST], 1);
            f.verify().unwrap();
        }
    }

    #[test]
    fn cost_model_keeps_calls_on_cold_paths() {
        let options = &relax_session::Options::default();
        let c = cheap_callee(30);
        let get = |id| (id == 1).then_some((&c as *const Func, 0));
        for term in [Term::Unreachable, Term::Resume] {
            let mut f = one_call(1);
            f.blocks[0].term = term;
            assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| true, &|_| false, &InlineLimits::tier1(), None, None).is_empty());
        }
    }

    #[test]
    fn cost_model_switch_disables_its_rule() {
        // -costmodel turns the cost model off
        let mut options = relax_session::Options::default();
        options.opt.push("-costmodel".into());
        let c = cheap_callee(30);
        let get = |id| (id == 1).then_some((&c as *const Func, 0));
        let mut f = one_call(1);
        assert!(inline_calls_ordered(&options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.0]), None).is_empty());
    }

    #[test]
    fn tiny_bodies_not_starved_by_large_cost_model_inlines() {
        let options = relax_session::Options::default();
        let large = cheap_callee(1000);
        let tiny = cheap_callee(10);
        let get = |id| Some((if id == 2 { &tiny } else { &large } as *const Func, 0));
        let mut f = one_call(1);
        f.block();
        // Queue the four large sites ahead of the tiny site by frequency.
        fill(&mut f, 0, vec![Inst::Call(Callee::Fn(1), vec![], vec![]); 4], Term::Jump(1));
        fill(&mut f, 1, vec![Inst::Call(Callee::Fn(2), vec![], vec![]), Inst::Call(Callee::Fn(3), vec![], vec![])], Term::Ret(vec![]));
        let lim = InlineLimits { budget: 0, growth_limit: Some(10000), ..InlineLimits::tier1() };
        let mut stats = InlineStats::remarks();
        let took = inline_calls_ordered(&options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[2.0, 1.0]), Some(&mut stats));
        assert_eq!(took, [1, 1, 1, 1, 2].map(|id| (id, RULE_COST)));
        assert!(stats.remarks.iter().any(|r| (r.callee, r.why, r.a) == (3, WHY_FREE_SPENT, 0)));
        f.verify().unwrap();
    }

    /// The fast and patched paths of a copy-version exit begin with the same calls.
    /// W is slot 1 and the patchable tiny body is slot 2.
    fn check_split_wrapper(wrapper: Func, continuation: bool, expect_tiny: bool) {
        let options = relax_session::Options::default();
        let mut f = Func::new("root".into(), 0);
        let (addr, ver, hit) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.copy_ver = Some((Sym::new(1), 7));
        f.patched_path = true;
        for _ in 0..3 { f.block(); }
        fill(&mut f, 0, vec![
            Inst::Call(Callee::Host(Sym::new(9)), vec![], vec![]),
            Inst::Addr(addr, Sym::new(1)), Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Relaxed, ver, addr),
            Inst::ICmpI(Cond::Eq, false, hit, ver, 7),
        ], Term::Branch(hit, 1, 2));
        for b in [1, 2] {
            let mut calls = vec![Inst::Call(Callee::Fn(1), vec![], vec![])];
            if continuation { calls.push(Inst::Call(Callee::Fn(2), vec![], vec![])); }
            fill(&mut f, b, calls, Term::Ret(vec![]));
        }
        let start = f.blocks.len();
        let mut tiny = cheap_callee(10);
        tiny.patch_flag = Some(Sym::new(2));
        let get = |id| match id {
            1 => Some((&wrapper as *const Func, ATTR_ALWAYS)),
            2 => Some((&tiny as *const Func, 0)),
            _ => None,
        };
        let mut stats = InlineStats::remarks();
        let took = inline_calls_ordered(&options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, Some(&mut stats));
        let ids: Vec<_> = took.iter().map(|x| x.0).collect();
        assert_eq!(ids, if expect_tiny { &[1, 2][..] } else { &[1][..] });
        assert_eq!(f.unguarded_flags.contains(&Sym::new(2)), expect_tiny);
        assert!(crate::patched::exits_of(&f)[0].is_some(), "the original copy-version exit covers the fast entry");
        let (patched, cover) = crate::patched::exit_cover(&options, &f);
        let fast_tiny_calls = f.blocks.iter().enumerate().filter(|(i, _)| !patched[*i])
            .flat_map(|(_, b)| &b.insts).filter(|i| matches!(i, Inst::Call(Callee::Fn(2), ..))).count();
        assert_eq!(fast_tiny_calls, usize::from(!expect_tiny));
        assert_eq!(stats.remarks.iter().any(|r| r.callee == 2 && r.why == WHY_NO_EXIT), !expect_tiny);
        if continuation { assert_eq!(cover[start], expect_tiny, "coverage on return from W"); }
        f.verify().unwrap();
    }

    #[test]
    fn round2_inlines_patchable_tiny_closure_exposed_at_covered_site() {
        for wait in [false, true] {
            let mut w = one_call(2);
            if wait {
                w.blocks[0].insts.insert(0, Inst::Call(Callee::Host(Sym::new(9)), vec![], vec![]));
                w.blocks[0].pos.insert(0, 0);
            }
            check_split_wrapper(w, false, !wait);
        }
    }

    #[test]
    fn round2_continuation_requires_all_wrapper_returns_covered() {
        // Both arms return into the second key call. One waiting arm loses coverage.
        for wait in [false, true] {
            let mut w = callee(1);
            w.block();
            w.block();
            w.blocks[0].term = Term::Branch(VReg(0), 1, 2);
            fill(&mut w, 1, vec![], Term::Ret(vec![]));
            let insts = if wait { vec![Inst::Call(Callee::Host(Sym::new(9)), vec![], vec![])] } else { vec![] };
            fill(&mut w, 2, insts, Term::Ret(vec![]));
            check_split_wrapper(w, true, !wait);
        }
    }

    #[test]
    fn round2_loop_wrapper_back_edge_leaves_patchable_closure_uncovered() {
        let mut w = callee(1);
        w.block();
        w.block();
        w.blocks[0].term = Term::Jump(1);
        fill(&mut w, 1, vec![Inst::Call(Callee::Fn(2), vec![], vec![])], Term::Branch(VReg(0), 1, 2));
        fill(&mut w, 2, vec![], Term::Ret(vec![]));
        check_split_wrapper(w, false, false);
    }

    #[test]
    fn cost_model_free_allowance_and_growth_limit() {
        let options = &relax_session::Options::default();
        let c = cheap_callee(1000);
        let get = |id| (id == 1).then_some((&c as *const Func, 0));
        let mut f = one_call(1);
        f.blocks[0].insts = vec![f.blocks[0].insts[0].clone(); 5];
        f.blocks[0].pos = vec![0; 5];
        let mut lim = InlineLimits::tier1();
        lim.budget = 0;
        lim.growth_limit = Some(10000);
        // Keep the site hot as the caller grows past the cold-site size gate.
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[1.0]), None), vec![(1, RULE_COST); 4]);
        f.verify().unwrap();
        lim.growth_limit = Some(999);
        assert!(inline_calls_ordered(options, &mut one_call(1), 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None).is_empty());
    }

    #[test]
    fn user_attr_chain_single_caller_inlines_switch_visitor() {
        let mut visitor = callee(548);
        let tag = visitor.vreg(Cls::I);
        visitor.params.push(tag);
        for _ in 0..3 { visitor.block(); }
        visitor.blocks[0].term = Term::Branch(tag, 1, 2);
        // At this pipeline stage a match has branch arms. Each arm invokes
        // the monomorphized callback on a different operand.
        fill(&mut visitor, 1, vec![Inst::Call(Callee::Fn(7), vec![VReg(0)], vec![])], Term::Jump(3));
        fill(&mut visitor, 2, vec![Inst::Call(Callee::Fn(7), vec![tag], vec![])], Term::Jump(3));
        visitor.blocks[3].term = Term::Ret(vec![]);
        let get = |id| (id == 2).then_some((&visitor as *const Func, ATTR_HINT | ATTR_CHAIN));
        for (single, expected) in [(true, vec![(2, RULE_CHAIN)]), (false, vec![])] {
            let mut f = caller();
            f.blocks[1].insts[0] = Inst::Call(Callee::Fn(2), vec![f.params[0]], vec![]);
            let took = inline_calls_ordered(&relax_session::Options::default(), &mut f, 0, &get,
                &|_| None, &|_, _| single, &|_| false, &InlineLimits::tier1(), None, None);
            assert_eq!(took, expected, "single caller = {single}");
            let callbacks = f.blocks.iter().flat_map(|b| &b.insts)
                .filter(|i| matches!(i, Inst::Call(Callee::Fn(7), ..))).count();
            assert_eq!(callbacks, if single { 2 } else { 0 });
            f.verify().unwrap();
        }
    }

    #[test]
    fn tiny_hot_leaf_unstarved_in_large_caller() {
        let filler = cheap_callee(20);
        let next = cheap_callee(8);
        let cold = cheap_callee(200);
        let get = |id| Some((match id { 1 => &filler, 2 => &next, _ => &cold } as *const Func, 0));
        let mut original = caller();
        let pad = original.vreg(Cls::I);
        let mut first = vec![Inst::Iconst(pad, 0); 3800];
        first.extend(vec![Inst::Call(Callee::Fn(1), vec![], vec![]); 200]);
        fill(&mut original, 0, first, Term::Jump(1));
        fill(&mut original, 2, vec![Inst::Call(Callee::Fn(3), vec![], vec![])], Term::Ret(vec![]));
        for (flag, take_next, take_cold) in [("", true, false), ("-tinyloop", false, false), ("-bigcostgate", true, true)] {
            let mut options = relax_session::Options::default();
            if !flag.is_empty() { options.opt.push(flag.into()); }
            let mut f = original.clone();
            let lim = InlineLimits { budget: 0, growth_limit: Some(12_000), ..InlineLimits::tier1() };
            let took = inline_calls_ordered(&options, &mut f, 0, &get, &|_| None, &|_, _| false,
                &|_| false, &lim, Some(&[2.0, 1.0, 0.01]), None);
            assert_eq!(took.iter().filter(|(id, _)| *id == 1).count(), 200, "ordinary allowance exhausted");
            assert_eq!(took.contains(&(2, RULE_COST)), take_next, "{flag}: eight-instruction hot leaf");
            assert_eq!(took.contains(&(3, RULE_COST)), take_cold, "{flag}: cold cost-model site");
        }
    }

    #[test]
    fn cost_model_history_and_multi_call_depth_limits() {
        let options = &relax_session::Options::default();
        let mut c = cheap_callee(30); // too large for the unsampled free rule
        let lim = InlineLimits::tier1();
        let rule = |c: &Func, depth, multi_depth| site_rule(options, c, 1, 0, 0, 0, false, false, true, false, depth, multi_depth, false, &lim, &CalleeMeta::new(c));
        assert_eq!(rule(&c, HISTORY_DEPTH_LIMIT - 1, 0), Some(RULE_COST));
        assert_eq!(rule(&c, HISTORY_DEPTH_LIMIT, 0), None);
        c.blocks[0].insts.extend(vec![Inst::IBinI(IOp::Add, I64, VReg(0), VReg(0), 1); 6]);
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), Some(RULE_COST));
        c.blocks[0].insts.push(Inst::IBinI(IOp::Add, I64, VReg(0), VReg(0), 1));
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT), Some(RULE_COST));
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), None);
        c.blocks[0].insts.pop();
        c.block();
        c.blocks[1].term = Term::Ret(vec![]);
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), None);
    }

    #[test]
    fn xcrate_body_referenced_once_decides_as_same_crate() {
        // rust_tokenize: State::next (another crate, no #[inline], not a leaf, 96 insts) called only
        // from the bench loop: a call per token while a same-crate body inlines by the O3 hint
        let options = &relax_session::Options::default();
        let mut c = callee(96);
        c.blocks[0].insts.push(Inst::Call(Callee::Fn(3), vec![], vec![]));
        c.blocks[0].pos.push(0);
        let lim = InlineLimits::tier1();
        let rule = |single| site_rule(options, &c, 1, 0, 0, ATTR_XCRATE, true, true, false, single, 0, 0, false, &lim, &CalleeMeta::new(&c));
        assert_eq!(rule(false), None);
        assert!(rule(true).is_some());
        // the same body under the A/B switch stays a call
        let off = &{ let mut o = relax_session::Options::default(); o.opt.push("-xcrate-single".into()); o };
        assert_eq!(site_rule(off, &c, 1, 0, 0, ATTR_XCRATE, true, true, false, true, 0, 0, false, &lim, &CalleeMeta::new(&c)), None);
    }

    /// A cross-crate callee that is no leaf: `size` instructions, the last a call.
    fn xcrate_callee(size: usize) -> Func {
        let mut c = callee(size);
        c.blocks[0].insts[size - 1] = Inst::Call(Callee::Fn(99), vec![], vec![]);
        c
    }

    /// A counted caller: block `k` calls slot `k + 1` and ran `counts[k]` times; a last block returns.
    fn counted_caller(counts: &[f32]) -> Func {
        let mut f = Func::new("caller".into(), 0);
        for (k, n) in counts.iter().enumerate() {
            f.block();
            f.blocks[k].insts = vec![Inst::Call(Callee::Fn(k as u32 + 1), vec![], vec![])];
            f.blocks[k].pos = vec![0];
            f.blocks[k].term = Term::Jump(k as u32 + 1);
            f.blocks[k].count = *n;
        }
        let last = f.block() as usize;
        f.blocks[last].term = Term::Ret(vec![]);
        f.blocks[last].count = counts[0];
        f
    }

    #[test]
    fn xcrate_pgo_lifts_hot_loop_callee_above_leaf_limit() {
        let options = &relax_session::Options::default();
        let c = xcrate_callee(180);
        let policy = XCratePolicy::tier1_default();
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.50, false, 180, None, 0), XCrateLift::HotPgo);
        // a site in a counted loop needs half the frequency; below it, or over the size, the wall stays
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.20, true, 180, None, 0), XCrateLift::HotPgo);
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.20, false, 180, None, 0), XCrateLift::KeepWall);
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.50, false, 221, None, 0), XCrateLift::KeepWall);
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE | ATTR_COLD_SRC, true, 0.50, false, 180, None, 0), XCrateLift::KeepWall);
        // a body that loops per call stays a call unless it is leaf-sized
        let mut looping = xcrate_callee(180);
        looping.blocks[0].term = Term::Branch(VReg(0), 0, 1);
        looping.block();
        looping.blocks[1].term = Term::Ret(vec![]);
        assert_eq!(eval_xcrate_lift(&policy, &looping, ATTR_XCRATE, true, 0.50, false, 180, None, 0), XCrateLift::KeepWall);
        assert_eq!(eval_xcrate_lift(&policy, &looping, ATTR_XCRATE, true, 0.50, false, XCRATE_LEAF_INSTS, None, 0), XCrateLift::HotPgo);
        let get = |id: u32| (id == 1).then_some((&c as *const Func, ATTR_XCRATE));
        let freqs = [0.50, 0.50];
        let mut f = counted_caller(&[5.0]);
        let mut stats = InlineStats::default();
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&freqs), Some(&mut stats)), vec![(1, RULE_XCRATE_PGO)]);
        assert_eq!(stats.rules[RULE_XCRATE_PGO], 1);
        f.verify().unwrap();
        // RELAX_OPT=-pgo-xcrate: the same site stays a call
        let off = &{ let mut o = relax_session::Options::default(); o.opt.push("-pgo-xcrate".into()); o };
        let mut lim = InlineLimits::tier1();
        lim.xcrate = XCratePolicy::for_options(off, true);
        assert!(!lim.xcrate.enabled && XCratePolicy::for_options(options, true).enabled && !XCratePolicy::for_options(options, false).enabled);
        assert!(inline_calls_ordered(off, &mut counted_caller(&[5.0]), 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&freqs), None).is_empty());
        // what a preparation may grow to follows the same switch and the caller's counts
        assert_eq!(max_admitted_insts_for(&InlineLimits::tier1(), ATTR_XCRATE, true), 320);
        assert_eq!(max_admitted_insts_for(&InlineLimits::tier1(), ATTR_XCRATE, false), 150);
        assert_eq!(max_admitted_insts_for(&lim, ATTR_XCRATE, true), 150);
        assert_eq!(max_admitted_insts(ATTR_HINT), 250);
    }

    #[test]
    fn xcrate_cold_setup_like_set_material_never_inlines() {
        // ModelDraw::set_material: 14 straight-line calls of DrawVars::set_uniform (139 insts,
        // another crate, no leaf), each run once per call of the counted caller
        let options = &relax_session::Options::default();
        let c = xcrate_callee(139);
        assert_eq!(eval_xcrate_lift(&XCratePolicy::tier1_default(), &c, ATTR_XCRATE, true, 0.10, false, 139, None, 0), XCrateLift::KeepWall);
        let get = |id: u32| (id == 1).then_some((&c as *const Func, ATTR_XCRATE));
        let mut f = counted_caller(&[1.0]);
        f.blocks[0].insts = vec![f.blocks[0].insts[0].clone(); 14];
        f.blocks[0].pos = vec![0; 14];
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.10, 0.10]), None).is_empty());
        assert_eq!(inline_inst_count(&f), 14);
    }

    #[test]
    fn xcrate_uncounted_structural_freqs_never_lift() {
        // an `--ahead` stand-in or any unprofiled build: structural frequencies call the loop hot
        let options = &relax_session::Options::default();
        let c = xcrate_callee(180);
        assert_eq!(eval_xcrate_lift(&XCratePolicy::tier1_default(), &c, ATTR_XCRATE, false, 1.0, true, 180, None, 0), XCrateLift::KeepWall);
        let get = |id: u32| (id == 2).then_some((&c as *const Func, ATTR_XCRATE));
        let mut f = caller();
        f.blocks[0].insts.clear();
        f.blocks[0].pos.clear();
        assert!(!relax_backend::profile::has_counts(&f));
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.01, 1.0, 0.0]), None).is_empty());
    }

    #[test]
    fn xcrate_specialization_lifts_large_callee_on_35pct_shrink() {
        let options = &relax_session::Options::default();
        // `mode` picks an arm: 100 instructions when it is set, 180 otherwise (280 as written)
        let mut c = Func::new("callee".into(), 0);
        let mode = c.vreg(Cls::I);
        c.params.push(mode);
        for (k, n) in [0usize, 100, 180].into_iter().enumerate() {
            c.block();
            c.blocks[k].insts = vec![Inst::Call(Callee::Fn(99), vec![], vec![]); n];
            c.blocks[k].pos = vec![0; n];
            c.blocks[k].term = Term::Ret(vec![]);
        }
        c.blocks[0].term = Term::Branch(mode, 1, 2);
        assert_eq!(inline_inst_count(&c), 280);
        let spec = inline_inst_count(&specialize_for_args(&c, &[Some(1)]).unwrap());
        assert!(spec <= 160, "{spec}");
        let policy = XCratePolicy::tier1_default();
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.10, false, 280, Some(spec), 0), XCrateLift::SpecializedPgo);
        // under a 35% shrink, or a body over the specialization size: the wall stays
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.10, false, 280, Some(183), 0), XCrateLift::KeepWall);
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.10, false, 321, Some(spec), 0), XCrateLift::KeepWall);
        assert_eq!(eval_xcrate_lift(&policy, &c, ATTR_XCRATE, true, 0.10, false, 280, None, 0), XCrateLift::KeepWall);
        let get = |id: u32| (id == 1).then_some((&c as *const Func, ATTR_XCRATE));
        let site = |constant: bool| {
            let mut f = Func::new("caller".into(), 0);
            let arg = f.vreg(Cls::I);
            f.block();
            if constant {
                f.blocks[0].insts.push(Inst::Iconst(arg, 1));
                f.blocks[0].pos.push(0);
            } else {
                f.params.push(arg);
            }
            f.blocks[0].insts.push(Inst::Call(Callee::Fn(1), vec![arg], vec![]));
            f.blocks[0].pos.push(0);
            f.blocks[0].term = Term::Ret(vec![]);
            f.blocks[0].count = 1.0;
            let mut stats = InlineStats::default();
            let inlined = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.10]), Some(&mut stats));
            f.verify().unwrap();
            (inlined, stats.in_context)
        };
        assert_eq!(site(true), (vec![(1, RULE_XCRATE_PGO)], 1));
        assert_eq!(site(false), (vec![], 0));
    }

    #[test]
    fn xcrate_per_caller_budget_caps_total_growth() {
        let options = &relax_session::Options::default();
        let c = xcrate_callee(200);
        assert_eq!(eval_xcrate_lift(&XCratePolicy::tier1_default(), &c, ATTR_XCRATE, true, 0.70, false, 200, None, 400), XCrateLift::HotPgo);
        assert_eq!(eval_xcrate_lift(&XCratePolicy::tier1_default(), &c, ATTR_XCRATE, true, 0.70, false, 200, None, 401), XCrateLift::KeepWall);
        let get = |id: u32| (1..=5).contains(&id).then_some((&c as *const Func, ATTR_XCRATE));
        // the coldest site first in the body: the budget goes to the hottest sites, not the first
        let mut f = counted_caller(&[6.0, 7.0, 8.0, 9.0, 10.0]);
        let mut inlined = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.6, 0.7, 0.8, 0.9, 1.0, 0.6]), None);
        inlined.sort_unstable();
        assert_eq!(inlined, vec![(3, RULE_XCRATE_PGO), (4, RULE_XCRATE_PGO), (5, RULE_XCRATE_PGO)]);
        f.verify().unwrap();
    }

    #[test]
    fn xcrate_two_rounds_share_the_caller_budget() {
        let options = &relax_session::Options::default();
        let callee = xcrate_callee(120);
        let get = |id: u32| (1..=2).contains(&id).then_some((&callee as *const Func, ATTR_XCRATE));
        let mut f = counted_caller(&[10.0, 9.0]);
        let mut limits = InlineLimits::tier1();
        let budget = inline_inst_count(&callee);
        limits.xcrate.caller_budget_insts = budget;
        let mut stats = InlineStats::remarks();
        let round = |f: &mut Func, limits: &InlineLimits, stats: &mut InlineStats| {
            let mut freqs = vec![0.9; f.blocks.len()];
            freqs[0] = 1.0;
            inline_calls_ordered(options, f, 0, &get, &|_| None, &|_, _| false, &|_| false, limits, Some(&freqs), Some(stats))
        };
        assert_eq!(round(&mut f, &limits, &mut stats), [(1, RULE_XCRATE_PGO)]);
        assert_eq!(stats.xcrate_insts, budget, "the hotter callee consumes the whole budget");
        limits.xcrate.caller_budget_insts = budget.saturating_sub(stats.xcrate_insts);
        assert!(round(&mut f, &limits, &mut stats).is_empty());
        assert_eq!(stats.xcrate_insts, budget, "both rounds together stay within the cap");
        assert_eq!(stats.rules[RULE_XCRATE_PGO], 1);
        limits.xcrate.caller_budget_insts = budget;
        assert_eq!(round(&mut f, &limits, &mut stats), [(2, RULE_XCRATE_PGO)], "a fresh budget would admit the remaining site");
        f.verify().unwrap();
    }

    #[test]
    fn cost_model_depths_follow_inline_ancestry() {
        let options = &relax_session::Options::default();
        for (multi, expected) in [(false, 20), (true, 6)] {
            let callees: Vec<Func> = (1..=22).map(|id| {
                let mut c = cheap_callee(30);
                c.blocks[0].insts[29] = Inst::Call(Callee::Fn(id + 1), vec![], vec![]);
                if multi { c.blocks[0].insts[28] = Inst::Call(Callee::Fn(99), vec![], vec![]); }
                c
            }).collect();
            let get = |id: u32| callees.get(id.wrapping_sub(1) as usize).map(|c| (c as *const Func, 0));
            let mut f = one_call(1);
            let inlined = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.0]), None);
            assert_eq!(inlined, (1..=expected).map(|id| (id, RULE_COST)).collect::<Vec<_>>());
            f.verify().unwrap();
        }
    }

}

#[cfg(test)]
mod slot_layout_tests {
    use super::*;
    use relax_backend::frame::slot_layout;

    /// slot_layout's offsets of two slots in a one-block loop `b1` (b0 jumps in, b1 loops on
    /// `c` or returns through b2), built by `body` from the slots' address vregs
    fn loop_layout(baseline: bool, slots: &[(u32, bool, bool)], body: &dyn Fn(&mut Func, &[VReg], VReg) -> Vec<Inst>) -> (Vec<i64>, i64) {
        let mut f = Func::new("loop".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, c]);
        f.baseline = baseline;
        let mut addrs = Vec::new();
        for &(size, arg, ret) in slots {
            let s = f.slot(size, 8);
            f.slots[s as usize].arg = arg;
            f.slots[s as usize].ret = ret;
            f.slots[s as usize].born = true;
            addrs.push(f.vreg(Cls::I));
        }
        for _ in 0..3 {
            f.block();
        }
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = body(&mut f, &addrs, p);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        let (at, end, _) = slot_layout(&f, 0, true, true);
        (at, end)
    }

    #[test]
    fn slot_layout_shares_argument_copies_consumed_in_a_loop() {
        // `out.push(a); out.push(b)` in a loop: each copy is built, then owned by its call
        let body = |f: &mut Func, a: &[VReg], p: VReg| {
            let k = f.vreg(Cls::I);
            vec![
                Inst::Iconst(k, 1),
                Inst::SlotAddr(a[0], 0), Inst::Store(Mem::Int(8, false), a[0], 0, k), Inst::Call(Callee::Fn(5), vec![p, a[0]], vec![]),
                Inst::SlotAddr(a[1], 1), Inst::Store(Mem::Int(8, false), a[1], 8, k), Inst::Call(Callee::Fn(5), vec![p, a[1]], vec![]),
            ]
        };
        let (at, end) = loop_layout(false, &[(128, true, false), (128, true, false)], &body);
        assert_eq!((at[0], end), (at[1], 128));
        // not argument copies: handed to a call with another pointer, they may be kept
        let (at, end) = loop_layout(false, &[(128, false, false), (128, false, false)], &body);
        assert_ne!(at[0], at[1]);
        assert_eq!(end, 256);
    }

    #[test]
    fn slot_layout_keeps_an_inlined_argument_copy_live_while_the_body_reads_it() {
        // `dbg_arr([1, 2])` inlined: the argument copy becomes the body's `a`, whose address the body
        // hands to a call that keeps it (`fmt::Argument::new_debug(&a)`) and reads it later, after
        // writing a result buffer (t15.rs const_generics read the String's bytes as the array)
        let mut callee = Func::new("callee".into(), 0);
        let rs = callee.slot(24, 8);
        let (p, q, r) = (callee.vreg(Cls::I), callee.vreg(Cls::I), callee.vreg(Cls::I));
        callee.params.push(p);
        callee.block();
        callee.blocks[0].insts = vec![
            Inst::Call(Callee::Fn(3), vec![p], vec![q]),
            Inst::SlotAddr(r, rs), Inst::Call(Callee::Fn(4), vec![r], vec![]),
            Inst::Call(Callee::Fn(5), vec![q], vec![]),
        ];
        callee.blocks[0].pos = vec![0; 4];
        callee.blocks[0].term = Term::Ret(vec![]);
        let mut f = Func::new("caller".into(), 0);
        let s = f.slot(16, 8);
        f.slots[s as usize].arg = true;
        f.slots[s as usize].born = true;
        let (a, k) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.block();
        f.blocks[0].insts = vec![
            Inst::Iconst(k, 1), Inst::SlotAddr(a, s), Inst::Store(Mem::Int(8, false), a, 0, k),
            Inst::Call(Callee::Fn(1), vec![a], vec![]),
        ];
        f.blocks[0].pos = vec![0; 4];
        f.blocks[0].term = Term::Ret(vec![]);
        inline_site(&mut f, 0, 3, &callee, &[a], &[], &|_| false, false);
        f.verify().unwrap();
        assert!(!f.slots[s as usize].arg);
        let (at, _, _) = slot_layout(&f, 0, true, true);
        assert_ne!(at[0], at[1]);
    }

    #[test]
    fn slot_layout_shares_a_temporary_copied_into_the_next() {
        // a value moved through a chain of temporaries: each copy is the source's last access
        let mut f = Func::new("chain".into(), 0);
        let (s0, s1) = (f.slot(128, 8), f.slot(128, 8));
        let (a, b, k, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.block();
        f.blocks[0].insts = vec![
            Inst::Iconst(k, 3), Inst::SlotAddr(a, s0), Inst::Store(Mem::Int(8, false), a, 16, k),
            Inst::SlotAddr(b, s1), Inst::Copy(b, a, 128), Inst::Load(Mem::Int(8, false), x, b, 16),
        ];
        f.blocks[0].term = Term::Ret(vec![x]);
        f.blocks[0].pos = vec![0; 6];
        let (at, end, _) = slot_layout(&f, 0, true, true);
        assert_eq!((at[0], end), (at[1], 128));
        // a partial copy (offset 8 into the destination) leaves them apart
        let off = f.vreg(Cls::I);
        f.blocks[0].insts[4] = Inst::Copy(off, a, 16);
        f.blocks[0].insts.insert(4, Inst::IBinI(IOp::Add, U64, off, b, 8));
        f.blocks[0].pos.push(0);
        let (at, _, _) = slot_layout(&f, 0, true, true);
        assert_ne!(at[0], at[1]);
    }

    #[test]
    fn slot_layout_reads_born_slots_of_baseline_bodies_by_their_addresses() {
        // two temporaries written and read in one loop body: around the loop each looks live
        // (its contents could be read on the next iteration), unless lowering's SlotAddr marks
        // where its value begins
        let body = |f: &mut Func, a: &[VReg], _p: VReg| {
            let (k, x, y) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            vec![
                Inst::Iconst(k, 1),
                Inst::SlotAddr(a[0], 0), Inst::Store(Mem::Int(8, false), a[0], 0, k), Inst::Load(Mem::Int(8, false), x, a[0], 0),
                Inst::SlotAddr(a[1], 1), Inst::Store(Mem::Int(8, false), a[1], 0, x), Inst::Load(Mem::Int(8, false), y, a[1], 0),
            ]
        };
        // eight slots totalling 4 KiB: a baseline body below the slot/byte threshold is laid out
        // sequentially, the cheap cold layout; the body uses slots 0 and 1, the others only make
        // the frame big enough to be coloured
        let slots = [(512, false, false); 8];
        let (at, _) = loop_layout(true, &slots, &body);
        assert_eq!(at[0], at[1]);
        let (at, _) = loop_layout(false, &slots, &body);
        assert_ne!(at[0], at[1]);
    }

    #[test]
    fn slot_layout_ends_a_result_buffer_before_its_call() {
        // `let t = f(); use(t); let u = f(); use(u);` in a loop: each call writes all of its
        // result buffer, so neither holds anything across the back edge
        let body = |f: &mut Func, a: &[VReg], _p: VReg| {
            let (x, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
            vec![
                Inst::SlotAddr(a[0], 0), Inst::Call(Callee::Fn(7), vec![a[0]], vec![]), Inst::Load(Mem::Int(8, false), x, a[0], 0),
                Inst::SlotAddr(a[1], 1), Inst::Call(Callee::Fn(7), vec![a[1]], vec![]), Inst::Load(Mem::Int(8, false), y, a[1], 8),
            ]
        };
        let with_sret = |f: &mut Func, a: &[VReg], p: VReg| {
            f.sret_callees.push(7);
            body(f, a, p)
        };
        let (at, end) = loop_layout(false, &[(128, false, true), (128, false, true)], &with_sret);
        assert_eq!((at[0], end), (at[1], 128));
        // not known to write all of it: the old contents may be read on the next iteration
        let (at, _) = loop_layout(false, &[(128, false, false), (128, false, false)], &with_sret);
        assert_ne!(at[0], at[1]);
    }
}

/// What every value a float register takes has in common, whichever definition wrote it.
#[derive(Clone, Copy, PartialEq, Debug)]
struct FloatFact {
    /// Never NaN (an infinity is possible unless `max_abs` bounds it).
    non_nan: bool,
    /// `|x| <= m`, m finite at the register's width: implies `non_nan`.
    max_abs: Option<f64>,
    /// Not below zero and not NaN (`-0.0` included: its square root is `-0.0`, no NaN).
    non_neg: bool,
}

const FLOAT_UNKNOWN: FloatFact = FloatFact { non_nan: false, max_abs: None, non_neg: false };

/// A magnitude bound that the operation's result, rounded at its width, stays within: the bound
/// was computed in f64, and both roundings (the bound's and the result's) are covered by the
/// factor. None when the result could round to an infinity.
#[inline]
fn cap_finite(v: f64, wide: bool) -> Option<f64> {
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    if wide {
        let safe = v * (1.0 + 4.0 * f64::EPSILON);
        safe.is_finite().then_some(safe)
    } else {
        let safe = v * (1.0 + 4.0 * f32::EPSILON as f64);
        (safe.is_finite() && (safe as f32).is_finite()).then_some(safe)
    }
}

/// Per register, whether it is never NaN by magnitude bounds: constants, integer conversions
/// and width changes are bounded; sums, differences and products of bounded values are while
/// the bound stays finite at their width (no overflow to an infinity, so no `Inf - Inf` or
/// `0 * Inf` later); a quotient by a normal constant (a subnormal one may be read as zero);
/// a square root of a value that is not negative (`x * x`, sums and products of such); min/max
/// and selects of bounded values. Registers are mutable: a register's fact covers all its
/// definitions, and a bound that keeps growing (a loop's `x += 1.0`) is given up after two
/// rises, so the passes are bounded. None: not settled within them (nothing is concluded).
fn finite_non_nan(f: &Func) -> Option<Vec<bool>> {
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
    // single-definition constants (value, width): the divisors
    let mut fconst: Vec<Option<(f64, bool)>> = vec![None; nv];
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::Fconst(d, bits, wide) = *i {
                if ndef[d.0 as usize] == 1 {
                    fconst[d.0 as usize] = Some((if wide { f64::from_bits(bits) } else { f32::from_bits(bits as u32) as f64 }, wide));
                }
            }
        }
    }
    // None: no definition seen yet (the first one sets the fact, later ones join it)
    let mut facts: Vec<Option<FloatFact>> = vec![None; nv];
    for p in &f.params {
        facts[p.0 as usize] = Some(FLOAT_UNKNOWN);
    }
    for (v, n) in ndef.iter().enumerate() {
        if *n == 0 {
            facts[v] = Some(FLOAT_UNKNOWN);
        }
    }
    let mut rises = vec![0u8; nv];
    let both = |a: Option<f64>, b: Option<f64>| a.zip(b);
    // `strict`: an operand without a fact (a cycle nothing enters) makes the result unknown
    for strict in [false, true] {
        let mut passes = 0;
        loop {
            passes += 1;
            if passes > 12 {
                return None;
            }
            let mut changed = false;
            for b in &f.blocks {
                for i in &b.insts {
                    let get = |v: VReg| facts[v.0 as usize];
                    let out: Option<FloatFact> = (|| Some(match *i {
                        Inst::Fconst(_, bits, wide) => {
                            let val = if wide { f64::from_bits(bits) } else { f32::from_bits(bits as u32) as f64 };
                            if val.is_nan() {
                                FLOAT_UNKNOWN
                            } else if val.is_infinite() {
                                FloatFact { non_nan: true, max_abs: None, non_neg: val.is_sign_positive() }
                            } else {
                                FloatFact { non_nan: true, max_abs: Some(val.abs()), non_neg: val >= 0.0 }
                            }
                        }
                        Inst::Conv(Conv::IntToF(from, wide), ..) => FloatFact {
                            non_nan: true,
                            max_abs: cap_finite(2.0f64.powi(from.bits as i32), wide),
                            non_neg: !from.signed,
                        },
                        Inst::Conv(Conv::F32ToF64, _, s) => get(s)?,
                        Inst::Conv(Conv::F64ToF32, _, s) => {
                            let s = get(s)?;
                            FloatFact { max_abs: s.max_abs.and_then(|m| cap_finite(m, false)), ..s }
                        }
                        Inst::Mov(_, s) => get(s)?,
                        Inst::FUnary(FUn::Neg, _, _, s) => {
                            let s = get(s)?;
                            FloatFact { non_neg: s.max_abs == Some(0.0), ..s }
                        }
                        Inst::FUnary(FUn::Abs, _, _, s) => {
                            let s = get(s)?;
                            FloatFact { non_neg: s.non_nan, ..s }
                        }
                        Inst::FUnary(FUn::Sqrt, wide, _, s) => {
                            let s = get(s)?;
                            if s.non_neg {
                                FloatFact { non_nan: true, max_abs: s.max_abs.and_then(|m| cap_finite(m.sqrt(), wide)), non_neg: true }
                            } else {
                                FLOAT_UNKNOWN
                            }
                        }
                        Inst::FBin(op @ (FOp::Add | FOp::Sub), wide, _, a, b2) => {
                            let (a, b2) = (get(a)?, get(b2)?);
                            let max_abs = both(a.max_abs, b2.max_abs).and_then(|(x, y)| cap_finite(x + y, wide));
                            FloatFact { non_nan: max_abs.is_some(), max_abs, non_neg: op == FOp::Add && max_abs.is_some() && a.non_neg && b2.non_neg }
                        }
                        Inst::FBin(FOp::Mul, wide, _, a, b2) => {
                            let square = a == b2;
                            let (a, b2) = (get(a)?, get(b2)?);
                            let max_abs = both(a.max_abs, b2.max_abs).and_then(|(x, y)| cap_finite(x * y, wide));
                            FloatFact { non_nan: max_abs.is_some(), max_abs, non_neg: max_abs.is_some() && (square || (a.non_neg && b2.non_neg)) }
                        }
                        Inst::FBin(FOp::Div, wide, _, a, b2) => {
                            let a = get(a)?;
                            let least = if wide { f64::MIN_POSITIVE } else { f32::MIN_POSITIVE as f64 };
                            match fconst[b2.0 as usize] {
                                Some((d, w)) if w == wide && d.is_finite() && d.abs() >= least => {
                                    let max_abs = a.max_abs.and_then(|m| cap_finite(m / d.abs(), wide));
                                    FloatFact { non_nan: max_abs.is_some(), max_abs, non_neg: max_abs.is_some() && a.non_neg && d > 0.0 }
                                }
                                _ => FLOAT_UNKNOWN,
                            }
                        }
                        Inst::FBin(op @ (FOp::Min | FOp::Max), _, _, a, b2) => {
                            let (a, b2) = (get(a)?, get(b2)?);
                            FloatFact {
                                non_nan: a.non_nan || b2.non_nan,
                                max_abs: both(a.max_abs, b2.max_abs).map(|(x, y)| x.max(y)),
                                non_neg: if op == FOp::Max { a.non_neg || b2.non_neg } else { a.non_neg && b2.non_neg },
                            }
                        }
                        Inst::FBin(op @ (FOp::MinLt | FOp::MaxGt), _, _, a, b2) => {
                            let (a, b2) = (get(a)?, get(b2)?);
                            FloatFact {
                                non_nan: b2.non_nan,
                                max_abs: both(a.max_abs, b2.max_abs).map(|(x, y)| x.max(y)),
                                non_neg: b2.non_neg && (op == FOp::MaxGt || a.non_neg),
                            }
                        }
                        Inst::Sel(_, _, a, b2) | Inst::SelCmp(_, _, a, b2) => {
                            let (a, b2) = (get(a)?, get(b2)?);
                            FloatFact {
                                non_nan: a.non_nan && b2.non_nan,
                                max_abs: both(a.max_abs, b2.max_abs).map(|(x, y)| x.max(y)),
                                non_neg: a.non_neg && b2.non_neg,
                            }
                        }
                        _ => FLOAT_UNKNOWN,
                    }))();
                    let out = match out {
                        Some(o) => o,
                        None if strict => FLOAT_UNKNOWN,
                        None => continue,
                    };
                    for_defs(i, |d| {
                        let k = d.0 as usize;
                        let new = match facts[k] {
                            None => out,
                            Some(old) => {
                                let mut max_abs = both(old.max_abs, out.max_abs).map(|(x, y)| x.max(y));
                                if max_abs.is_some() && max_abs != old.max_abs {
                                    rises[k] = rises[k].saturating_add(1);
                                    if rises[k] > 2 {
                                        max_abs = None;
                                    }
                                }
                                FloatFact { non_nan: old.non_nan && out.non_nan, max_abs, non_neg: old.non_neg && out.non_neg }
                            }
                        };
                        if facts[k] != Some(new) {
                            facts[k] = Some(new);
                            changed = true;
                        }
                    });
                }
            }
            if !changed {
                break;
            }
        }
    }
    Some(facts.iter().map(|x| x.is_some_and(|x| x.non_nan)).collect())
}

/// x86-64: Rust `min`/`max` (`FOp::Min`/`Max`: a NaN operand yields the other) whose second
/// operand is never NaN become `a < b ? a : b` / `a > b ? a : b` (`MinLt`/`MaxGt`): `minss`
/// returns its second operand when either is NaN, which is then the right answer -- one
/// instruction instead of the general NaN fix-up. Never NaN: non-NaN constants, integer
/// conversions, and (to a fixpoint over every definition, loop-carried ones included) moves,
/// negations / absolute values of such values and min/max results with such an operand (`p.min(lo)`
/// of a bounding box's running `lo` from `f32::MAX`). A non-NaN constant first operand goes
/// second (`c.min(x)` as `x < c ? x : c`). Returns whether anything changed.
///
/// Equal operands (`0.0` and `-0.0`) give the second operand of the rewrite: the general form's
/// second (x64.rs), or the constant, as the back end's constant form and rustc's code give it.
/// Only those: `lo.min(p)` with only `lo` known, a value that is no constant, stays general --
/// `p < lo ? p : lo` would give `lo` where the general form gives `p` (a mesh's bounds got `-0.0`
/// or `0.0` depending on the tier, and rustc gives `p` for a running minimum). Never on AArch64,
/// whose general form (fminnm) orders `-0.0` below `0.0`, which a compare and select does not.
pub fn min_max_non_nan(options: &relax_session::Options, f: &mut Func) -> bool {
    if !options.target.starts_with("x86_64") {
        return false;
    }
    let nv = f.vregs.len();
    // candidates: vregs all of whose definitions are of a kind that can be non-NaN
    let mut non_nan = vec![false; nv];
    let mut seen = vec![false; nv];
    let mut any_minmax = false;
    for b in &f.blocks {
        for i in &b.insts {
            match i {
                Inst::FBin(FOp::Min | FOp::Max, ..) => {
                    any_minmax = true;
                }
                _ => {}
            }
        }
    }
    if !any_minmax {
        return false;
    }
    // constants: one definition, a non-NaN Fconst
    let mut konst = vec![false; nv];
    for p in &f.params {
        seen[p.0 as usize] = true; // params: unknown
    }
    for b in &f.blocks {
        for i in &b.insts {
            let (ok, k_) = match i {
                Inst::Fconst(_, bits, f64_) => {
                    let n = if *f64_ { !f64::from_bits(*bits).is_nan() } else { !f32::from_bits(*bits as u32).is_nan() };
                    (n, n)
                }
                Inst::Conv(Conv::IntToF(..), ..) => (true, false),
                Inst::Mov(..) | Inst::FUnary(FUn::Neg | FUn::Abs, ..) | Inst::FBin(FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..) => (true, false),
                _ => (false, false),
            };
            for_defs(i, |d| {
                let k = d.0 as usize;
                if !seen[k] {
                    seen[k] = true;
                    non_nan[k] = ok;
                    konst[k] = k_;
                } else {
                    konst[k] = false;
                    if !ok {
                        non_nan[k] = false;
                    }
                }
            });
        }
    }
    // operands decide, to a fixpoint (only falls)
    let mut changed = true;
    while changed {
        changed = false;
        for b in &f.blocks {
            for i in &b.insts {
                let (d, ok) = match *i {
                    Inst::Mov(d, s) => (d, non_nan[s.0 as usize]),
                    Inst::FUnary(FUn::Neg | FUn::Abs, _, d, s) => (d, non_nan[s.0 as usize]),
                    Inst::FBin(FOp::Min | FOp::Max, _, d, a, b2) => (d, non_nan[a.0 as usize] || non_nan[b2.0 as usize]),
                    Inst::FBin(FOp::MinLt | FOp::MaxGt, _, d, _, b2) => (d, non_nan[b2.0 as usize]),
                    _ => continue,
                };
                if non_nan[d.0 as usize] && !ok {
                    non_nan[d.0 as usize] = false;
                    changed = true;
                }
            }
        }
    }
    // Arithmetic on values of bounded magnitude cannot make a NaN either (RELAX_OPT=-finiteminmax:
    // only the kinds above).
    if !opt_off(options, "-finiteminmax") {
        if let Some(finite) = finite_non_nan(f) {
            for (known, more) in non_nan.iter_mut().zip(finite) {
                *known |= more;
            }
        }
    }
    let mut any = false;
    for b in &mut f.blocks {
        for i in &mut b.insts {
            if let Inst::FBin(op @ (FOp::Min | FOp::Max), w, d, a, b2) = *i {
                let lt = if op == FOp::Min { FOp::MinLt } else { FOp::MaxGt };
                if konst[a.0 as usize] && !konst[b2.0 as usize] {
                    *i = Inst::FBin(lt, w, d, b2, a);
                    any = true;
                } else if non_nan[b2.0 as usize] {
                    *i = Inst::FBin(lt, w, d, a, b2);
                    any = true;
                }
            }
        }
    }
    any
}


#[cfg(test)]
mod min_max_non_nan_tests {
    use super::*;

    /// `min_max_non_nan` on a loop `b1` (b0 jumps in, b1 loops on `c` or returns through b2):
    /// b0 sets a running minimum `acc = f64::INFINITY` and a constant `k = 0.0`; b1 loads `x` and
    /// computes `acc = acc.min(x)`, `x.min(k)` and `k.min(x)`. Returns b1's three min/max and
    /// the vregs acc, k, x, y, z.
    fn rewrite(target: &str) -> (Vec<Inst>, [VReg; 5]) {
        let mut f = Func::new("mm".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, c]);
        let (acc, k, x, y, z) = (f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64));
        for _ in 0..3 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Fconst(acc, f64::INFINITY.to_bits(), true), Inst::Fconst(k, 0f64.to_bits(), true)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![
            Inst::Load(Mem::F64, x, p, 0),
            Inst::FBin(FOp::Min, true, acc, acc, x),
            Inst::FBin(FOp::Min, true, y, x, k),
            Inst::FBin(FOp::Min, true, z, k, x),
        ];
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        let mut options = relax_session::Options::default();
        options.target = target.into();
        min_max_non_nan(&options, &mut f);
        (f.blocks[1].insts[1..].to_vec(), [acc, k, x, y, z])
    }

    #[test]
    fn a_running_minimum_stays_general_and_a_constant_goes_second() {
        let (r, [acc, k, x, y, z]) = rewrite("x86_64-unknown-linux-gnu");
        // `acc` is never NaN (its definitions: INFINITY and min results), but rustc's code gives
        // `x` for equal zeros there, as the general form does; `x < acc ? x : acc` would give `acc`
        assert_eq!(r[0], Inst::FBin(FOp::Min, true, acc, acc, x));
        // a constant gives itself for equal zeros on either side, as the back end's constant
        // form and rustc's code do: it goes second
        assert_eq!(r[1], Inst::FBin(FOp::MinLt, true, y, x, k));
        assert_eq!(r[2], Inst::FBin(FOp::MinLt, true, z, x, k));
        // AArch64's general form (fminnm) orders -0.0 below 0.0: nothing is rewritten
        let (r, _) = rewrite("aarch64-apple-darwin");
        assert_eq!(r[1], Inst::FBin(FOp::Min, true, y, x, k));
        assert_eq!(r[2], Inst::FBin(FOp::Min, true, z, k, x));
    }
}

/// Slots whose addresses are used only as (a) bases of loads / stores / vector accesses at
/// constant offsets, copy operands and constant derivations -- what `slot_scan` follows -- and
/// (b) `slot + i` with a runtime `i` (one IBin add of a slot address and a non-address, then
/// constant adds) used only as the base of loads and as copy sources: Some(the instructions
/// making such runtime-offset reads), else None (the slot escapes, or none such reads).
fn dyn_read_slots(f: &Func, vs: &[(u32, i64)]) -> Vec<Option<Vec<(u32, u32)>>> {
    const NONE: u32 = u32::MAX;
    let ns = f.slots.len();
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
    let sl = |v: VReg| vs[v.0 as usize].0;
    // runtime-offset addresses: vreg -> slot
    let mut dynv = vec![NONE; nv];
    for _ in 0..3 {
        for b in &f.blocks {
            for i in &b.insts {
                match *i {
                    Inst::IBin(IOp::Add, it, d, x, y) if it.bits == 64 && ndef[d.0 as usize] == 1 => {
                        let (sx, sy) = (sl(x), sl(y));
                        let (dx, dy) = (dynv[x.0 as usize], dynv[y.0 as usize]);
                        let other_plain = |o: VReg| sl(o) == NONE && dynv[o.0 as usize] == NONE;
                        if sx != NONE && other_plain(y) {
                            dynv[d.0 as usize] = sx;
                        } else if sy != NONE && other_plain(x) {
                            dynv[d.0 as usize] = sy;
                        } else if dx != NONE && other_plain(y) {
                            dynv[d.0 as usize] = dx;
                        } else if dy != NONE && other_plain(x) {
                            dynv[d.0 as usize] = dy;
                        }
                    }
                    Inst::IBinI(IOp::Add, it, d, x, _) if it.bits == 64 && ndef[d.0 as usize] == 1 && dynv[x.0 as usize] != NONE => {
                        dynv[d.0 as usize] = dynv[x.0 as usize];
                    }
                    Inst::Mov(d, x) if ndef[d.0 as usize] == 1 && dynv[x.0 as usize] != NONE => {
                        dynv[d.0 as usize] = dynv[x.0 as usize];
                    }
                    _ => {}
                }
            }
        }
    }
    let mut bad = vec![false; ns];
    let mut reads: Vec<Vec<(u32, u32)>> = vec![Vec::new(); ns];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match *i {
                Inst::Load(_, _, base, _) if dynv[base.0 as usize] != NONE => {
                    reads[dynv[base.0 as usize] as usize].push((bi as u32, ii as u32));
                    continue;
                }
                Inst::Copy(d, s2, _) if dynv[s2.0 as usize] != NONE && dynv[d.0 as usize] == NONE => {
                    reads[dynv[s2.0 as usize] as usize].push((bi as u32, ii as u32));
                    if sl(d) != NONE || true {
                        // the destination is checked below like any operand
                    }
                }
                _ => {}
            }
            // every other use of a runtime-offset address escapes its slot; uses of constant
            // addresses are judged by slot_scan (its `esc`); the derivations above are fine
            let deriv = matches!(*i, Inst::IBin(IOp::Add, _, d, ..) | Inst::IBinI(IOp::Add, _, d, ..) | Inst::Mov(d, _) if dynv[d.0 as usize] != NONE);
            let copy_src = matches!(*i, Inst::Copy(d, s2, _) if dynv[s2.0 as usize] != NONE && dynv[d.0 as usize] == NONE);
            if deriv {
                continue;
            }
            for_uses(i, |v| {
                let dv = dynv[v.0 as usize];
                if dv != NONE && !(copy_src && matches!(*i, Inst::Copy(_, s2, _) if s2 == v)) {
                    bad[dv as usize] = true;
                }
            });
        }
        term_uses(&b.term, &mut tu);
        for v in &tu {
            if dynv[v.0 as usize] != NONE {
                bad[dynv[v.0 as usize] as usize] = true;
            }
        }
    }
    // the slot's constant-address uses must be what slot_scan follows, plus the IBin adds
    let mut const_ok = vec![true; ns];
    for b in &f.blocks {
        for i in &b.insts {
            match *i {
                Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) => {
                    let _ = base;
                }
                Inst::Store(_, base, _, v) | Inst::VStore(base, _, v) => {
                    let _ = base;
                    if sl(v) != NONE {
                        const_ok[sl(v) as usize] = false;
                    }
                    if dynv[v.0 as usize] != NONE {
                        bad[dynv[v.0 as usize] as usize] = true;
                    }
                }
                Inst::Copy(..) | Inst::SlotAddr(..) => {}
                Inst::Mov(d, x) | Inst::IBinI(IOp::Add, _, d, x, _) if sl(x) != NONE && sl(d) == sl(x) => {}
                Inst::IBin(IOp::Add, _, d, x, y) if dynv[d.0 as usize] != NONE && (sl(x) != NONE || sl(y) != NONE) => {}
                _ => for_uses(i, |v| {
                    if sl(v) != NONE {
                        const_ok[sl(v) as usize] = false;
                    }
                }),
            }
        }
        term_uses(&b.term, &mut tu);
        for v in &tu {
            if sl(*v) != NONE {
                const_ok[sl(*v) as usize] = false;
            }
        }
    }
    (0..ns).map(|s2| (!bad[s2] && const_ok[s2] && !reads[s2].is_empty()).then(|| std::mem::take(&mut reads[s2]))).collect()
}

/// Write-through promotion of a slot that is also read at runtime offsets (an array iterator:
/// `IntoIter { data, start, end }` reads `data[start]`): its constant-offset cells live in
/// vregs -- loads of them read the vreg, stores also set the vreg, a copy into the slot reloads
/// the cells it covers -- while memory stays exact for the runtime-offset reads (every store is
/// kept). The loop counter `start` then is a register, so the loop can be fully unrolled, after
/// which the reads have constant offsets and ordinary SROA removes the slot. Slots qualify per
/// `dyn_read_slots`; their constant accesses must be loads / stores of one kind and size per
/// offset, not overlapping, and copies into them must not cut a cell. Returns whether anything
/// changed.
pub fn promote_dyn_read_slots(f: &mut Func) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    let ns = f.slots.len();
    if ns == 0 || !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::Add, ..)))) {
        return false;
    }
    let SlotScan { vs, dynamic, .. } = slot_scan(f);
    if !dynamic { return false; }
    let dynr = dyn_read_slots(f, &vs);
    if dynr.iter().all(|x| x.is_none()) {
        return false;
    }
    const NONE: u32 = u32::MAX;
    let sl = |v: VReg| vs[v.0 as usize].0;
    let at = |v: VReg| vs[v.0 as usize].1;
    // cells per slot: (offset, kind)
    let mut cells: Vec<Vec<(i64, Mem)>> = vec![Vec::new(); ns];
    let mut ok: Vec<bool> = dynr.iter().map(|x| x.is_some()).collect();
    let mut copies_in: Vec<Vec<(i64, i64)>> = vec![Vec::new(); ns];
    for b in &f.blocks {
        for i in &b.insts {
            match *i {
                Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) if sl(base) != NONE => {
                    cells[sl(base) as usize].push((at(base) + off as i64, m));
                }
                Inst::VLoad(_, base, _) | Inst::VStore(base, ..) if sl(base) != NONE => ok[sl(base) as usize] = false,
                Inst::Copy(d, _, n) if sl(d) != NONE => copies_in[sl(d) as usize].push((at(d), at(d) + n as i64)),
                _ => {}
            }
        }
    }
    for s2 in 0..ns {
        if !ok[s2] {
            continue;
        }
        let c = &mut cells[s2];
        c.sort_unstable_by_key(|x| (x.0, mem_size(x.1)));
        c.dedup_by(|b2, a| a.0 == b2.0 && a.1 == b2.1);
        for w in c.windows(2) {
            // one kind per offset, no overlaps
            if w[0].0 + mem_size(w[0].1) as i64 > w[1].0 {
                ok[s2] = false;
            }
        }
        if c.is_empty() || c.iter().any(|x| x.0 < 0 || x.0 + mem_size(x.1) as i64 > f.slots[s2].size as i64) {
            ok[s2] = false;
        }
        for &(lo, hi) in &copies_in[s2] {
            for x in c.iter() {
                let end = x.0 + mem_size(x.1) as i64;
                if (x.0 < lo && end > lo) || (x.0 < hi && end > hi) {
                    ok[s2] = false;
                }
            }
        }
    }
    if !ok.iter().any(|x| *x) {
        return false;
    }
    // one vreg per cell
    let mut cell_vreg: Vec<Vec<VReg>> = vec![Vec::new(); ns];
    for s2 in 0..ns {
        if ok[s2] {
            for &(_, m) in &cells[s2] {
                let cls = match m {
                    Mem::F32 => Cls::F32,
                    Mem::F64 => Cls::F64,
                    Mem::Int(..) => Cls::I,
                };
                let v = f.vreg(cls);
                cell_vreg[s2].push(v);
            }
        }
    }
    let find = |s2: usize, off: i64| -> Option<usize> { cells[s2].iter().position(|x| x.0 == off) };
    // the cells start as zeros at entry (read before any write only in undefined programs)
    let mut init = Vec::new();
    for s2 in 0..ns {
        if ok[s2] {
            for (k, &(_, m)) in cells[s2].iter().enumerate() {
                let v = cell_vreg[s2][k];
                init.push(match m {
                    Mem::F32 => Inst::Fconst(v, 0, false),
                    Mem::F64 => Inst::Fconst(v, 0, true),
                    Mem::Int(..) => Inst::Iconst(v, 0),
                });
            }
        }
    }
    let p0 = f.blocks[0].pos.first().copied().unwrap_or(f.blocks[0].term_pos);
    let ninit = init.len();
    f.blocks[0].insts.splice(0..0, init);
    f.blocks[0].pos.splice(0..0, std::iter::repeat(p0).take(ninit));
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].insts.iter().any(|i| matches!(*i, Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::Copy(base, _, _) if sl(base) != NONE && ok[sl(base) as usize])) {
            continue;
        }
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let oldp = std::mem::take(&mut f.blocks[bi].pos);
        let mut ins = Vec::with_capacity(old.len() + 4);
        let mut pos = Vec::with_capacity(old.len() + 4);
        for (i, p) in old.into_iter().zip(oldp) {
            match i {
                Inst::Load(_, d, base, off) if sl(base) != NONE && ok[sl(base) as usize] => {
                    let s2 = sl(base) as usize;
                    let k = find(s2, at(base) + off as i64).unwrap();
                    ins.push(Inst::Mov(d, cell_vreg[s2][k]));
                    pos.push(p);
                }
                Inst::Store(m, base, off, v) if sl(base) != NONE && ok[sl(base) as usize] => {
                    let s2 = sl(base) as usize;
                    let k = find(s2, at(base) + off as i64).unwrap();
                    ins.push(Inst::Store(m, base, off, v));
                    pos.push(p);
                    // the cell holds what a load of it gives: a narrow integer re-extended
                    ins.push(match m {
                        Mem::Int(n, signed) if n < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: n * 8, signed }), cell_vreg[s2][k], v),
                        _ => Inst::Mov(cell_vreg[s2][k], v),
                    });
                    pos.push(p);
                }
                Inst::Copy(d, s3, n) if sl(d) != NONE && ok[sl(d) as usize] => {
                    let s2 = sl(d) as usize;
                    let (lo, hi) = (at(d), at(d) + n as i64);
                    let copy_at = ins.len();
                    ins.push(Inst::Copy(d, s3, n));
                    pos.push(p);
                    for (k, &(off, m)) in cells[s2].iter().enumerate() {
                        if off >= lo && off + mem_size(m) as i64 <= hi {
                            // the copied bytes' value when this block stored them into the source
                            // slot itself (an iterator built in a temporary, then moved): that
                            // value, so the cell is a known constant where it was one
                            let stored = (sl(s3) != NONE).then(|| {
                                let want = at(s3) + (off - lo);
                                let mut found = None;
                                for j in (0..copy_at).rev() {
                                    match ins[j] {
                                        Inst::Store(m2, b2, o2, v) if sl(b2) == sl(s3) && at(b2) + o2 as i64 == want && m2 == m => {
                                            found = Some(v);
                                            break;
                                        }
                                        // another field of the source: no overlap, keep looking
                                        Inst::Store(m2, b2, o2, _) if sl(b2) == sl(s3) && {
                                            let o = at(b2) + o2 as i64;
                                            o + mem_size(m2) as i64 <= want || want + mem_size(m) as i64 <= o
                                        } => {}
                                        // a store into another known slot cannot touch the source
                                        Inst::Store(_, b2, ..) if sl(b2) != NONE && sl(b2) != sl(s3) => {}
                                        Inst::Store(..) | Inst::Copy(..) | Inst::Call(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VMaskStore(..) => break,
                                        _ => {}
                                    }
                                }
                                found
                            }).flatten();
                            match stored {
                                Some(v) => ins.push(match m {
                                    Mem::Int(sz, signed) if sz < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: sz * 8, signed }), cell_vreg[s2][k], v),
                                    _ => Inst::Mov(cell_vreg[s2][k], v),
                                }),
                                None => ins.push(Inst::Load(m, cell_vreg[s2][k], d, (off - lo) as i32)),
                            }
                            pos.push(p);
                        }
                    }
                }
                other => {
                    ins.push(other);
                    pos.push(p);
                }
            }
        }
        f.blocks[bi].insts = ins;
        f.blocks[bi].pos = pos;
    }
    true
}

/// The mask idiom of bit readers, `x & ((1 << n) - 1)` (and `x & !(-1 << n)`) on 64-bit values,
/// becomes `x bzhi n` (IOp::Bzhi) when the shift and the mask are read only there: x64 BMI2 `and`
/// of the count + `bzhi` (was `mov 1; shlx; sub; and`, a three-deep chain), arm64 `movn; lslv;
/// bic`. The shift and subtraction are left for DCE. The count must hold the same value at the
/// mask as at the shift: one definition, or none between them in their block. Only where the
/// target has the short form (x64 without BMI2 would expand it again). Returns whether anything
/// changed.
pub fn form_bzhi(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-bzhi") || !(cfg!(target_arch = "aarch64") || options.cpu.bmi2) {
        return false;
    }
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::IBin(IOp::Shl, IntTy { bits: 64, .. }, ..)))) { return false; }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    let mut def_at = vec![(u32::MAX, 0u32); nv];
    // the constant every definition of a vreg assigns (a constant materialised on several paths)
    let mut kval: Vec<Option<Option<i64>>> = vec![None; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 1;
        kval[p.0 as usize] = Some(None);
    }
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let c = if let Inst::Iconst(_, c) = *i { Some(c) } else { None };
            i.for_uses_defs(|u| nuse[u.0 as usize] += 1, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k as u32);
                let e = &mut kval[d.0 as usize];
                *e = Some(match (*e, c) {
                    (None, c) => c,
                    (Some(Some(x)), Some(y)) if x == y => Some(x),
                    _ => None,
                });
            });
        }
        term_uses(&b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    let single = |v: VReg| ndef[v.0 as usize] == 1 && def_at[v.0 as usize].0 != u32::MAX;
    let def = |f: &Func, v: VReg| -> Inst { let (b, k) = def_at[v.0 as usize]; f.blocks[b as usize].insts[k as usize].clone() };
    let konst = |_: &Func, v: VReg, want: i64| kval[v.0 as usize] == Some(Some(want));
    // (shift's block, index, count) of `m` when it is the low-n-bits mask of a count n
    let mask = |f: &Func, m: VReg| -> Option<(u32, u32, VReg)> {
        if !single(m) || nuse[m.0 as usize] != 1 {
            return None;
        }
        let (s, ones) = match def(f, m) {
            Inst::IBinI(IOp::Sub, it, _, s, 1) if it.bits == 64 => (s, 1),
            Inst::IBinI(IOp::Add, it, _, s, -1) if it.bits == 64 => (s, 1),
            Inst::IBinI(IOp::Xor, it, _, s, -1) if it.bits == 64 => (s, -1),
            _ => return None,
        };
        if !single(s) || nuse[s.0 as usize] != 1 {
            return None;
        }
        match def(f, s) {
            Inst::IBin(IOp::Shl, it, _, one, n) if it.bits == 64 && konst(f, one, ones) => {
                let (b, k) = def_at[s.0 as usize];
                Some((b, k, n))
            }
            _ => None,
        }
    };
    let mut edits = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let Inst::IBin(IOp::And, it, d, p, q) = *i else { continue };
            if it.bits != 64 {
                continue;
            }
            for (x, m) in [(p, q), (q, p)] {
                let Some((sb, sk, n)) = mask(f, m) else { continue };
                // n unchanged from the shift to here
                let same = if single(n) || f.params.contains(&n) && ndef[n.0 as usize] == 1 {
                    true
                } else if sb as usize == bi && (sk as usize) < k {
                    !b.insts[sk as usize + 1..k].iter().any(|j| {
                        let mut w = false;
                        for_defs(j, |v| w |= v == n);
                        w
                    })
                } else {
                    false
                };
                if same && x != m {
                    edits.push((bi, k, Inst::IBin(IOp::Bzhi, U64, d, x, n)));
                    break;
                }
            }
        }
    }
    let changed = !edits.is_empty();
    for (bi, k, i) in edits {
        f.blocks[bi].insts[k] = i;
    }
    changed
}

// Preserve definition order for the shared recursion budget. One flat
// chain per register avoids allocating a Vec for every temporary.
struct SmallSetDefs<'a> {
    head: Vec<usize>,
    sites: Vec<(&'a Inst, usize)>,
}

/// The few values an integer vreg can hold where it is read, when its definitions make them a
/// small set: constants, compare outcomes (0 / 1, or what the operands' sets give), selects of such
/// values, and unary maps of them (integer conversions, operations with a constant). A vreg with
/// several definitions (RIR is not SSA: a constant per path, `Iconst(v, 0)` in two blocks) holds
/// one of their values. At most four values, eight definitions deep. `defs.head[v]` is empty for a
/// parameter (unknown).
fn small_set(defs: &SmallSetDefs<'_>, v: VReg, depth: u32, out: &mut Vec<i64>, budget: &mut u32) -> bool {
    let mut at = defs.head[v.0 as usize];
    if depth == 0 || at == usize::MAX || *budget == 0 { return false; }
    *budget -= 1;
    while at != usize::MAX {
        let (i, next) = defs.sites[at];
        if !small_set_def(defs, i, depth, out, budget) { return false; }
        at = next;
    }
    true
}

fn small_set_def(defs: &SmallSetDefs<'_>, i: &Inst, depth: u32, out: &mut Vec<i64>, budget: &mut u32) -> bool {
    let push = |out: &mut Vec<i64>, x: i64| -> bool {
        if !out.contains(&x) {
            if out.len() == 4 {
                return false;
            }
            out.push(x);
        }
        true
    };
    match *i {
        Inst::Iconst(_, c) => push(out, c),
        // a compare of small sets: its outcomes; else either
        Inst::ICmpI(cc, sg, _, x, c) => {
            let mut xs = Vec::new();
            if small_set(defs, x, depth - 1, &mut xs, budget) {
                xs.into_iter().all(|a| push(out, cmp_i(cc, sg, a, c) as i64))
            } else {
                push(out, 0) && push(out, 1)
            }
        }
        Inst::ICmp(cc, sg, _, x, y) => {
            let (mut xs, mut ys) = (Vec::new(), Vec::new());
            if small_set(defs, x, depth - 1, &mut xs, budget) && small_set(defs, y, depth - 1, &mut ys, budget) {
                xs.iter().all(|&a| ys.iter().all(|&b| push(out, cmp_i(cc, sg, a, b) as i64)))
            } else {
                push(out, 0) && push(out, 1)
            }
        }
        Inst::FCmp(..) => push(out, 0) && push(out, 1),
        Inst::Mov(_, a) => small_set(defs, a, depth - 1, out, budget),
        Inst::Sel(_, _, a, b) => small_set(defs, a, depth - 1, out, budget) && small_set(defs, b, depth - 1, out, budget),
        Inst::Conv(Conv::IntToInt(it), _, a) => {
            let mut xs = Vec::new();
            small_set(defs, a, depth - 1, &mut xs, budget) && xs.into_iter().all(|x| push(out, extend_const(x, it)))
        }
        Inst::IBinI(op, it, _, a, c) if !matches!(op, IOp::Div | IOp::Rem) => {
            let mut xs = Vec::new();
            small_set(defs, a, depth - 1, &mut xs, budget) && xs.into_iter().all(|x| fold_ibin(op, it, x, c).map_or(false, |y| push(out, y)))
        }
        _ => false,
    }
}

/// Compares and selects decided by the small value sets of their operands (LLVM's fold of a
/// compare of a select of constants, InstCombine `foldCmpLoadFromIndexedGlobal`'s set form):
/// tuple `lt` compares fields through `Ordering` as an i8 (`lt ? -1 : (eq ^ 1)`) and tests the
/// sign-extended byte against `ControlFlow`'s niche (254), which no value of the set is: the
/// branch is always taken. A compare all of whose operand values give one outcome becomes that
/// constant; a select on a condition with one possible value becomes a copy. Returns whether
/// anything changed (simplify then folds the branches).
pub fn fold_small_sets(f: &mut Func) -> bool {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::ICmpI(..) | Inst::ICmp(..) | Inst::Sel(..)))) { return false; }
    let nv = f.vregs.len();
    let mut defs = SmallSetDefs { head: vec![usize::MAX; nv], sites: Vec::with_capacity(nv) };
    for b in f.blocks.iter().rev() {
        for i in b.insts.iter().rev() {
            for_defs(i, |d| {
                let next = std::mem::replace(&mut defs.head[d.0 as usize], defs.sites.len());
                defs.sites.push((i, next));
            });
        }
    }
    // A parameter (also when redefined) has values no definition shows.
    for p in &f.params { defs.head[p.0 as usize] = usize::MAX; }
    let mut edits: Vec<(usize, usize, Inst)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let (d, cc, sg, x, y) = match *i {
                Inst::ICmpI(cc, sg, d, x, c) => (d, cc, sg, x, Err(c)),
                Inst::ICmp(cc, sg, d, x, y) => (d, cc, sg, x, Ok(y)),
                Inst::Sel(d, c, a, b2) => {
                    let mut cs = Vec::new();
                    if small_set(&defs, c, 8, &mut cs, &mut 64) && !cs.is_empty() {
                        let t = cs.iter().all(|&x| x != 0);
                        if t || cs.iter().all(|&x| x == 0) {
                            edits.push((bi, k, Inst::Mov(d, if t { a } else { b2 })));
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            let mut xs = Vec::new();
            if !small_set(&defs, x, 8, &mut xs, &mut 64) || xs.is_empty() {
                continue;
            }
            let ys = match y {
                Err(c) => vec![c],
                Ok(y) => {
                    let mut ys = Vec::new();
                    if !small_set(&defs, y, 8, &mut ys, &mut 64) || ys.is_empty() {
                        continue;
                    }
                    ys
                }
            };
            let r0 = cmp_i(cc, sg, xs[0], ys[0]);
            if xs.iter().all(|&a| ys.iter().all(|&b| cmp_i(cc, sg, a, b) == r0)) {
                // a single-value pair is a constant compare simplify folds itself
                if xs.len() > 1 || ys.len() > 1 {
                    edits.push((bi, k, Inst::Iconst(d, r0 as i64)));
                }
            }
        }
    }
    let changed = !edits.is_empty();
    for (bi, k, i) in edits {
        f.blocks[bi].insts[k] = i;
    }
    changed
}

/// Bit-tracking dead code for masks and casts (LLVM's BDCE): per integer vreg, the bits any of
/// its uses reads (a fixed point over every use, so multi-definition variables -- a bit
/// reader's `bitsleft`, read only as `bitsleft as u8` and `(bitsleft >> 3) & 7` -- are covered);
/// an `x & k` whose result is read only within k, or an integer cast whose result is read only
/// within the source's low bits, becomes a copy of x (then coalesced: `bitsleft -= entry & 0xff`
/// was movzx + sub). Narrow operations re-extend their results (both backends), so a narrow
/// result's demanded bits above its width demand its top bit (signed) or nothing (unsigned).
/// RELAX_OPT=-bdce: off (bisection).
pub fn drop_undemanded_masks(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-bdce") {
        return false;
    }
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::IBinI(IOp::And, ..) | Inst::Conv(Conv::IntToInt(_), ..)))) { return false; }
    let nv = f.vregs.len();
    const ALL: u64 = !0;
    let mask = |w: u8| if w >= 64 { ALL } else { (1u64 << w) - 1 };
    // the bits of an operation's w-bit result that its demanded 64-bit register bits read
    let narrow = |d: u64, it: IntTy| -> u64 {
        if it.bits >= 64 {
            d
        } else {
            let m = mask(it.bits);
            (d & m) | if it.signed && d & !m != 0 { 1u64 << (it.bits - 1) } else { 0 }
        }
    };
    // the low bits an add / sub / mul result's bits depend on
    let upto = |d: u64| if d == 0 { 0 } else { mask(64 - d.leading_zeros() as u8) };
    let mut dem = vec![0u64; nv];
    // Visit users before definitions. Only growth after a definition
    // has already been processed can require another backward sweep.
    let mut visited = vec![false; nv];
    let mut changed = true;
    let mut tu = Vec::new();
    let isint = |f: &Func, v: VReg| f.vregs[v.0 as usize] == Cls::I;
    while changed {
        changed = false;
        visited.fill(false);
        let mut need = |v: VReg, m: u64, dem: &mut Vec<u64>, visited: &[bool]| {
            let e = &mut dem[v.0 as usize];
            if *e | m != *e {
                *e |= m;
                changed |= visited[v.0 as usize];
            }
        };
        for b in f.blocks.iter().rev() {
            term_uses(&b.term, &mut tu);
            for &u in &tu { need(u, ALL, &mut dem, &visited); }
            for i in b.insts.iter().rev() {
                match *i {
                    Inst::Mov(d, _) | Inst::IBin(_, _, d, ..) | Inst::IBinI(_, _, d, ..)
                    | Inst::INeg(_, d, _) | Inst::INot(_, d, _) | Inst::Conv(Conv::IntToInt(_), d, _) =>
                        visited[d.0 as usize] = true,
                    _ => {}
                }
                match *i {
                    Inst::Mov(d, x) => need(x, dem[d.0 as usize], &mut dem, &visited),
                    Inst::IBin(op, it, d, x, y) => {
                        let r = narrow(dem[d.0 as usize], it);
                        match op {
                            IOp::Add | IOp::Sub | IOp::Mul => {
                                need(x, upto(r), &mut dem, &visited);
                                need(y, upto(r), &mut dem, &visited);
                            }
                            // bitwise results are not re-extended: the operands' upper bits pass through
                            IOp::And | IOp::Or | IOp::Xor => {
                                need(x, dem[d.0 as usize], &mut dem, &visited);
                                need(y, dem[d.0 as usize], &mut dem, &visited);
                            }
                            IOp::Shl | IOp::Shr if it.bits == 64 && x != y => {
                                need(x, ALL, &mut dem, &visited);
                                need(y, 63, &mut dem, &visited);
                            }
                            _ => {
                                need(x, ALL, &mut dem, &visited);
                                need(y, ALL, &mut dem, &visited);
                            }
                        }
                    }
                    Inst::IBinI(op, it, d, x, k) => {
                        let full = dem[d.0 as usize];
                        let r = narrow(full, it);
                        // a narrow bitwise immediate may be emitted as the 64-bit form with the
                        // immediate sign-extended: the operand's upper bits pass through
                        let kk = if it.bits >= 64 { k as u64 } else { k as u64 | !mask(it.bits) };
                        let m = match op {
                            IOp::Add | IOp::Sub | IOp::Mul => upto(r),
                            IOp::And => full & kk,
                            IOp::Or => full & !(k as u64 & mask(it.bits)),
                            IOp::Xor => full,
                            // shifted left (and re-extended when narrow)
                            IOp::Shl if (0..it.bits as i64).contains(&k) => r >> k,
                            // a 64-bit logical shift of the register (narrow values too): bit i
                            // of the result is bit i + k of the operand
                            IOp::Shr if !it.signed && (0..it.bits as i64).contains(&k) => full << k,
                            _ => ALL,
                        };
                        need(x, m, &mut dem, &visited);
                    }
                    Inst::INeg(it, d, x) | Inst::INot(it, d, x) => {
                        let r = narrow(dem[d.0 as usize], it);
                        need(x, if matches!(i, Inst::INeg(..)) { upto(r) } else { r }, &mut dem, &visited);
                    }
                    Inst::Conv(Conv::IntToInt(it), d, x) => need(x, narrow(dem[d.0 as usize], it), &mut dem, &visited),
                    Inst::Store(Mem::Int(n, _), base, _, v) if base != v => {
                        need(base, ALL, &mut dem, &visited);
                        need(v, mask(8 * n), &mut dem, &visited);
                    }
                    Inst::StoreX(Mem::Int(n, _), base, idx, _, _, v) if base != v && idx != v => {
                        need(base, ALL, &mut dem, &visited);
                        need(idx, ALL, &mut dem, &visited);
                        need(v, mask(8 * n), &mut dem, &visited);
                    }
                    _ => for_uses(i, |u| if isint(f, u) { need(u, ALL, &mut dem, &visited) }),
                }
            }
        }
    }
    let mut any = false;
    for b in &mut f.blocks {
        for i in &mut b.insts {
            let n = match *i {
                Inst::IBinI(IOp::And, it, d, x, k) if dem[d.0 as usize] & !(k as u64 & mask(it.bits)) == 0 => Inst::Mov(d, x),
                Inst::Conv(Conv::IntToInt(it), d, x) if f.vregs[x.0 as usize] == Cls::I && dem[d.0 as usize] & !mask(it.bits) == 0 => Inst::Mov(d, x),
                _ => continue,
            };
            *i = n;
            any = true;
        }
    }
    any
}

/// Distribute small address shifts over adds in 64-bit wrapping arithmetic. Track the
/// version of each root: RIR variables (including induction variables) can be reassigned.
pub fn fold_scaled_offsets(f: &mut Func) -> bool {
    let mut changed = false;
    let mut missing = Vec::new();
    for (bi, b) in f.blocks.iter_mut().enumerate() {
        if !b.insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, _, 1..=3)))
            || !b.insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..))) {
            continue;
        }
        let mut versions = FxHashMap::<VReg, usize>::default();
        // v = ((root at version t) << shift) + disp.
        let mut exprs = FxHashMap::<VReg, (VReg, usize, u8, i64)>::default();
        let mut shifts = FxHashMap::default();
        for (k, inst) in b.insts.iter_mut().enumerate() {
            let version = |v| versions.get(&v).copied().unwrap_or(0);
            let expr = |v| exprs.get(&v).copied().filter(|&(r, t, _, _)| version(r) == t)
                .unwrap_or((v, version(v), 0, 0));
            let result = match *inst {
                Inst::Mov(d, x) => Some((d, expr(x))),
                Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, x, c) => {
                    let (r, t, sh, off) = expr(x);
                    Some((d, (r, t, sh, off.wrapping_add(c))))
                }
                Inst::IBinI(IOp::Shl, it, d, x, s @ 1..=3) if it.bits == 64 => {
                    let (r, t, sh, off) = expr(x);
                    let sh = sh + s as u8;
                    let off = off.wrapping_shl(s as u32);
                    if sh < 64 && i32::try_from(off).is_ok() {
                        if off == 0 {
                            if sh != s as u8 {
                                *inst = Inst::IBinI(IOp::Shl, it, d, r, sh as i64);
                                changed = true;
                            }
                            shifts.insert((r, t, sh), (d, k + 1));
                        } else if let Some(&(scaled, _)) = shifts.get(&(r, t, sh)).filter(|(v, stamp)| version(*v) == *stamp) {
                            *inst = Inst::IBinI(IOp::Add, it, d, scaled, off);
                            changed = true;
                        } else {
                            missing.push((bi, k, r, sh, off));
                        }
                        Some((d, (r, t, sh, off)))
                    } else { None }
                }
                _ => None,
            };
            match inst {
                Inst::LoadX(_, _, _, idx, shift, disp) | Inst::StoreX(_, _, idx, shift, disp, _)
                | Inst::VLoadX(_, _, idx, shift, disp) | Inst::VStoreX(_, idx, shift, disp, _) => {
                    let (r, t, sh, off) = expr(*idx);
                    let total = sh + *shift;
                    let delta = off.wrapping_shl(*shift as u32).wrapping_add(*disp as i64);
                    let index = if total <= 3 {
                        Some((r, total))
                    } else {
                        shifts.get(&(r, t, sh)).filter(|(v, stamp)| version(*v) == *stamp)
                            .map(|&(v, _)| (v, *shift))
                    };
                    if let (Some((v, scale)), Ok(delta)) = (index, i32::try_from(delta)) {
                        if (*idx, *shift, *disp) != (v, scale, delta) {
                            (*idx, *shift, *disp) = (v, scale, delta);
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
            for_defs(inst, |d| {
                versions.insert(d, k + 1);
                exprs.remove(&d);
            });
            if let Some((d, e)) = result { exprs.insert(d, e); }
        }
    }
    // A shift hoisted to a dominating block is also available if neither its
    // input nor its result can be reassigned. Build dominance only on an actual hit.
    if !missing.is_empty() && f.blocks.len() > 1 {
        let mut wanted: FxHashMap<_, Option<(usize, VReg)>> = missing.iter()
            .map(|&(_, _, r, sh, _)| ((r, sh), None)).collect();
        let mut defs = vec![0u32; f.vregs.len()];
        for p in &f.params { defs[p.0 as usize] += 1; }
        for (bi, b) in f.blocks.iter().enumerate() {
            for i in &b.insts {
                for_defs(i, |d| defs[d.0 as usize] += 1);
                if let Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, d, r, sh @ 1..=63) = *i {
                    if let Some(site) = wanted.get_mut(&(r, sh as u8)) { site.get_or_insert((bi, d)); }
                }
            }
        }
        let mut dom = None;
        for (bi, k, r, sh, off) in missing {
            let Some((sb, scaled)) = wanted[&(r, sh)] else { continue };
            if bi == sb || defs[r.0 as usize] != 1 || defs[scaled.0 as usize] != 1 { continue; }
            let (pre, post, _) = dom.get_or_insert_with(|| dom_numbers(&idoms(f)));
            if pre[sb] < pre[bi] && post[bi] <= post[sb] && pre[bi] != u32::MAX {
                let inst = &mut f.blocks[bi].insts[k];
                if let Inst::IBinI(IOp::Shl, it, d, _, _) = *inst {
                    *inst = Inst::IBinI(IOp::Add, it, d, scaled, off);
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Normalize the bases of adjacent accesses before forming vector snapshots. This
/// runs after addr_modes, so a materialised base shared by vector pairs stays shared.
pub fn fold_offset_bases(options: &relax_session::Options, f: &mut Func) -> bool {
    let changed = !opt_off(options, "-offbase") && fold_constant_bases(f);
    let native_vectors = options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-");
    let widened = native_vectors && !options.no_vectorize && !opt_off(options, "-snapshots") && widen_snapshots(f);
    if widened { f.used_features |= IrFeature::SlpVectorize.bit(); }
    changed | widened
}

/// A memory access through `p = q + k` (a single-def constant offset) reads `[q + k + off]`
/// when q still holds its value there (defined once, or not redefined between in the block): an
/// unrolled byte loop's `lea rsi,[r12+1]; movzx edx,byte [rsi-1]` per byte was left by
/// fold_post_increments and flatten_step_chains; p then dies (the CRC loop of ogg parse_page:
/// four leas per four bytes). Returns whether an access changed.
fn fold_constant_bases(f: &mut Func) -> bool {
    if !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..)))) { return false; }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 2;
    }
    let mut off_of: Vec<Option<(VReg, i64, u32, u32)>> = vec![None; nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            if let Inst::IBinI(IOp::Add, it, d, q, c) = *i {
                if it.bits == 64 && d != q {
                    off_of[d.0 as usize] = Some((q, c, bi as u32, k as u32));
                }
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for k in 0..f.blocks[bi].insts.len() {
            let base = match f.blocks[bi].insts[k] {
                Inst::Load(_, _, b, _) | Inst::Store(_, b, _, _) | Inst::VLoad(_, b, _) | Inst::VStore(b, _, _) | Inst::LoadX(_, _, b, ..) | Inst::StoreX(_, b, ..) | Inst::VLoadX(_, b, ..) | Inst::VStoreX(b, ..) => b,
                _ => continue,
            };
            if ndef[base.0 as usize] != 1 {
                continue;
            }
            let Some((q, c, db, dk)) = off_of[base.0 as usize] else { continue };
            let same = ndef[q.0 as usize] == 1
                || db as usize == bi && (dk as usize) < k && (dk as usize + 1..k).all(|j| {
                    let mut hit = false;
                    for_defs(&f.blocks[bi].insts[j], |v| hit |= v == q);
                    !hit
                });
            if !same {
                continue;
            }
            let fits = |o: i32| -> Option<i32> { i32::try_from(o as i64 + c).ok() };
            let n = match f.blocks[bi].insts[k] {
                Inst::Load(m, d, _, o) => fits(o).map(|o| Inst::Load(m, d, q, o)),
                Inst::Store(m, _, o, v) if v != base => fits(o).map(|o| Inst::Store(m, q, o, v)),
                Inst::VLoad(d, _, o) => fits(o).map(|o| Inst::VLoad(d, q, o)),
                Inst::VStore(_, o, v) => fits(o).map(|o| Inst::VStore(q, o, v)),
                Inst::LoadX(m, d, _, x, sh, o) if x != base => fits(o).map(|o| Inst::LoadX(m, d, q, x, sh, o)),
                Inst::StoreX(m, _, x, sh, o, v) if x != base && v != base => fits(o).map(|o| Inst::StoreX(m, q, x, sh, o, v)),
                Inst::VLoadX(d, _, x, sh, o) if x != base => fits(o).map(|o| Inst::VLoadX(d, q, x, sh, o)),
                Inst::VStoreX(_, x, sh, o, v) if x != base => fits(o).map(|o| Inst::VStoreX(q, x, sh, o, v)),
                _ => None,
            };
            if let Some(n) = n {
                f.blocks[bi].insts[k] = n;
                changed = true;
            }
        }
    }
    changed
}

/// `passes::rename` plus the backend-only indexed memory forms `addr_modes` makes (the passes
/// at the end of O3 run after it).
fn rename_operands(i: &Inst, a: &dyn Fn(VReg) -> VReg) -> Inst {
    match *i {
        Inst::LoadX(m, d, b, x, sh, o) => Inst::LoadX(m, d, a(b), a(x), sh, o),
        Inst::StoreX(m, b, x, sh, o, v) => Inst::StoreX(m, a(b), a(x), sh, o, a(v)),
        Inst::VLoadX(d, b, x, sh, o) => Inst::VLoadX(d, a(b), a(x), sh, o),
        Inst::VStoreX(b, x, sh, o, v) => Inst::VStoreX(a(b), a(x), sh, o, a(v)),
        _ => rename(i, a),
    }
}

/// Variables read again after a copy into them: `t = x >> n; x = t; ... use t` (O3, before
/// register allocation). Copy propagation and value numbering make later reads of a variable x
/// (several definitions: a loop-carried bit buffer, a counter) read the single-definition
/// temporary t its value came from. t and x then hold the same value over the same stretch,
/// both live: two registers, and the copy `x = t` stays a move (`shrx rdi,r13,rsi; mov r13,rdi`,
/// `mov rax,r12; sub eax,esi; mov rsi,rax; mov r12,rsi` per bit-reader step in inflate).
/// LLVM has no such pair: SSA phis coalesce.
/// Here every read of t at which x still holds t's value (on every path from the copy, a
/// forward must-analysis over copies, kill at any other definition of x or of t) reads x
/// instead, when that leaves t read only between its definition and the copy in the copy's
/// block: t then dies at the copy and the allocator gives both one register.
/// Candidates: `Mov(x, t)`, x defined more than once, t defined once in the same block before
/// it, not a parameter and not a value the allocator recomputes (constants, addresses).
/// RELAX_OPT=-revar: off (bisection).
pub fn reuse_copied_variables(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-revar") {
        return false;
    }
    if !f.blocks.iter().any(|b| b.insts.iter().skip(1).any(|i| matches!(i, Inst::Mov(..)))) { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.0 as usize] += 2;
    }
    // single-def vreg -> (block, index) of its definition
    let mut def_at = vec![(u32::MAX, 0u32); nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, k as u32);
            });
        }
    }
    let reach = reachable(f);
    // candidates: (block, index of the copy, x, t)
    const NONE: u32 = u32::MAX;
    let mut cand: Vec<(u32, u32, VReg, VReg)> = Vec::new();
    let mut by_t = vec![NONE; nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for (k, i) in b.insts.iter().enumerate() {
            let Inst::Mov(x, t) = *i else { continue };
            let (xu, tu) = (x.0 as usize, t.0 as usize);
            if x == t || ndef[tu] != 1 || ndef[xu] < 2 || by_t[tu] != NONE || def_at[tu].0 != bi as u32 || def_at[tu].1 >= k as u32 {
                continue;
            }
            let (db, di) = def_at[tu];
            if matches!(f.blocks[db as usize].insts[di as usize], Inst::Iconst(..) | Inst::Fconst(..) | Inst::VConst(..) | Inst::Addr(..) | Inst::SlotAddr(..)) {
                continue;
            }
            by_t[tu] = cand.len() as u32;
            cand.push((bi as u32, k as u32, x, t));
        }
    }
    if cand.is_empty() {
        return false;
    }
    let nc = cand.len();
    let w = (nc + 63) / 64;
    // x -> its candidates (x is the target of several copies: one per temporary)
    let mut by_x: Vec<Vec<u32>> = vec![Vec::new(); nv];
    for (c, &(_, _, x, _)) in cand.iter().enumerate() {
        by_x[x.0 as usize].push(c as u32);
    }
    let bit = |s: &[u64], c: usize| s[c / 64] >> (c % 64) & 1 != 0;
    // the state change of one instruction: copies set their bit, other defs of x or t clear
    let step = |s: &mut [u64], bi: usize, k: usize, i: &Inst| {
        for_defs(i, |d| {
            for &c in &by_x[d.0 as usize] {
                let c = c as usize;
                if cand[c].0 as usize == bi && cand[c].1 as usize == k {
                    s[c / 64] |= 1 << (c % 64);
                } else {
                    s[c / 64] &= !(1 << (c % 64));
                }
            }
            let c = by_t[d.0 as usize];
            if c != NONE {
                s[c as usize / 64] &= !(1 << (c % 64));
            }
        });
    };
    let preds = relax_backend::regalloc::preds_of(f, &reach);
    let order = relax_backend::frame::block_rpo(f);
    let mut inn = vec![!0u64; nb * w];
    let mut out = vec![!0u64; nb * w];
    let mut cur = vec![0u64; w];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order {
            let bi = b as usize;
            if !reach[bi] {
                continue;
            }
            if bi == 0 {
                cur.iter_mut().for_each(|x| *x = 0);
            } else {
                cur.iter_mut().for_each(|x| *x = !0);
                for &p in &preds[bi] {
                    for j in 0..w {
                        cur[j] &= out[p as usize * w + j];
                    }
                }
            }
            inn[bi * w..bi * w + w].copy_from_slice(&cur);
            for (k, i) in f.blocks[bi].insts.iter().enumerate() {
                step(&mut cur, bi, k, i);
            }
            if out[bi * w..bi * w + w] != cur[..] {
                out[bi * w..bi * w + w].copy_from_slice(&cur);
                changed = true;
            }
        }
    }
    // a candidate qualifies when each read of t is either rewritable or lies between t's
    // definition and the copy
    let mut ok = vec![true; nc];
    let mut uses = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        cur.copy_from_slice(&inn[bi * w..bi * w + w]);
        let mut check = |cur: &[u64], u: VReg, k: usize| {
            let c = by_t[u.0 as usize];
            if c != NONE && !bit(cur, c as usize) {
                let (cb, ck, _, _) = cand[c as usize];
                if !(cb as usize == bi && k <= ck as usize) {
                    ok[c as usize] = false;
                }
            }
        };
        for (k, i) in b.insts.iter().enumerate() {
            for_uses(i, |u| check(&cur, u, k));
            step(&mut cur, bi, k, i);
        }
        term_uses(&b.term, &mut uses);
        for &u in &uses {
            check(&cur, u, usize::MAX);
        }
    }
    if !ok.iter().any(|&o| o) {
        return false;
    }
    // RELAX_OPT=-revarx: indexed memory operands keep the temporary (bisection)
    let indexed = !opt_off(options, "-revarx");
    let mut any = false;
    for bi in 0..nb {
        if !reach[bi] {
            continue;
        }
        cur.copy_from_slice(&inn[bi * w..bi * w + w]);
        for k in 0..f.blocks[bi].insts.len() {
            let look = |u: VReg| -> VReg {
                let c = by_t[u.0 as usize];
                if c != NONE && ok[c as usize] && bit(&cur, c as usize) {
                    cand[c as usize].2
                } else {
                    u
                }
            };
            let n = if indexed { rename_operands(&f.blocks[bi].insts[k], &look) } else { rename(&f.blocks[bi].insts[k], &look) };
            if n != f.blocks[bi].insts[k] {
                f.blocks[bi].insts[k] = n;
                any = true;
            }
            step(&mut cur, bi, k, &f.blocks[bi].insts[k]);
        }
        let mut t = f.blocks[bi].term.clone();
        relax_backend::regalloc::term_vregs_mut(&mut t, |v| {
            let c = by_t[v.0 as usize];
            if c != NONE && ok[c as usize] && bit(&cur, c as usize) {
                *v = cand[c as usize].2;
                any = true;
            }
        });
        f.blocks[bi].term = t;
    }
    any
}

// A half-open range of slot bytes or chunks, in whole-word masks. The two
// liveness passes share the same treatment of partial first and last words.
#[inline]
fn slot_masks(a: usize, b: usize) -> impl Iterator<Item = (usize, u64)> {
    let first = a / 64;
    let end = b.div_ceil(64);
    (first..end).map(move |i| {
        let left = if i == first { !0u64 << (a % 64) } else { !0 };
        let right = if i + 1 == end { !0u64 >> (b.wrapping_neg() % 64) } else { !0 };
        (i, left & right)
    })
}

fn slot_set(s: &mut [u64], a: usize, b: usize) {
    for (i, m) in slot_masks(a, b) { s[i] |= m; }
}

fn slot_clear(s: &mut [u64], a: usize, b: usize) {
    for (i, m) in slot_masks(a, b) { s[i] &= !m; }
}

fn slot_any(s: &[u64], a: usize, b: usize) -> bool {
    slot_masks(a, b).any(|(i, m)| s[i] & m != 0)
}

// Backwards across a copy: clear the destination and union its old live
// bytes into the source. Walk overlapping ranges in memmove order.
fn slot_transfer_copy(live: &mut [u64], dst: usize, src: usize, n: usize) {
    if src == dst { return; }
    let mut left = n;
    while left != 0 {
        let (off, width) = if src > dst {
            let width = left.min(1 + (dst + left - 1) % 64).min(1 + (src + left - 1) % 64);
            (left - width, width)
        } else {
            let off = n - left;
            (off, left.min(64 - (dst + off) % 64).min(64 - (src + off) % 64))
        };
        let (d, s) = (dst + off, src + off);
        let mask = u64::MAX >> (64 - width);
        let bits = live[d / 64] >> (d % 64) & mask;
        live[d / 64] &= !(mask << (d % 64));
        live[s / 64] |= bits << (s % 64);
        left -= width;
    }
}

/// Dead stores into slots (O3): a store, vector store or copy into a slot whose bytes no later
/// read can see -- on every path from it the bytes are overwritten first, or never read again
/// -- goes. Backward liveness of slot bytes over the CFG, for the slots `slot_scan` follows
/// completely (not escaping): every read of such a slot is a load or a copy out of it.
/// `let mut tmp = [0u8; 16]; tmp.copy_from_slice(src); dst.copy_from_slice(&tmp)` (brotli's
/// ring-buffer copy): the 16 zero byte stores before the copy were kept, and with them the slot
/// (forwarding needs one store per byte range); after full unrolling, a write-through counter's
/// memory copy nobody reads. Slots over 256 bytes are tracked in 256 chunks (a store kills only
/// the chunks it covers). Returns whether any store went.
pub fn dead_slot_stores(f: &mut Func) -> bool {
    dead_slot_stores_with_scan(f, None)
}

pub fn dead_slot_stores_with_scan(f: &mut Func, initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    let ns = f.slots.len();
    if ns == 0 {
        return false;
    }
    let fresh;
    let SlotScan { vs, esc, writes, accesses, .. } = match initial_scan {
        Some(sc) => sc,
        None => { fresh = slot_scan(f); &fresh }
    };
    const NONE: u32 = u32::MAX;
    // per tracked slot: first bit, bytes per bit, bit count
    let mut base = vec![NONE; ns];
    let mut gran = vec![1i64; ns];
    let mut nbits = vec![0i64; ns];
    let mut tot = 0usize;
    for s2 in 0..ns {
        let size = f.slots[s2].size as i64;
        if esc[s2] || writes[s2] == 0 || size == 0 {
            continue;
        }
        let g = (size + 255) / 256;
        base[s2] = tot as u32;
        gran[s2] = g;
        nbits[s2] = (size + g - 1) / g;
        tot += nbits[s2] as usize;
    }
    if tot == 0 {
        return false;
    }
    let w = (tot + 63) / 64;
    let sl = |v: VReg| vs[v.0 as usize].0;
    // what an instruction does to a tracked slot: (slot, lo, hi) read and written byte ranges,
    // hi = i64::MAX: unknown offset (the whole slot)
    #[derive(Clone, Copy)]
    struct Acc {
        rd: Option<(u32, i64, i64)>,
        wr: Option<(u32, i64, i64)>,
    }
    let acc = |f: &Func, i: &Inst| -> Acc {
        let at = |v: VReg| vs[v.0 as usize].1;
        let tracked = |v: VReg| sl(v) != NONE && base[sl(v) as usize] != NONE;
        let mut a = Acc { rd: None, wr: None };
        let vw = |v: VReg| vec_bytes(&f.vregs, v);
        match *i {
            Inst::Load(m, _, b, o) if tracked(b) => a.rd = Some((sl(b), at(b) + o as i64, at(b) + o as i64 + mem_size(m) as i64)),
            Inst::VLoad(d, b, o) if tracked(b) => a.rd = Some((sl(b), at(b) + o as i64, at(b) + o as i64 + vw(d))),
            Inst::LoadX(_, _, b, ..) | Inst::VLoadX(_, b, ..) | Inst::VMaskLoad(_, b, ..) if tracked(b) => a.rd = Some((sl(b), 0, i64::MAX)),
            Inst::Store(m, b, o, _) if tracked(b) => a.wr = Some((sl(b), at(b) + o as i64, at(b) + o as i64 + mem_size(m) as i64)),
            Inst::VStore(b, o, v) if tracked(b) => a.wr = Some((sl(b), at(b) + o as i64, at(b) + o as i64 + vw(v))),
            Inst::StoreX(_, b, ..) | Inst::VStoreX(b, ..) if tracked(b) => a.wr = Some((sl(b), 0, i64::MAX)),
            // a masked store may write any of its bytes: it kills no earlier store and stays
            Inst::VMaskStore(..) => {}
            Inst::Copy(d, s2, n) => {
                if tracked(s2) {
                    a.rd = Some((sl(s2), at(s2), at(s2) + n as i64));
                }
                if tracked(d) {
                    a.wr = Some((sl(d), at(d), at(d) + n as i64));
                }
            }
            _ => {}
        }
        a
    };
    // a byte range as bits: (overlapping bits, fully covered bits); None: out of the slot
    let bits = |s2: u32, lo: i64, hi: i64| -> Option<((usize, usize), (usize, usize))> {
        let s2 = s2 as usize;
        let (b0, g, n) = (base[s2] as i64, gran[s2], nbits[s2]);
        if hi == i64::MAX || lo < 0 || hi > f.slots[s2].size as i64 || lo >= hi {
            return None;
        }
        let over = ((b0 + lo / g) as usize, (b0 + (hi + g - 1) / g).min(b0 + n) as usize);
        let full_hi = if hi == f.slots[s2].size as i64 { n } else { hi / g };
        let cov = ((b0 + (lo + g - 1) / g) as usize, (b0 + full_hi) as usize);
        Some((over, if cov.0 < cov.1 { cov } else { (0, 0) }))
    };
    let whole = |s2: u32| (base[s2 as usize] as usize, (base[s2 as usize] as i64 + nbits[s2 as usize]) as usize);
    // backward transfer of one instruction; returns whether its write is dead
    let xfer = |live: &mut [u64], a: Acc| -> bool {
        let mut dead = false;
        if let Some((s2, lo, hi)) = a.wr {
            match bits(s2, lo, hi) {
                Some((over, cov)) => {
                    dead = !slot_any(live, over.0, over.1);
                    slot_clear(live, cov.0, cov.1);
                }
                None => {
                    let (x, y) = whole(s2);
                    dead = hi == i64::MAX && !slot_any(live, x, y);
                }
            }
        }
        if let Some((s2, lo, hi)) = a.rd {
            match bits(s2, lo, hi) {
                Some((over, _)) => slot_set(live, over.0, over.1),
                None => {
                    let (x, y) = whole(s2);
                    slot_set(live, x, y);
                }
            }
        }
        dead
    };
    let nb = f.blocks.len();
    let (mut work, mut queued) = relax_backend::frame::reachable_rpo(f);
    let preds = (!forward_only(f)).then(|| relax_backend::regalloc::preds_of(f, &queued));
    let mut live_in = vec![0u64; nb * w];
    let mut cur = vec![0u64; w];
    let mut dead = vec![Vec::new(); nb];
    let mut ops = vec![&[][..]; nb];
    for run in accesses.chunk_by(|x, y| x.0 == y.0) {
        ops[run[0].0 as usize] = run;
    }
    // In postorder an acyclic block is final on its first visit. A growing
    // loop input must also refresh its predecessors' dead-store decisions,
    // even when a store there kills the newly live bytes.
    while let Some(b) = work.pop() {
        let bi = b as usize;
        queued[bi] = false;
        cur.fill(0);
        for t in f.blocks[bi].term.succs() {
            let from = t as usize * w;
            for (dst, &x) in cur.iter_mut().zip(&live_in[from..from + w]) { *dst |= x; }
        }
        let removed = &mut dead[bi];
        removed.clear();
        for &(_, k) in ops[bi].iter().rev() {
            let k = k as usize;
            let i = &f.blocks[bi].insts[k];
            if xfer(&mut cur, acc(f, i)) { removed.push(k); }
        }
        let row = &mut live_in[bi * w..bi * w + w];
        if row != cur.as_slice() {
            row.copy_from_slice(&cur);
            if let Some(preds) = &preds {
                for &p in &preds[bi] {
                    if !queued[p as usize] {
                        queued[p as usize] = true;
                        work.push(p);
                    }
                }
            }
        }
    }
    let mut changed = false;
    for (b, removed) in f.blocks.iter_mut().zip(dead) {
        if removed.is_empty() { continue; }
        changed = true;
        let keep = || {
            let mut kills = removed.iter().rev().copied().peekable();
            (0..).map(move |k| kills.next_if_eq(&k).is_none())
        };
        let mut insts = keep();
        b.insts.retain(|_| insts.next().unwrap());
        let mut pos = keep();
        b.pos.retain(|_| pos.next().unwrap());
    }
    changed
}

/// A branch condition coalesce_slot_copies' liveness follows per value: a drop flag (true: not 0)
/// or an integer of a tracked slot compared with a constant (true: `== k`; a branch on `!= k` tests
/// the same condition with its edges the other way round, so `x == k` and `x != k` of one place are
/// one condition: an `Option`'s `match` tests `== None` and its drop `!= None`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum SlotCond {
    Flag(VReg),
    Slot { slot: u32, off: i64, size: u8, signed: bool, k: i64 },
}

/// What an instruction does to a SlotCond's value: keeps it, makes it unknown, sets it, or makes it
/// the value of another condition before the instruction (a copy).
#[derive(Clone, Copy)]
enum CondEff {
    Same,
    Kill,
    Set(bool),
    From(usize),
}

/// Whether a stored integer `c` (its low `size` bytes, loaded back extended by `signed`) makes the
/// condition `== k` true.
fn cond_holds(c: i64, size: u8, signed: bool, k: i64) -> bool {
    let v = if size >= 8 {
        c
    } else {
        let bits = size as u32 * 8;
        let m = c & ((1i64 << bits) - 1);
        if signed && m >> (bits - 1) & 1 != 0 { m - (1i64 << bits) } else { m }
    };
    v == k
}

/// vreg -> its value when its only definition is an integer constant (not a parameter).
fn single_consts(f: &Func) -> Vec<Option<i64>> {
    let nv = f.vregs.len();
    let mut n = vec![0u32; nv];
    let mut c: Vec<Option<i64>> = vec![None; nv];
    for p in &f.params {
        n[p.0 as usize] += 2;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_defs(i, |d| n[d.0 as usize] += 1);
            if let Inst::Iconst(d, k) = *i {
                c[d.0 as usize] = Some(k);
            }
        }
    }
    (0..nv).map(|v| if n[v] == 1 { c[v] } else { None }).collect()
}

const SLOT_CONDS: usize = 12;

/// The branch conditions of `f` coalesce_slot_copies follows (at most 12; branches `near` reads of
/// the slots it may join) and per block the one its branch tests. Drop flags: vregs defined only by integer constants. Slot integers: the branch
/// tests `ICmpI(Eq|Ne, c, x, k)` of `x = Load(Int)` from a tracked slot (`slot_of`: slot and offset
/// of an address vreg) in the same block, with no write of that slot (`writes`) after the load; the
/// conditions on the slots copied into such a place are added (a copy carries the value). Per
/// block: (condition, whether its branch's taken edge is the condition being false).
fn slot_conds(f: &Func, slot_of: &dyn Fn(VReg) -> Option<(u32, i64)>, near: &dyn Fn(usize) -> bool, writes: &dyn Fn(usize, usize) -> Vec<(u32, i64, i64)>) -> (Vec<SlotCond>, Vec<Option<(usize, bool)>>) {
    let nv = f.vregs.len();
    // 0 no def, 1 constants only, 2 another def; definition sites
    let mut kind = vec![0u8; nv];
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        kind[p.0 as usize] = 2;
        ndef[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            let c = matches!(i, Inst::Iconst(..));
            for_defs(i, |d| {
                let k = &mut kind[d.0 as usize];
                *k = if c && *k != 2 { 1 } else { 2 };
                ndef[d.0 as usize] += 1;
            });
        }
    }
    let mut conds: Vec<SlotCond> = Vec::new();
    let mut branch: Vec<Option<(usize, bool)>> = vec![None; f.blocks.len()];
    let add = |conds: &mut Vec<SlotCond>, c: SlotCond| -> Option<usize> {
        if let Some(j) = conds.iter().position(|x| *x == c) { return Some(j); }
        if conds.len() >= SLOT_CONDS { return None; }
        conds.push(c);
        Some(conds.len() - 1)
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e || !near(bi) {
            continue;
        }
        if kind[c.0 as usize] == 1 && f.vregs[c.0 as usize] == Cls::I {
            branch[bi] = add(&mut conds, SlotCond::Flag(c)).map(|j| (j, false));
            continue;
        }
        if ndef[c.0 as usize] != 1 {
            continue;
        }
        // c = x ==/!= k and x = a slot's integer, both in this block, the slot unwritten after the load
        let Some(ci) = b.insts.iter().rposition(|i| matches!(i, Inst::ICmpI(_, _, d, _, _) if *d == c)) else { continue };
        let Inst::ICmpI(cc, _, _, x, k) = b.insts[ci] else { continue };
        let ne = match cc { Cond::Ne => true, Cond::Eq => false, _ => continue };
        if ndef[x.0 as usize] != 1 {
            continue;
        }
        let Some(li) = b.insts[..ci].iter().rposition(|i| matches!(i, Inst::Load(Mem::Int(..), d, _, _) if *d == x)) else { continue };
        let Inst::Load(Mem::Int(size, signed), _, base, o) = b.insts[li] else { continue };
        let Some((slot, at)) = slot_of(base) else { continue };
        let off = at + o as i64;
        if (li + 1..b.insts.len()).any(|ii| writes(bi, ii).iter().any(|&(s2, lo, hi)| s2 == slot && (hi == i64::MAX || lo < off + size as i64 && off < hi))) {
            continue;
        }
        branch[bi] = add(&mut conds, SlotCond::Slot { slot, off, size, signed, k }).map(|j| (j, ne));
    }
    // the same condition on the source of every copy that fills such a place
    let mut grew = true;
    while grew && conds.len() < SLOT_CONDS {
        grew = false;
        for b in &f.blocks {
            for i in &b.insts {
                let Inst::Copy(d, s2, n) = *i else { continue };
                let (Some((ds, dat)), Some((ss, sat))) = (slot_of(d), slot_of(s2)) else { continue };
                for j in 0..conds.len() {
                    if let SlotCond::Slot { slot, off, size, signed, k } = conds[j] {
                        if slot == ds && dat <= off && off + size as i64 <= dat + n as i64 {
                            let c = SlotCond::Slot { slot: ss, off: sat + (off - dat), size, signed, k };
                            if !conds.contains(&c) && add(&mut conds, c).is_some() {
                                grew = true;
                            }
                        }
                    }
                }
            }
        }
    }
    (conds, branch)
}

/// RELAX_SLOTCOAL_TRACE=1: coalesce_slot_copies' candidates and why copies are none
fn slotcoal_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_SLOTCOAL_TRACE").is_some())
}

fn slotcoal_dump() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| {
        let _k = relax_session::phase::kept();
        std::env::var("RELAX_SLOTCOAL_DUMP").ok()
    }).as_deref()
}

/// Slot coalescing along whole copies (O3): `Copy(C <- B)` of one slot's bytes into an equal slot
/// (or the whole smaller slot at an aligned offset in the larger one) joins B and C when they
/// do not interfere: at every write of B the corresponding bytes of
/// C are dead, and at every write of C those of B are, by backward byte liveness over the CFG (the
/// copy itself writes C with B's bytes and is exempt). The copy then vanishes. LLVM's SROA and
/// stack colouring reach this through SSA values; here the slots meet directly, also around
/// loops, where the block-reachability tests of forward_slot_dests_x always see an access
/// "after" the copy. pulldown-cmark's parse loop moved each 80-byte `Item` through three slots
/// (call result -> peek slot -> current slot -> match scrutinee) on every item.
/// A slot handed to calls only as the result buffer of an sret callee counts as fully written there
/// (the callee writes the value; bytes it leaves are padding or an inactive variant's, which Rust
/// leaves undefined). `prefix`: the smaller-into-larger joins too (RELAX_OPT=-slotprefix
/// turns them off). Returns whether any copy went.
pub fn coalesce_slot_copies(f: &mut Func, prefix: bool) -> bool {
    coalesce_slot_copies_with_scan(f, prefix, None)
}

pub fn coalesce_slot_copies_with_scan(f: &mut Func, prefix: bool, mut initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    const NONE: u32 = u32::MAX;
    #[derive(Clone, Copy)]
    struct CoalCand {
        bi: usize, ii: usize,
        bs: u32, cs: u32, // copy source and destination
        small: u32, large: u32, off: i64, // small occupies large[off..off + small.size]
    }
    let subslot = prefix && !relax_backend::stats::opt_env_off("-slotsub");
    let mut any = false;
    for _round in 0..8 {
        let ns = f.slots.len();
        if ns < 2 || (initial_scan.is_none() && !has_copy(f)) {
            return any;
        }
        if slotcoal_trace() && slotcoal_dump().is_some_and(|n| f.name.contains(n)) {
            eprintln!("slotcoal {}: round {} RIR\n{}", f.name, _round, f.dump());
        }
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        if sc.copies.is_empty() { return any; }
        let vs = &sc.vs;
        let sl = |v: VReg| vs[v.0 as usize].0;
        // a result buffer written by one sret call and accessed otherwise only by loads, stores and
        // copies: tracked, with the call as a whole write
        let mut sret_call: Vec<Option<(usize, usize)>> = vec![None; ns];
        for s2 in 0..ns {
            if let Some((bi, ii)) = sc.ret_call[s2] {
                if bi == usize::MAX {
                    continue;
                }
                if let Inst::Call(Callee::Fn(id), args, _) = &f.blocks[bi].insts[ii] {
                    let ok = f.sret_callees.contains(id) && args.first().map_or(false, |a| vs[a.0 as usize] == (s2 as u32, 0)) && !args[1..].iter().any(|a| sl(*a) == s2 as u32);
                    if ok {
                        sret_call[s2] = Some((bi, ii));
                    }
                }
            }
        }
        // a slot whose address goes only to calls that keep no copy of it and do not return it
        // (`f.nocapture`: LLVM's nocapture from FunctionAttrs; reconcile's entries reached
        // Arc::drop_slow on the cold path of their `Option<Arc>` field): tracked, each such call
        // reading the bytes of the slot its access reads from where the slot is passed and maybe
        // writing those it writes (all of them, both ways, when its access is not known)
        let nocap_ext = |c: &Callee, k: u32| f.nocapture.iter().find(|x| x.0 == *c && x.1 == k && !x.2).map(|x| x.3);
        let nocap = |c: &Callee, k: u32| nocap_ext(c, k).is_some();
        // A call's own memory, at the slot's start: the result buffer of a call returning in
        // memory (written whole, never read: it is uninitialised to the callee) and a by-value
        // argument copy lowering made for one call and nothing reads (the callee owns it: it reads
        // and may write all of it). Neither is reached through a kept pointer after the return
        // (rustc: indirect arguments and the indirect return place are `noalias
        // captures(address)`), as frame::slot_sets reads them. (read, write) byte ranges.
        // `out.push(entry)` hands the entry to an outlined push as such a copy (GAPB).
        let owned = |c: &Callee, k: u32, s2: usize, at: i64| -> Option<((i64, i64), (i64, i64))> {
            let size = f.slots[s2].size as i64;
            if at != 0 || relax_backend::stats::opt_env_off("-ownedslots") {
                return None;
            }
            if k == 0 && matches!(c, Callee::Fn(id) if f.sret_callees.contains(id)) {
                return Some(((0, 0), (0, size)));
            }
            (f.slots[s2].arg && sc.call_args[s2].len() == 1 && sc.reads[s2] == 0).then_some(((0, size), (0, size)))
        };
        let arg_at = |bi: usize, ii: usize, k: u32| -> i64 {
            match &f.blocks[bi].insts[ii] { Inst::Call(_, args, _) => vs[args[k as usize].0 as usize].1, _ => -1 }
        };
        let nc_only: Vec<bool> = (0..ns).map(|s2| sc.esc[s2] && !sc.esc_other[s2] && sret_call[s2].is_none()
            && sc.call_args[s2].iter().all(|&(bi, ii, k)| matches!(&f.blocks[bi].insts[ii], Inst::Call(c, _, _) if nocap(c, k) || owned(c, k, s2, arg_at(bi, ii, k)).is_some()))).collect();
        let tracked: Vec<bool> = (0..ns).map(|s2| f.slots[s2].size > 0 && (!sc.esc[s2] || sret_call[s2].is_some() || nc_only[s2])).collect();
        // copies that joined slots made into a slot's bytes onto themselves: gone
        let mut selfs: Vec<(usize, usize)> = Vec::new();
        for &(bi, ii) in &sc.copies {
            let Inst::Copy(d, src, _) = f.blocks[bi].insts[ii] else { unreachable!() };
            if vs[d.0 as usize] == vs[src.0 as usize] { selfs.push((bi, ii)); }
        }
        if !selfs.is_empty() {
            for &(bi, ii) in selfs.iter().rev() {
                f.blocks[bi].insts.remove(ii);
                if ii < f.blocks[bi].pos.len() {
                    f.blocks[bi].pos.remove(ii);
                }
            }
            any = true;
            continue;
        }
        let mut cands = Vec::new();
        for &(bi, ii) in &sc.copies {
            let Inst::Copy(d, s, n) = f.blocks[bi].insts[ii] else { unreachable!() };
            let ((cs, doff), (bs, soff)) = (vs[d.0 as usize], vs[s.0 as usize]);
            if cs == NONE || bs == NONE || cs == bs || !tracked[cs as usize] || !tracked[bs as usize] {
                continue;
            }
            let (zc, zb) = (f.slots[cs as usize].size, f.slots[bs as usize].size);
            if n != zc.min(zb) { continue; }
            let (small, large, off) = match zb.cmp(&zc) {
                std::cmp::Ordering::Equal if doff == 0 && soff == 0 => (bs, cs, 0),
                std::cmp::Ordering::Less if prefix && soff == 0 && (0..=i64::from(zc - zb)).contains(&doff) => (bs, cs, doff),
                std::cmp::Ordering::Greater if prefix && doff == 0 && (0..=i64::from(zb - zc)).contains(&soff) => (cs, bs, soff),
                _ => continue,
            };
            if (off == 0 || subslot) && off % i64::from(f.slots[small as usize].align.max(1)) == 0 {
                cands.push(CoalCand { bi, ii, bs, cs, small, large, off });
            }
        }
        if slotcoal_trace() {
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    if let Inst::Copy(d, s2, n) = *i {
                        let (cs, bs) = (sl(d), sl(s2));
                        if cs == NONE || bs == NONE || cands.iter().any(|c| c.bi == bi && c.ii == ii) {
                            continue;
                        }
                        eprintln!("slotcoal {}: copy {}->{} ({} bytes of {}/{}, at {}/{}) not a candidate: tracked {}/{} escapes {}/{}", f.name, bs, cs, n, f.slots[bs as usize].size, f.slots[cs as usize].size,
                            vs[s2.0 as usize].1, vs[d.0 as usize].1, tracked[bs as usize], tracked[cs as usize], sc.esc[bs as usize], sc.esc[cs as usize]);
                        // the first use of an escaping slot's address that is no load/store base or copy operand
                        for e in [bs, cs] {
                            if !sc.esc[e as usize] {
                                continue;
                            }
                            let hit = f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().map(move |i| (bi, i))).find(|(_, i)| {
                                let mut u = false;
                                match i {
                                    Inst::Load(..) | Inst::VLoad(..) | Inst::Copy(..) | Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBinI(IOp::Add, ..) => {}
                                    Inst::Store(_, _, _, v) | Inst::VStore(_, _, v) => u = sl(*v) == e,
                                    _ => for_uses(i, |v| if sl(v) == e { u = true }),
                                }
                                u
                            });
                            eprintln!("slotcoal {}:   slot {} escapes at {:?}", f.name, e, hit.map(|(bi, i)| format!("b{} {:?}", bi, i)));
                        }
                    }
                }
            }
        }
        if cands.is_empty() {
            return any;
        }
        // (block, inst) of a nocapture call -> the tracked slots' bytes it may read (`nc_rd`) and
        // write (`nc_wr`): (slot, lo, hi; hi = i64::MAX: anywhere in the slot)
        let mut nc_rd: FxHashMap<(usize, usize), Vec<(u32, i64, i64)>> = FxHashMap::default();
        let mut nc_wr: FxHashMap<(usize, usize), Vec<(u32, i64, i64)>> = FxHashMap::default();
        for s2 in 0..ns {
            if nc_only[s2] && tracked[s2] {
                for &(bi, ii, k) in &sc.call_args[s2] {
                    let Inst::Call(c, args, _) = &f.blocks[bi].insts[ii] else { continue };
                    let at = vs[args[k as usize].0 as usize].1;
                    let own = if nocap(c, k) { None } else { owned(c, k, s2, at) };
                    let (rd, wr) = match (own, nocap_ext(c, k).flatten()) {
                        (Some((r, w)), _) => ((r.0 as i32, r.1 as i32), (w.0 as i32, w.1 as i32)),
                        (None, Some(e)) => (e.read, e.write),
                        (None, None) => ((0, 0), (0, 0)),
                    };
                    let known = own.is_some() || nocap_ext(c, k).flatten().is_some();
                    for ((lo, hi), map) in [(rd, &mut nc_rd), (wr, &mut nc_wr)] {
                        let r = if !known { (s2 as u32, 0, i64::MAX) } else if lo == hi { continue } else { (s2 as u32, at + lo as i64, at + hi as i64) };
                        let v = map.entry((bi, ii)).or_default();
                        if !v.contains(&r) {
                            v.push(r);
                        }
                    }
                }
            }
        }
        let mut of_slot: Vec<Vec<usize>> = vec![Vec::new(); ns];
        for (k, c) in cands.iter().enumerate() {
            of_slot[c.bs as usize].push(k);
            of_slot[c.cs as usize].push(k);
        }
        let is_cand = |s: u32| !of_slot[s as usize].is_empty();
        // byte liveness of the candidates' slots (bits of up to 256 per slot, as dead_slot_stores;
        // the other tracked slots get no bits: only the candidates' bytes decide interference)
        let mut base = vec![NONE; ns];
        let mut gran = vec![1i64; ns];
        let mut nbits = vec![0i64; ns];
        let mut tot = 0usize;
        for s2 in 0..ns {
            if !tracked[s2] {
                continue;
            }
            if !is_cand(s2 as u32) {
                base[s2] = tot as u32;
                continue;
            }
            let size = f.slots[s2].size as i64;
            let g = (size + 255) / 256;
            base[s2] = tot as u32;
            gran[s2] = g;
            nbits[s2] = (size + g - 1) / g;
            tot += nbits[s2] as usize;
        }
        let w = (tot + 63) / 64;
        // (slot, lo, hi) read / written by an instruction; hi = i64::MAX: anywhere in the slot
        let acc = |i: &Inst, bi: usize, ii: usize| -> (Option<(u32, i64, i64)>, Option<(u32, i64, i64)>) {
            let at = |v: VReg| vs[v.0 as usize].1;
            let tr = |v: VReg| sl(v) != NONE && tracked[sl(v) as usize];
            let vw = |v: VReg| vec_bytes(&f.vregs, v);
            match *i {
                Inst::Load(m, _, b, o) if tr(b) => (Some((sl(b), at(b) + o as i64, at(b) + o as i64 + mem_size(m) as i64)), None),
                Inst::VLoad(d, b, o) if tr(b) => (Some((sl(b), at(b) + o as i64, at(b) + o as i64 + vw(d))), None),
                Inst::LoadX(_, _, b, ..) | Inst::VLoadX(_, b, ..) | Inst::VMaskLoad(_, b, ..) if tr(b) => (Some((sl(b), 0, i64::MAX)), None),
                Inst::Store(m, b, o, _) if tr(b) => (None, Some((sl(b), at(b) + o as i64, at(b) + o as i64 + mem_size(m) as i64))),
                Inst::VStore(b, o, v) if tr(b) => (None, Some((sl(b), at(b) + o as i64, at(b) + o as i64 + vw(v)))),
                Inst::StoreX(_, b, ..) | Inst::VStoreX(b, ..) | Inst::VMaskStore(b, ..) if tr(b) => (None, Some((sl(b), 0, i64::MAX))),
                Inst::Copy(d, s2, n) => (
                    if tr(s2) { Some((sl(s2), at(s2), at(s2) + n as i64)) } else { None },
                    if tr(d) { Some((sl(d), at(d), at(d) + n as i64)) } else { None },
                ),
                Inst::Call(_, ref args, _) => {
                    // A tracked result buffer is always argument zero.
                    let wr = args.first().and_then(|&arg| {
                        let s = sl(arg);
                        if s == NONE || sret_call[s as usize] != Some((bi, ii)) { return None; }
                        Some((s, 0, f.slots[s as usize].size as i64))
                    });
                    (None, wr)
                }
                _ => (None, None),
            }
        };
        // a byte range as bits: (overlapping, fully covered); None: unknown offset (whole slot)
        let bits = |s2: u32, lo: i64, hi: i64| -> Option<((usize, usize), (usize, usize))> {
            let s2 = s2 as usize;
            let (b0, g, n) = (base[s2] as i64, gran[s2], nbits[s2]);
            if n == 0 {
                return Some(((0, 0), (0, 0)));
            }
            if hi == i64::MAX || lo < 0 || hi > f.slots[s2].size as i64 || lo >= hi {
                return None;
            }
            let over = ((b0 + lo / g) as usize, (b0 + (hi + g - 1) / g).min(b0 + n) as usize);
            let full_hi = if hi == f.slots[s2].size as i64 { n } else { hi / g };
            let cov = ((b0 + (lo + g - 1) / g) as usize, (b0 + full_hi) as usize);
            Some((over, if cov.0 < cov.1 { cov } else { (0, 0) }))
        };
        let whole = |s2: u32| (base[s2 as usize] as usize, (base[s2 as usize] as i64 + nbits[s2 as usize]) as usize);
        let xfer = |live: &mut [u64], rd: Option<(u32, i64, i64)>, wr: Option<(u32, i64, i64)>| {
            if let Some((s2, lo, hi)) = wr {
                if let Some((_, cov)) = bits(s2, lo, hi) {
                    slot_clear(live, cov.0, cov.1);
                }
            }
            if let Some((s2, lo, hi)) = rd {
                match bits(s2, lo, hi) {
                    Some((over, _)) => slot_set(live, over.0, over.1),
                    None => {
                        let (x, y) = whole(s2);
                        slot_set(live, x, y);
                    }
                }
            }
        };
        let nb = f.blocks.len();
        let reach = reachable(f);
        // Path facts: byte liveness is also computed per known value of a few branch conditions, so
        // a read behind a branch that goes the other way on every path from a point keeps nothing
        // live there. Two kinds (`SlotCond`):
        // - drop flags (a vreg set only by constants, branched on: rustc's drop flags as
        //   elaborate_drop_flags leaves the maybe ones). reconcile moved its entry out of the
        //   `(Option<Entry>, kind)` tuple and set the flag; the tuple's drop in the push's unwind
        //   cleanup sits behind it and kept the tuple slot live across every write of the entry;
        // - a tracked slot's integer compared with a constant (an enum's discriminant: `match`
        //   on an Option just built), known from a constant store into it or a copy of a slot whose
        //   value is known. reconcile's `have` (Option<Entry>) is copied into the match's tuple
        //   on every entity; on the None path only the discriminant was written, and the copy
        //   kept every byte of `have` live around the loop through it.
        // A copy reads only the source bytes whose destination bytes are live after it.
        // Mode 0 is plain liveness, mode 1 + 2j: condition j is false, 2 + 2j: true.
        let consts = single_consts(f);
        let tr_slot = |v: VReg| { let s2 = sl(v); (s2 != NONE && tracked[s2 as usize]).then_some((s2, vs[v.0 as usize].1)) };
        // blocks reading a candidate slot, and whether one is a few blocks after a branch: only
        // branches near such reads are followed (the conditions are capped)
        let cand_read: Vec<bool> = f.blocks.iter().enumerate().map(|(bi, b)| (0..b.insts.len()).any(|ii| {
            let (rd, _) = acc(&b.insts[ii], bi, ii);
            rd.is_some_and(|r| is_cand(r.0)) || nc_rd.get(&(bi, ii)).is_some_and(|v| v.iter().any(|&(s2, _, _)| is_cand(s2)))
        })).collect();
        let near = |bi: usize| -> bool {
            let mut todo: Vec<(usize, u32)> = f.blocks[bi].term.succs().map(|t| (t as usize, 0)).collect();
            let mut seen: Vec<usize> = Vec::new();
            while let Some((b, d)) = todo.pop() {
                if seen.contains(&b) { continue; }
                seen.push(b);
                if cand_read[b] { return true; }
                if d < 8 && seen.len() < 64 {
                    todo.extend(f.blocks[b].term.succs().map(|t| (t as usize, d + 1)));
                }
            }
            false
        };
        let (conds, branch_cond) = slot_conds(f, &tr_slot, &near, &|bi: usize, ii: usize| {
            let (_, wr) = acc(&f.blocks[bi].insts[ii], bi, ii);
            let mut ws: Vec<(u32, i64, i64)> = wr.into_iter().collect();
            if let Some(v) = nc_wr.get(&(bi, ii)) { ws.extend(v.iter().copied()); }
            ws
        });
        let nf = conds.len();
        let nm = 1 + 2 * nf;
        if slotcoal_trace() {
            let at: Vec<String> = branch_cond.iter().enumerate().filter_map(|(bi, c)| c.map(|(j, inv)| format!("b{}:{}{}", bi, if inv { "!" } else { "" }, j))).collect();
            eprintln!("slotcoal {}:   conditions {:?} at {}", f.name, conds, at.join(" "));
        }
        // what instruction (bi, ii) does to condition j after it
        let effect = |bi: usize, ii: usize, j: usize| -> CondEff {
            let i = &f.blocks[bi].insts[ii];
            match conds[j] {
                SlotCond::Flag(v) => {
                    let mut e = CondEff::Same;
                    for_defs(i, |d| if d == v { e = match *i { Inst::Iconst(_, k) => CondEff::Set(k != 0), _ => CondEff::Kill }; });
                    e
                }
                SlotCond::Slot { slot, off, size, signed, k } => {
                    let hit = |s2: u32, lo: i64, hi: i64| s2 == slot && (hi == i64::MAX || lo < off + size as i64 && off < hi);
                    match *i {
                        Inst::Store(Mem::Int(sz, _), b, o, v) if tr_slot(b).is_some_and(|(s2, at)| hit(s2, at + o as i64, at + o as i64 + sz as i64)) => {
                            let (_, at) = tr_slot(b).unwrap();
                            match consts[v.0 as usize] {
                                Some(c) if at + o as i64 == off && sz == size => CondEff::Set(cond_holds(c, size, signed, k)),
                                _ => CondEff::Kill,
                            }
                        }
                        Inst::Copy(d, s2v, n) if tr_slot(d).is_some_and(|(s2, at)| hit(s2, at, at + n as i64)) => {
                            let (_, at) = tr_slot(d).unwrap();
                            // the source's value at the same place, when it is a condition too
                            match tr_slot(s2v) {
                                Some((src, sat)) if at <= off && off + size as i64 <= at + n as i64 => {
                                    let so = sat + (off - at);
                                    conds.iter().position(|c| *c == SlotCond::Slot { slot: src, off: so, size, signed, k }).map_or(CondEff::Kill, CondEff::From)
                                }
                                _ => CondEff::Kill,
                            }
                        }
                        _ => {
                            let (_, wr) = acc(i, bi, ii);
                            let killed = wr.is_some_and(|(s2, lo, hi)| hit(s2, lo, hi))
                                || nc_wr.get(&(bi, ii)).is_some_and(|v| v.iter().any(|&(s2, lo, hi)| hit(s2, lo, hi)));
                            if killed { CondEff::Kill } else { CondEff::Same }
                        }
                    }
                }
            }
        };
        // forward: per block entry and condition, its known value (0 unknown, 1 false, 2 true,
        // 3 not reached yet)
        let order_f = relax_backend::frame::block_rpo(f);
        let mut fin = vec![[3u8; SLOT_CONDS]; nb];
        // Forward and backward dataflow revisit the same effects. Keep
        // only transfers that affect a candidate or change a path fact.
        let mut events = Vec::new();
        let mut starts = Vec::with_capacity(nb + 1);
        let mut effects = Vec::new();
        let mut written = vec![0u64; w];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for (bi, b) in f.blocks.iter().enumerate() {
            starts.push(events.len());
            for t in b.term.succs() { preds[t as usize].push(bi); }
            for (ii, i) in b.insts.iter().enumerate() {
                let (rd, wr) = acc(i, bi, ii);
                let mut relevant = rd.is_some_and(|r| is_cand(r.0))
                    || nc_rd.get(&(bi, ii)).is_some_and(|v| v.iter().any(|r| is_cand(r.0)));
                // Padding no instruction writes holds no value, so a read
                // of that padding never keeps a slot live.
                for (s, lo, hi) in wr.into_iter().chain(nc_wr.get(&(bi, ii)).into_iter().flatten().copied()) {
                    if !is_cand(s) { continue; }
                    relevant = true;
                    let (x, y) = bits(s, lo, hi).map_or_else(|| whole(s), |(over, _)| over);
                    slot_set(&mut written, x, y);
                }
                let start = effects.len();
                for j in 0..nf {
                    let e = effect(bi, ii, j);
                    if !matches!(e, CondEff::Same) { effects.push((j, e)); }
                }
                if relevant || effects.len() != start {
                    events.push((ii, start..effects.len()));
                }
            }
        }
        starts.push(events.len());
        let block_events = |bi: usize| &events[starts[bi]..starts[bi + 1]];
        let apply = |st: &mut [u8; SLOT_CONDS], changes: &[(usize, CondEff)]| {
            let before = *st;
            for &(j, e) in changes {
                st[j] = match e {
                    CondEff::Same => before[j],
                    CondEff::Kill => 0,
                    CondEff::Set(b) => if b { 2 } else { 1 },
                    CondEff::From(i) => if before[i] == 3 { 0 } else { before[i] },
                };
            }
        };
        if nf > 0 {
            let mut exits: Vec<Option<[u8; SLOT_CONDS]>> = vec![None; nb];
            let mut changed = true;
            while changed {
                changed = false;
                for &b in &order_f {
                    let bi = b as usize;
                    let mut st = if bi == 0 { [0; SLOT_CONDS] } else { [3; SLOT_CONDS] };
                    for &p in &preds[bi] {
                        let Some(ex) = &exits[p] else { continue };
                        let mut e = *ex;
                        if let (Some((j, inv)), Term::Branch(_, t, el)) = (branch_cond[p], &f.blocks[p].term) {
                            if t != el {
                                // the value this edge says (2 true, 1 false); the other one makes it unreachable
                                let v = if (*t as usize == bi) != inv { 2 } else { 1 };
                                e[j] = if e[j] == 3 - v { 3 } else { v };
                            }
                        }
                        for j in 0..nf {
                            st[j] = match (st[j], e[j]) { (3, x) | (x, 3) => x, (x, y) if x == y => x, _ => 0 };
                        }
                    }
                    if bi != 0 && st.iter().all(|&x| x == 3) && preds[bi].iter().all(|&p| exits[p].is_none()) {
                        continue;
                    }
                    if fin[bi] != st || exits[bi].is_none() {
                        fin[bi] = st;
                        for (_, changes) in block_events(bi) {
                            if !changes.is_empty() { apply(&mut st, &effects[changes.clone()]); }
                        }
                        exits[bi] = Some(st);
                        changed = true;
                    }
                }
            }
        }
        // a block's live-out per mode from its successors' live-in (`li`: nb * nm * w)
        let live_out = |li: &[u64], bi: usize, out: &mut [u64]| {
            out.iter_mut().for_each(|x| *x = 0);
            let term = &f.blocks[bi].term;
            let fl = match *term { Term::Branch(_, t, e) if t != e => branch_cond[bi].map(|(j, inv)| if inv { (j, e as usize, t as usize) } else { (j, t as usize, e as usize) }), _ => None };
            for m in 0..nm {
                let o = &mut out[m * w..m * w + w];
                match fl {
                    Some((j, t, e)) => {
                        // the true edge says the condition is true, the other that it is false
                        let (from_t, from_e) = if m == 0 { (2 + 2 * j, 1 + 2 * j) } else if m == 1 + 2 * j { (usize::MAX, m) } else if m == 2 + 2 * j { (m, usize::MAX) } else { (m, m) };
                        if from_t != usize::MAX {
                            for x in 0..w { o[x] |= li[(t * nm + from_t) * w + x]; }
                        }
                        if from_e != usize::MAX {
                            for x in 0..w { o[x] |= li[(e * nm + from_e) * w + x]; }
                        }
                    }
                    None => {
                        for t in term.succs() {
                            for x in 0..w { o[x] |= li[(t as usize * nm + m) * w + x]; }
                        }
                    }
                }
            }
        };
        // one instruction backwards on one live set (a copy reads the source bytes whose
        // destination bytes are live after it, when both are tracked at known offsets, byte
        // granular)
        let xfer_inst = |live: &mut [u64], i: &Inst, bi: usize, ii: usize| {
            let (rd, wr) = acc(i, bi, ii);
            let mut done = false;
            if let Inst::Copy(d, s2v, n) = *i {
                if let (Some((ds, dat)), Some((ss, sat))) = (tr_slot(d), tr_slot(s2v)) {
                    let n = n as i64;
                    if gran[ds as usize] == 1 && gran[ss as usize] == 1 && nbits[ds as usize] > 0 && nbits[ss as usize] > 0 && dat >= 0 && sat >= 0
                        && dat + n <= f.slots[ds as usize].size as i64 && sat + n <= f.slots[ss as usize].size as i64 {
                        let (db, sb) = (base[ds as usize] as usize + dat as usize, base[ss as usize] as usize + sat as usize);
                        slot_transfer_copy(live, db, sb, n as usize);
                        done = true;
                    }
                }
            }
            if !done {
                xfer(live, rd, wr);
            }
            if let Some(v) = nc_rd.get(&(bi, ii)) {
                for &r in v {
                    xfer(live, Some(r), None);
                }
            }
        };
        // one instruction backwards in every mode: before it in mode m (nothing known, or
        // condition c has value v) the live set after it is the plain one cut by every
        // condition whose value after it follows from m and the instruction
        let mut tmp = vec![0u64; nm * w];
        let mut effs: Vec<CondEff> = vec![CondEff::Same; nf];
        let mut step = |cur: &mut [u64], i: &Inst, bi: usize, ii: usize, changes: &[(usize, CondEff)]| {
            if nf == 0 {
                xfer_inst(cur, i, bi, ii);
                return;
            }
            // (the usual case: the instruction leaves every condition as it is; each mode then
            // goes on from its own after-state)
            if changes.is_empty() {
                for m in 0..nm {
                    xfer_inst(&mut cur[m * w..m * w + w], i, bi, ii);
                }
                return;
            }
            effs.fill(CondEff::Same);
            for &(j, e) in changes { effs[j] = e; }
            for m in 0..nm {
                let (mc, mv) = if m == 0 { (usize::MAX, false) } else { ((m - 1) / 2, (m - 1) % 2 == 1) };
                let t = &mut tmp[m * w..m * w + w];
                t.copy_from_slice(&cur[0..w]);
                for j in 0..nf {
                    let val = match effs[j] {
                        CondEff::Set(b) => Some(b),
                        CondEff::From(c) if c == mc => Some(mv),
                        CondEff::Same if j == mc => Some(mv),
                        _ => None,
                    };
                    if let Some(v) = val {
                        let mm = if v { 2 + 2 * j } else { 1 + 2 * j };
                        for x in 0..w { t[x] &= cur[mm * w + x]; }
                    }
                }
            }
            for m in 0..nm {
                let t = &mut tmp[m * w..m * w + w];
                xfer_inst(t, i, bi, ii);
            }
            cur.copy_from_slice(&tmp);
        };
        let mut live_in = vec![0u64; nb * nm * w];
        let mut cur = vec![0u64; nm * w];
        let mut dirty = reach.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for &b in order_f.iter().rev() {
                let bi = b as usize;
                if !std::mem::take(&mut dirty[bi]) { continue; }
                live_out(&live_in, bi, &mut cur);
                for (ii, changes) in block_events(bi).iter().rev() {
                    step(&mut cur, &f.blocks[bi].insts[*ii], bi, *ii, &effects[changes.clone()]);
                }
                if live_in[bi * nm * w..(bi + 1) * nm * w] != cur[..] {
                    live_in[bi * nm * w..(bi + 1) * nm * w].copy_from_slice(&cur);
                    for &p in &preds[bi] {
                        if reach[p] && !dirty[p] { dirty[p] = true; changed = true; }
                    }
                }
            }
        }
        // the live set after an instruction: plain liveness cut by each condition's known value there
        let mut eff = vec![0u64; w];
        // per candidate: interference found
        let mut bad = vec![false; cands.len()];
        // (trace: where each candidate first interfered)
        let mut bad_at: Vec<String> = vec![String::new(); cands.len()];
        let mut facts = Vec::new();
        for bi in 0..nb {
            if !reach[bi] {
                continue;
            }
            live_out(&live_in, bi, &mut cur);
            // the conditions' known values after each instruction
            facts.clear();
            if nf > 0 {
                let mut st = fin[bi];
                for (_, changes) in block_events(bi) {
                    if !changes.is_empty() { apply(&mut st, &effects[changes.clone()]); }
                    facts.push(st);
                }
            }
            for (pos, (ii, changes)) in block_events(bi).iter().enumerate().rev() {
                let ii = *ii;
                let i = &f.blocks[bi].insts[ii];
                let (_, wr) = acc(i, bi, ii);
                let ncw = nc_wr.get(&(bi, ii)).map(Vec::as_slice).unwrap_or_default();
                if wr.is_none() && ncw.is_empty() {
                    step(&mut cur, i, bi, ii, &effects[changes.clone()]);
                    continue;
                }
                eff.copy_from_slice(&cur[0..w]);
                for x in 0..w { eff[x] &= written[x]; }
                if nf > 0 {
                    for (j, &k) in facts[pos][..nf].iter().enumerate() {
                        let m = match k { 1 => 1 + 2 * j, 2 => 2 + 2 * j, _ => continue };
                        for x in 0..w { eff[x] &= cur[m * w + x]; }
                    }
                }
                // a nocapture call may write any byte of its extent in the slots it is passed
                // `cur` is live after this instruction: a write of one candidate slot needs the
                // partner's same bytes dead here
                for (s2, lo, hi) in wr.into_iter().chain(ncw.iter().copied()) {
                    for &k in &of_slot[s2 as usize] {
                        let c = cands[k];
                        if (c.bi, c.ii) == (bi, ii) || bad[k] {
                            continue;
                        }
                        // Project the write into the partner's byte coordinates before rounding
                        // to its liveness buckets. A tag outside the payload cannot clobber it.
                        let small_size = i64::from(f.slots[c.small as usize].size);
                        let (other, range) = if s2 == c.small {
                            let range = if hi == i64::MAX { Some((c.off, c.off + small_size)) }
                                else if lo < 0 || hi > small_size || lo >= hi { None }
                                else { Some((lo + c.off, hi + c.off)) };
                            (c.large, range)
                        } else {
                            let range = if hi == i64::MAX || lo < 0 || hi > i64::from(f.slots[c.large as usize].size) || lo >= hi {
                                None
                            } else {
                                let (start, end) = (lo.max(c.off), hi.min(c.off + small_size));
                                if start >= end { continue; }
                                Some((start - c.off, end - c.off))
                            };
                            (c.small, range)
                        };
                        let (start, end) = range.and_then(|(lo, hi)| bits(other, lo, hi)).map_or_else(|| whole(other), |(over, _)| over);
                        let hit = slot_any(&eff, start, end);
                        if hit {
                            bad[k] = true;
                            if slotcoal_trace() {
                                let (x, y) = whole(other);
                                let live: Vec<usize> = (x..y).filter(|&q| eff[q / 64] >> (q % 64) & 1 != 0).map(|q| (q - x) * gran[other as usize] as usize).collect();
                                bad_at[k] = format!(" at b{}#{} (write of {} [{}..{}) by {:?}{}); {} live bytes of {} there: {:?}", bi, ii, s2, lo, if hi == i64::MAX { -1 } else { hi }, f.blocks[bi].insts[ii], if nc_wr.contains_key(&(bi, ii)) { ", a nocapture call" } else { "" }, live.len(), other, &live[..live.len().min(24)]);
                            }
                        }
                    }
                }
                step(&mut cur, i, bi, ii, &effects[changes.clone()]);
            }
        }
        // One instruction reading one slot of a pair and writing the other: liveness after it says
        // nothing about the instruction itself. Joined, the slots share storage at the candidate's
        // offset, so its read and write meet unless they are
        // disjoint there -- or, for a copy, the very same bytes (a copy onto itself, which moves
        // nothing). DFREE: FxHashMap::entry's key (40 bytes) joined the Entry result (64) along the
        // Vacant copy at offset 0, and the Occupied variant's move of the key to offset 8 became a
        // copy of the joined slot onto itself shifted by a word: the copied key's ext word held
        // the stale bytes after its bool, and its drop freed a stack address. A call handed both
        // (nocapture extents) may write one before it reads the other: any overlap interferes.
        let to_large = |s, lo: i64, hi: i64, c: CoalCand| {
            if s == c.large { (lo, hi) }
            else if hi == i64::MAX { (c.off, c.off + i64::from(f.slots[c.small as usize].size)) }
            else { (lo.saturating_add(c.off), hi.saturating_add(c.off)) }
        };
        for (bi, b) in f.blocks.iter().enumerate() {
            if !reach[bi] {
                continue;
            }
            for (ii, i) in b.insts.iter().enumerate() {
                let (rd, wr) = acc(i, bi, ii);
                let is_copy = matches!(i, Inst::Copy(..));
                if !is_copy && !matches!(i, Inst::Call(..)) { continue; }
                let rds = rd.iter().chain(nc_rd.get(&(bi, ii)).into_iter().flatten());
                let wrs = wr.iter().chain(nc_wr.get(&(bi, ii)).into_iter().flatten());
                for &(rs, rlo, rhi) in rds {
                    for &(ws, wlo, whi) in wrs.clone() {
                        if rs == ws {
                            continue;
                        }
                        for &k in &of_slot[rs as usize] {
                            let c = cands[k];
                            if (c.bi, c.ii) == (bi, ii) || bad[k] || !((rs, ws) == (c.bs, c.cs) || (rs, ws) == (c.cs, c.bs)) {
                                continue;
                            }
                            let (r0, r1) = to_large(rs, rlo, rhi, c);
                            let (w0, w1) = to_large(ws, wlo, whi, c);
                            let same = is_copy && r0 == w0 && r1 == w1 && rhi != i64::MAX && whi != i64::MAX;
                            if r0 >= w1 || w0 >= r1 || same { continue; }
                            bad[k] = true;
                            if slotcoal_trace() {
                                bad_at[k] = format!(" at b{}#{} (reads {} [{}..{}) and writes {} [{}..{}) in one instruction: {:?})", bi, ii, rs, rlo, if rhi == i64::MAX { -1 } else { rhi }, ws, wlo, if whi == i64::MAX { -1 } else { whi }, i);
                            }
                        }
                    }
                }
            }
        }
        if slotcoal_trace() {
            let label = |c: &CoalCand| {
                let offset = if c.off == 0 { String::new() } else { format!("@+{}", c.off) };
                format!("{}->{}{}", c.bs, c.cs, offset)
            };
            eprintln!("slotcoal {}: candidates {}", f.name, cands.iter().zip(&bad).map(|(c, &b)| format!("{}{}", label(c), if b { " interferes" } else { "" })).collect::<Vec<_>>().join(", "));
            if bad.iter().any(|&b| b) {
                eprintln!("slotcoal {}:   nocapture facts (callee, arg, returned, access): {:?}", f.name, f.nocapture);
            }
            for (k, w) in bad_at.iter().enumerate() {
                if !w.is_empty() {
                    eprintln!("slotcoal {}:   {} interferes{}", f.name, label(&cands[k]), w);
                }
            }
        }
        // slots handed to a call returning in memory as its result buffer
        let sret_use: Vec<bool> = (0..ns)
            .map(|s2| {
                sc.call_args[s2].iter().any(|&(bi, ii, k)| {
                    k == 0 && matches!(&f.blocks[bi].insts[ii], Inst::Call(Callee::Fn(id) | Callee::CFn(id, _), _, _) if f.sret_callees.contains(id))
                })
            })
            .collect();
        // join the first good candidate per slot pair (slots may sit in several candidates)
        let mut used = vec![false; ns];
        let mut to: Vec<(u32, i64)> = (0..ns as u32).map(|s| (s, 0)).collect();
        let mut dels: Vec<(usize, usize)> = Vec::new();
        for (k, c) in cands.iter().enumerate() {
            let (from, into) = (c.small, c.large);
            if bad[k] || used[from as usize] || used[into as usize] {
                continue;
            }
            used[from as usize] = true;
            used[into as usize] = true;
            to[from as usize] = (into, c.off);
            f.slots[into as usize].align = f.slots[into as usize].align.max(f.slots[from as usize].align);
            // The joined slot is a call's whole result buffer (`Slot::ret`: every call handed it as
            // one writes all of it) when one side was and the other is no call's partial one: a
            // call result moved on whole (`?` hands `rd(..)`'s result to `Try::branch` through
            // a by-value argument copy, the slot that stays) keeps the flag that spares a guarded
            // copy's slow call the flush of its result (sroa); a smaller result buffer that
            // becomes the start of a larger slot is written only in part by its call.
            let (fr, ir) = (f.slots[from as usize].ret, f.slots[into as usize].ret);
            f.slots[into as usize].ret = if f.slots[from as usize].size == f.slots[into as usize].size {
                (fr && (ir || !sret_use[into as usize])) || (ir && !sret_use[from as usize])
            } else {
                ir && !sret_use[from as usize]
            };
            dels.push((c.bi, c.ii));
        }
        if dels.is_empty() {
            return any;
        }
        dels.sort_unstable_by(|x, y| y.cmp(x));
        for (cb, ci) in dels {
            f.blocks[cb].insts.remove(ci);
            if ci < f.blocks[cb].pos.len() {
                f.blocks[cb].pos.remove(ci);
            }
        }
        for d in &mut f.dbg {
            if let DbgLoc::Slot(slot, off) = &mut d.loc {
                if let Some(&(into, add)) = to.get(*slot as usize) {
                    if let Ok(sum) = i32::try_from(i64::from(*off) + add) {
                        *slot = into;
                        *off = sum;
                    } else {
                        *slot = NONE;
                    }
                }
            }
        }
        for bi in 0..nb {
            let mut k = 0;
            while k < f.blocks[bi].insts.len() {
                if let Inst::SlotAddr(d, s) = f.blocks[bi].insts[k] {
                    let (into, off) = to[s as usize];
                    if off != 0 {
                        let t = f.vreg(Cls::I);
                        let b = &mut f.blocks[bi];
                        b.insts[k] = Inst::SlotAddr(t, into);
                        b.insts.insert(k + 1, Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, d, t, off));
                        if b.pos.len() + 1 == b.insts.len() {
                            b.pos.insert(k + 1, b.pos[k]);
                        }
                        k += 1;
                    } else if s != into {
                        f.blocks[bi].insts[k] = Inst::SlotAddr(d, into);
                    }
                }
                k += 1;
            }
        }
        any = true;
    }
    any
}

fn copy_use_counts(f: &Func) -> Vec<u32> {
    let nv = f.vregs.len();
    let mut nuse = vec![0u32; nv];
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in &b.insts {
            for_uses(i, |v| nuse[v.0 as usize] += 1);
        }
        tu.clear();
        term_uses(&b.term, &mut tu);
        for v in &tu {
            nuse[v.0 as usize] += 1;
        }
    }
    nuse
}

/// A contiguous series of integer loads followed by their stores is a snapshot, even
/// when the caller supplied overlapping pointers. Keep *all* vector reads before the
/// first write. A Copy would need a disjointness proof here.
fn widen_snapshots(f: &mut Func) -> bool {
    fn load(i: &Inst) -> Option<(VReg, VReg, i32, u8)> {
        match *i {
            Inst::Load(Mem::Int(w @ (1 | 2 | 4 | 8), _), v, base, off) => Some((v, base, off, w)),
            _ => None,
        }
    }

    let mut uses = Vec::new();
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut edits = Vec::new();
        let insts = &f.blocks[bi].insts;
        for (st, i) in insts.iter().enumerate() {
            let Inst::Store(Mem::Int(_, _), dst, dst_off, first) = *i else { continue };
            if st < 2 || load(&insts[st - 1]).is_none() {
                continue;
            }
            // Find the load read by the first store. Earlier unrelated loads can stay.
            let Some(start) = (0..st)
                .rev()
                .take_while(|&j| matches!(insts[j], Inst::Load(Mem::Int(..), ..) | Inst::LoadX(Mem::Int(..), ..)))
                .find(|&j| matches!(insts[j], Inst::Load(_, v, ..) | Inst::LoadX(_, v, ..) if v == first))
            else {
                continue;
            };
            let n = st - start;
            if n < 2 || n > insts.len() - st {
                continue;
            }
            let Some((_, src, _, _)) = load(&insts[start + 1]) else { continue };
            // addr_modes can fold the first access of a materialised base into [a+b].
            let first_load = match insts[start] {
                Inst::LoadX(Mem::Int(w @ (1 | 2 | 4 | 8), _), v, a, b, 0, off) if start > 0 => {
                    let Inst::IBin(IOp::Add, IntTy { bits: 64, .. }, d, x, y) = insts[start - 1] else { continue };
                    if d != src || d == a || d == b || !((a, b) == (x, y) || (a, b) == (y, x)) {
                        continue;
                    }
                    (v, src, off, w)
                }
                ref i => match load(i) {
                    Some(field) => field,
                    None => continue,
                },
            };
            let src_off = first_load.2;
            if uses.is_empty() {
                uses = copy_use_counts(f);
            }
            let mut bytes = 0i32;
            for k in 0..n {
                let field = if k == 0 { Some(first_load) } else { load(&insts[start + k]) };
                let Some((v, base, off, w)) = field else { break };
                if base != src
                    || src_off.checked_add(bytes) != Some(off)
                    || v == src
                    || v == dst
                    || uses[v.0 as usize] != 1
                    || !matches!(insts[st+k],
                        Inst::Store(Mem::Int(width, _), db, doff, val)
                        if width == w && db == dst && val == v && dst_off.checked_add(bytes) == Some(doff))
                {
                    break;
                }
                let Some(end) = bytes.checked_add(i32::from(w)) else { break };
                bytes = end;
                if k + 1 == n && bytes % 16 == 0 {
                    edits.push((start, st, src, src_off, dst, dst_off, bytes));
                }
            }
        }
        if edits.is_empty() {
            continue;
        }
        changed = true;
        let mut old = std::mem::take(&mut f.blocks[bi].insts).into_iter();
        let mut pos = std::mem::take(&mut f.blocks[bi].pos);
        if !pos.is_empty() {
            pos.resize(old.len(), 0);
        }
        let mut next = Vec::with_capacity(old.len());
        let mut positions = Vec::with_capacity(pos.len());
        let mut cursor = 0;
        for (start, st, src, so, dst, doff, bytes) in edits {
            next.extend(old.by_ref().take(start - cursor));
            if !pos.is_empty() {
                positions.extend_from_slice(&pos[cursor..start]);
            }
            let mut stores = Vec::new();
            for off in (0..bytes).step_by(16) {
                let v = f.vreg(Cls::V128);
                next.push(Inst::VLoad(v, src, so + off));
                stores.push(Inst::VStore(dst, doff + off, v));
                if !pos.is_empty() {
                    positions.push(pos[start]);
                }
            }
            if !pos.is_empty() {
                positions.resize(positions.len() + stores.len(), pos[st]);
            }
            next.extend(stores);
            cursor = st + (st - start);
            old.by_ref().nth(cursor - start - 1);
        }
        next.extend(old);
        if !pos.is_empty() {
            positions.extend_from_slice(&pos[cursor..]);
        }
        f.blocks[bi].insts = next;
        f.blocks[bi].pos = positions;
    }
    changed
}

/// Field-wise copies become one `Copy`: in one block, loads from one base whose values only go
/// to stores at the same distance from another base, covering a contiguous byte range of at least
/// 16 bytes, are one copy of that range at the last store (LLVM gets there with the SLP
/// vectorizer and memcpyopt). A derived `Clone` of a struct of `Copy` fields (an app's reconcile
/// `MirrorEntry`, 208 bytes: 49 scalar stores and as many loads) is copied in 16-byte moves, and
/// the copy is what slot forwarding and coalescing join along. Kept apart: ranges that may
/// overlap each other, a write in between that may touch either range, a read in between that
/// may see the destination's bytes early, calls and other effects in between, and a base address
/// redefined in between.
pub fn merge_copy_runs(f: &mut Func) -> bool {
    merge_copy_runs_with_scan(f, None)
}

pub fn merge_copy_runs_with_scan(f: &mut Func, initial_scan: Option<&SlotScan>) -> bool {
    let _timer = pass_timer(SLOT_OPTS);
    const NONE: u32 = u32::MAX;
    // A run is two fields at least: no block with two stores or copies, nothing to scan.
    if !f.blocks.iter().any(|b| {
        b.insts.iter().filter(|i| matches!(i, Inst::Store(..) | Inst::VStore(..) | Inst::Copy(..))).take(2).count() == 2
    }) {
        return false;
    }
    // slot_scan adds displacements along single-def chains, then adds a read's
    // offset and size (at most u32::MAX together). For extreme immediates,
    // give it the equivalent subtraction, which it treats as an opaque use.
    // Other slots and their runs can still be analysed normally.
    let safe_step = (i64::MAX as u64 - u64::from(u32::MAX)) / f.vregs.len().max(1) as u64;
    let extreme_add = |i: &Inst| matches!(i, Inst::IBinI(IOp::Add, _, _, _, k) if k.unsigned_abs() > safe_step);
    let fresh;
    let sc = if !f.slots.is_empty() && f.blocks.iter().any(|b| b.insts.iter().any(extreme_add)) {
        let mut scan_input = f.clone();
        for i in scan_input.blocks.iter_mut().flat_map(|b| &mut b.insts).filter(|i| extreme_add(i)) {
            if let Inst::IBinI(op, _, _, _, k) = i {
                *op = IOp::Sub;
                *k = k.wrapping_neg();
            }
        }
        fresh = slot_scan(&scan_input);
        &fresh
    } else if let Some(sc) = initial_scan {
        sc
    } else {
        fresh = slot_scan(f);
        &fresh
    };
    let nuse = copy_use_counts(f);
    // Fields copied as a mix of scalars and block copies into a stack slot. A 32-bit add
    // of a slot address is no address of that slot (slot_scan follows adds of any width).
    let mixed = !f.slots.is_empty() && (!relax_backend::stats::opt_env_off("-mixedptr") || f.slots.len() >= 2)
        && !relax_backend::stats::opt_env_off("-mixedcopy")
        && has_copy(f)
        && !f.blocks.iter().any(|b| b.insts.iter().any(|i| {
            matches!(*i, Inst::IBinI(IOp::Add, ty, d, _, _) if ty.bits != 64 && sc.vs[d.0 as usize].0 != NONE)
        }));
    // (base, offset, length) of two accesses: may they share a byte?
    let place = |v: VReg| -> (u32, i64) { sc.vs[v.0 as usize] };
    let may_overlap = |a: VReg, ao: i64, al: i64, b: VReg, bo: i64, bl: i64| -> bool {
        if al <= 0 || bl <= 0 {
            return false;
        }
        if a == b {
            return ao < bo + bl && bo < ao + al;
        }
        let ((sa, pa), (sb, pb)) = (place(a), place(b));
        match (sa != NONE, sb != NONE) {
            (true, true) if sa != sb => false,
            (true, true) => {
                let (Some(a), Some(b)) = (pa.checked_add(ao), pb.checked_add(bo)) else { return true };
                let (Some(ae), Some(be)) = (a.checked_add(al), b.checked_add(bl)) else { return true };
                a < be && b < ae
            }
            // a slot whose address goes nowhere else is not behind another pointer
            (true, false) => sc.esc[sa as usize],
            (false, true) => sc.esc[sb as usize],
            (false, false) => true,
        }
    };
    let vw = |f: &Func, v: VReg| vec_bytes(&f.vregs, v);
    let mut any = false;
    for bi in 0..f.blocks.len() {
        if mixed && f.blocks[bi].insts.iter().any(|i| matches!(i, Inst::Copy(..))) && merge_mixed_copy_runs(f, bi, sc, &nuse) {
            // (the block's other runs wait for the next call: its instructions moved)
            any = true;
            continue;
        }
        // (store index, load index, src base, src off, dst base, dst off, len)
        let mut pairs: Vec<(usize, usize, VReg, i64, VReg, i64, i64)> = Vec::new();
        {
            let b = &f.blocks[bi];
            let mut ld: FxHashMap<u32, (usize, VReg, i64, i64)> = FxHashMap::default();
            for (ii, i) in b.insts.iter().enumerate() {
                let st = match *i {
                    Inst::Store(m, base, o, v) => Some((base, o as i64, mem_size(m) as i64, v)),
                    Inst::VStore(base, o, v) => Some((base, o as i64, vw(f, v), v)),
                    _ => None,
                };
                if let Some((db, dof, n, v)) = st {
                    if let Some(&(li, sb, sof, ln)) = ld.get(&v.0) {
                        if ln == n && sb != db {
                            pairs.push((ii, li, sb, sof, db, dof, n));
                        }
                    }
                }
                match *i {
                    Inst::Load(m, d, base, o) => { ld.insert(d.0, (ii, base, o as i64, mem_size(m) as i64)); }
                    Inst::VLoad(d, base, o) => { ld.insert(d.0, (ii, base, o as i64, vw(f, d))); }
                    _ => for_defs(i, |d| { ld.remove(&d.0); }),
                }
            }
        }
        if pairs.len() < 2 {
            continue;
        }
        // groups by (src base, dst base, distance), runs of touching ranges in source order
        pairs.sort_by_key(|p| (p.2.0, p.4.0, p.5 - p.3, p.3));
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for k in 0..pairs.len() {
            let p = pairs[k];
            let joins = runs.last().is_some_and(|r| {
                let q = pairs[*r.last().unwrap()];
                q.2 == p.2 && q.4 == p.4 && q.5 - q.3 == p.5 - p.3 && q.3 + q.6 == p.3
            });
            if joins {
                runs.last_mut().unwrap().push(k);
            } else {
                runs.push(vec![k]);
            }
        }
        let mut edits: Vec<(Vec<usize>, Vec<usize>, usize, VReg, i64, VReg, i64, i64)> = Vec::new();
        let mut taken: FxHashSet<usize> = FxHashSet::default();
        'run: for r in &runs {
            let (sb, so, db, dof) = (pairs[r[0]].2, pairs[r[0]].3, pairs[r[0]].4, pairs[r[0]].5);
            let len: i64 = r.iter().map(|&k| pairs[k].6).sum();
            if r.len() < 2 || len < 16 || may_overlap(sb, so, len, db, dof, len) {
                continue;
            }
            let stores: Vec<usize> = r.iter().map(|&k| pairs[k].0).collect();
            let loads: Vec<usize> = r.iter().map(|&k| pairs[k].1).collect();
            if stores.iter().chain(&loads).any(|x| taken.contains(x)) {
                continue;
            }
            let lo = *stores.iter().chain(&loads).min().unwrap();
            let at = *stores.iter().max().unwrap();
            let b = &f.blocks[bi];
            for ii in lo..=at {
                if stores.contains(&ii) || loads.contains(&ii) {
                    continue;
                }
                let i = &b.insts[ii];
                let mut redef = false;
                for_defs(i, |d| redef |= d == sb || d == db);
                if redef {
                    continue 'run;
                }
                let bad = match *i {
                    Inst::Load(m, _, base, o) => may_overlap(base, o as i64, mem_size(m) as i64, db, dof, len),
                    Inst::VLoad(d, base, o) => may_overlap(base, o as i64, vw(f, d), db, dof, len),
                    Inst::LoadX(..) | Inst::VLoadX(..) => true,
                    Inst::Store(m, base, o, _) => { let n = mem_size(m) as i64; may_overlap(base, o as i64, n, db, dof, len) || may_overlap(base, o as i64, n, sb, so, len) }
                    Inst::VStore(base, o, v) => { let n = vw(f, v); may_overlap(base, o as i64, n, db, dof, len) || may_overlap(base, o as i64, n, sb, so, len) }
                    Inst::Copy(d, s2, n) => { let n = n as i64; may_overlap(d, 0, n, db, dof, len) || may_overlap(d, 0, n, sb, so, len) || may_overlap(s2, 0, n, db, dof, len) }
                    ref other => !relax_backend::passes::is_pure(other),
                };
                if bad {
                    continue 'run;
                }
            }
            // loads whose value goes only to its store go; the others stay
            let dead_loads: Vec<usize> = r.iter().filter(|&&k| {
                let (Inst::Store(_, _, _, v) | Inst::VStore(_, _, v)) = b.insts[pairs[k].0] else { return false };
                nuse[v.0 as usize] == 1
            }).map(|&k| pairs[k].1).collect();
            taken.extend(stores.iter().copied());
            taken.extend(loads.iter().copied());
            edits.push((stores, dead_loads, at, sb, so, db, dof, len));
        }
        if edits.is_empty() {
            continue;
        }
        // rebuild the block: the run's last store becomes the copy (with its address adds)
        let old_i = std::mem::take(&mut f.blocks[bi].insts);
        let old_p = std::mem::take(&mut f.blocks[bi].pos);
        let had_pos = !old_p.is_empty();
        let mut drop_at = vec![false; old_i.len()];
        let mut copy_at: FxHashMap<usize, (VReg, i64, VReg, i64, i64)> = FxHashMap::default();
        for (stores, dead, at, sb, so, db, dof, len) in &edits {
            for &x in stores.iter().chain(dead.iter()) {
                drop_at[x] = true;
            }
            copy_at.insert(*at, (*sb, *so, *db, *dof, *len));
        }
        let (mut ni, mut np) = (Vec::with_capacity(old_i.len()), Vec::with_capacity(old_p.len()));
        for (ii, i) in old_i.into_iter().enumerate() {
            let p = old_p.get(ii).copied().unwrap_or(0);
            if let Some(&(sb, so, db, dof, len)) = copy_at.get(&ii) {
                let mut addr = |base: VReg, o: i64, ni: &mut Vec<Inst>, np: &mut Vec<u64>| -> VReg {
                    if o == 0 {
                        return base;
                    }
                    let a = f.vreg(Cls::I);
                    ni.push(Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, a, base, o));
                    np.push(p);
                    a
                };
                let s2 = addr(sb, so, &mut ni, &mut np);
                let d = addr(db, dof, &mut ni, &mut np);
                ni.push(Inst::Copy(d, s2, len as u32));
                np.push(p);
                continue;
            }
            if drop_at[ii] {
                continue;
            }
            ni.push(i);
            np.push(p);
        }
        f.blocks[bi].insts = ni;
        f.blocks[bi].pos = if had_pos { np } else { Vec::new() };
        any = true;
    }
    any
}

/// Merge contiguous scalar and block copies into a private destination. A source may be a
/// slot or a pointer whose root stays invariant until the last piece. Slot-to-slot runs
/// must fill the destination. Only pointer sources can fill a subslot payload.
fn merge_mixed_copy_runs(f: &mut Func, bi: usize, sc: &SlotScan, nuse: &[u32]) -> bool {
    const NONE: u32 = u32::MAX;
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum SrcKey { Slot(u32), Ptr(u32) }
    struct Seg { at: usize, load: Option<usize>, src: SrcKey, so: i64, sb: u32, dof: i64, delta: i64, end: i64 }
    let allow_ptr = !relax_backend::stats::opt_env_off("-mixedptr");
    let place = |v: VReg| -> (u32, i64) { sc.vs.get(v.0 as usize).copied().unwrap_or((NONE, 0)) };
    let vw = |v: VReg| vec_bytes(&f.vregs, v);
    let mut segs: Vec<Seg> = Vec::new();
    let b = &f.blocks[bi];
    let mut blk_defs: FxHashMap<u32, u32> = FxHashMap::default();
    for i in &b.insts {
        for_defs(i, |d| *blk_defs.entry(d.0).or_default() += 1);
    }
    let mut seen_def = FxHashSet::default();
    let mut ptr_base = FxHashMap::default();
    let resolve_ptr = |bases: &FxHashMap<u32, (VReg, i64)>, v: VReg| bases.get(&v.0).copied().unwrap_or((v, 0));
    let resolve_src = |bases: &FxHashMap<u32, (VReg, i64)>, base: VReg, offset: i64| {
        let (s, so) = place(base);
        if s != NONE { Some((SrcKey::Slot(s), so.checked_add(offset)?)) }
        else if allow_ptr {
            let (root, so) = resolve_ptr(bases, base);
            Some((SrcKey::Ptr(root.0), so.checked_add(offset)?))
        } else { None }
    };
    let mut ld: FxHashMap<u32, (usize, SrcKey, i64, i64)> = FxHashMap::default();
    let mut push_seg = |at, load, src, so, dst, dof, len| {
        let (sb, pb) = place(dst);
        if sb != NONE && !sc.esc[sb as usize] && src != SrcKey::Slot(sb) && len > 0 {
            let Some(dof) = pb.checked_add(dof) else { return };
            let (Some(delta), Some(end)) = (dof.checked_sub(so), so.checked_add(len)) else { return };
            if dof.checked_add(len).is_some() {
                segs.push(Seg { at, load, src, so, sb, dof, delta, end });
            }
        }
    };
    for (ii, i) in b.insts.iter().enumerate() {
        let st = match *i {
            Inst::Store(m, base, o, v) => Some((base, o as i64, mem_size(m) as i64, v)),
            Inst::VStore(base, o, v) => Some((base, o as i64, vw(v), v)),
            _ => None,
        };
        if let Some((db, dof, n, v)) = st {
            if let Some(&(li, src, so, ln)) = ld.get(&v.0) {
                if ln == n {
                    push_seg(ii, Some(li), src, so, db, dof, n);
                }
            }
        }
        // Capture the source at the load: an address register can be reassigned before the store.
        for_defs(i, |d| { ld.remove(&d.0); });
        match *i {
            Inst::Load(_, d, base, o) | Inst::VLoad(d, base, o) => {
                if let Some((src, so)) = resolve_src(&ptr_base, base, i64::from(o)) {
                    let len = if let Inst::Load(m, ..) = *i { i64::from(mem_size(m)) } else { vw(d) };
                    ld.insert(d.0, (ii, src, so, len));
                }
            }
            Inst::Copy(d, s, n) => {
                if let Some((src, so)) = resolve_src(&ptr_base, s, 0) {
                    push_seg(ii, None, src, so, d, 0, i64::from(n));
                }
            }
            Inst::Mov(d, a) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, a, _) if allow_ptr => {
                let ready = !blk_defs.contains_key(&a.0) || (blk_defs.get(&a.0) == Some(&1) && seen_def.contains(&a.0));
                if ready && place(d).0 == NONE && place(a).0 == NONE && blk_defs.get(&d.0) == Some(&1) {
                    let (root, base) = resolve_ptr(&ptr_base, a);
                    let k = if let Inst::IBinI(_, _, _, _, k) = *i { k } else { 0 };
                    if let Some(off) = base.checked_add(k) {
                        ptr_base.insert(d.0, (root, off));
                    }
                }
            }
            _ => {}
        }
        for_defs(i, |d| { seen_def.insert(d.0); });
    }
    if segs.len() < 2 || !segs.iter().any(|s| s.load.is_none()) {
        return false;
    }
    segs.sort_by_key(|s| (s.src, s.sb, s.delta, s.so));
    // does the access [base + o, +n) share a byte with [slot + so, +len)?
    let hits = |base: VReg, o: i64, n: i64, slot: u32, so: i64, len: i64| -> bool {
        let (s, p) = place(base);
        if s == NONE { return sc.esc[slot as usize]; }
        if s != slot { return false; }
        let Some(start) = p.checked_add(o) else { return true };
        let (Some(end), Some(limit)) = (start.checked_add(n), so.checked_add(len)) else { return true };
        start < limit && so < end
    };
    let mut taken = FxHashSet::default();
    let mut drop = FxHashSet::default();
    let mut edits = FxHashMap::default();
    let mut k = 0;
    while k < segs.len() {
        let mut e = k + 1;
        while e < segs.len() && (segs[e].src, segs[e].sb, segs[e].delta) == (segs[k].src, segs[k].sb, segs[k].delta)
            && segs[e - 1].end == segs[e].so {
            e += 1;
        }
        let r = &segs[k..e];
        k = e;
        let (src, so, sb, dof) = (r[0].src, r[0].so, r[0].sb, r[0].dof);
        let end = r.last().unwrap().end;
        let Some(len) = end.checked_sub(so) else { continue };
        let size = i64::from(f.slots[sb as usize].size);
        if r.len() < 2 || !r.iter().any(|s| s.load.is_none())
            || dof < 0 || !dof.checked_add(len).is_some_and(|end| end <= size)
            || !((dof == 0 && len == size) || (matches!(src, SrcKey::Ptr(_)) && len >= 32)) {
            continue;
        }
        if let SrcKey::Slot(sa) = src {
            if so < 0 || end > i64::from(f.slots[sa as usize].size) { continue; }
        }
        let pieces: FxHashSet<_> = r.iter().flat_map(|s| Some(s.at).into_iter().chain(s.load)).collect();
        if !taken.is_disjoint(&pieces) { continue; }
        let lo = r.iter().map(|s| s.load.unwrap_or(s.at)).min().unwrap();
        let at = r.iter().map(|s| s.at).max().unwrap();
        if let SrcKey::Ptr(root) = src {
            // A load belonging to the run may itself overwrite the root.
            if b.insts[lo..=at].iter().any(|i| {
                let mut hit = false;
                for_defs(i, |d| hit |= d.0 == root);
                hit
            }) { continue; }
        }
        let write_ok = |base, o, n| !hits(base, o, n, sb, dof, len) && match src {
            SrcKey::Slot(sa) => !hits(base, o, n, sa, so, len),
            SrcKey::Ptr(_) => { let ds = place(base).0; ds != NONE && !sc.esc[ds as usize] }
        };
        let clear = (lo..=at).filter(|ii| !pieces.contains(ii)).all(|ii| match b.insts[ii] {
            Inst::Load(m, _, base, o) => !hits(base, o as i64, mem_size(m) as i64, sb, dof, len),
            Inst::VLoad(d, base, o) => !hits(base, o as i64, vw(d), sb, dof, len),
            Inst::Store(m, base, o, _) => write_ok(base, o as i64, mem_size(m) as i64),
            Inst::VStore(base, o, v) => write_ok(base, o as i64, vw(v)),
            Inst::Copy(d, s, n) => write_ok(d, 0, n as i64) && !hits(s, 0, n as i64, sb, dof, len),
            Inst::LoadX(..) | Inst::VLoadX(..) | Inst::StorageDead(..) => false,
            ref other => relax_backend::passes::is_pure(other),
        });
        if !clear {
            continue;
        }
        taken.extend(pieces);
        drop.extend(r.iter().map(|s| s.at));
        drop.extend(r.iter().filter_map(|s| s.load).filter(|&li| {
            matches!(b.insts[li], Inst::Load(_, v, ..) | Inst::VLoad(v, ..) if nuse[v.0 as usize] == 1)
        }));
        edits.insert(at, (src, so, sb, dof, len));
    }
    if edits.is_empty() {
        return false;
    }
    let old_i = std::mem::take(&mut f.blocks[bi].insts);
    let old_p = std::mem::take(&mut f.blocks[bi].pos);
    let had_pos = !old_p.is_empty();
    let (mut ni, mut np) = (Vec::with_capacity(old_i.len()), Vec::with_capacity(old_p.len()));
    for (ii, i) in old_i.into_iter().enumerate() {
        let p = old_p.get(ii).copied().unwrap_or(0);
        if let Some(&(src, so, sb, dof, len)) = edits.get(&ii) {
            let mut addr = |key, off| {
                let base = match key {
                    SrcKey::Ptr(root) => VReg(root),
                    SrcKey::Slot(s) => {
                        let v = f.vreg(Cls::I);
                        ni.push(Inst::SlotAddr(v, s));
                        v
                    }
                };
                if off == 0 { return base; }
                let v = f.vreg(Cls::I);
                ni.push(Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, v, base, off));
                v
            };
            let from = addr(src, so);
            let dst = addr(SrcKey::Slot(sb), dof);
            ni.push(Inst::Copy(dst, from, len as u32));
            np.resize(ni.len(), p);
            continue;
        }
        if drop.contains(&ii) {
            continue;
        }
        ni.push(i);
        np.push(p);
    }
    f.blocks[bi].insts = ni;
    f.blocks[bi].pos = if had_pos { np } else { Vec::new() };
    true
}

#[cfg(test)]
mod mixed_copy_tests {
    use super::*;
    const U64: IntTy = IntTy { bits: 64, signed: false };
    const M8: Mem = Mem::Int(8, false);

    fn destination(size: u32) -> (Func, VReg, VReg, VReg) {
        let mut f = Func::new("mixed_copy".into(), 0);
        let (p, other, dst) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, other]);
        let s = f.slot(size, 8);
        f.block();
        f.blocks[0].insts.push(Inst::SlotAddr(dst, s));
        f.blocks[0].term = Term::Ret(vec![]);
        (f, p, other, dst)
    }

    fn payload(intervening: impl FnOnce(VReg, VReg, VReg) -> Option<Inst>) -> (Func, VReg, VReg) {
        let (mut f, p, other, dst) = destination(152);
        let mut fields = Vec::new();
        for (off, bytes) in [(64, 8), (96, 4), (100, 4)] {
            let v = f.vreg(Cls::I);
            let m = Mem::Int(bytes, false);
            fields.extend([Inst::Load(m, v, p, off), Inst::Store(m, dst, 8 + off, v)]);
        }
        let one = f.vreg(Cls::I);
        fields.push(Inst::Iconst(one, 1));
        fields.extend(intervening(p, other, one));
        for (off, bytes) in [(0, 32), (32, 32), (72, 24), (104, 40)] {
            let (src, to) = (f.vreg(Cls::I), f.vreg(Cls::I));
            fields.extend([Inst::IBinI(IOp::Add, U64, src, p, off),
                Inst::IBinI(IOp::Add, U64, to, dst, off + 8), Inst::Copy(to, src, bytes)]);
        }
        fields.push(Inst::Store(M8, dst, 0, one));
        f.blocks[0].insts.extend(fields);
        f.blocks[0].pos = (1..=f.blocks[0].insts.len() as u64).collect();
        (f, p, dst)
    }

    #[test]
    fn merge_mixed_copy_runs_merges_ptr_source_into_subslot_payload() {
        let (mut f, p, tag) = payload(|_, _, _| None);
        assert!(merge_copy_runs(&mut f));
        f.verify().unwrap();
        let sc = slot_scan(&f);
        let insts = &f.blocks[0].insts;
        let copies: Vec<_> = insts.iter().filter_map(|i| match *i {
            Inst::Copy(d, s, n) => Some((sc.vs[d.0 as usize], s, n)), _ => None,
        }).collect();
        assert_eq!(copies, [((0, 8), p, 144)]);
        assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::VLoad(..))));
        assert!(matches!(insts.last(), Some(Inst::Store(M8, d, 0, _)) if *d == tag));
        assert_eq!(insts.len(), f.blocks[0].pos.len());
    }

    #[test]
    fn merge_mixed_copy_runs_rejects_intervening_aliasing_store_for_ptr_source() {
        let (mut f, _, _) = payload(|_, other, v| Some(Inst::Store(M8, other, 0, v)));
        assert!(!merge_copy_runs(&mut f));
    }

    #[test]
    fn merge_mixed_copy_runs_rejects_redefined_ptr_root() {
        let (mut f, _, _) = payload(|p, _, _| Some(Inst::IBinI(IOp::Add, U64, p, p, 32)));
        assert!(!merge_copy_runs(&mut f));
    }

    #[test]
    fn merge_mixed_copy_runs_rejects_ptr_base_redefined_between_load_and_store() {
        let (mut f, p0, p1, dst) = destination(40);
        let v = f.vreg(Cls::I);
        f.blocks[0].insts.extend([Inst::Load(M8, v, p0, 32), Inst::Mov(p0, p1),
            Inst::Store(M8, dst, 32, v), Inst::Copy(dst, p1, 32)]);
        assert!(!merge_copy_runs(&mut f), "the load used p0 before it was reassigned");
    }

    #[test]
    fn merge_mixed_copy_runs_rejects_self_redefining_load_of_ptr_root() {
        let (mut f, p, _, dst) = destination(40);
        f.blocks[0].insts.extend([Inst::Copy(dst, p, 32), Inst::Load(M8, p, p, 32), Inst::Store(M8, dst, 32, p)]);
        f.rets.push(Cls::I);
        f.blocks[0].term = Term::Ret(vec![p]);
        assert!(!merge_copy_runs(&mut f), "the retained load overwrites the original source address");
    }
}

#[cfg(test)]
mod rotate_tests {
    use super::*;

    /// `while i < n { s += i; i += 1 }` with the header `i = k; c = i < n; branch c` (b1),
    /// body + latch b2 (`jump b1`); i is read in the body, c only in the header.
    fn counted_loop() -> (Func, VReg, VReg) {
        let mut f = Func::new("rot".into(), 0);
        let n = f.vreg(Cls::I);
        f.params.push(n);
        f.rets.push(Cls::I);
        let (k, i, c, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..4 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Iconst(k, 0), Inst::Iconst(s, 0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::Mov(i, k), Inst::ICmp(Cond::Lt, false, c, i, n)];
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks[2].insts = vec![Inst::IBin(IOp::Add, U64T, s, s, i), Inst::IBinI(IOp::Add, U64T, k, i, 1)];
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret(vec![s]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        (f, i, c)
    }
    const U64T: IntTy = IntTy { bits: 64, signed: false };

    #[test]
    fn rotation_keeps_a_header_value_the_body_reads() {
        let (mut f, i, c) = counted_loop();
        // a counted build's counts: one entry, 100 iterations
        for (b, n) in [1.0, 101.0, 100.0, 1.0].into_iter().enumerate() {
            f.blocks[b].count = n;
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the header runs on entry only now, the latch's copy of its test each iteration
        assert_eq!((f.blocks[1].count, f.blocks[2].count), (1.0, 100.0), "the rotated header keeps only its entries' count");
        // the latch runs the test itself: i keeps its vreg (the body reads it), c gets a fresh one
        let l = &f.blocks[2];
        assert!(matches!(l.term, Term::Branch(c2, 2, 3) if c2 != c));
        assert!(matches!(l.insts[2], Inst::Mov(d, _) if d == i));
        assert!(matches!(l.insts[3], Inst::ICmp(Cond::Lt, false, _, a, _) if a == i));
        // the header is unchanged (the entry still runs it)
        assert!(matches!(f.blocks[1].term, Term::Branch(c1, 2, 3) if c1 == c));
    }

    /// `while n != 0 { n -= 1; if skip(n) { continue } work }`: the skip branch's false edge
    /// goes to the header; it gets its own copy of the header's test.
    #[test]
    fn rotation_gives_a_branch_latch_its_own_test() {
        let mut f = Func::new("rotb".into(), 0);
        let n0 = f.vreg(Cls::I);
        f.params.push(n0);
        f.rets.push(Cls::I);
        let (n, c, s, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Mov(n, n0), Inst::Iconst(k, 0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmpI(Cond::Ne, false, c, n, 0)];
        f.blocks[1].term = Term::Branch(c, 2, 4);
        f.blocks[2].insts = vec![Inst::IBinI(IOp::Sub, U64T, n, n, 1), Inst::ICmpI(Cond::Eq, false, s, n, 7)];
        f.blocks[2].term = Term::Branch(s, 3, 1);
        f.blocks[3].insts = vec![Inst::IBinI(IOp::Add, U64T, k, k, 1)];
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret(vec![k]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the skip block's false edge goes to a block of its own that tests n again
        let li = f.blocks.iter().position(|b| matches!(b.insts.last(), Some(Inst::ICmpI(Cond::Eq, _, _, _, 7)))).unwrap();
        let Term::Branch(_, _, t) = f.blocks[li].term else { panic!("latch branch") };
        assert!(matches!(f.blocks[t as usize].insts[..], [Inst::ICmpI(Cond::Ne, false, _, x, 0)] if x == n));
        assert_eq!(f.blocks.iter().filter(|b| b.term.succs().any(|x| x == t)).count(), 1);
        assert!(matches!(f.blocks[t as usize].term, Term::Branch(..)));
    }

    /// inflate's block loop: the header picks a fast or a slow refill, both in the loop, and the
    /// exit is further down. A copy of that test in the latch would enter the loop at both refills
    /// (two entries: no natural loop); the header stays the loop's one entry.
    #[test]
    fn rotation_keeps_a_header_that_does_not_exit() {
        let mut f = Func::new("rotin".into(), 0);
        let n0 = f.vreg(Cls::I);
        f.params.push(n0);
        f.rets.push(Cls::I);
        let (n, c, e) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..6 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Mov(n, n0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmpI(Cond::Ge, false, c, n, 8)];
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks[2].insts = vec![Inst::IBinI(IOp::Sub, U64T, n, n, 8)];
        f.blocks[2].term = Term::Jump(4);
        f.blocks[3].insts = vec![Inst::IBinI(IOp::Sub, U64T, n, n, 1)];
        f.blocks[3].term = Term::Jump(4);
        f.blocks[4].insts = vec![Inst::ICmpI(Cond::Eq, false, e, n, 0)];
        f.blocks[4].term = Term::Branch(e, 5, 1);
        f.blocks[5].term = Term::Ret(vec![n]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // nothing but the header branches to the refills
        for t in [2u32, 3] {
            let into: Vec<usize> = (0..f.blocks.len()).filter(|&b| f.blocks[b].term.succs().any(|x| x == t)).collect();
            assert_eq!(into.len(), 1, "b{} entered from {:?}", t, into);
            assert!(matches!(f.blocks[into[0]].insts[..], [Inst::ICmpI(Cond::Ge, false, _, x, 8)] if x == n));
        }
    }

    /// `for x in xs { if x == k { for i in 0..m { .. } } }`: the inner header's exit goes back to
    /// the outer header, so the outer rotation first gives it a block of its own (a copy of the
    /// outer test). That block is outside the inner loop: the inner latch still gets its test.
    #[test]
    fn rotation_reaches_an_inner_loop_whose_header_is_an_outer_latch() {
        let mut f = Func::new("rotn".into(), 0);
        let (p0, end, k, m) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p0, end, k, m]);
        f.rets.push(Cls::I);
        let (p, c1, x, c2, i, c3, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..7 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Mov(p, p0), Inst::Iconst(s, 0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmp(Cond::Eq, false, c1, p, end)];
        f.blocks[1].term = Term::Branch(c1, 6, 2);
        f.blocks[2].insts = vec![Inst::IBinI(IOp::Add, U64T, p, p, 8), Inst::Load(Mem::Int(8, false), x, p, -8), Inst::ICmp(Cond::Eq, false, c2, x, k)];
        f.blocks[2].term = Term::Branch(c2, 3, 1);
        f.blocks[3].insts = vec![Inst::Iconst(i, 0)];
        f.blocks[3].term = Term::Jump(4);
        f.blocks[4].insts = vec![Inst::ICmp(Cond::Lt, false, c3, i, m)];
        f.blocks[4].term = Term::Branch(c3, 5, 1);
        f.blocks[5].insts = vec![Inst::IBin(IOp::Add, U64T, s, s, i), Inst::IBinI(IOp::Add, U64T, i, i, 1)];
        f.blocks[5].term = Term::Jump(4);
        f.blocks[6].term = Term::Ret(vec![s]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the inner body ends in its own `i < m` test: back into itself, or out to the outer test
        let body = f.blocks.iter().position(|b| matches!(b.insts.first(), Some(Inst::IBin(IOp::Add, _, d, _, _)) if *d == s)).unwrap();
        let Term::Branch(c, t, e) = f.blocks[body].term else { panic!("inner latch not rotated: {:?}", f.blocks[body].term) };
        assert_eq!(t as usize, body);
        assert!(matches!(f.blocks[body].insts.last(), Some(Inst::ICmp(Cond::Lt, false, d, a, b)) if *d == c && *a == i && *b == m));
        assert!(matches!(f.blocks[e as usize].insts[..], [Inst::ICmp(Cond::Eq, false, _, a, b)] if a == p && b == end));
    }

    /// `for x in xs { if x == k { continue } s += x }` with the continue on the test's TRUE edge: it
    /// gets its own copy of the header test, so it stays inside the rotated loop
    #[test]
    fn rotation_gives_a_true_edge_continue_its_own_header_test() {
        let mut f = Func::new("rotc".into(), 0);
        let (p0, end, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p0, end, k]);
        f.rets.push(Cls::I);
        let (p, c1, x, c2, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Mov(p, p0), Inst::Iconst(s, 0)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmp(Cond::Eq, false, c1, p, end)];
        f.blocks[1].term = Term::Branch(c1, 4, 2);
        f.blocks[2].insts = vec![Inst::IBinI(IOp::Add, U64T, p, p, 8), Inst::Load(Mem::Int(8, false), x, p, -8), Inst::ICmp(Cond::Eq, false, c2, x, k)];
        f.blocks[2].term = Term::Branch(c2, 1, 3);
        f.blocks[3].insts = vec![Inst::IBin(IOp::Add, U64T, s, s, x)];
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret(vec![s]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // no edge goes back to the original header any more: the continue reaches a block of its
        // own that runs the `p == end` test and branches to the exit or straight into the body
        let header = f.blocks.iter().position(|b| matches!(b.insts[..], [Inst::ICmp(Cond::Eq, false, d, _, _)] if d == c1)).unwrap();
        let body = f.blocks.iter().position(|b| matches!(b.insts.last(), Some(Inst::ICmp(Cond::Eq, false, d, _, _)) if *d == c2)).unwrap();
        let Term::Branch(_, t, e) = f.blocks[body].term else { panic!() };
        assert_ne!(t as usize, header, "the continue still jumps to the original header");
        assert!(matches!(f.blocks[t as usize].insts[..], [Inst::ICmp(Cond::Eq, false, _, a, b)] if a == p && b == end));
        let Term::Branch(_, et, ee) = f.blocks[t as usize].term else { panic!() };
        assert_eq!(ee as usize, body);
        assert!(matches!(f.blocks[et as usize].term, Term::Ret(_)));
        assert_ne!(e as usize, header);
    }

    /// `if (lo <= hi) & (hi <= len) { a } else { b }`: a branch on x, then one on y; `|` likewise
    #[test]
    fn branch_on_and_or_of_compares_splits() {
        for or in [false, true] {
            let mut f = Func::new("splitbr".into(), 0);
            let (lo, hi, len) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.extend([lo, hi, len]);
            f.rets.push(Cls::I);
            let (x, y, c, r1, r2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            for _ in 0..3 {
                f.block();
            }
            f.blocks[0].insts = vec![Inst::ICmp(Cond::Le, false, x, lo, hi), Inst::ICmp(Cond::Le, false, y, hi, len), Inst::IBin(if or { IOp::Or } else { IOp::And }, U64T, c, x, y)];
            f.blocks[0].term = Term::Branch(c, 1, 2);
            f.blocks[1].insts = vec![Inst::Iconst(r1, 1)];
            f.blocks[1].term = Term::Ret(vec![r1]);
            f.blocks[2].insts = vec![Inst::Iconst(r2, 2)];
            f.blocks[2].term = Term::Ret(vec![r2]);
            for b in &mut f.blocks {
                b.pos = vec![0; b.insts.len()];
            }
            let opts = relax_session::Options::default();
            assert!(relax_backend::passes::split_branch_conditions(&opts, &mut f));
            f.verify().unwrap();
            // the entry tests x alone; its other edge goes to a block testing y alone
            let b0 = &f.blocks[0];
            assert!(!b0.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::And | IOp::Or, ..))));
            let Term::Branch(cx, t0, e0) = b0.term else { panic!() };
            assert_eq!(cx, x);
            let yb = e0;
            assert!(matches!(f.blocks[yb as usize].insts[..], [Inst::ICmp(Cond::Le, false, d, a, b)] if d == y && a == hi && b == len));
            let ret_of = |b: u32| match &f.blocks[b as usize].term { Term::Ret(v) => v[0], _ => panic!() };
            let Term::Branch(cy, ty, ey) = f.blocks[yb as usize].term else { panic!() };
            assert_eq!(cy, y);
            assert_eq!((ret_of(ty), ret_of(ey)), (r1, r2));
            if or {
                // x true -> taken, as `x | y`
                assert!(matches!(b0.insts[0], Inst::ICmp(Cond::Le, ..)));
                assert_eq!(ret_of(t0), r1);
            } else {
                // x negated (`lo > hi` -> not taken), y's block next
                assert!(matches!(b0.insts[0], Inst::ICmp(Cond::Gt, ..)));
                assert_eq!(ret_of(t0), r2);
            }
        }
    }

    /// A signed division's overflow check in a loop: `(b == -1) & (a == MIN)` with `b == -1`
    /// hoisted out (a flag from another block). The branch tests the flag; the block's compare
    /// moves to a new block reached only when the flag holds. A plain value (not a compare's
    /// result) in place of the flag is a bitwise `&` and stays.
    #[test]
    fn branch_on_flag_and_compare_splits() {
        for plain in [false, true] {
            let mut f = Func::new("divcheck".into(), 0);
            let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
            f.params.extend([a, b]);
            f.rets.push(Cls::I);
            let (x, y, c, r1, r2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            for _ in 0..4 {
                f.block();
            }
            f.blocks[0].insts = if plain { vec![Inst::IBinI(IOp::Add, U64T, x, b, 1)] } else { vec![Inst::ICmpI(Cond::Eq, true, x, b, -1)] };
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = vec![Inst::ICmpI(Cond::Eq, true, y, a, i64::MIN), Inst::IBin(IOp::And, U64T, c, x, y)];
            f.blocks[1].term = Term::Branch(c, 2, 3);
            f.blocks[2].insts = vec![Inst::Iconst(r1, 1)];
            f.blocks[2].term = Term::Ret(vec![r1]);
            f.blocks[3].insts = vec![Inst::Iconst(r2, 2)];
            f.blocks[3].term = Term::Ret(vec![r2]);
            for b in &mut f.blocks {
                b.pos = vec![0; b.insts.len()];
            }
            let opts = relax_session::Options::default();
            let changed = relax_backend::passes::split_branch_conditions(&opts, &mut f);
            f.verify().unwrap();
            let b1 = f.blocks.iter().position(|bl| bl.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::And, ..))) || matches!(bl.term, Term::Branch(cv, _, _) if cv == x)).unwrap();
            if plain {
                assert!(!changed && matches!(f.blocks[b1].term, Term::Branch(cv, _, _) if cv == c), "a bitwise & of a plain value is not a branch condition pair");
                continue;
            }
            assert!(changed);
            let ret_of = |b: u32| match &f.blocks[b as usize].term { Term::Ret(v) => v[0], _ => panic!() };
            // the flag first: false -> r2; true -> the block that compares a with MIN
            assert!(f.blocks[b1].insts.is_empty(), "the compare left the flag's block: {:?}", f.blocks[b1].insts);
            let Term::Branch(cx, tx, ex) = f.blocks[b1].term else { panic!() };
            assert_eq!((cx, ret_of(ex)), (x, r2));
            assert!(matches!(f.blocks[tx as usize].insts[..], [Inst::ICmpI(Cond::Eq, true, d, s, k)] if d == y && s == a && k == i64::MIN));
            let Term::Branch(cy, ty, ey) = f.blocks[tx as usize].term else { panic!() };
            assert_eq!((cy, ret_of(ty), ret_of(ey)), (y, r1, r2));
        }
    }
}

#[cfg(test)]
mod merge_slot_addr_tests {
    use super::*;

    #[test]
    fn copied_enum_payload_keeps_its_offset_and_snapshot() {
        let mut f = Func::new("payload".into(), 0);
        let (a, b) = (f.slot(152, 8), f.slot(144, 8));
        let (base, payload, tmp, field, out, value) =
            (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(out);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].insts = vec![
            Inst::SlotAddr(base, a), Inst::SlotAddr(tmp, b),
            Inst::IBinI(IOp::Add, U64, payload, base, 8), Inst::Copy(tmp, payload, 144),
            Inst::IBinI(IOp::Add, U64, field, tmp, 32), Inst::Load(Mem::Int(8, false), value, field, 0),
            Inst::Copy(out, tmp, 144),
        ];
        f.blocks[0].term = Term::Ret(vec![value]);
        let mut dirty = f.clone();
        dirty.blocks[0].insts.insert(4, Inst::Store(Mem::Int(8, false), base, 40, out));
        assert!(!forward_slot_copies(&mut dirty), "the field read needs the pre-store bytes");
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[tmp.0 as usize], (a, 8));
        assert_eq!(scan.vs[field.0 as usize], (a, 40));
        assert_eq!(f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::Copy(..))).count(), 1);
        assert!(!f.blocks[0].insts.iter().any(|i| matches!(i, Inst::SlotAddr(_, slot) if *slot == b)));
        assert_eq!(compact_slots(&mut f), 144);
    }

    /// `x = if c { None } else { Some(*p) }` then `x` moved into `y` and read: lowering /
    /// inlining define y's address on both paths into the merge. One entry definition makes
    /// the move forwardable: the read goes to x and the copy goes.
    #[test]
    fn duplicated_slot_address_is_one_value() {
        let mut f = Func::new("unify".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([p, c]);
        f.rets.push(Cls::I);
        let (x, y) = (f.slot(16, 8), f.slot(16, 8));
        let (ax, ay, k, t) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..4 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::SlotAddr(ax, x)];
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].insts = vec![Inst::Iconst(k, 2), Inst::Store(Mem::Int(4, false), ax, 8, k), Inst::SlotAddr(ay, y)];
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].insts = vec![Inst::Copy(ax, p, 16), Inst::SlotAddr(ay, y)];
        f.blocks[2].term = Term::Jump(3);
        f.blocks[3].insts = vec![Inst::Copy(ay, ax, 16), Inst::Load(Mem::Int(4, false), t, ay, 8)];
        f.blocks[3].term = Term::Ret(vec![t]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        assert!(merge_slot_addr_defs(&mut f));
        f.verify().unwrap();
        let defs: Vec<usize> = f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().filter(move |i| matches!(i, Inst::SlotAddr(d, _) if *d == ay)).map(move |_| bi)).collect();
        assert_eq!(defs, vec![0]);
        assert!(forward_slot_copies(&mut f));
        assert!(!f.blocks[3].insts.iter().any(|i| matches!(i, Inst::Copy(..))));
        // a second pass changes nothing
        assert!(!merge_slot_addr_defs(&mut f));
    }
}

#[cfg(test)]
mod float_identity_tests {
    use super::*;

    /// The identities simplify drops: x * 1.0, x / 1.0, x - 0.0 and x + -0.0 are x; x + 0.0
    /// is not (-0.0 + 0.0 = +0.0) and stays.
    #[test]
    fn exact_float_identities_fold() {
        let opts = relax_session::Options::default();
        for (op, k, folds) in [(FOp::Mul, 1.0f32, true), (FOp::Div, 1.0, true), (FOp::Sub, 0.0, true), (FOp::Add, -0.0, true), (FOp::Add, 0.0, false)] {
            let mut f = Func::new("fid".into(), 0);
            let x = f.vreg(Cls::F32);
            f.params.push(x);
            f.rets.push(Cls::F32);
            let (c, d) = (f.vreg(Cls::F32), f.vreg(Cls::F32));
            f.block();
            f.blocks[0].insts = vec![Inst::Fconst(c, k.to_bits() as u64, false), Inst::FBin(op, false, d, x, c)];
            f.blocks[0].pos = vec![0; 2];
            f.blocks[0].term = Term::Ret(vec![d]);
            simplify(&opts, &mut f, None, true, true);
            f.verify().unwrap();
            let has_op = f.blocks[0].insts.iter().any(|i| matches!(i, Inst::FBin(..)));
            assert_eq!(!has_op, folds, "{op:?} {k}");
        }
    }
}

#[cfg(test)]
mod post_increment_tests {
    use super::*;
    const U64T: IntTy = IntTy { bits: 64, signed: false };

    /// `for e in es { if e.f != 0 { e.g = 1 } }` with es a pointer pair: the element pointer's
    /// accesses move to the cursor (offset - 424 after the step) and the copy goes.
    fn walk(extra_def: bool) -> Func {
        let mut f = Func::new("walk".into(), 0);
        let (start, end) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.extend([start, end]);
        let (x, c, p, t, v, z, one) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks[0].insts = vec![Inst::Mov(x, start), Inst::Iconst(one, 1)];
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts = vec![Inst::ICmp(Cond::Eq, false, c, x, end)];
        f.blocks[1].term = Term::Branch(c, 4, 2);
        f.blocks[2].insts = vec![Inst::Mov(p, x), Inst::Load(Mem::Int(8, false), v, p, 0), Inst::IBinI(IOp::Add, U64T, t, p, 424), Inst::Mov(x, t), Inst::Load(Mem::Int(1, false), z, p, 96)];
        f.blocks[2].term = Term::Branch(z, 3, 1);
        f.blocks[3].insts = vec![Inst::Store(Mem::Int(8, false), p, 8, one)];
        if extra_def {
            f.blocks[3].insts.push(Inst::Mov(x, start));
            f.blocks[3].insts.push(Inst::Store(Mem::Int(8, false), p, 16, one));
        }
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret(vec![]);
        for b in &mut f.blocks {
            b.pos = vec![0; b.insts.len()];
        }
        f
    }

    #[test]
    fn element_pointer_reads_the_cursor() {
        let mut f = walk(false);
        assert!(fold_post_increments(&mut f));
        f.verify().unwrap();
        let x = f.blocks[0].insts.iter().find_map(|i| if let Inst::Mov(d, _) = i { Some(*d) } else { None }).unwrap();
        // the element pointer's copy and the temporary went; the cursor steps in place
        assert!(matches!(f.blocks[2].insts[0], Inst::Load(_, _, b, 0) if b == x));
        assert!(matches!(f.blocks[2].insts[1], Inst::IBinI(IOp::Add, _, d, a, 424) if a == x && d == x));
        assert!(matches!(f.blocks[2].insts[2], Inst::Load(_, _, b, -328) if b == x));
        assert!(matches!(f.blocks[3].insts[0], Inst::Store(_, b, -416, _) if b == x));
    }

    #[test]
    fn cursor_rewritten_before_a_use_keeps_the_pointer() {
        let mut f = walk(true);
        assert!(!fold_post_increments(&mut f));
    }
}

#[cfg(test)]
mod v256_slot_tests {
    use super::tests::fill;
    use super::*;
    use relax_backend::rir_eval::{self, Arg, EvalInput, EvalOutcome};

    /// Bytes the fixture writes at `d`.
    const OUT: usize = 136;

    /// 256-bit values through 32-byte stack slots, from `a` (64 bytes) into `d` (`OUT` bytes):
    /// - slot s: a 256-bit store of `a[..32]` over an older 64-bit store to its third word, read
    ///   back as 256 bits, its upper half, its third word and its lower half (`d[..72]`);
    /// - slot e: 64-bit stores to its upper half, then a 16-byte copy of s below them, read as 256
    ///   bits (`d[72..104]`);
    /// - slot c: a 256-bit store, then slot b (`a[32..48]`) copied into its upper half, read as
    ///   256 bits (`d[104..]`).
    fn fixture() -> Func {
        let mut f = Func::new("v256_slots".into(), 0);
        let [a, d, p, pe, pb, pc, pc16, k, q] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [x, y, w, v] = std::array::from_fn(|_| f.vreg(Cls::V256));
        let [g, h, l] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.params = vec![a, d];
        let [s, e, c] = std::array::from_fn(|_| f.slot(32, 16));
        let b = f.slot(16, 16);
        let entry = f.block();
        let u64 = Mem::Int(8, false);
        fill(&mut f, entry, vec![
            Inst::SlotAddr(p, s), Inst::SlotAddr(pe, e), Inst::SlotAddr(pb, b), Inst::SlotAddr(pc, c),
            Inst::IBinI(IOp::Add, U64, pc16, pc, 16), Inst::Iconst(k, 0x5a5a_5a5a_5a5a_5a5a),
            Inst::VLoad(x, a, 0), Inst::VLoad(g, a, 32),
            Inst::Store(u64, p, 16, k), Inst::VStore(p, 0, x),
            Inst::VLoad(y, p, 0), Inst::VStore(d, 0, y),
            Inst::VLoad(h, p, 16), Inst::VStore(d, 32, h),
            Inst::Load(u64, q, p, 16), Inst::Store(u64, d, 48, q),
            Inst::VLoad(l, p, 0), Inst::VStore(d, 56, l),
            Inst::Store(u64, pe, 16, k), Inst::Store(u64, pe, 24, k), Inst::Copy(pe, p, 16),
            Inst::VLoad(w, pe, 0), Inst::VStore(d, 72, w),
            Inst::VStore(pb, 0, g), Inst::VStore(pc, 0, x), Inst::Copy(pc16, pb, 16),
            Inst::VLoad(v, pc, 0), Inst::VStore(d, 104, v),
        ], Term::Ret(vec![]));
        f.verify().unwrap();
        f
    }

    fn input(a: &[u8], buf: Vec<u8>) -> EvalInput {
        EvalInput { args: (0..2).map(|buf| Arg::Buf { buf, off: 0 }).collect(), bufs: vec![a.to_vec(), buf], ro: Vec::new() }
    }

    /// The bytes `f` writes at `d`, under the evaluator (256-bit values as their halves).
    fn outcome(f: &Func, a: &[u8]) -> Vec<u8> {
        let mut halves = f.clone();
        relax_backend::legal::split_v256(&mut halves);
        halves.verify().unwrap();
        match rir_eval::eval(&halves, &input(a, vec![0; OUT])) {
            EvalOutcome::Return(_, mem) => mem.bufs[1].clone(),
            o => panic!("{o:?}\n{}", halves.dump()),
        }
    }

    type Pass = fn(&relax_session::Options, &mut Func) -> bool;

    /// A 256-bit store to a stack slot writes 32 bytes, and a 256-bit load reads 32, in every slot
    /// pass: no forwarding of the older word under the upper half, of the 256-bit value into a
    /// 128-bit load, of a copy covering half a 256-bit read, or of a slot into the half of another
    /// that a 256-bit store overwrites later; sroa and promote_vector_slots keep such slots in
    /// memory (their cells hold 16 bytes). Each pass alone, then all of them in O3 order twice;
    /// native code before and after.
    #[test]
    fn v256_slot_bytes_survive_the_slot_passes() {
        let o = relax_session::Options::default();
        let a: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37).wrapping_add(1)).collect();
        let k = [0x5a; 16];
        let want = [&a[..32], &a[16..32], &a[16..24], &a[..16], &a[..16], &k[..], &a[..16], &a[32..48]].concat();
        let f0 = fixture();
        assert_eq!(outcome(&f0, &a), want);
        let passes: [(&str, Pass); 9] = [
            ("forward_const_slots", |_, f| forward_const_slots(f, None)),
            ("forward_slot_copies", |_, f| forward_slot_copies(f)),
            ("forward_slot_dests", |_, f| forward_slot_dests(f)),
            ("forward_slot_loads", |_, f| forward_slot_loads(f)),
            ("dead_slot_stores", |_, f| dead_slot_stores(f)),
            ("sroa", |_, f| sroa(f)),
            ("promote_vector_slots", |_, f| promote_vector_slots(f)),
            ("live_dce", |_, f| live_dce(f)),
            ("simplify", |o, f| {
                simplify_core(o, f, None, true, true, 2);
                true
            }),
        ];
        let check = |f: &Func, how: &str| {
            f.verify().unwrap_or_else(|e| panic!("{how}: {e}\n{}", f.dump()));
            assert_eq!(outcome(f, &a), want, "{how}\n{}", f.dump());
        };
        for (name, pass) in passes {
            let mut f = f0.clone();
            pass(&o, &mut f);
            check(&f, name);
        }
        let mut f = f0.clone();
        for _ in 0..2 {
            for (name, pass) in passes {
                pass(&o, &mut f);
                check(&f, name);
            }
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            #[cfg(target_arch = "x86_64")]
            let o = relax_session::Options { cpu: relax_backend::x64::detect_cpu(&o), ..o };
            for g in [&f0, &f] {
                let code = crate::pass_oracle_tests::native_code(&o, g);
                match crate::pass_oracle_tests::run_entry(code.code.ptr(), g, &input(&a, vec![0; OUT])) {
                    EvalOutcome::Return(_, mem) => assert_eq!(mem.bufs[1], want, "{}", g.dump()),
                    other => panic!("{other:?}\n{}", g.dump()),
                }
            }
        }
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&HIST, [const { std::sync::atomic::AtomicU64::new(0) }; 12]);
    reset(&UNWIND_HOSTS, std::sync::OnceLock::new());
    reset(&INVOKES_SEEN, std::sync::atomic::AtomicU64::new(0));
    reset(&INVOKES_DEMOTED, std::sync::atomic::AtomicU64::new(0));
}
