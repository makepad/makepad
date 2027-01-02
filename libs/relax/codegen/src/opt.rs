//! Cheap, target-independent O1 optimisations on RIR. Every pass is linear
//! (or a few linear sweeps) in the function size:
//! - inlining of tiny leaf callees (bottom-up: callees are already optimised),
//! - constant folding incl. loads from immutable data (const arrays, literals),
//! - copy propagation for single-definition vregs,
//! - immediate operand forms, branch folding, jump threading, dead code removal,
//! - block re-layout so fall-through follows the hot edge.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use relax_base::zone_alloc::pass_checkpoint;
use relax_backend::bitset_simd::{bit_and_assign, bit_or2, bit_or_assign};
use relax_backend::analysis::{DenseVRegMap, DomTree, FuncAnalysis, PassMut, PredGraph};
use relax_backend::regalloc::{for_defs, for_uses, reachable, term_uses};
use relax_backend::dom::idoms;
use relax_backend::frame::slot_colors_used;
use relax_backend::stats::{opt_off, pass_timer, NOCAPTURE, SLOT_OPTS};
pub use crate::OptObjective;

/// RELAX_OPT_HIST: opt-pipeline cpu ns (0..6) and function counts (6..12) by optimised size
pub static HIST: [std::sync::atomic::AtomicU64; 12] = [const { std::sync::atomic::AtomicU64::new(0) }; 12];
use relax_backend::rir::*;
use relax_backend::passes::*;

pub(crate) fn simd_fast(f: &Func) -> bool {
    f.aux().hints.contains(relax_base::hints::RelaxHints::SIMD_FAST)
}

// The numeric contract belongs to a function. Integer indexing and iterator
// helpers can still inline across this boundary. Keep floating arithmetic with
// its own policy, including an arithmetic helper exposed by bottom-up inlining.
fn compatible_float_policy(caller: &Func, callee: &Func) -> bool {
    if simd_fast(caller) == simd_fast(callee) { return true; }
    // Inline the standard float clamp with its bounds check and panic path intact.
    // Its two ordered selections introduce no arithmetic or reassociation.
    if simd_fast(caller) && matches!(callee.name(),
        "core::num::float_impls::f32::clamp" | "core::num::float_impls::f64::clamp") { return true; }
    // A wrapper for one numeric min/max has no intermediate rounding or
    // internal reduction. Keep the operation visible to its caller's recurrence.
    if simd_fast(caller) && callee.blocks.len() == 1 {
        let b = callee.blocks.at(0);
        let mut ops = b.insts.iter().filter(|i| !matches!(i, Inst::Mov(..)));
        if matches!(b.term, any_ret!()) && matches!(ops.next(), Some(Inst::FBin(FOp::Min | FOp::Max, ..))) && ops.next().is_none() {
            return true;
        }
    }
    !callee.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,
        Inst::FBin(..) | Inst::FCmp(..) | Inst::VX(VX::FMul(..) | VX::FAdd(..) | VX::FSub(..), ..))
        || matches!(i, Inst::SelCmp(_, c, ..) if matches!(callee.ops.cmp(*c), Cmp::F(..)))))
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
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for j in 0..b.insts().len() {
            let select = match b.insts()[j] {
                Inst::Sel(d, c, t, e) => {
                    let (block, at) = def[c.0 as usize];
                    if block != bi { None } else if let Inst::FCmp(cc, w, _, a, z) = b.insts()[at] {
                        [a,z].iter().all(|r| {
                            let (bb, k) = def[r.0 as usize];
                            bb != bi || k < at
                        }).then_some((d, cc, w, a, z, t, e))
                    } else { None }
                }
                Inst::SelCmp(d, c, t, e) if let Cmp::F(cc, w, a, z) = f.ops.cmp(c) => Some((d, cc, w, a, z, t, e)),
                _ => None,
            };
            if let Some((d, cc @ (Cond::Lt | Cond::Gt), w, a, z, t, e)) = select {
                if (t,e) == (a,z) || (t,e) == (z,a) {
                    let min = (cc == Cond::Lt) == ((t,e) == (a,z));
                    b.set(j, Inst::FBin(if min { FOp::MinLt } else { FOp::MaxGt }, w, d, t, e));
                    changed = true;
                }
            }
            b.insts()[j].defs(&f.ops, |r| def[r.0 as usize] = (bi,j));
        }
    }
    if changed {
        dce(f);
        // An inlined clamp often assigns both selections to the same Rust local.
        // Give the intermediate its own name for the single-def stream planner.
        for bi in 0..f.blocks.len() {
            for j in 1..f.blocks.insts(bi).len() {
                let pair = &f.blocks.insts(bi)[j - 1..=j];
                let [Inst::FBin(first, w, d, a, b), Inst::FBin(second, w2, e, l, r)] = *pair else { continue };
                if d != e || w != w2 || (d != l && d != r)
                    || !matches!((first, second), (FOp::MinLt, FOp::MaxGt) | (FOp::MaxGt, FOp::MinLt)) { continue; }
                let mid = f.vreg(if w { Cls::F64 } else { Cls::F32 });
                f.blocks.at_mut(bi).set(j - 1, Inst::FBin(first, w, mid, a, b));
                f.blocks.at_mut(bi).set(j, Inst::FBin(second, w, d, if l == d { mid } else { l }, if r == d { mid } else { r }));
            }
        }
    }
    // The outer test of a returning clamp can still be a diamond. Speculate
    // only the ordered inner min/max. The original condition keeps the first
    // arm's priority even for reversed or unordered bounds.
    for bi in 0..f.blocks.len() {
        let b = f.blocks.at(bi);
        let Term::Branch(c, t, e) = b.term else { continue };
        let Some(&Inst::FCmp(cc, w, test, x, bound)) = b.insts.last() else { continue };
        let (yes, no) = (f.blocks.at(t as usize), f.blocks.at(e as usize));
        let (Term::Jump(join), Term::Jump(other)) = (&yes.term, &no.term) else { continue };
        let [Inst::Mov(out, selected)] = *yes.insts else { continue };
        let [Inst::FBin(op, w2, temp, limit, value), Inst::Mov(dest, src)] = *no.insts else { continue };
        let ret = f.blocks.at(*join as usize);
        if c != test || w != w2 || bound != selected || x != value || out != dest || src != temp || join != other
            || !matches!((cc, op), (Cond::Lt, FOp::MinLt) | (Cond::Gt, FOp::MaxGt))
            || !ret.insts.is_empty() || !matches!(f.ops.as_ret(&ret.term), Some(v) if *v == [out]) { continue; }
        let mid = f.vreg(if w { Cls::F64 } else { Cls::F32 });
        let mut b = f.blocks.at_mut(bi);
        b.extend([Inst::FBin(op, w, mid, limit, x), Inst::Sel(out, c, bound, mid)], b.term_pos());
        b.term = Term::Ret1(out);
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
        defs[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            i.defs(&f.ops, |v| defs[v.0 as usize] += 1);
            if let Inst::Fconst(d, bits, double) = *i {
                constants[d.0 as usize] = Some((bits, double));
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut reciprocals = Vec::new();
        let mut positions = Vec::new();
        for j in 0..f.blocks.insts(bi).len() {
            let Inst::FBin(op, double, d, a, b) = f.blocks.insts(bi)[j] else { continue };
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
                    let block = f.blocks.at(bi);
                    reciprocals.push(Inst::Fconst(r, bits, double));
                    positions.push(block.pos().at(j));
                    Inst::FBin(FOp::Mul, double, d, a, r)
                }
                _ => continue,
            };
            f.blocks.at_mut(bi).set(j, replacement);
            changed = true;
        }
        if !reciprocals.is_empty() {
            f.blocks.at_mut(bi).splice_with(..0, &reciprocals, &positions);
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
    for bi in 0..f.blocks.len() {
        let mut block = f.blocks.at_mut(bi);
        let mut first = 0;
        for j in 0..block.insts().len() {
            let consumer = match block.insts()[j] {
                Inst::FBin(op @ (FOp::Add | FOp::Sub), w, d, a, b) => Some((false, w, op == FOp::Sub, d, a, b)),
                Inst::VX(op @ (VX::FAdd(w, NanBits::Host) | VX::FSub(w, NanBits::Host)), d, a, b)
                    if matches!(w, VW::S | VW::D) =>
                {
                    Some((true, w == VW::D, matches!(op, VX::FSub(..)), d, a, b))
                }
                any_call!() | Inst::FpEnv(..) => {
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
                    let (a, b) = match block.insts()[at] {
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
                    block.set(j, if vector {
                        Inst::VFma(np, na, false, double, d, a, b, c)
                    } else {
                        Inst::FMulAdd(np, na, double, d, a, b, c)
                    });
                    changed = true;
                    break;
                }
            }
            block.insts()[j].defs(&f.ops, |v| defs[v.0 as usize] = (bi, j));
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
        for _ in 0..3 {
            let changed = size_slot_round(options, f, ro);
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

/// A slot pass over the scan its predecessors left. The pass must return true for any edit: the
/// scan goes with it, and otherwise serves the next pass. RELAX_VERIFY_PASSES=1 recomputes a
/// scan before it is read again.
fn slot_pass_with_cached_scan(f: &mut Func, scan: &mut Option<SlotScan>, pass: impl FnOnce(&mut Func, Option<&SlotScan>) -> bool) -> bool {
    if cfg!(test) || relax_backend::rir::verify_passes_on() {
        if let Some(sc) = scan.as_ref() {
            assert!(*sc == slot_scan(f), "relax: stale slot scan in {}\n{}", f.name(), f.dump());
        }
    }
    let changed = pass(f, scan.as_ref());
    if changed { *scan = None; }
    changed
}

/// `slot_pass_with_cached_scan` for a pass that reads the scan: built here when none is left.
pub fn run_slot_pass_with_scan(f: &mut Func, scan: &mut Option<SlotScan>, pass: impl FnOnce(&mut Func, Option<&SlotScan>) -> bool) -> bool {
    if scan.is_none() { *scan = Some(slot_scan(f)); }
    slot_pass_with_cached_scan(f, scan, pass)
}

/// One round of the size objectives' slot cleanup, over one scan until a pass changes the body.
fn size_slot_round(options: &relax_session::Options, f: &mut Func, ro: Option<RoReader>) -> bool {
    use slot_pass_with_cached_scan as cached;
    use run_slot_pass_with_scan as run;
    let mut changed = forward_const_slots(f, ro);
    let mut scan = None;
    changed |= run(f, &mut scan, merge_copy_runs_with_scan);
    changed |= run(f, &mut scan, dead_slot_stores_with_scan);
    changed |= run(f, &mut scan, forward_slot_dests_with_scan);
    changed |= run(f, &mut scan, |f, sc| forward_slot_dests_x_with_scan(options, f, 16, sc));
    changed |= run(f, &mut scan, |f, sc| coalesce_slot_copies_with_scan(f, true, sc));
    changed |= run(f, &mut scan, split_wide_slot_accesses_with_scan);
    changed |= run(f, &mut scan, |f, sc| stores_for_copies_limited(f, 16, 4, true, sc));
    // these have cheaper tests of their own: they read a scan, and never ask for one
    changed |= cached(f, &mut scan, |f, _| forward_diamond_slots(f));
    changed |= cached(f, &mut scan, |f, _| forward_narrow_stores(f));
    changed |= cached(f, &mut scan, |f, sc| sroa_with_scan(f, false, sc));
    changed |= cached(f, &mut scan, sroa_post_inline_with_scan);
    // (the bytes freed are 0 for an empty slot too, which renumbers the others all the same)
    let slots = f.slots.len();
    compact_slots(f);
    if f.slots.len() != slots { scan = None; }
    changed |= run(f, &mut scan, forward_slot_copies_with_scan);
    changed |= run(f, &mut scan, forward_slot_loads_with_scan);
    changed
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
/// Registers a caller may reach by tiny bodies past its room: the allocator stops splitting live
/// ranges at 1200.
const INLINE_TINY_VREGS: usize = 1100;
/// The same for a precompiled loop's one `#[inline]` step, whatever pays for the copy.
const STEP_VREGS: usize = 1150;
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
pub const RULE_NAMES: [&str; 6] = ["tiny(<=call)", "inline-attr", "small-leaf", "closure-chain", "rustc-cost", "single-caller"];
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
/// is running.
pub const ATTR_PATCHABLE: u8 = 128;
/// size limit of rule 4 (fused chains; the callee may call: its callees were inlined bottom-up)
pub const INLINE_CHAIN_INSTS: usize = 120;
/// ATTR_XCRATE: largest leaf (RIR instructions) taken as rustc's 100-statement cross-crate bound
pub const XCRATE_LEAF_INSTS: usize = 100;
const HISTORY_DEPTH_LIMIT: usize = 20;
const TOP_DOWN_DEPTH_LIMIT: usize = 5;

fn inline_call_like(inst: &Inst) -> bool {
    matches!(inst, any_call!()) || matches!(inst, Inst::Copy(_, _, n) if i64::from(*n) > INLINE_COPY_MAX)
}

/// The calls of `f` an inlined copy of it makes.
fn inline_call_count(f: &Func) -> usize {
    f.blocks.insts_with(op::CALL | op::COPY).filter(|i| inline_call_like(i)).count()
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
    c + if invoked && matches!(inst, any_call!()) { RUSTC_LANDINGPAD_PENALTY } else { 0 }
}

/// rustc_mir_transform's CostChecker on RIR. Calls replace the ordinary instruction
/// charge; operands (moves, constants and addresses) are free. Recursion is checked at
/// the site, independently of cost. RIR has no switch terminator. The made cells'
/// sets (`FuncAux::guard_size`) are not charged.
pub fn rustc_inline_cost(callee: &Func, _callee_id: u32) -> usize {
    if callee.blocks.is_empty() { return 0; }
    inline_cost(callee, inline_call_count(callee))
}

fn inline_cost(callee: &Func, calls: usize) -> usize {
    const RESUME_PENALTY: usize = 45;
    if callee.blocks.is_empty() { return 0; }
    let mut penalty: usize = 0;
    // As in rustc, this is a body-wide count, not a bonus per call/block.
    let mut bonus = if calls == 1 { RUSTC_CALL_PENALTY } else { 0 };
    let live = (callee.blocks.len() > 1).then(|| reachable(callee));
    for bi in 0..callee.blocks.len() {
        if live.as_ref().is_some_and(|r| !r[bi]) { continue; }
        let block = callee.blocks.at(bi);
        for (ii, inst) in block.insts.iter().enumerate() {
            // Only the last call is invoked; earlier calls in the block have no
            // cleanup edge (Term::Invoke's RIR invariant).
            penalty += rustc_inst_cost(inst, ii + 1 == block.insts.len() && matches!(block.term, Term::Invoke(..)));
        }
        match block.term {
            Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..) => penalty += RUSTC_INSTR_COST,
            Term::Resume => penalty += RESUME_PENALTY,
            Term::Unreachable => bonus += RUSTC_INSTR_COST,
            Term::Jump(..) | any_ret!() | Term::Invoke(..) => {}
        }
    }
    penalty.saturating_sub(callee.aux().guard_size.cost as usize).saturating_sub(bonus)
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
    for b in &f.blocks {
        // a call on a path that ends in Unreachable (a panic: unwrap's failure, a bounds check)
        // never returns: it does not make the callee a non-leaf
        if !b.may_have(op::CALL) || matches!(b.term, Term::Unreachable | Term::Resume) { continue; }
        for i in b.insts {
            let Some(call) = f.ops.as_call(i) else { continue };
            if matches!(call.callee, Callee::Host(_) | Callee::CHost(..)) { continue; }
            leaf = false;
            rec |= matches!(call.callee, Callee::Fn(c) if c == callee_id);
        }
    }
    (leaf, rec)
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
    /// How much of `insts` is room to grow: what the largest one copy can cost.
    pub room: usize,
    /// The largest callee copied at a site outside loops, as the site's constant arguments leave it.
    /// Of any size: one marked `#[inline(always)]`, and one no larger than the call it replaces.
    /// usize::MAX: what STRAIGHT_INSTS allows.
    pub straight: usize,
}

/// The largest copy a bounded pass takes at a site outside loops, `#[inline]` or not. Without
/// counts nothing says such a site is hot, and every copy there is code the program keeps.
const STRAIGHT_INSTS: usize = 60;
const STRAIGHT_HINT_INSTS: usize = 120;
/// What a call costs in that measure: its moves, the spills around it and, invoked, its cleanup.
const CALL_INSTS: usize = 6;
/// A copy of at most this weight is about the size of the call it replaces.
const CALL_SIZED_INSTS: usize = 12;
/// The largest copy of a callee with one argument and no result, and only one per body beyond
/// `CALL_SIZED_INSTS`. That is what a drop looks like: it gives its caller nothing to fold, and
/// every early exit drops the same locals, so each `?` would carry its own copy of the drop code.
/// A result returned in memory (`T::default()`) is no drop: its stores fold.
const DROP_INSTS: usize = 25;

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
}

impl InlineLimits {
    /// O1 ("obviously inline"); RELAX_INLINE_LEAF=insts,blocks overrides the leaf rule
    pub fn tier0(options: &relax_session::Options) -> InlineLimits {
        let (leaf_insts, leaf_blocks) = leaf_budget(options);
        InlineLimits { budget: INLINE_BUDGET, leaf_insts, leaf_blocks, hint_insts: INLINE_HINT_INSTS, chain_insts: INLINE_CHAIN_INSTS, chain_single_insts: 0, always_insts: 200, free_any: false, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false }
    }
    /// O1 (startup code, no opt pipeline): only Relax core callees whose optimised
    /// body is about as small as the call that reaches them (accessors, index, len, next, the
    /// checked/wrapping integer helpers); jit.rs base_inline_wanted picks the candidates
    pub fn baseline() -> InlineLimits {
        InlineLimits { budget: 400, leaf_insts: 16, leaf_blocks: 3, hint_insts: 24, chain_insts: 0, chain_single_insts: 0, always_insts: 24, free_any: true, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false }
    }
    /// Raw baseline wrappers and their small, call-free callees.
    pub fn baseline_leaf() -> InlineLimits {
        InlineLimits { budget: 300, leaf_insts: INLINE_FREE_INSTS, leaf_blocks: 6, hint_insts: 0, chain_insts: 0, chain_single_insts: 0, always_insts: 0, free_any: true, ordered: false, hot_insts: 0, growth_limit: None, bounds: None, cold_tiny: false, lto: false }
    }
    pub const TINY_INSTS: usize = 18;
    pub const TINY_ALWAYS_INSTS: usize = 36;
    const TINY_CALLER_BUDGET: usize = 140;
    pub const TINY_BLOCKS: usize = 8;

    /// Apply the streaming limits before packing a raw callee. A forced
    /// wrapper can invoke a closure on its error edge. Its unwind path must
    /// belong to an actual call. The normal path must be forward-only, and no
    /// path may loop: lowering places a pad behind the block it resumes in.
    pub fn tiny_callee(f: &Func, attrs: u8) -> bool {
        const { assert!(InlineLimits::TINY_BLOCKS <= u8::BITS as usize); }
        let forced = attrs & ATTR_ALWAYS != 0;
        let limit = if forced { Self::TINY_ALWAYS_INSTS } else { Self::TINY_INSTS };
        let n = f.blocks.len();
        if n == 0 || n > Self::TINY_BLOCKS || f.blocks.n_insts() > limit { return false; }
        let (mut normal, mut pads, mut resumes) = (1u8, 0u8, 0u8);
        let mut succs = [0u8; Self::TINY_BLOCKS];
        for (bi, b) in f.blocks.iter().enumerate() {
            let unwind = match b.term {
                Term::Invoke(ret, unwind) => {
                    if !forced || ret == unwind || b.insts.last().and_then(|i| f.ops.as_call(i)).is_none() { return false; }
                    Some(unwind)
                }
                Term::Resume => { resumes |= 1 << bi; None }
                _ => None,
            };
            for next in b.term.succs(&f.ops) {
                if next as usize >= n { return false; }
                succs[bi] |= 1 << next;
                if unwind == Some(next) { pads |= 1 << next; }
                else if normal & (1 << bi) != 0 {
                    if next as usize <= bi { return false; }
                    normal |= 1 << next;
                }
            }
        }
        // Every pass follows one more edge, and takes out the blocks that only lead out of the body.
        let (mut cleanup, mut open) = (pads, !0u8 >> (Self::TINY_BLOCKS - n));
        for _ in 0..n {
            for (bi, to) in succs[..n].iter().enumerate() {
                if cleanup & (1 << bi) != 0 { cleanup |= to; }
                if to & open == 0 { open &= !(1 << bi); }
            }
        }
        open == 0 && resumes & (normal | !cleanup) == 0
    }

    /// Raw wrappers in streaming builds, with a separate allowance for free copies.
    pub fn baseline_tiny() -> InlineLimits {
        InlineLimits { budget: Self::TINY_CALLER_BUDGET, leaf_insts: Self::TINY_INSTS, leaf_blocks: Self::TINY_BLOCKS,
            hint_insts: Self::TINY_INSTS, always_insts: Self::TINY_ALWAYS_INSTS, ..Self::baseline_leaf() }
    }
    /// O3 (hot functions): rustc --release-like reach
    pub fn tier1() -> InlineLimits {
        InlineLimits { budget: 4000, leaf_insts: 150, leaf_blocks: 24, hint_insts: 250, chain_insts: 300, chain_single_insts: 800, always_insts: 600, free_any: true, ordered: true, hot_insts: 80, growth_limit: None, bounds: None, cold_tiny: false, lto: false }
    }
}

/// The largest body any rule of `lim` admits for a callee with these attributes (the cost rule's
/// bodies are small: at most 25 instructions that are not moves or constants): a bottom-up
/// preparation whose O1 body is already larger rarely optimises down into range, so it is not
/// prepared and its sites decide on the snapshot body.
/// A cross-crate callee is admitted up to the leaf size.
pub fn max_admitted_insts_for(lim: &InlineLimits, attrs: u8) -> usize {
    if attrs & ATTR_XCRATE != 0 && !lim.lto {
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
    if rec || f.naked() {
        return None;
    }
    // a callee that never returns (panic helpers) only runs on cold paths: keep it a call
    if !f.blocks.iter().any(|b| matches!(b.term, any_ret!())) {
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
    caller.aux().inl.len() + 1 + callee.aux().inl.len() < POS_CTX_LOST as usize
}

// One call buys at most one straight-line operation. For compressed output
// keep the shared body even for a single operation (especially a literal).
// Empty returns and identity functions can disappear in either mode.
fn compact_inline(callee: &Func, objective: OptObjective) -> bool {
    if callee.blocks.len() != 1 { return false; }
    let b = callee.blocks.at(0);
    matches!(b.term, any_ret!()) && callee.slots.is_empty()
        && b.insts.len() <= usize::from(objective == OptObjective::SizeRaw)
        && !b.insts.iter().any(|i| matches!(i, any_call!() | Inst::Copy(..)))
}

// A splice can move both the instruction slab and the operand pool.
// Keep the site's operands together in one buffer for the round.
fn inline_operands<'a>(buf: &'a mut Vec<VReg>, args: &[VReg], rets: &[VReg]) -> (&'a [VReg], &'a [VReg]) {
    buf.clear();
    buf.reserve(args.len() + rets.len());
    buf.extend_from_slice(args);
    buf.extend_from_slice(rets);
    buf.split_at(args.len())
}

fn inline_calls_inner(options: &relax_session::Options, f: &mut Func, self_id: u32, get: &dyn Fn(u32) -> Option<(*const Func, u8)>, nounwind: &dyn Fn(u32) -> bool, lim: &InlineLimits, hop1_zero_call: bool, objective: OptObjective) -> Vec<(u32, usize)> {
    if objective == OptObjective::Speed && lim.ordered && !hop1_zero_call {
        return inline_calls_ordered(options, f, self_id, get, &|_| None, &|_, _| false, nounwind, lim, None, None);
    }
    let mut arg_slots = None;
    let mut operands = Vec::new();
    let mut inlined = Vec::new();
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
        if depth >= 2 || !f.blocks[bi].may_have(op::CALL) { bi += 1; continue; }
        let mut ii = 0;
        // a block on a panic path or reachable only via Invoke unwind edges keeps its calls
        let cold = cold_blk[bi];
        while ii < f.blocks.insts(bi).len() && !cold {
            let (id, args, rets) = match &f.blocks.insts(bi)[ii] {
                _ if let Some(CallRef { callee: Callee::Fn(id), args: a, rets: r, .. }) = f.ops.as_call(&f.blocks.insts(bi)[ii]) && id != self_id => (id, a, r),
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
                    f.vregs.len() + callee.vregs.len() <= 2048
                        || callee.vregs.len() <= 16 && inline_inst_count(callee) <= 6
                } else {
                    compact_inline(callee, objective)
                };
                if !admit { ii += 1; continue; }
            }
            if !inline_contexts_fit(f, callee) || !compatible_float_policy(f, callee) { ii += 1; continue; }
            if depth == 1 && callee.blocks.insts_with(op::CALL).any(|i| matches!(i, any_call!())) {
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
                Some(r) if (free || size <= budget) && callee.params.len() == args.len() && callee.rets().len() == rets.len() => r,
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
            let (args, rets) = inline_operands(&mut operands, args, rets);
            let start = f.blocks.len();
            let tracker = arg_slots.get_or_insert_with(|| ArgSlotTracker::new(f));
            inline_site_with_tracker(f, bi, ii, callee, args, rets, nounwind, Some(tracker));
            let callee_cold = if use_coldpad && depth == 0 { callee_cold_blocks(callee) } else { None };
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
    if !inlined.is_empty() { f.settle_sret_calls(); }
    inlined
}

/// Fraction of the hottest block required for the hot-site rule.
pub const HOT_FREQ: f32 = 0.05;

/// The size the inliner prices `f` at: its instructions, the made cells' sets aside
/// (`FuncAux::guard_size`).
fn inline_inst_count(f: &Func) -> usize {
    f.blocks.n_insts().saturating_sub(f.aux().guard_size.insts as usize)
}

/// ... and its blocks, likewise.
fn inline_block_count(f: &Func) -> usize {
    f.blocks.len().saturating_sub(f.aux().guard_size.blocks as usize)
}

/// The share (`FuncAux::guard_size`) of code a body's callers price it without: `insts`, the
/// `branches` that end its blocks, and the `blocks` it adds.
pub fn priced_out<'a>(insts: impl IntoIterator<Item = &'a Inst>, branches: usize, blocks: usize) -> GuardSize {
    let (mut n, mut cost) = (0, branches * RUSTC_INSTR_COST);
    for i in insts {
        n += 1;
        cost += rustc_inst_cost(i, false);
    }
    GuardSize { insts: n as u32, cost: cost as u32, blocks: blocks as u32 }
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
        val[p.vreg.0 as usize] = meet(val[p.vreg.0 as usize], consts.get(k).copied().flatten().map_or(V::Bot, V::C));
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
            let b = callee.blocks.at(bi);
            for i in b.insts {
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
                i.defs(&callee.ops, |d| {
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
                t => for s in t.succs(&callee.ops) { mark(s, &mut changed); },
            }
        }
        if !changed { break; }
    }
    // Most refusals stay refusals. Only materialize a body on the first edit.
    let mut result = None;
    for (bi, b) in callee.blocks.iter().enumerate() {
        if !exec[bi] {
            if !b.insts.is_empty() || !matches!(b.term, Term::Unreachable) {
                let mut dead = result.get_or_insert_with(|| callee.clone()).blocks.at_mut(bi);
                dead.clear();
                dead.term = Term::Unreachable;
            }
            continue;
        }
        for (ii, i) in b.insts.iter().enumerate() {
            if matches!(i, Inst::Iconst(..)) || !is_pure(i) { continue; }
            let mut one = None;
            let mut n = 0;
            i.defs(&callee.ops, |d| { one = Some(d); n += 1; });
            if let (1, Some(d)) = (n, one) {
                if let V::C(k) = val[d.0 as usize] {
                    if callee.cls(d) == Cls::I {
                        result.get_or_insert_with(|| callee.clone()).blocks.at_mut(bi).set(ii, Inst::Iconst(d, k));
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

/// `callee` is the body that prices the site. `copied_regs` is the caller's registers plus those of
/// the body copied in, which can have more than `callee`.
fn site_rule(options: &relax_session::Options, callee: &Func, id: u32, nargs: usize, nrets: usize, attrs: u8, hot: bool, in_loop: bool, unsampled: bool, single: bool, depth: usize, multi_depth: usize, large_caller: bool, copied_regs: usize, lim: &InlineLimits, meta: &CalleeMeta) -> Option<usize> {
    // Unlike the leaf heuristic, recursion on a panic path still forbids inlining.
    let n = meta.inst_count;
    let site = meta.site(callee, id);
    // A snapshot can share one immutable body between distinct slot IDs.
    let recursive = if id == site.id { site.recursive } else {
        callee.blocks.insts_with(op::CALL).any(|i| matches!(callee.ops.as_call(i), Some(CallRef { callee: Callee::Fn(c), .. }) if c == id))
    };
    if recursive || site.returns == 0 {
        return None;
    }
    if single && attrs & ATTR_COLD == 0 && (lim.lto
        || lim.bounds.is_some() && in_loop && n <= lim.always_insts && copied_regs <= STEP_VREGS) {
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
        return (site.leaf && !site.unwinds && n <= XCRATE_LEAF_INSTS && meta.blocks <= lim.leaf_blocks).then_some(RULE_SMALL_LEAF);
    }
    if attrs & ATTR_CHAIN != 0 && single && (hot || in_loop) && n <= lim.chain_single_insts
        && !opt_off(options, "-chainsingle") {
        return Some(RULE_CHAIN);
    }
    let skip_cost = large_caller && !hot && !in_loop && n > INLINE_TINY_LOOP_INSTS;
    if !skip_cost && !opt_off(options, "-costmodel") && depth < HISTORY_DEPTH_LIMIT {
        let past_depth = multi_depth > TOP_DOWN_DEPTH_LIMIT;
        let threshold = if past_depth { 30 } else { inline_threshold(meta.blocks, attrs) };
        if (!past_depth || meta.blocks == 1) && *site.cost.get_or_init(|| inline_cost(callee, site.calls)) <= threshold {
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
    // which loop block the samples call hot varies from build to build (an app's
    // reconcile's derived `MirrorEntry::clone`, 138 insts, in the per-entity loop: inlined in one
    // O3 build, a call in the next; GAPB).
    let mut lim = *lim;
    let in_loop = in_loop && !opt_off(options, "-loopinline");
    if !hot && !in_loop && attrs & ATTR_CHAIN == 0 { lim.hint_insts = lim.hint_insts.min(120); }
    let ordinary = if callee.naked() { None } else {
        inline_rule_for_shape(site.leaf, meta.blocks, nargs, nrets, attrs, &lim, n)
    };
    ordinary.or_else(|| {
        (hot && n <= lim.hot_insts).then_some(RULE_SMALL_LEAF)
    })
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
    has_loop: std::cell::OnceCell<bool>,
    cold_blocks: std::cell::OnceCell<Option<Vec<bool>>>,
    site: std::cell::OnceCell<SiteFacts>,
}

struct SiteFacts {
    id: u32,
    calls: usize,
    returns: usize,
    copy_cost: usize,
    call_insts: usize,
    recursive: bool,
    leaf: bool,
    unwinds: bool,
    cost: std::cell::OnceCell<usize>,
}

impl CalleeMeta {
    fn new(f: &Func) -> Self {
        let raw = f.blocks.n_insts();
        Self {
            inst_count: raw.saturating_sub(f.aux().guard_size.insts as usize),
            raw, blocks: inline_block_count(f),
            has_loop: Default::default(),
            cold_blocks: Default::default(), site: Default::default(),
        }
    }

    // Queue ordering usually needs only the block sizes. Defer the DFS
    // until loop-sensitive pricing or an actual inline needs its answer.
    fn has_loop(&self, f: &Func) -> bool {
        *self.has_loop.get_or_init(|| has_back_edge(f))
    }

    // Price the copy and the site in one walk. A large Copy counts like a
    // call for admission, but only real calls can require invoke splits.
    fn site(&self, f: &Func, id: u32) -> &SiteFacts {
        self.site.get_or_init(|| {
            let (mut calls, mut returns, mut recursive, mut leaf) = (0, 0, false, true);
            let mut copy_cost = f.params.len() + self.raw + f.blocks.len();
            let mut call_insts = 0;
            let mut unwinds = false;
            for b in &f.blocks {
                let cold = matches!(b.term, Term::Unreachable | Term::Resume);
                unwinds |= matches!(b.term, Term::Resume | Term::Invoke(..));
                if let Some(values) = f.ops.as_ret(&b.term) {
                    returns += 1;
                    copy_cost += values.len();
                }
                if !b.may_have(op::CALL | op::COPY) { continue; }
                for i in b.insts {
                    if !inline_call_like(i) { continue; }
                    calls += 1;
                    let Some(call) = f.ops.as_call(i) else { continue };
                    call_insts += 1;
                    recursive |= matches!(call.callee, Callee::Fn(c) if c == id);
                    if !cold && !matches!(call.callee, Callee::Host(_) | Callee::CHost(..)) { leaf = false; }
                }
            }
            SiteFacts { id, calls, returns, copy_cost, call_insts, recursive, leaf, unwinds, cost: Default::default() }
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
            ref t => st.extend(t.succs(&f.ops)),
        }
    }
    for (c, live) in panic.iter_mut().zip(normal) { *c |= !live; }
    panic
}

/// Use the same panic and cleanup exclusions when gathering callees
/// as when copying their blocks. Most tiny helpers need no mask.
pub fn callee_cold_blocks(f: &Func) -> Option<Vec<bool>> {
    f.blocks.headers().iter().any(|b| matches!(b.term, Term::Invoke(..) | Term::Resume | Term::Unreachable))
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
    if matches!(entry.term, any_ret!() | Term::Resume | Term::Unreachable) || forward_only(f) { return false; }
    let mut color = vec![0u8; f.blocks.len()];
    let mut stack = vec![(0, f.blocks[0].term.succs(&f.ops))];
    color[0] = 1;
    while let Some((b, succs)) = stack.last_mut() {
        match succs.next() {
            Some(t) => match color[t as usize] {
                1 => return true,
                0 => {
                    color[t as usize] = 1;
                    stack.push((t as usize, f.blocks[t as usize].term.succs(&f.ops)));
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
    let mut pending = Vec::new();
    let mut first = Some(root);
    let mut seen = Vec::new();
    let mut reaches_loop = false;
    while let Some(id) = first.take().or_else(|| pending.pop()) {
        if let Some(&known) = memo.get(&id) {
            if known == YES { reaches_loop = true; break; }
            continue;
        }
        let Some((p, _)) = get(id).filter(|(_, attrs)| attrs & ATTR_CHAIN != 0) else {
            memo.insert(id, NO);
            continue;
        };
        memo.insert(id, VISITING);
        seen.push(id);
        let callee = unsafe { &*p };
        let meta = meta_of(metas, callee);
        if meta.has_loop(callee) { reaches_loop = true; break; }
        for inst in callee.blocks.insts_with(op::CALL) {
            if let Some(CallRef { callee: Callee::Fn(c), .. }) = callee.ops.as_call(inst) { pending.push(c); }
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

/// Size decisions use only the shared, unspecialized body. They bypass
/// preparation and the ordered inliner's speed-rule statistics.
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
    if !f.blocks.insts_with(op::CALL).any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(_), .. }))) {
        if let Some(s) = stats.as_deref_mut().filter(|s| !s.remarks_only) { s.growth_after = inst_count; }
        return Vec::new();
    }
    let reach = reachable(f);
    let depths = relax_backend::regalloc::loop_depths(f, &reach);
    let freqs = freqs.filter(|v| v.len() == f.blocks.len());
    let mut priorities: Vec<(u32, bool, bool)> = depths.iter().enumerate().map(|(b, d)| {
        freqs.map_or((*d, *d >= 1 && f.blocks.len() <= 64, false), |v| (v[b].max(0.0).to_bits(), v[b] >= HOT_FREQ, v[b] == 0.0))
    }).collect();
    let mut loop_sites: Vec<bool> = depths.iter().map(|d| *d > 0).collect();
    let mut ancestry = AncestryTree::new(self_id, f.blocks.len());
    let mut arg_slots = None;
    let mut operands = Vec::new();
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
    let mut inlined = Vec::new();
    let mut dropped = FxHashSet::default();
    // RELAX_INLINE_TRACE=<suffix>: every site decision of the callers whose name ends with it
    let trace = inline_trace(f.name());
    let keep_rejected = stats.is_some() || trace;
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
    let bounded = lim.bounds.is_some();
    // A cold block takes in what is smaller than its call.
    let shrink_cold = bounded && lim.cold_tiny;
    let specialize = bounded && inst_count >= 1000;
    let constant = |defs: &[(u32, Option<i64>)], a: &VReg| {
        defs.get(a.0 as usize).and_then(|&(n, k)| if n == 1 { k } else { None })
    };
    let mut enqueue = |f: &Func, kdef: &[(u32, Option<i64>)], start: usize, cold_blk: &[bool], priorities: &[(u32, bool, bool)], loop_sites: &[bool], ancestry: &AncestryTree, metas: &mut CalleeMetas, queue: &mut BinaryHeap<_>| {
        for bi in start..f.blocks.len() {
            if !f.blocks[bi].may_have(op::CALL) || cold_blk[bi] && !shrink_cold || lim.bounds.is_some_and(|b| ancestry.depth(bi) >= b.depth) { continue; }
            // Hot and loop sites come first, hottest first: a chain only orders
            // sites of one frequency, so a cold chain (a setup path's
            // `Iterator::all`) never spends a bounded pass's room before a
            // hot loop's index or step is reached.
            let hot = priorities[bi].1 || loop_sites[bi];
            for (ii, inst) in f.blocks.insts(bi).iter().enumerate() {
                let Some(CallRef { callee: Callee::Fn(id), args, .. }) = f.ops.as_call(inst) else { continue };
                let Some((p, attrs)) = get(id).filter(|_| !ancestry.contains(bi, id)) else {
                    // Price rejected calls last. Splits discard stale tail entries
                    // before their continuations record the surviving sites.
                    if keep_rejected {
                        queue.push((hot, priorities[bi].0, false, Reverse(usize::MAX), Reverse(bi), Reverse(ii)));
                    }
                    continue;
                };
                let callee = unsafe { &*p };
                let priced = if loop_sites[bi] { prepared(id).map_or(p, |x| x.1) } else { p };
                let size = meta_of(metas, unsafe { &*priced }).inst_count;
                // Complete a forwarding chain that exposes a loop before spending
                // growth on ordinary calls as hot. An ordinary wrapper may lead into one.
                let chain = *chains.entry(id).or_insert_with(|| {
                    attrs & ATTR_CHAIN != 0 && loop_chain(id, get, &mut loop_chains, metas)
                        || callee.blocks.insts_with(op::CALL).any(|i| matches!(callee.ops.as_call(i),
                            Some(CallRef { callee: Callee::Fn(c), .. }) if loop_chain(c, get, &mut loop_chains, metas)))
                });
                let chain = chain || loop_sites[bi] && attrs & ATTR_CHAIN != 0;
                // In an unprofiled loop a single surviving accessor can keep
                // a whole stack object in memory. Give tiny leaves and forced
                // copies with constant selectors first use of the shared room.
                let priority = if bounded && loop_sites[bi] && size <= INLINE_FREE_INSTS && callee.blocks.len() == 1
                    && !callee.blocks.insts(0).iter().any(|i| matches!(i, any_call!())) {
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
    fn note_defs(ops: &OpPool, kdef: &mut [(u32, Option<i64>)], insts: &[Inst]) {
        for i in insts {
            let k = match i {
                Inst::Iconst(_, k) => Some(*k),
                Inst::Mov(_, a) if kdef[a.0 as usize].0 == 1 => kdef[a.0 as usize].1,
                _ => None,
            };
            i.defs(ops, |d| {
                let e = &mut kdef[d.0 as usize];
                e.0 += 1;
                e.1 = if e.0 == 1 { k } else { None };
            });
        }
    }
    let caller_defs = || {
        let mut defs = vec![(0, None); f.vregs.len()];
        for p in &f.params { defs[p.vreg.0 as usize].0 = 1; }
        for b in &f.blocks { note_defs(&f.ops, &mut defs, b.insts); }
        defs
    };
    // Only specialization reads constants while ordering the initial sites.
    let mut kdef = if specialize { caller_defs() } else { Vec::new() };
    enqueue(f, &kdef, 0, &cold_blk, &priorities, &loop_sites, &ancestry, &mut metas, &mut queue);
    if !specialize && !queue.is_empty() { kdef = caller_defs(); }
    let mut specialized: FxHashMap<(u32, bool, Vec<Option<i64>>), Option<Box<Func>>> = FxHashMap::default();
    let mut room = lim.bounds.map(|b| b.insts.saturating_sub(self::inst_count(f)));
    // An #[inline(always)] body a loop runs is the loop's own step (a small driver around
    // `find_map(|e| match_row(..))`), and the driver's size says nothing about it. One larger than
    // the whole room, which no order of sites would take in, draws on an allowance of one such
    // body, which all rounds share. What it leaves of that is for the calls the body came with.
    let whole_room = lim.bounds.map_or(usize::MAX, |b| b.room);
    let always_loop = !opt_off(options, "-alwaysloop");
    // A tiny body a hot path or a loop runs costs less than its call, whatever filled the room. It
    // draws its physical growth, call credits left out, on the same allowance, and so do the calls
    // it came with; together they stop short of the register count from which the allocator no
    // longer splits live ranges.
    let mut extra_room = lim.bounds.map_or(0, |b|
        (b.insts + lim.always_insts).saturating_sub(self::inst_count(f)).min(lim.always_insts));
    // blocks that came with a tiny body past the room
    let mut past_room = vec![false; f.blocks.len()];
    /// What an admitted body is charged to.
    enum Draw { Room(usize), Forced(usize), Tiny(usize) }
    while let Some((.., Reverse(bi), Reverse(ii))) = queue.pop() {
        pass_checkpoint();
        let Some(CallRef { callee: Callee::Fn(id), args, rets, .. }) = f.blocks.insts(bi).get(ii).and_then(|i| f.ops.as_call(i)) else { continue };
        let found = get(id);
        let recursive = ancestry.contains(bi, id);
        // The bottom-up body first, then the snapshot body (inlined body, priced body).
        let mut pick = None;
        // Charge a copy its unspecialized body, moves and possible invoke splits. The deleted
        // call pays for its own moves.
        let invoke = matches!(f.blocks[bi].term, Term::Invoke(..)) && ii + 1 == f.blocks.insts(bi).len();
        let credit = args.len() + rets.len() + 3;
        let step = lim.bounds.is_some() && !lim.lto && single(ancestry.owner(bi), id);
        let always = found.is_some_and(|(_, a)| a & ATTR_ALWAYS != 0);
        let forced = always_loop && loop_sites[bi] && (step || always);
        let hot_site = (loop_sites[bi] || priorities[bi].1) && !cold_blk[bi];
        let (regs, came_past) = (f.vregs.len(), past_room[bi]);
        // Err: the cost no room takes
        let draw = |callee: &Func, left: usize, extra: usize, metas: &mut CalleeMetas| {
            let meta = meta_of(metas, callee);
            let site = meta.site(callee, id);
            let raw = site.copy_cost + if invoke { site.call_insts } else { 0 };
            let cost = raw.saturating_sub(credit);
            if forced && cost > whole_room && cost <= extra && (always || regs + callee.vregs.len() <= STEP_VREGS) { return Ok(Draw::Forced(cost)); }
            let fits = raw <= extra && regs + callee.vregs.len() <= INLINE_TINY_VREGS;
            // A body its call pays for still grows the caller, without end when it brings more calls
            // of its kind: past the room those draw on the allowance too, in later rounds as well.
            if cost == 0 && raw > 1 && (came_past || left == 0 && site.calls > 1) {
                return if fits { Ok(Draw::Tiny(raw)) } else { Err(cost) };
            }
            if cost <= left { return Ok(Draw::Room(cost)); }
            let tiny = hot_site && fits && meta.inst_count <= INLINE_FREE_INSTS.max(credit) && !site.recursive && !meta.has_loop(callee);
            if tiny { Ok(Draw::Tiny(raw)) } else { Err(cost) }
        };
        // Most sites of a full body are refused here, before anything prices them.
        // SAFETY: `get` returns bodies of the caller's snapshot, which outlives this pass.
        let drawn = room.zip(found).map(|(left, (p, _))| (draw(unsafe { &*p }, left, extra_room, &mut metas), left));
        let over = drawn.as_ref().and_then(|(d, left)| d.as_ref().err().map(|&cost| (cost, *left)));
        let past = matches!(drawn, Some((Ok(Draw::Tiny(_)), _)));
        let offered = found.filter(|_| over.is_none());
        // bottom-up bodies serve sites in loops (where a callee's own inlining pays per
        // iteration); elsewhere the snapshot body decides, top-down, and no preparation is made
        // (one too large for what a tiny snapshot body draws on leaves the site to that body)
        let bottom = if loop_sites[bi] && offered.is_some() && !recursive { prepared(id) } else { None }
            .filter(|&(b, _)| !past || room.is_some_and(|left| draw(unsafe { &*b }, left, extra_room, &mut metas).is_ok()));
        let plain = [bottom.map(|(b, s)| (true, b, s)), offered.map(|(p, _)| (false, p, p))];
        // Normally price as written first. A forced copy in a large loop
        // benefits from avoiding work on the arms its arguments exclude.
        let constant = |a: &VReg| constant(&kdef, a);
        let first = specialize && loop_sites[bi] && !recursive && found.is_some_and(|(_, a)| a & ATTR_ALWAYS != 0)
            && args.iter().any(|a| constant(a).is_some());
        let mut site_cold = None;
        let mut tries = 0;
        // The first refusal supplies the remark when nothing is taken.
        let mut why = over.map(|(cost, left)| SiteRemark { pos: f.blocks.pos(bi).get(ii).unwrap_or(0), callee: id, why: WHY_GROWTH, hot: priorities[bi].1, size: 0, a: cost as u32, b: left as u32 });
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
            let meta = meta_of(&mut metas, shape);
            let size = meta.inst_count;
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
            let copied_regs = regs + callee.vregs.len();
            let rule = site_rule(options, shape, id, args.len(), rets.len(), attrs, priorities[bi].1, loop_sites[bi], priorities[bi].2, single(ancestry.owner(bi), id), ancestry.depth(bi), multi_depths[bi], big_cost_gate && inst_count >= 3000, copied_regs, lim, meta);
            // New admissions respect the actual growth ceiling, including ABI moves.
            let growth = size.saturating_add(args.len()).saturating_add(
                site.returns.saturating_mul(rets.len())
            ).saturating_sub(1);
            let cold_site = lim.cold_tiny && !priorities[bi].1 && !loop_sites[bi] && !tiny && !no_growth && rule != Some(RULE_SINGLE);
            let weight = size + CALL_INSTS * site.calls;
            let bulky = bounded && !no_growth && attrs & ATTR_ALWAYS == 0
                && (!loop_sites[bi] && (weight > if attrs & ATTR_HINT != 0 { STRAIGHT_HINT_INSTS } else { STRAIGHT_INSTS }
                        || lim.bounds.is_some_and(|b| size > b.straight))
                    || callee.params.len() == 1 && callee.rets().is_empty() && callee.sret().is_none()
                        && (weight > DROP_INSTS || weight > CALL_SIZED_INSTS && dropped.contains(&id)));
            let refused = cold_blk[bi] && !(shrink_cold && no_growth && site.calls == 0)
                || recursive || rule.is_none() || cold_site || bulky
                || attrs & ATTR_COLD != 0 && !free && rule != Some(RULE_COST)
                || attrs & ATTR_COLD_SRC != 0 && !free
                || callee.params.len() != args.len() || callee.rets().len() != rets.len()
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
                let mk = |why: u8, a: usize, b: usize| SiteRemark { pos: f.blocks.pos(bi).get(ii).unwrap_or(0), callee: id, why, hot: priorities[bi].1, size: size as u32, a: a.min(u32::MAX as usize) as u32, b: b.min(u32::MAX as usize) as u32 };
                why = Some(if recursive {
                    mk(WHY_RECURSIVE, 0, 0)
                } else if rule.is_none() {
                    mk(WHY_NO_RULE, attrs as usize, 0)
                } else if attrs & ATTR_COLD != 0 && !free && rule != Some(RULE_COST) || attrs & ATTR_COLD_SRC != 0 && !free {
                    mk(WHY_COLD_ATTR, 0, 0)
                } else if callee.params.len() != args.len() || callee.rets().len() != rets.len() {
                    mk(WHY_ARITY, 0, 0)
                } else if cold_site || bulky {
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
                why = Some(SiteRemark { pos: f.blocks.pos(bi).get(ii).unwrap_or(0), callee: id, why: WHY_FORBIDDEN, hot: priorities[bi].1, size: 0, a: 0, b: 0 });
            } else if pick.is_none() && tok("+inl@") && !recursive {
                if let Some((p, _)) = found {
                    let callee: &Func = unsafe { &*p };
                    if inline_contexts_fit(f, callee) && callee.params.len() == args.len()
                        && callee.rets().len() == rets.len() && callee.blocks.iter().any(|b| matches!(b.term, any_ret!())) {
                        let size = meta_of(&mut metas, callee).inst_count;
                        let growth = size.saturating_add(args.len()).saturating_sub(1);
                        pick = Some((callee, RULE_ALWAYS, growth, size, size.saturating_sub(args.len() + rets.len() + 3), false, false, true, false));
                    }
                }
            }
        }
        let mut took_past = came_past;
        if let (Some(left), Some((callee, ..))) = (&mut room, pick) {
            match draw(callee, *left, extra_room, &mut metas) {
                Ok(Draw::Room(cost)) => *left -= cost,
                Ok(Draw::Forced(cost)) => *left += std::mem::take(&mut extra_room) - cost,
                Ok(Draw::Tiny(raw)) => {
                    extra_room -= raw;
                    took_past = true;
                }
                Err(cost) => {
                    pick = None;
                    why = Some(SiteRemark { pos: f.blocks.pos(bi).get(ii).unwrap_or(0), callee: id, why: WHY_GROWTH, hot: priorities[bi].1, size: 0, a: cost as u32, b: *left as u32 });
                }
            }
        }
        if pick.is_none() {
            if let Some(s) = stats.as_deref_mut() {
                let r = why.unwrap_or(SiteRemark { pos: f.blocks.pos(bi).get(ii).unwrap_or(0), callee: id, why: WHY_NO_BODY, hot: priorities[bi].1, size: 0, a: 0, b: 0 });
                s.remarks.push(r);
            }
        }
        if trace {
            let fq = f32::from_bits(priorities[bi].0);
            let name = found.map_or_else(|| format!("fn#{}", id), |(p, _)| unsafe { &*p }.name().to_string());
            match &pick {
                Some((c, r, g, sz, cost, free, _, _, ic)) => eprintln!("inline-trace {}: take {} freq {:.2} rule {} size {} (body {}) growth {} cost {} free {} ctx {} | budget {} priced {} limit {}", f.name(), name, fq, r, sz, meta_of(&mut metas, c).inst_count, g, cost, free, ic, budget, priced, growth_limit),
                None => eprintln!("inline-trace {}: left {} freq {:.2} tries {} | budget {} priced {} limit {}", f.name(), name, fq, tries, budget, priced, growth_limit),
            }
        }
        let Some((callee, rule, growth, size, cost, free, loop_free, no_growth, in_context)) = pick else { continue };
        let (args, rets) = inline_operands(&mut operands, args, rets);
        if callee.rets().is_empty() { dropped.insert(id); }
        match rule {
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
        inlined.push((id, rule));
        if let Some(s) = stats.as_deref_mut() {
            s.inlined += 1;
            s.in_context += usize::from(in_context);
            s.rules[rule] += 1;
            s.hot_inlined += usize::from(priorities[bi].1);
        }
        let start = f.blocks.len();
        // the callee's made cells' sets (`inline_inst_count` does not count them)
        let meta = meta_of(&mut metas, callee);
        let site = meta.site(callee, id);
        let guard_insts = meta.raw.saturating_sub(meta.inst_count);
        let tracker = arg_slots.get_or_insert_with(|| ArgSlotTracker::new(f));
        inline_site_with_tracker(f, bi, ii, callee, args, rets, nounwind, Some(tracker));
        // the call's results lose its definition; the parameter moves and the body add theirs
        // (block `start` is the continuation: instructions that were there already)
        for r in rets { kdef[r.0 as usize].0 = kdef[r.0 as usize].0.saturating_sub(1); }
        kdef.resize(f.vregs.len(), (0, None));
        note_defs(&f.ops, &mut kdef, &f.blocks.insts(bi)[ii..]);
        for b in start + 1..f.blocks.len() { note_defs(&f.ops, &mut kdef, f.blocks.insts(b)); }
        let before = inst_count;
        // The continuation and invoke splits only move instructions.
        let added = site.copy_cost - callee.blocks.len();
        inst_count = (inst_count + added).saturating_sub(1 + guard_insts);
        // the ceiling counts what moved in (a bottom-up body's unoptimised size: its priced size
        // let collect_hybrid_decode_run take prepared bodies past the room top-down had, llm_host
        // +2.1%), except a body priced in context (its constants fold it right away)
        priced = if in_context { priced.saturating_add(growth) } else { priced + inst_count - before };
        priorities.resize(f.blocks.len(), priorities[bi]);
        past_room.push(came_past); // the continuation
        past_room.resize(f.blocks.len(), took_past);
        let parent_loop = loop_sites[bi];
        loop_sites.resize(f.blocks.len(), parent_loop);
        // Only blocks containing calls will ever consult these scheduling facts.
        if !parent_loop && site.call_insts != 0 && meta.has_loop(callee) {
            for (cb, depth) in relax_backend::regalloc::loop_depths(callee, &reachable(callee)).iter().enumerate() {
                loop_sites[start + 1 + cb] = *depth > 0;
            }
        }
        ancestry.push_child(bi, id, start, f.blocks.len());
        let multi_depth = multi_depths[bi];
        multi_depths.resize(f.blocks.len(), multi_depth);
        if site.calls > 1 {
            for depth in &mut multi_depths[start + 1..] { *depth += 1; }
        }
        let callee_cold = site_cold.as_deref().or_else(|| (use_coldpad && site.call_insts != 0).then(|| meta.cold_blocks
            .get_or_init(|| callee_cold_blocks(callee)).as_deref()).flatten());
        extend_cold_blocks(f, &mut cold_blk, bi, start, callee.blocks.len(), callee_cold, use_coldpad);
        enqueue(f, &kdef, start, &cold_blk, &priorities, &loop_sites, &ancestry, &mut metas, &mut queue);
    }
    if !inlined.is_empty() { f.settle_sret_calls(); }
    if let Some(s) = stats.as_deref_mut().filter(|s| !s.remarks_only) {
        s.growth_after = inst_count;
        for (bi, block) in f.blocks.iter().enumerate() {
            for inst in block.insts {
                let Some(CallRef { callee: Callee::Fn(id), args, rets, .. }) = f.ops.as_call(inst) else { continue };
                s.hot_left += usize::from(priorities[bi].1 && !cold_blk[bi]);
                let found = get(id);
                let callee = found.map(|(p, _)| unsafe { &*p });
                let reason = if cold_blk[bi] {
                    0
                } else if let Some((_, attrs)) = found {
                    let c = callee.unwrap();
                    let meta = meta_of(&mut metas, c);
                    let callee_insts = meta.inst_count;
                    let rule = site_rule(options, c, id, args.len(), rets.len(), attrs, priorities[bi].1, loop_sites[bi], priorities[bi].2, single(ancestry.owner(bi), id), ancestry.depth(bi), multi_depths[bi], big_cost_gate && inst_count >= 3000, f.vregs.len() + c.vregs.len(), lim, meta);
                    let nested_cold = use_colddepth && !priorities[bi].1 && !loop_sites[bi] && ancestry.depth(bi) >= 2;
                    if ancestry.contains(bi, id) || rule.is_none() {
                        2
                    } else if (attrs & ATTR_COLD != 0 && rule != Some(RULE_COST) || attrs & ATTR_COLD_SRC != 0) && !(callee_insts <= INLINE_FREE_INSTS && !nested_cold && callee_insts <= tiny_budget) {
                        0
                    } else if c.params.len() != args.len() || c.rets().len() != rets.len() {
                        4
                    } else {
                        3
                    }
                } else {
                    1
                };
                let hot = (priorities[bi].1 && reason != 0).then(|| callee.map_or(0, |c| meta_of(&mut metas, c).inst_count));
                s.reject(callee.map_or_else(|| format!("fn#{}", id), |c| c.name().to_string()), reason, hot);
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
        let active_arg_slots = f.slots.iter().filter(|s| s.arg()).count() as u32;
        let mut tracker = Self { of: Vec::new(), active_arg_slots };
        if active_arg_slots != 0 {
            tracker.of.resize(f.vregs.len(), u32::MAX);
            tracker.propagate_all(f);
        }
        tracker
    }

    fn live_slot(&self, f: &Func, v: VReg) -> u32 {
        let slot = self.of[v.0 as usize];
        if slot != u32::MAX && f.slots[slot as usize].arg() { slot } else { u32::MAX }
    }

    fn step_inst(&mut self, f: &Func, inst: &Inst) -> bool {
        let (d, slot) = match *inst {
            Inst::SlotAddr(d, s) if f.slots[s as usize].arg() => (d, s),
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
                for inst in b.insts { changed |= self.step_inst(f, inst); }
            }
            if !changed { break; }
        }
    }

    fn release(&mut self, f: &mut Func, args: &[VReg]) {
        if self.active_arg_slots == 0 { return; }
        for &arg in args {
            let slot = self.live_slot(f, arg);
            if slot != u32::MAX {
                f.slots[slot as usize].set_arg(false);
                self.active_arg_slots -= 1;
            }
        }
    }

    fn propagate_splice(&mut self, f: &Func, bi: usize, inst_start: usize, start: usize, slot_base: u32, rets: &[VReg]) {
        let added = f.slots[slot_base as usize..].iter().filter(|s| s.arg()).count() as u32;
        self.active_arg_slots += added;
        if self.active_arg_slots == 0 { return; }
        self.of.resize(f.vregs.len(), u32::MAX);
        // release() cleared every live tag passed as an argument. Fresh
        // callee registers can acquire one only from its own argument slots.
        if added == 0 { return; }
        let before: Vec<_> = rets.iter().map(|&r| self.live_slot(f, r)).collect();
        loop {
            pass_checkpoint();
            let mut changed = false;
            for i in &f.blocks.insts(bi)[inst_start..] { changed |= self.step_inst(f, i); }
            // The continuation at start contains the caller's already visited tail.
            for b in f.blocks.iter().skip(start + 1) {
                for i in b.insts { changed |= self.step_inst(f, i); }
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
    if !f.slots.iter().any(|s| s.arg()) {
        return;
    }
    // vreg -> the argument copy it addresses: SlotAddr, moves and address arithmetic
    let mut of: Vec<u32> = vec![u32::MAX; f.vregs.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for b in &f.blocks {
            for i in b.insts {
                let (d, s) = match i {
                    Inst::SlotAddr(d, s) if f.slots[*s as usize].arg() => (*d, *s),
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
            f.slots[s as usize].set_arg(false);
        }
    }
}

#[cfg(test)]
fn inline_site(f: &mut Func, bi: usize, ii: usize, callee: &Func, args: &[VReg], rets: &[VReg], nounwind: &dyn Fn(u32) -> bool) {
    inline_site_with_tracker(f, bi, ii, callee, args, rets, nounwind, None)
}

fn inline_site_with_tracker(f: &mut Func, bi: usize, ii: usize, callee: &Func, args: &[VReg], rets: &[VReg], nounwind: &dyn Fn(u32) -> bool, mut arg_slots: Option<&mut ArgSlotTracker>) {
    let (id, sret) = f.ops.as_call(&f.blocks.insts(bi)[ii]).and_then(|c| Some((c.slot()?, c.sret()))).expect("inline site must name a function instance");
    if let Some(tracker) = arg_slots.as_deref_mut() {
        tracker.release(f, args);
    } else {
        release_arg_copies(f, args);
    }
    f.used_features |= callee.used_features;
    for &note in &callee.aux().notes {
        if !f.aux().notes.contains(&note) {
            f.aux_mut().notes.push(note);
        }
    }
    for c in &callee.aux().nocapture {
        f.add_nocapture(&callee.ops, c);
    }
    // (the round's end drops the repeats: `settle_sret_calls`)
    if sret {
        f.aux_mut().sret_callees.push(id);
    }
    if !callee.aux().sret_callees.is_empty() {
        f.aux_mut().sret_callees.extend_from_slice(&callee.aux().sret_callees);
    }
    // the copy's calls keep what its build knew of their callees; a slot both bodies carry a
    // summary of keeps what holds of both (sorted by slot, as `Func::call_summary` searches)
    for &(c, sum) in &callee.aux().call_summaries {
        match f.aux().call_summaries.binary_search_by_key(&c, |x| x.0) {
            Ok(i) => {
                let m = f.aux().call_summaries[i].1.meet(sum);
                if m.has_facts() {
                    f.aux_mut().call_summaries[i].1 = m;
                } else {
                    f.aux_mut().call_summaries.remove(i);
                }
            }
            Err(i) => f.aux_mut().call_summaries.insert(i, (c, sum)),
        }
    }
    // split the block after the call (the code after it runs as often as the call)
    let call_count = f.blocks.count(bi);
    let cont = f.blocks.split_block(bi, ii + 1) as u32;
    let mut blk = f.blocks.at_mut(bi);
    let call_pos = blk.pos().at(ii);
    blk.pop().expect("inline site");
    blk.term = Term::Unreachable;
    // the invoked call itself (last in its block): its body continues at the normal
    // target, and whatever unwinds in it continues at the invoke's cleanup pad
    let mut unwind = None;
    let tail = &mut f.blocks[cont as usize];
    if let Term::Invoke(n, u) = tail.term {
        if tail.n_insts() == 0 {
            tail.term = Term::Jump(n);
            unwind = Some(u);
        }
    }
    // the inline stack: the callee's body runs in a new context under the call's (its own
    // contexts follow, renumbered); the callee is named by a position in its own body
    let root = f.aux().inl.len() as u64 + 1;
    let anchor = callee.blocks.iter().flat_map(|b| b.pos().iter().chain(std::iter::once(b.term_pos()))).find(|&p| p != 0 && pos_ctx(p) == 0).unwrap_or(0);
    f.aux_mut().inl.push((call_pos, anchor));
    f.aux_mut().inl_slots.push(id);
    f.aux_mut().inl_slots.extend_from_slice(&callee.aux().inl_slots);
    // the digest gate: what each new context took in, parallel to inl_slots (a callee whose
    // list fell short of its contexts: unknown)
    f.aux_mut().inl_digest.push(callee.digest.clone());
    for k in 0..callee.aux().inl_slots.len() {
        f.aux_mut().inl_digest.push(callee.aux().inl_digest.get(k).cloned().flatten());
    }
    let base = f.aux().inl.len() as u64;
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
    for &(cp, a) in &callee.aux().inl {
        f.aux_mut().inl.push((ctx_of(cp), a));
    }
    // map callee vregs and slots
    let vbase = f.vregs.len() as u32;
    let m = |v: VReg| VReg(vbase + v.0);
    f.vregs.reserve(callee.vregs.len());
    for c in &callee.vregs {
        let v = f.vreg(c.cls());
        if c.has(NONNULL) { f.mark(v, NONNULL); }
    }
    for &(v, n, lo, hi) in &callee.aux().ranged {
        f.add_range(m(v), n, lo, hi);
    }
    let ops = f.ops.append(&callee.ops, m);
    let slot_base = f.slots.len() as u32;
    // the callee's named locals, in its new contexts (side metadata: makepad inspect `locals`)
    for d in &callee.aux().dbg {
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
        f.aux_mut().dbg.push(DbgVar { ctx: c as u16, local: d.local, loc, k: d.k.clone() });
    }
    // an inlined body's SlotAddrs were moved by its own optimisation: not `born` here
    f.slots.extend(callee.slots.iter().map(|&s| {
        let mut s = s;
        s.set_born(false);
        s
    }));
    let boff = f.blocks.len() as u32;
    // parameter moves, then jump into the callee body
    for (k, p) in callee.params.iter().enumerate() {
        let d = m(p.vreg);
        f.blocks.at_mut(bi).push(Inst::Mov(d, args[k]), call_pos);
    }
    f.blocks[bi].term = Term::Jump(boff);
    f.blocks.set_term_pos(bi, call_pos);
    f.aux_mut().guard_size.add(callee.aux().guard_size);
    // PGO: a counted callee's block counts, scaled from its own entries to this call's
    let scale = (call_count >= 0.0 && callee.blocks.first().is_some_and(|b| b.count() > 0.0)).then(|| call_count / callee.blocks.count(0));
    let scaled = |c: f32| match scale {
        Some(k) if c >= 0.0 => c * k,
        _ => -1.0,
    };
    for cb in &callee.blocks {
        let term = match &cb.term {
            any_ret!() => Term::Jump(cont),
            Term::Jump(t) => Term::Jump(t + boff),
            Term::Branch(c, t, e) => Term::Branch(m(*c), t + boff, e + boff),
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
        let term_pos = ctx_of(cb.term_pos());
        let to = f.blocks.push_empty(term, term_pos, scaled(cb.count()));
        let mut to = f.blocks.at_mut(to);
        for (&x, p) in cb.insts.iter().zip(cb.pos()) {
            let mut x = ops.inst(&x, m);
            if let Inst::SlotAddr(_, s) = &mut x {
                *s += slot_base;
            }
            to.push(x, ctx_of(p));
        }
        for (k, v) in callee.ops.as_ret(&cb.term).iter().flat_map(|vals| vals.iter()).enumerate() {
            to.push(Inst::Mov(rets[k], m(*v)), term_pos);
        }
    }
    // Calls that may unwind in the callee's blocks, when the callee is inlined at an Invoke:
    // each ends a block of its own whose Invoke continues at the caller's pad.
    if let Some(u) = unwind {
        for bi in boff as usize..f.blocks.len() {
            if !f.blocks[bi].may_have(op::CALL) { continue; }
            let b = f.blocks.at(bi);
            // the last call of an invoking block is invoked already
            let n = b.insts.len().saturating_sub(usize::from(matches!(b.term, Term::Invoke(..))));
            let cuts: Vec<usize> = (0..n).filter(|&k| matches!(f.ops.as_call(&b.insts[k]), Some(CallRef { callee: c, .. }) if may_unwind(&f.ops, c, nounwind))).collect();
            let (mut piece, mut start) = (bi, 0);
            for c in cuts {
                let rest = f.blocks.split_block(piece, c + 1 - start);
                let call_pos = f.blocks.pos(piece).at(c - start);
                f.blocks[piece].term = Term::Invoke(rest as u32, u);
                f.blocks.set_term_pos(piece, call_pos);
                (piece, start) = (rest, c + 1);
            }
        }
    }
    if let Some(tracker) = arg_slots { tracker.propagate_splice(f, bi, ii, cont as usize, slot_base, rets); }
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
/// pointers, the panic entries, `extern "C-unwind"` calls. Other C ABI calls never unwind (rustc:
/// `extern "C"` aborts instead).
pub fn may_unwind(ops: &OpPool, c: Callee, nounwind: &dyn Fn(u32) -> bool) -> bool {
    match c {
        Callee::Fn(id) => !nounwind(id),
        Callee::Part(_) | Callee::Indirect(_) => true,
        // a C-unwind call: a panic may cross it (callee facts are per Rust slot, not asked)
        Callee::CFn(_, s) | Callee::CIndirect(_, s) | Callee::CHost(_, s) => ops.csig(s).unwinds,
        Callee::Host(a) => UNWIND_HOSTS.get().map_or(false, |v| v.contains(&a)),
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
            if let Some(CallRef { callee: c, .. }) = f.ops.as_call(i) {
                let invoked = k + 1 == n && matches!(b.term, Term::Invoke(..));
                if !invoked && may_unwind(&f.ops, c, nounwind) {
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
        let callee_unwinds = f.blocks.insts(bi).last().and_then(|i| f.ops.as_call(i)).is_none_or(|c| may_unwind(&f.ops, c.callee, nounwind));
        let mut x = u as usize;
        let mut empty_pad = false;
        for _ in 0..64 {
            let b = f.blocks.at(x);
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
    f.blocks.n_insts() + f.blocks.len()
}

/// For the first 64 parameters, return the mask of local escapes and the
/// remaining (parameter, callee, argument) dependencies. A bit here includes
/// returning a derived value, since callers need a no-return guarantee too.
pub fn params_nocapture_local(f: &Func) -> (u64, Vec<(usize, Callee, usize)>) {
    let (escaped, calls) = capture_facts(f, &f.param_vregs().take(64).collect::<Vec<_>>(), None);
    let mut edges = Vec::new();
    for (mut live, c, j) in calls {
        while live != 0 {
            let k = live.trailing_zeros() as usize;
            live &= live - 1;
            edges.push((k, c, j));
        }
    }
    (escaped, edges)
}

type CaptureFacts = (u64, Vec<(u64, Callee, usize)>);

fn capture_facts(f: &Func, params: &[VReg], eager: Option<&dyn Fn(Callee, usize) -> bool>) -> CaptureFacts {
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
fn capture_origins<T>(f: &Func, params: &[VReg], bit: impl Fn(usize) -> T, eager: Option<&dyn Fn(Callee, usize) -> bool>) -> CaptureFacts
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
            for i in b.insts {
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
    for b in &f.blocks {
        for i in b.insts {
            match i {
                Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v)
                | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) => escaped |= mask(*v),
                Inst::AtomicCas(_, _, _, _, _, e, n) => escaped |= mask(*e) | mask(*n),
                _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                    if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                        escaped |= mask(v);
                    }
                    let opaque = matches!(c, Callee::Asm(_));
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
                _ => for_uses(&f.ops, i, |v| escaped |= mask(v)),
            }
            if escaped == all { return (all, Vec::new()); }
        }
        if let Some(vals) = f.ops.as_ret(&b.term) {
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
            Callee::Fn(id) => (0, Sym::new(id), j),
            Callee::Host(h) => (1, h, j),
            _ => (2, Sym::new(0), j),
        });
        calls.dedup_by(|a, b| {
            if a.2 != b.2 || !f.ops.same_callee(a.1, b.1) { return false; }
            b.0 |= a.0;
            true
        });
    }
    (escaped, calls)
}

/// Whether `f` neither keeps nor returns the pointer it gets as parameter `k`.
/// Check every local escape before descending into any callees.
pub fn param_nocapture(f: &Func, k: usize, sub: &dyn Fn(Callee, usize) -> bool) -> bool {
    let Some(p) = f.params.get(k) else { return false };
    let eager = relax_backend::stats::opt_env_off("-nocapmask").then_some(sub);
    let (escaped, calls) = capture_facts(f, &[p.vreg], eager);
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
    if f.naked() || f.aux().cabi.is_some() || f.blocks.is_empty() {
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
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut konst: Vec<Option<i64>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::Iconst(d, k) = i {
                konst[d.0 as usize] = Some(*k);
            }
        }
    }
    // a load of a parameter's dereferenceable bytes cannot trap
    let deref = |base: VReg, off: i64, n: i64| {
        ndef[base.0 as usize] == 1 && off >= 0 && off.checked_add(n).is_some_and(|hi| {
            f.deref_of(base).is_some_and(|sz| hi <= sz as i64)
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
            any_ret!() => has_ret = true,
            Term::Unreachable => {
                effect(true, true, true); // lowers to a hardware trap
                willreturn = false;
            }
            Term::Resume => willreturn = false,
            Term::Jump(_) | Term::Branch(..) | Term::BranchCmp(..) | Term::Invoke(..) | Term::Switch(..) => {}
        }
        for i in b.insts {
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
                _ if let Some(CallRef { callee: c, .. }) = f.ops.as_call(i) => {
                    let s = match c {
                        Callee::Fn(id) => sub(id),
                        Callee::Host(h) => host_sub(h),
                        // a libm math function: no memory, returns, traps nowhere
                        Callee::CHost(_, sig) if f.ops.csig(sig).math => continue,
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
    let hinted = f.aux().hints.contains(relax_base::hints::RelaxHints::PURE);
    if hinted {
        pure = true;
        readonly = true;
        willreturn = has_ret;
    }
    if f.sret().is_some() {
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
    let vouch = |c: Callee, j: usize| match c {
        Callee::Fn(id) => sub(id).arg_nocapture(j),
        Callee::Host(h) => host_sub(h).arg_nocapture(j),
        _ => false,
    };
    for (k, p) in f.params.iter().take(32).enumerate() {
        if f.cls(p.vreg) == Cls::I { out.nocapture_mask |= 1 << k; }
    }
    if out.nocapture_mask != 0 {
        if relax_backend::stats::opt_env_off("-nocapmask") {
            for k in 0..f.params.len().min(32) {
                if out.arg_nocapture(k) && !param_nocapture(f, k, &vouch) {
                    out.nocapture_mask &= !(1 << k);
                }
            }
        } else {
            let (escaped, calls) = capture_facts(f, &f.param_vregs().take(32).collect::<Vec<_>>(), None);
            out.nocapture_mask &= !(escaped as u32);
            for (bits, c, j) in calls {
                if out.nocapture_mask & bits as u32 != 0 && !vouch(c, j) {
                    out.nocapture_mask &= !(bits as u32);
                }
            }
        }
    }
    if f.sret().is_some() || f.rets().len() != 1 || f.rets()[0] != Cls::I {
        return out;
    }
    let mut returned: Vec<VReg> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if let (true, Some(&[v])) = (reach[bi], f.ops.as_ret(&b.term)) {
            {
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
    let marked = |v: VReg| f.has(v, NONNULL);
    let mut nn = vec![true; nv];
    for v in 0..nv {
        nn[v] = ndef[v] > 0;
    }
    for p in &f.params {
        if !f.deref_of(p.vreg).is_some_and(|sz| sz > 0) {
            nn[p.vreg.0 as usize] = false;
        }
    }
    let mut more = true;
    while more {
        more = false;
        for b in &f.blocks {
            for i in b.insts {
                let good = match i {
                    Inst::SlotAddr(..) | Inst::Addr(..) | Inst::FnAddr(..) => true,
                    Inst::Iconst(_, x) => *x != 0,
                    Inst::Load(Mem::Int(8, _), d, ..) => marked(*d),
                    Inst::Mov(_, x) => nn[x.0 as usize],
                    Inst::Sel(_, _, x, y) => nn[x.0 as usize] && nn[y.0 as usize],
                    _ if let Some(CallRef { callee: Callee::Fn(id), rets, .. }) = f.ops.as_call(i) && rets.len() == 1 => sub(id).is_nonnull_ret(),
                    _ => false,
                };
                if !good {
                    for_defs(&f.ops, i, |d| {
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
        for p in &f.params {
            match p.int() {
                Some((bytes, false)) if bytes < 8 => put(p.vreg, Some((0, (1u64 << (8 * bytes as u32)) - 1))),
                _ => {}
            }
        }
        for b in &f.blocks {
            for i in b.insts {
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
                        match f.aux().ranged.iter().find(|x| x.0 == *d && x.1 == *n) {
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
                    _ if let Some(CallRef { callee: Callee::Fn(id), rets, .. }) = f.ops.as_call(i) && rets.len() == 1 => sub(id).return_range().map(|(_, lo, hi)| (lo, hi)),
                    _ => None,
                };
                for_defs(&f.ops, i, |d| put(d, r));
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
pub fn param_escape(f: &Func, k: usize, sub: &dyn Fn(Callee, usize) -> Option<(bool, Extent)>) -> Option<(bool, Extent)> {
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
    off[p.vreg.0 as usize] = Off::At(0);
    let t = |off: &[Off], v: VReg| off[v.0 as usize] != Off::Unset;
    let mut returned = false;
    // The flattened-body oracle also tracks returned pointers and extents.
    // Ask once per callee argument after local escapes have settled. Only
    // a returned pointer can introduce more derived values to propagate.
    let defer = !relax_backend::stats::opt_env_off("-nocapmask");
    let mut calls: Vec<(Callee, usize, Option<(bool, Extent)>)> = Vec::new();
    loop {
        let mut more = false;
        for b in &f.blocks {
            for i in b.insts {
                let from = match i {
                    Inst::Mov(_, x) if t(&off, *x) => off[x.0 as usize],
                    Inst::IBinI(IOp::Add, _, _, x, c) if t(&off, *x) => match off[x.0 as usize] { Off::At(o) => Off::At(o.wrapping_add(*c)), o => o },
                    Inst::IBinI(IOp::Sub, _, _, x, c) if t(&off, *x) => match off[x.0 as usize] { Off::At(o) => Off::At(o.wrapping_sub(*c)), o => o },
                    Inst::IBinI(_, _, _, x, _) | Inst::Conv(_, _, x) if t(&off, *x) => Off::Any,
                    Inst::IBin(_, _, _, x, y) | Inst::Sel(_, _, x, y) if t(&off, *x) || t(&off, *y) => Off::Any,
                    Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v) | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) if t(&off, *v) => return None,
                    Inst::AtomicCas(_, _, _, _, _, e, n) if t(&off, *e) || t(&off, *n) => return None,
                    _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                        if matches!(c, Callee::Indirect(v) | Callee::CIndirect(v, _) if t(&off, v)) || matches!(c, Callee::Asm(_)) && args.iter().any(|a| t(&off, *a)) {
                            return None;
                        }
                        let mut r = false;
                        for (j, a) in args.iter().enumerate() {
                            if t(&off, *a) {
                                if let Some(&(_, _, answer)) = calls.iter().find(|x| x.1 == j && f.ops.same_callee(x.0, c)) {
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
                        for_uses(&f.ops, i, |v| derived |= t(&off, v));
                        if derived { return None; }
                        Off::Unset
                    }
                };
                if from != Off::Unset {
                    i.defs(&f.ops, |d| {
                        if join(&mut off[d.0 as usize], from) {
                            more = true;
                        }
                    });
                }
            }
            if let Some(vals) = f.ops.as_ret(&b.term) {
                returned |= vals.iter().any(|v| t(&off, *v));
            }
        }
        if more { continue; }
        for (c, j, answer) in &mut calls {
            if answer.is_none() {
                let result = sub(*c, *j)?;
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
        for i in b.insts {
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
                _ if let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                    for (j, a) in args.iter().enumerate() {
                        if !t(&off, *a) {
                            continue;
                        }
                        match calls.iter().find(|x| x.1 == j && f.ops.same_callee(x.0, c)).and_then(|x| x.2?.1) {
                            Some(e) => {
                                acc.push((*a, e.read.0 as i64, e.read.1 as i64 - e.read.0 as i64, false));
                                acc.push((*a, e.write.0 as i64, e.write.1 as i64 - e.write.0 as i64, true));
                            }
                            None => known = false,
                        }
                    }
                }
                _ => for_uses(&f.ops, i, |v| if t(&off, v) { known = false }),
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
    if f.blocks.iter().any(|b| b.term.succs(&f.ops).any(|s| s == 0)) {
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
        for i in b.insts {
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
            for i in b.insts {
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
                    && f.blocks.insts(bi).iter().any(|i| {
                        let mut hit = false;
                        for_uses(&f.ops, i, |v| hit |= at(v, 0).0 == s as u32);
                        hit
                    })
                {
                    for (k, r) in regs[s].iter().enumerate() {
                        flush.push(Inst::VStore(ptrs[s], 16 * k as i32, *r));
                    }
                }
            }
            let p = f.blocks.pos(bi).first().unwrap_or(f.blocks.term_pos(bi));
            f.blocks.at_mut(bi).splice(0..0, flush, p);
            continue;
        }
        let (old, oldp) = f.blocks.at_mut(bi).take();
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
        f.blocks.at_mut(bi).replace(&out, &pos);
    }
    let p = f.blocks.pos(0).first().unwrap_or(f.blocks.term_pos(0));
    f.blocks.at_mut(0).splice(0..0, init, p);
    // Lowering initializes byte arrays one field at a time. Fold those lane
    // writes after promotion so a zeroed buffer remains one vector constant,
    // rather than sixteen dependent inserts on every call. Facts are local:
    // promoted registers can have different values on incoming loop edges.
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let mut ints = vec![None; f.vregs.len()];
        let mut vectors = vec![None; f.vregs.len()];
        for i in &mut *b.insts_mut() {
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
            for_defs(&f.ops, i, |d| {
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
    let promoted = sroa_with_scan(f, true, scan);
    let split = split_word_pairs(f);
    promoted | split
}

/// Half of a 64-bit word: nothing set in it, or the low 32 bits of a register.
#[derive(Clone, Copy, PartialEq, Debug)]
enum HalfWord {
    Zero,
    Low(VReg),
}

/// Two 32-bit values put into one word and taken out of it again: `(x, y): (f32, f32)` returned
/// in a register by an inlined function (`FToBits(x) | FToBits(y) << 32`, then `BitsToF(w)` and
/// `BitsToF(w >> 32)`), or the two halves of a copied 8-byte cell. The readers take the values
/// themselves, and the word goes: a word some other instruction reads is needed anyway, and stays
/// with all its readers (the values would live on beside it).
/// Bits move unchanged, a NaN's too. RELAX_OPT=-pairbits. Returns whether anything changed.
pub fn split_word_pairs(f: &mut Func) -> bool {
    if relax_backend::stats::opt_env_off("-pairbits")
        || !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, _, 32)))) { return false; }
    let nv = f.vregs.len();
    const NONE: (u32, u32) = (u32::MAX, 0);
    let mut at = vec![NONE; nv];
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| {
                ndef[d.0 as usize] += 1;
                at[d.0 as usize] = (bi as u32, ii as u32);
            });
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu { nuse[u.0 as usize] += 1; }
    }
    // (a parameter has a definition and no place)
    fn half(f: &Func, at: &[(u32, u32)], ndef: &[u32], v: VReg, high: bool, depth: u32) -> Option<HalfWord> {
        if ndef[v.0 as usize] != 1 { return None; }
        let own = (!high).then_some(HalfWord::Low(v));
        if at[v.0 as usize] == NONE || depth == 0 { return own; }
        let (b, k) = at[v.0 as usize];
        let of = |x: VReg, high: bool| half(f, at, ndef, x, high, depth - 1);
        match f.blocks.insts(b as usize)[k as usize] {
            Inst::Mov(_, x) => of(x, high).or(own),
            Inst::Conv(Conv::IntToInt(IntTy { bits: 32, signed: false }), _, x) | Inst::IBinI(IOp::And, IntTy { bits: 64, .. }, _, x, 0xffff_ffff) =>
                if high { Some(HalfWord::Zero) } else { of(x, false).or(own) },
            Inst::Conv(Conv::IntToInt(IntTy { bits: 32, .. }), _, x) if !high => of(x, false).or(own),
            Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, x, 32) => if high { of(x, false) } else { Some(HalfWord::Zero) },
            Inst::IBinI(IOp::Shr, IntTy { bits: 64, signed: false }, _, x, 32) => if high { Some(HalfWord::Zero) } else { of(x, true).or(own) },
            Inst::IBin(IOp::Or, IntTy { bits: 64, .. }, _, x, y) => match (of(x, high), of(y, high)) {
                (Some(HalfWord::Zero), Some(h)) | (Some(h), Some(HalfWord::Zero)) => Some(h),
                _ => own,
            },
            Inst::Load(Mem::Int(1 | 2 | 4, false), ..) if high => Some(HalfWord::Zero),
            Inst::Iconst(_, k) if k as u64 >> if high { 32 } else { 0 } & 0xffff_ffff == 0 => Some(HalfWord::Zero),
            _ => own,
        }
    }
    // the words, by register, with how many reads take one half each
    let mut words: FxHashMap<u32, u32> = FxHashMap::default();
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::IBin(IOp::Or, IntTy { bits: 64, .. }, d, ..) = *i {
                let known = |high| half(f, &at, &ndef, d, high, 8).is_some_and(|h| h != HalfWord::Low(d));
                if ndef[d.0 as usize] == 1 && known(false) && known(true) { words.insert(d.0, 0); }
            }
        }
    }
    if words.is_empty() { return false; }
    // (where, the word, what the half is, the register that takes it)
    let mut takes: Vec<(u32, u32, u32, HalfWord, VReg)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let (d, w, high) = match *i {
                Inst::Conv(Conv::BitsToF(false), d, w) => (d, w, false),
                Inst::Conv(Conv::IntToInt(IntTy { bits: 32, signed: false }), d, w) => (d, w, false),
                Inst::IBinI(IOp::Shr, IntTy { bits: 64, signed: false }, d, w, 32) => (d, w, true),
                _ => continue,
            };
            let Some(n) = words.get_mut(&w.0) else { continue };
            *n += 1;
            takes.push((bi as u32, ii as u32, w.0, half(f, &at, &ndef, w, high, 8).unwrap(), d));
        }
    }
    takes.retain(|t| words[&t.2] == nuse[t.2 as usize]);
    if takes.is_empty() { return false; }
    let bits_of = |f: &Func, v: VReg| (at[v.0 as usize] != NONE).then(|| &f.blocks.insts(at[v.0 as usize].0 as usize)[at[v.0 as usize].1 as usize])
        .and_then(|i| if let Inst::Conv(Conv::FToBits(false), _, x) = *i { (ndef[x.0 as usize] == 1).then_some(x) } else { None });
    const LOW: IntTy = IntTy { bits: 32, signed: false };
    let mut moved: Vec<(VReg, VReg)> = Vec::new();
    for (b, k, _, h, d) in takes {
        let float = matches!(f.blocks.insts(b as usize)[k as usize], Inst::Conv(Conv::BitsToF(_), ..));
        let new = match h {
            HalfWord::Zero if float => Inst::Fconst(d, 0, false),
            HalfWord::Zero => Inst::Iconst(d, 0),
            HalfWord::Low(x) if float => match bits_of(f, x) {
                Some(y) => { moved.push((d, y)); Inst::Mov(d, y) }
                None => Inst::Conv(Conv::BitsToF(false), d, x),
            },
            HalfWord::Low(x) => Inst::Conv(Conv::IntToInt(LOW), d, x),
        };
        f.blocks.at_mut(b as usize).set(k as usize, new);
    }
    // `BitsToF(FToBits(x))` through the masks a half was taken with
    for b in 0..f.blocks.len() {
        for k in 0..f.blocks.insts(b).len() {
            let Inst::Conv(Conv::BitsToF(false), d, mut x) = f.blocks.insts(b)[k] else { continue };
            for _ in 0..8 {
                let (db, di) = at[x.0 as usize];
                if ndef[x.0 as usize] != 1 || db == u32::MAX { break; }
                match f.blocks.insts(db as usize)[di as usize] {
                    Inst::Mov(_, y) | Inst::Conv(Conv::IntToInt(IntTy { bits: 32, .. }), _, y) => x = y,
                    _ => break,
                }
            }
            if ndef[x.0 as usize] != 1 { continue; }
            if let Some(y) = bits_of(f, x) {
                f.blocks.at_mut(b).set(k, Inst::Mov(d, y));
                moved.push((d, y));
            }
        }
    }
    // the readers of a value moved out of a word read its source
    let mut to = vec![u32::MAX; nv];
    for (d, y) in moved { if ndef[d.0 as usize] == 1 { to[d.0 as usize] = y.0; } }
    let source = |v: VReg| {
        let mut v = v.0;
        while to[v as usize] != u32::MAX { v = to[v as usize]; }
        VReg(v)
    };
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() {
            // (the move itself is dead now)
            if matches!(*i, Inst::Mov(d, _) if to[d.0 as usize] != u32::MAX) { continue; }
            i.vregs_mut(&mut f.ops, |v| *v = source(*v));
        }
        b.term.vregs_mut(&mut f.ops, |v| *v = source(*v));
    }
    dce(f);
    true
}

/// What a register holds on every path to a point.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Known {
    Is(i64),
    NonZero,
    Any,
}

impl Known {
    fn meet(self, o: Known) -> Known {
        match (self, o) {
            (a, b) if a == b => a,
            (Known::Any, _) | (_, Known::Any) | (Known::Is(0), _) | (_, Known::Is(0)) => Known::Any,
            _ => Known::NonZero,
        }
    }
    fn truth(self) -> Option<bool> {
        match self {
            Known::Is(k) => Some(k != 0),
            Known::NonZero => Some(true),
            Known::Any => None,
        }
    }
}

/// Registers one run of `fold_known_branches` follows, about.
const KNOWN_REGS: usize = 64;

/// Branches the constants assigned on the way to them decide, across calls and joins: a drop flag
/// set on the only path to its test (`match t { Node(l, x, r) => .. }` moves the fields out, sets
/// the flag, calls and allocates, then tests it), and a value tested again below its first test.
/// `thread_known` reads such constants along a few effect-free blocks only. A flag's test holds
/// more than its branch: the arms drop what was moved out, so the value stays stored in its slot
/// and the flag in a register over every call.
///
/// Constants flow forward over the edges that can be taken (sparse conditional constant
/// propagation, over the registers the branches read); a branch adds what it tested on its edges.
/// The blocks keep their order. RELAX_OPT=-flagfold. Returns whether a branch went.
pub fn fold_known_branches(f: &mut Func) -> bool {
    if relax_backend::stats::opt_env_off("-flagfold") || f.blocks.len() < 4 { return false; }
    if !f.blocks.headers().iter().any(|b| matches!(b.term, Term::Branch(_, t, e) if t != e)) { return false; }
    let nv = f.vregs.len();
    // the definitions of each register, linked, and the registers a constant and something else set
    let mut head = vec![u32::MAX; nv];
    let mut defs: Vec<(u32, u32, u32)> = Vec::with_capacity(f.blocks.n_insts());
    let mut ndef = vec![0u32; nv];
    let mut konst = vec![false; nv];
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                let d = d.0 as usize;
                ndef[d] += 1;
                konst[d] |= matches!(i, Inst::Iconst(..));
                defs.push((bi as u32, ii as u32, head[d]));
                head[d] = defs.len() as u32 - 1;
            });
        }
    }
    // the registers each branch depends on; it is worth following with a flag among them, or when
    // another branch compares the same value
    let mut tests = vec![0u32; nv];
    // Append each branch's dependencies in discovery order. Most lists have
    // just the condition and one operand.
    let mut deps = Vec::new();
    let mut conds = Vec::new();
    let mut seen = vec![u32::MAX; nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e { continue; }
        let start = deps.len();
        deps.push(c);
        seen[c.0 as usize] = bi as u32;
        let (mut at, mut flag, mut tested) = (start, false, None);
        while at < deps.len() && deps.len() - start < KNOWN_REGS {
            let v = deps[at].0 as usize;
            at += 1;
            flag |= konst[v] && ndef[v] > 1;
            let mut d = head[v];
            while d != u32::MAX {
                let (db, di, next) = defs[d as usize];
                let i = &f.blocks.insts(db as usize)[di as usize];
                if v == c.0 as usize {
                    if let Inst::ICmpI(Cond::Eq | Cond::Ne, _, _, x, _) = *i { tested = Some(x); }
                }
                // What `known_step` reads, in operand order.
                let mut visit = |o: VReg| {
                    if std::mem::replace(&mut seen[o.0 as usize], bi as u32) != bi as u32 { deps.push(o); }
                };
                match *i {
                    Inst::Mov(_, a) | Inst::ICmpI(_, _, _, a, _) | Inst::IBinI(_, _, _, a, _) | Inst::Conv(Conv::IntToInt(_), _, a) => visit(a),
                    Inst::ICmp(_, _, _, a, b) | Inst::IBin(_, _, _, a, b) => { visit(a); visit(b); }
                    _ => {}
                }
                d = next;
            }
        }
        let tested = tested.unwrap_or(c);
        tests[tested.0 as usize] += 1;
        conds.push((start..deps.len(), (!flag).then_some(tested)));
    }
    conds.retain(|(_, tested)| tested.is_none_or(|x| tests[x.0 as usize] > 1));
    if conds.is_empty() { return false; }
    let mut changed = false;
    let mut index = seen;
    index.fill(u32::MAX);
    let mut steps = vec![Vec::new(); f.blocks.len()];
    let mut touched = Vec::new();
    let mut regs = Vec::new();
    // (the groups only take edges away: the order serves them all)
    let order = relax_backend::frame::block_rpo(f);
    let mut at = 0;
    while at < conds.len() {
        while at < conds.len() && (regs.is_empty() || regs.len() + conds[at].0.len() <= 2 * KNOWN_REGS) {
            for &v in &deps[conds[at].0.clone()] {
                if index[v.0 as usize] == u32::MAX {
                    index[v.0 as usize] = regs.len() as u32;
                    regs.push(v);
                    // Groups rewrite only terminators. The definition lists
                    // stay valid until the final unreachable-block cleanup.
                    let mut d = head[v.0 as usize];
                    while d != u32::MAX {
                        let (b, i, next) = defs[d as usize];
                        let block = &mut steps[b as usize];
                        if block.is_empty() { touched.push(b as usize); }
                        block.push(i);
                        d = next;
                    }
                }
            }
            at += 1;
        }
        // One transfer per instruction in program order, even for multiple results.
        for &b in &touched {
            steps[b].sort_unstable();
            steps[b].dedup();
        }
        changed |= fold_known_group(f, &index, regs.len(), &steps, &order, #[cfg(test)] &mut 0);
        for b in touched.drain(..) { steps[b].clear(); }
        for v in regs.drain(..) { index[v.0 as usize] = u32::MAX; }
    }
    if changed {
        crate::loops::clear_unreachable(f);
        live_dce(f);
    }
    changed
}

/// The results of `i` in `st`, one entry per register `index` numbers.
fn known_step(ops: &OpPool, i: &Inst, index: &[u32], st: &mut [Known]) {
    let at = |v: VReg| Some(index[v.0 as usize] as usize).filter(|&k| k != u32::MAX as usize);
    let get = |st: &[Known], v: VReg| at(v).map_or(Known::Any, |k| st[k]);
    let int = |st: &[Known], v: VReg| if let Known::Is(k) = get(st, v) { Some(k) } else { None };
    let is = |k: Option<i64>| k.map_or(Known::Any, Known::Is);
    let r = match *i {
        Inst::Iconst(_, k) => Known::Is(k),
        Inst::Mov(_, a) => get(st, a),
        Inst::IBinI(op, it, _, a, k) => is(int(st, a).and_then(|x| fold_ibin(op, it, x, k))),
        Inst::IBin(op, it, _, a, b) => is(int(st, a).zip(int(st, b)).and_then(|(x, y)| fold_ibin(op, it, x, y))),
        Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), _, _, a, 0) if get(st, a) == Known::NonZero => Known::Is((c == Cond::Ne) as i64),
        Inst::ICmpI(c, signed, _, a, k) => is(int(st, a).map(|x| cmp_i(c, signed, x, k) as i64)),
        Inst::ICmp(c, signed, _, a, b) => is(int(st, a).zip(int(st, b)).map(|(x, y)| cmp_i(c, signed, x, y) as i64)),
        Inst::Conv(c @ Conv::IntToInt(_), _, a) => is(int(st, a).and_then(|x| match fold_conv(c, K::I(x)) {
            Some(K::I(k)) => Some(k),
            _ => None,
        })),
        _ => Known::Any,
    };
    for_defs(ops, i, |d| if let Some(k) = at(d) { st[k] = r; });
}

/// `order`: every block once in reverse postorder, shared by all groups.
fn fold_known_group(f: &mut Func, index: &[u32], n: usize, steps: &[Vec<u32>], order: &[u32], #[cfg(test)] probes: &mut usize) -> bool {
    use std::rc::Rc;
    let nb = f.blocks.len();
    // Most blocks leave this group's registers untouched. Forward their
    // input by reference and detach only for definitions, refinements and joins.
    let out_of = |f: &Func, b: usize, mut st: Rc<[Known]>| {
        if !steps[b].is_empty() {
            let dst = Rc::make_mut(&mut st);
            for &ii in &steps[b] { known_step(&f.ops, &f.blocks.insts(b)[ii as usize], index, dst); }
        }
        st
    };
    // None is unreachable. A register read before any write holds anything.
    let mut entry: Vec<Option<Rc<[Known]>>> = vec![None; nb];
    entry[0] = Some(vec![Known::Any; n].into());
    // Everyone starts queued in RPO. Only a changed input to a block already
    // visited needs a second visit. Never rescan the ranks inside a back edge.
    let mut queued = vec![true; nb];
    let mut sweep = order.iter().copied();
    let mut revisit = std::collections::VecDeque::new();
    while let Some(b) = sweep.next().or_else(|| revisit.pop_front()) {
        #[cfg(test)]
        { *probes += 1; }
        let b = b as usize;
        queued[b] = false;
        let Some(input) = &entry[b] else { continue };
        let st = out_of(f, b, input.clone());
        let mut flow = |to: u32, st: &Rc<[Known]>| {
            let at = &mut entry[to as usize];
            if let Some(prev) = at {
                if Rc::ptr_eq(prev, st) { return; }
                // A shared input often already covers the incoming facts.
                // Detach only when the first register actually changes.
                let Some(k) = prev.iter().zip(st.iter()).position(|(&a, &x)| a.meet(x) != a) else { return };
                for (a, &x) in Rc::make_mut(prev)[k..].iter_mut().zip(&st[k..]) {
                    *a = a.meet(x);
                }
            } else {
                *at = Some(st.clone());
            }
            if !std::mem::replace(&mut queued[to as usize], true) {
                revisit.push_back(to);
            }
        };
        match f.blocks[b].term {
            Term::Branch(c, t, e) if t != e && index[c.0 as usize] != u32::MAX => {
                let ci = index[c.0 as usize] as usize;
                let way = st[ci].truth();
                // `x == k` / `x != k` computed here, with x unchanged since
                let test = last_def(&f.ops, f.blocks.insts(b), c).and_then(|k| match f.blocks.insts(b)[k] {
                    Inst::ICmpI(cond @ (Cond::Eq | Cond::Ne), _, _, x, imm)
                        if x != c && index[x.0 as usize] != u32::MAX && last_def(&f.ops, &f.blocks.insts(b)[k + 1..], x).is_none() =>
                        Some((cond == Cond::Eq, index[x.0 as usize] as usize, imm)),
                    _ => None,
                });
                for (to, taken) in [(t, true), (e, false)] {
                    if way.is_some_and(|w| w != taken) { continue; }
                    let mut edge = st.clone();
                    if way.is_none() {
                        Rc::make_mut(&mut edge)[ci] = if taken { Known::NonZero } else { Known::Is(0) };
                    }
                    if let Some((eq, x, imm)) = test {
                        if !matches!(edge[x], Known::Is(_)) {
                            if eq == taken { Rc::make_mut(&mut edge)[x] = Known::Is(imm); }
                            else if imm == 0 { Rc::make_mut(&mut edge)[x] = Known::NonZero; }
                        }
                    }
                    flow(to, &edge);
                }
            }
            ref t => for s in t.succs(&f.ops) { flow(s, &st); },
        }
    }
    let mut changed = false;
    for (b, input) in entry.into_iter().enumerate() {
        let Term::Branch(c, t, e) = f.blocks[b].term else { continue };
        if t == e || index[c.0 as usize] == u32::MAX { continue; }
        let Some(input) = input else { continue };
        let st = out_of(f, b, input);
        let Some(way) = st[index[c.0 as usize] as usize].truth() else { continue };
        f.blocks[b].term = Term::Jump(if way { t } else { e });
        changed = true;
    }
    changed
}

fn last_def(ops: &OpPool, insts: &[Inst], v: VReg) -> Option<usize> {
    insts.iter().rposition(|i| {
        let mut hit = false;
        for_defs(ops, i, |d| hit |= d == v);
        hit
    })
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
///   iteration on its path, the write-backs on the loop's exits before it. Such a loop is
///   promoted for its carried fields only (below). RELAX_OPT=-promotereach: a capture anywhere in the
///   function counts (A/B);
/// * every access in the loop through a pointer based on the parameter is a plain load or store
///   through the parameter, and every one overlapping the field has its exact offset and type;
/// * no atomic or fence in the loop but relaxed loads through pointers not based on the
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
    if forward_only(f) || (!f.any_marked(NOALIAS) && f.slots.is_empty()) {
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
        let borrows = !a.header_loops(f).is_empty() && !f.slots.is_empty() && f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, any_call!())));
        // the scan an earlier pass left, when it still describes `f`
        let scan = borrows.then(|| a.take_slot_scan(f));
        let (preds, loops) = a.preds_header_loops(f);
        let mut progressed = false;
        for (h, body) in loops {
            if *h == 0 || (one && done.contains_key(h)) {
                continue;
            }
            let st = done.entry(*h).or_default();
            if scan.as_ref().is_some_and(|sc| promote_borrowed_loop_slot(f, *h, body, preds, sc, &mut local_tried, borrow_sync.entry(*h).or_default()))
                || (f.any_marked(NOALIAS) && promote_in_loop(f, preds, *h, body, st)) {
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
    for p in &f.params { seen[p.vreg.0 as usize] = true; }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, inst) in b.insts.iter().enumerate() {
            for_defs(&f.ops, inst, |v| {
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
    let dom = DomTree::build(f);
    let mut changed = false;
    for (b, k, dst, key) in other {
        if let Some(&(head, src)) = leaders.get(&key) {
            if head != b && dom.reaches_and_dominates(head as u32, b as u32)
                && (!f.has(src, NONNULL) || f.has(dst, NONNULL)) {
                f.blocks.at_mut(b).set(k, Inst::Mov(dst, src));
                changed = true;
            }
        }
    }
    changed
}

// A mutable index can be initialized with a constant on the entry edge
// and checked on the backedge. Walk back to the last write or a proving
// edge on every path. A cycle without writes preserves the incoming bound.
fn guarded_index(f: &Func, preds: &PredGraph, x: VReg, (b, k): (usize, usize)) -> Option<u64> {
    let written = |i: &Inst| {
        let mut writes = false;
        for_defs(&f.ops, i, |d| writes |= x == d);
        writes
    };
    if f.blocks.insts(b)[..k].iter().any(written) { return None; }
    let mut pending = vec![b];
    let mut seen = vec![false; f.blocks.len()];
    let mut bound = None;
    while let Some(b) = pending.pop() {
        if std::mem::replace(&mut seen[b], true) { continue; }
        if b == 0 || preds[b].is_empty() { return None; }
        for &p in &preds[b] {
            let from = f.blocks.at(p as usize);
            if let (Term::Branch(c, yes, no), Some(&Inst::ICmpI(cc, false, d, y, n))) = (&from.term, from.insts.last()) {
                let copy = matches!(from.insts, [.., Inst::Mov(dst, src), _] if *dst == x && *src == y);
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
    if !f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::IBinI(IOp::Shl, _, _, _, 1..=6))) { return false; }
    let (preds, loops) = natural_loops(f);
    if loops.is_empty() { return false; }
    let nv = f.vregs.len();
    let mut defs = vec![None; nv];
    let mut seen = vec![false; nv];
    for p in &f.params { seen[p.vreg.0 as usize] = true; }
    for (b, block) in f.blocks.iter().enumerate() {
        for (k, i) in block.insts.iter().enumerate() {
            for_defs(&f.ops, i, |v| {
                let v = v.0 as usize;
                defs[v] = (!seen[v]).then_some((b, k));
                seen[v] = true;
            });
        }
    }
    let def = |v: VReg| defs[v.0 as usize].map(|(b,k)| &f.blocks.insts(b)[k]);
    let slot = |v| match def(v)? { Inst::SlotAddr(_, s) => Some(*s), _ => None };
    // At a copy of the outer counter, its unique incoming edge may have
    // checked the old value. No definition between compare and copy is allowed.
    let upper = |v: VReg| -> Option<u64> {
        let (b,k) = defs[v.0 as usize]?;
        match f.blocks.insts(b)[k] {
            Inst::Iconst(_, n) => Some(n as u64),
            Inst::IBinI(IOp::And, ty, _, _, mask) if ty.bits == pointer_bits => Some(mask as u64),
            Inst::Mov(_, src) if b != 0 && preds[b].len() == 1 => {
                let from = f.blocks.at(preds[b][0] as usize);
                let Term::Branch(c, yes, no) = from.term else { return None };
                let Inst::ICmpI(cc, false, d, x, n) = *from.insts.last()? else { return None };
                if yes == no || d != c || d == src || x != src { return None; }
                let mut modified = false;
                for i in &f.blocks.insts(b)[..k] { for_defs(&f.ops, i, |d| modified |= d == src); }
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
    let dom = DomTree::build(f);
    let dominates = |b: usize, h: usize| dom.dominates(b as u32, h as u32);
    let mut changed = false;
    for (h, body) in &loops {
        if *h == 0 || loops.iter().any(|(other, _)| h != other && body[*other as usize]) { continue; }
        let blocks: Vec<_> = (0..body.len()).filter(|&b| body[b]).collect();
        let outside: Vec<_> = f.blocks.iter().enumerate().filter(|(b, block)| !body.get(*b).copied().unwrap_or(false) && block.term.succs(&f.ops).any(|s| s == *h)).map(|(b, _)| b as u32).collect();
        if outside.is_empty() || outside.iter().any(|&b| !matches!(f.blocks[b as usize].term, Term::Jump(_) | Term::Branch(..))) { continue; }
        let mut accesses = Vec::new();
        let mut exits = Vec::new();
        let mut safe = true;
        for &bi in &blocks {
            let b = f.blocks.at(bi);
            if !matches!(b.term, Term::Jump(_) | Term::Branch(..)) { safe = false; break; }
            for e in b.term.succs(&f.ops) {
                if e as usize >= body.len() { safe = false; break; }
                if !body[e as usize] && !exits.contains(&e) { exits.push(e); }
            }
            for i in b.insts {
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
                for i in f.blocks.insts(bi) {
                    for_defs(&f.ops, i, |v| { used.insert(v); });
                    for_uses(&f.ops, i, |v| { used.insert(v); });
                }
                term_uses(&f.ops, &f.blocks[bi].term, &mut terms);
                used.extend(terms.iter().copied());
            }
            ints = used.iter().filter(|v| f.cls(**v) == Cls::I).count();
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
            let pos = f.blocks.term_pos(target as usize);
            let b = f.blocks.len() as u32;
            f.blocks.push(BlockBuf { pos: vec![pos; insts.len()], insts, term: Term::Jump(target), term_pos: pos, count: -1.0 });
            b
        };
        let init = edge(f, *h, fields.iter().map(|&(p, o, m, r)| Inst::Load(m, r, p, o)).collect());
        for b in outside { retarget(&mut f.blocks[b as usize].term, *h, init); }
        let nuse = copy_use_counts(f);
        for &b in &blocks {
            let mut k = 0;
            while k < f.blocks.insts(b).len() {
                let i = f.blocks.insts(b)[k].clone();
                k += 1;
                let (Inst::Store(m, p, o, _) | Inst::Load(m, _, p, o)) = i else { continue };
                let Some(&(_, _, _, r)) = fields.iter().find(|x| (x.0, x.1, x.2) == (p, o, m)) else { continue };
                let at = k - 1;
                let new = match i {
                    Inst::Load(_, d, ..) => Inst::Mov(d, r),
                    Inst::Store(Mem::Int(w, signed), _, _, v) if w < 8 =>
                        Inst::Conv(Conv::IntToInt(IntTy { bits: w * 8, signed }), r, v),
                    Inst::Store(_, _, _, v) => {
                        // The stored value's only reader was this store and the instruction in
                        // front of it computes it without reading the field: it writes the field's
                        // register itself, no copy on the recurrence.
                        let direct = at > 0 && v != r && nuse[v.0 as usize] == 1 && f.cls(v) == f.cls(r) && {
                            let prev = &f.blocks.insts(b)[at - 1];
                            let (mut defs, mut only, mut reads) = (0, true, false);
                            for_defs(&f.ops, prev, |d| { defs += 1; only &= d == v; });
                            for_uses(&f.ops, prev, |u| reads |= u == r || u == v);
                            defs == 1 && only && !reads
                        };
                        if direct {
                            let mut block = f.blocks.at_mut(b);
                            block.inst_mut(at - 1).vregs_mut(&mut f.ops, |x| if *x == v { *x = r; });
                            block.remove(at);
                            k -= 1;
                            continue;
                        }
                        Inst::Mov(r, v)
                    }
                    _ => unreachable!(),
                };
                f.blocks.at_mut(b).set(at, new);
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
fn promote_borrowed_loop_slot(f: &mut Func, h: u32, body: &[bool], preds: &PredGraph, scan: &SlotScan, tried: &mut Vec<(u32, usize)>, sync_used: &mut usize) -> bool {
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
            let Some(CallRef { callee: c, .. }) = f.ops.as_call(&f.blocks.insts(b)[i]) else { unreachable!() };
            reaches[b] && !f.nocapture_of(c, k as usize).any(|x| !x.2)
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
            for s in f.blocks[b as usize].term.succs(&f.ops).filter(|&s| inside(s)) {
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
        let mut safe = !f.blocks.iter().flat_map(|b| b.insts).any(|i|
            matches!(i, Inst::IBinI(IOp::Add, it, _, base, _) if it.bits != 64 && belongs(*base)));
        for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, _)| body[*bi]) {
            if matches!(b.term, Term::Invoke(_, u) if inside(u))
                || !matches!(b.term, Term::Jump(_) | Term::Branch(..) | Term::Invoke(..)) { safe = false; break; }
            let invoke = matches!(b.term, Term::Invoke(..));
            if !invoke { exit_targets.extend(b.term.succs(&f.ops).filter(|&t| !inside(t))); }
            for (ii, i) in b.insts.iter().enumerate() {
                let invoking = invoke && ii + 1 == b.insts.len();
                let borrow = matches!(f.ops.as_call(i), Some(CallRef { args, .. }) if args.iter().any(|&v| belongs(v)));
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
                    Inst::Mov(..) | Inst::SlotAddr(..) | Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..) | any_call!() => {}
                    _ => for_uses(&f.ops, i, |v| safe &= !belongs(v)),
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
            f.blocks.push(BlockBuf { pos: vec![pos; insts.len()], insts, term: Term::Jump(target), term_pos: pos, count: -1.0 });
            b
        };
        let init = std::iter::once(Inst::SlotAddr(base, slot as u32)).chain(reload()).collect();
        let pre = edge(f, h, init, f.blocks.term_pos(h as usize));
        for b in outside { retarget(&mut f.blocks[b as usize].term, h, pre); }
        let mut exits = Vec::new();
        for bi in 0..body.len() {
            if !body[bi] { continue; }
            let mut b = f.blocks.at_mut(bi);
            let invoke = matches!(b.term, Term::Invoke(..));
            let len = b.insts().len();
            let mut invoke_borrows = false;
            let (old, old_pos) = b.take();
            for (ix, (mut i, pos)) in old.into_iter().zip(old_pos).enumerate() {
                let borrow = matches!(f.ops.as_call(&i), Some(CallRef { args: a, .. }) if a.iter().any(|&r| belongs(r)));
                let invokes = invoke && ix + 1 == len;
                if borrow || invokes {
                    for st in flush() { b.push(st, pos); }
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
                b.push(i, pos);
                if borrow && !invokes { for ld in reload() { b.push(ld, pos); } }
                invoke_borrows |= invokes && borrow;
            }
            let pos = b.term_pos();
            if let Term::Invoke(normal, _) = b.term {
                // The unwind pad sees the callee's final memory (including partial writes).
                // The normal edge reloads only when it returns to the promoted region.
                if invoke_borrows && inside(normal) {
                    let x = edge(f, normal, reload().collect(), pos);
                    if let Term::Invoke(n, _) = &mut f.blocks[bi].term { *n = x; }
                }
                continue;
            }
            for t in f.blocks[bi].term.succs(&f.ops).collect::<Vec<_>>() {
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

/// Definitions per vreg over all blocks, a parameter counting as one.
fn def_counts(f: &Func) -> Vec<u32> {
    let mut ndef = vec![0u32; f.vregs.len()];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
    }
    ndef
}

fn promote_in_loop(f: &mut Func, preds: &PredGraph, h: u32, body: &[bool], (tried, n_fields, n_writebacks): &mut (Vec<VReg>, usize, usize)) -> bool {
    let n = f.blocks.len();
    let nv = f.vregs.len();
    // the parameters the loop loads through: a field of no other one can promote
    let mut loaded: Vec<VReg> = Vec::new();
    // anything in the loop that stops every promotion, and what stops only stored fields
    let mut atomic_or_fence = false;
    let mut calls = 0usize;
    let mut has_invoke = false;
    for bi in 0..n {
        if !body[bi] {
            continue;
        }
        has_invoke |= matches!(f.blocks[bi].term, Term::Invoke(..));
        for i in f.blocks.insts(bi) {
            match i {
                // RELAX_OPT=-promoterelaxed: any atomic stops the promotion (bisection)
                Inst::AtomicLoad(_, AtomOrd::Relaxed, ..) if !relax_backend::stats::opt_env_off("-promoterelaxed") => {}
                Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) | Inst::FpEnv(..) => atomic_or_fence = true,
                any_call!() => calls += 1,
                Inst::Load(_, _, base, _) if f.has(*base, NOALIAS) && !loaded.contains(base) => loaded.push(*base),
                _ => {}
            }
        }
    }
    if atomic_or_fence {
        return false;
    }
    // vregs with one definition, the parameters among them: counted for the first candidate
    let mut ndef: Vec<u32> = Vec::new();
    // the blocks the header can be reached from: the loop, and what may run before an iteration of it
    let reaching = || {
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
        before
    };
    let mut before: Vec<bool> = Vec::new();
    let mut did = false;
    for p in f.noalias().collect::<Vec<_>>() {
        if tried.contains(&p) {
            continue;
        }
        tried.push(p);
        if !loaded.contains(&p) {
            continue;
        }
        // the accesses through p in the loop
        let mut fields: Vec<(i32, Mem, bool, bool, u32)> = Vec::new(); // offset, type, loaded, stored, accesses
        for i in (0..n).filter(|&bi| body[bi] && f.blocks[bi].may_have(op::LOAD | op::STORE)).flat_map(|bi| f.blocks.insts(bi)) {
            let (m, off, store) = match *i {
                Inst::Load(m, _, base, off) if base == p => (m, off, false),
                Inst::Store(m, base, off, _) if base == p => (m, off, true),
                _ => continue,
            };
            match fields.iter_mut().find(|x| x.0 == off && x.1 == m) {
                Some(x) => {
                    x.2 |= !store;
                    x.3 |= store;
                    x.4 += 1;
                }
                None => fields.push((off, m, !store, store, 1)),
            }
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
            if !f.deref_of(p).is_some_and(|sz| x.0 >= 0 && (x.0 as i64 + size(x.1) as i64) <= sz as i64) {
                continue;
            }
            take.push(*x);
        }
        // (write-only fields are left: without a loaded one the rest need not be asked)
        if !take.iter().any(|x| x.2) {
            continue;
        }
        if ndef.is_empty() {
            ndef = def_counts(f);
            before = reaching();
        }
        // defined once, as a parameter
        if ndef[p.0 as usize] != 1 {
            continue;
        }
        // RELAX_OPT=-owned: by-value argument copies as any noalias param (bisection)
        let owned = f.has(p, OWNED) && !relax_backend::stats::opt_env_off("-owned");
        // the vregs based on p: moves and arithmetic on one, and call results when a based-on
        // pointer went into the call
        let mut based = vec![false; nv];
        based[p.0 as usize] = true;
        let mut grew = true;
        while grew {
            grew = false;
            for b in &f.blocks {
                for i in b.insts {
                    if matches!(i, Inst::Load(..) | Inst::LoadX(..) | Inst::AtomicLoad(..)) {
                        continue;
                    }
                    let mut any = false;
                    for_uses(&f.ops, i, |u| any |= based[u.0 as usize]);
                    if any {
                        for_defs(&f.ops, i, |d| {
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
            for i in b.insts {
                match i {
                    Inst::Store(_, _, _, src) | Inst::StoreX(_, _, _, _, _, src) | Inst::VStore(_, _, src) | Inst::AtomicStore(_, _, _, src) => c |= based[src.0 as usize],
                    Inst::AtomicRmw(_, _, _, _, _, src) => c |= based[src.0 as usize],
                    Inst::AtomicCas(_, _, _, _, _, e, nw) | Inst::VMaskStore(_, _, e, _, nw) => c |= based[e.0 as usize] || based[nw.0 as usize],
                    _ if let Some(CallRef { callee: cl, args, .. }) = f.ops.as_call(i) => {
                        c |= args.iter().enumerate().any(|(k, a)| based[a.0 as usize] && !sroa_nocapture(cl, k));
                        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = cl {
                            c |= based[v.0 as usize];
                        }
                    }
                    _ => {}
                }
            }
            if let Some(vs) = f.ops.as_ret(&b.term) {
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
        // whether anything else based on p is used in the loop
        let mut bad = false;
        for bi in 0..n {
            if !body[bi] {
                continue;
            }
            for i in f.blocks.insts(bi) {
                match i {
                    Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) if *base == p => {}
                    _ if let Some(CallRef { args, .. }) = f.ops.as_call(i) => bad |= args.iter().any(|a| based[a.0 as usize]),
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
                for t in f.blocks[bi].term.succs(&f.ops) {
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
                    let blk = f.blocks.at(x);
                    if matches!(blk.term, any_ret!()) || body[x] {
                        return false;
                    }
                    let mut touches = false;
                    for i in blk.insts {
                        for_uses(&f.ops, i, |u| touches |= based[u.0 as usize]);
                    }
                    if touches {
                        return false;
                    }
                    work.extend(blk.term.succs(&f.ops));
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
        let hp = f.blocks.insts(h as usize).first().map(|_| f.blocks.pos(h as usize).at(0)).unwrap_or(f.blocks.term_pos(h as usize));
        f.blocks.push(BlockBuf { insts: Vec::new(), pos: Vec::new(), term: Term::Jump(h), term_pos: hp, count: -1.0 });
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
            f.blocks.at_mut(pre as usize).push(Inst::Load(x.1, r, p, x.0), hp);
        }
        for bi in 0..n {
            if !body[bi] {
                continue;
            }
            for k in 0..f.blocks.insts(bi).len() {
                let rewrite = match &f.blocks.insts(bi)[k] {
                    Inst::Load(m, d, base, off) if *base == p => take.iter().position(|x| x.0 == *off && x.1 == *m).map(|t| Inst::Mov(*d, regs[t])),
                    Inst::Store(m, base, off, src) if *base == p => take.iter().position(|x| x.0 == *off && x.1 == *m).map(|t| match m {
                        Mem::Int(w, signed) if *w < 8 => Inst::Conv(Conv::IntToInt(IntTy { bits: *w * 8, signed: *signed }), regs[t], *src),
                        _ => Inst::Mov(regs[t], *src),
                    }),
                    _ => None,
                };
                if let Some(i) = rewrite {
                    f.blocks.at_mut(bi).set(k, i);
                }
            }
        }
        // write-back of the stored fields on every edge out of the loop: one block per distinct
        // target (LoopSimplify's dedicated exits), the loop's edges to it redirected; and before
        // every call in the loop
        let stored: Vec<usize> = (0..take.len()).filter(|t| take[*t].3).collect();
        if !stored.is_empty() && call_writebacks > 0 {
            for bi in 0..n {
                if !body[bi] || !f.blocks.insts(bi).iter().any(|i| matches!(i, any_call!())) {
                    continue;
                }
                let mut blk = f.blocks.at_mut(bi);
                let (insts, pos) = blk.take();
                for (i, at) in insts.into_iter().zip(pos) {
                    if matches!(i, any_call!()) {
                        for &k in &stored {
                            blk.push(Inst::Store(take[k].1, p, take[k].0, regs[k]), at);
                        }
                    }
                    blk.push(i, at);
                }
            }
        }
        if !stored.is_empty() {
            for &t in &exit_targets {
                let x = f.blocks.len() as u32;
                let tp = f.blocks.iter().enumerate().find(|(bi, b)| body[*bi] && b.term.succs(&f.ops).any(|s| s == t)).map(|(_, b)| b.term_pos()).unwrap_or(0);
                let ins: Vec<Inst> = stored.iter().map(|&k| Inst::Store(take[k].1, p, take[k].0, regs[k])).collect();
                let np = ins.len();
                f.blocks.push(BlockBuf { insts: ins, pos: vec![tp; np], term: Term::Jump(t), term_pos: tp, count: -1.0 });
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
        ndef[p.vreg.0 as usize] += 2;
    }
    let mut tu = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    // candidates: (block, i0 = Mov(p, x), i1 = Add(t, p, K), i2 = Mov(x, t))
    let mut cands: Vec<(usize, usize, usize, usize, VReg, VReg, VReg, i64)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (i0, inst) in b.insts.iter().enumerate() {
            let Inst::Mov(p, x) = *inst else { continue };
            if p == x || ndef[p.0 as usize] != 1 || ndef[x.0 as usize] < 2 || f.cls(p) != Cls::I {
                continue;
            }
            // the add of p and the move back into x, with no other write of p or x before them
            let mut add: Option<(usize, VReg, i64)> = None;
            let mut back: Option<usize> = None;
            for (k, j) in b.insts.iter().enumerate().skip(i0 + 1) {
                let mut hit = false;
                for_defs(&f.ops, j, |d| hit |= d == x || d == p);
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
            term_uses(&f.ops, &b.term, &mut tu);
            if tu.contains(&p) {
                ok = false;
                break;
            }
            for (ii, i) in b.insts.iter().enumerate() {
                let mut reads = false;
                for_uses(&f.ops, i, |u| reads |= u == p);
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
                for_defs(&f.ops, i, |d| w |= d == x);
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
            for s in f.blocks[bx as usize].term.succs(&f.ops) {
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
            match &mut *f.blocks.at_mut(bi).inst_mut(ii) {
                Inst::Load(_, _, base, o) | Inst::VLoad(_, base, o) | Inst::Store(_, base, o, _) | Inst::VStore(base, o, _) => {
                    *base = x;
                    *o = (*o as i64 + d) as i32;
                }
                _ => unreachable!(),
            }
        }
        // the step in place where x took t: x = x + K (t had no other reader); p = x and the
        // add into t have no reader left
        let Inst::IBinI(_, it, ..) = f.blocks.insts(m)[i1] else { unreachable!() };
        f.blocks.at_mut(m).set(i2, Inst::IBinI(IOp::Add, it, x, x, k));
        dead.push((m, i0));
        dead.push((m, i1));
    }
    dead.sort_unstable_by(|a, b| b.cmp(a));
    for &(m, i0) in &dead {
        f.blocks.at_mut(m).remove(i0);
    }
    !dead.is_empty()
}

// A copy is a necessary input to each whole-slot forwarding pass. Many
// bodies still have stack slots after scalar promotion but no copies.
fn has_copy(f: &Func) -> bool {
    f.blocks.insts_with(op::COPY).any(|i| matches!(i, Inst::Copy(..)))
}

/// Sites grouped by a dense slot or register number, newest first. A body
/// needs just two buffers even when most lists have only one or two entries.
#[derive(Default)]
pub(crate) struct SiteLists<T> {
    /// per key its newest site, u32::MAX: none
    head: Vec<u32>,
    /// a site and the one pushed before it under the same key
    sites: Vec<(T, u32)>,
}

const _: () = assert!(size_of::<(u32, u32)>() == 8 && size_of::<((u32, u32), u32)>() == 12);

impl<T: Copy> SiteLists<T> {
    pub(crate) fn new(n: usize) -> Self {
        Self { head: vec![u32::MAX; n], sites: Vec::new() }
    }

    /// Empty lists for `n` keys, in the buffers of a kept scratch.
    fn reset(&mut self, n: usize) {
        reset_kept(&mut self.head, n, u32::MAX);
        ready_kept(&mut self.sites);
    }

    pub(crate) fn push(&mut self, key: usize, site: T) {
        assert!(self.sites.len() < u32::MAX as usize, "too many sites");
        let prev = std::mem::replace(&mut self.head[key], self.sites.len() as u32);
        self.sites.push((site, prev));
    }

    pub(crate) fn iter(&self, key: usize) -> impl Iterator<Item = T> + '_ {
        let mut next = self.head[key];
        std::iter::from_fn(move || {
            let &(site, prev) = self.sites.get(next as usize)?;
            next = prev;
            Some(site)
        })
    }

    /// The site pushed last.
    fn first(&self, key: usize) -> Option<T> {
        self.sites.get(self.head[key] as usize).map(|s| s.0)
    }

    fn is_empty(&self, key: usize) -> bool {
        self.head[key] == u32::MAX
    }

    fn is_singleton(&self, key: usize) -> bool {
        self.sites.get(self.head[key] as usize).is_some_and(|s| s.1 == u32::MAX)
    }
}

/// A set of block numbers that a new stamp empties.
#[derive(Default)]
struct StampSet {
    stamp: Vec<u32>,
    now: u32,
}

impl StampSet {
    fn reset(&mut self, n: usize) {
        if self.stamp.len() < n { relax_base::zone_alloc::kept_with(|| self.stamp.resize(n, 0)); }
        if self.now == u32::MAX {
            self.stamp.fill(0);
            self.now = 0;
        }
        self.now += 1;
    }

    #[inline]
    fn has(&self, i: usize) -> bool {
        self.stamp[i] == self.now
    }

    /// Whether `i` was not in the set.
    #[inline]
    fn insert(&mut self, i: usize) -> bool {
        std::mem::replace(&mut self.stamp[i], self.now) != self.now
    }
}

/// An empty buffer of a kept scratch. Its first allocation is the kept phase's, where growth then
/// stays: nothing a thread keeps between functions pins a chunk of the compiler arena.
fn ready_kept<T>(v: &mut Vec<T>) -> &mut Vec<T> {
    v.clear();
    if v.capacity() == 0 { relax_base::zone_alloc::kept_with(|| v.reserve_exact(16)); }
    v
}

fn reset_kept<T: Clone>(v: &mut Vec<T>, len: usize, value: T) -> &mut Vec<T> {
    v.clear();
    if v.capacity() < len { relax_base::zone_alloc::kept_with(|| v.reserve(len)); }
    v.resize(len, value);
    v
}

/// What the slot passes' scratch may hold between functions: past this the buffers over
/// SCRATCH_KEEP_LARGE go, and all of them when the rest is still past it, so a giant function
/// leaves nothing pinned on each worker.
const SCRATCH_KEEP_BYTES: usize = 512 << 10;
const SCRATCH_KEEP_LARGE: usize = 16 << 10;

/// A zeroed matrix of `total` words for one pass: in the scratch's buffer when the scratch may keep
/// it, else in `own`, freshly allocated, where a row nobody writes takes no memory.
fn zeroed_matrix<'a>(kept: &'a mut Vec<u64>, own: &'a mut Vec<u64>, total: usize) -> &'a mut [u64] {
    if total.saturating_mul(size_of::<u64>()) <= SCRATCH_KEEP_BYTES { return reset_kept(kept, total, 0); }
    *own = vec![0; total];
    own
}

trait KeptBuffer {
    /// its capacity
    fn bytes(&self) -> usize;
    /// frees what is over SCRATCH_KEEP_LARGE
    fn free_large(&mut self);
    /// frees what a program domain holds: its heap ends before the thread does
    fn leave_domain(&mut self);
    /// a new buffer of `bytes` bytes
    #[cfg(test)]
    fn hold(&mut self, bytes: usize);
}

impl<T> KeptBuffer for Vec<T> {
    #[inline]
    fn bytes(&self) -> usize { self.capacity() * size_of::<T>() }
    fn free_large(&mut self) {
        if self.bytes() > SCRATCH_KEEP_LARGE { *self = Vec::new(); }
    }
    fn leave_domain(&mut self) {
        if self.capacity() != 0 && relax_base::zone_alloc::domain_owns(self.as_ptr().cast()) { *self = Vec::new(); }
    }
    #[cfg(test)]
    fn hold(&mut self, bytes: usize) { *self = Vec::with_capacity(bytes / size_of::<T>()); }
}

impl<T> KeptBuffer for SiteLists<T> {
    #[inline]
    fn bytes(&self) -> usize { self.head.bytes() + self.sites.bytes() }
    fn free_large(&mut self) {
        self.head.free_large();
        self.sites.free_large();
    }
    fn leave_domain(&mut self) {
        self.head.leave_domain();
        self.sites.leave_domain();
    }
    #[cfg(test)]
    fn hold(&mut self, bytes: usize) {
        self.head.hold(bytes);
        self.sites.hold(bytes);
    }
}

impl KeptBuffer for StampSet {
    #[inline]
    fn bytes(&self) -> usize { self.stamp.bytes() }
    fn free_large(&mut self) { self.stamp.free_large(); }
    fn leave_domain(&mut self) { self.stamp.leave_domain(); }
    #[cfg(test)]
    fn hold(&mut self, bytes: usize) { self.stamp.hold(bytes); }
}

macro_rules! slot_opt_scratch {
    ($($(#[$attr:meta])* $field:ident: $ty:ty,)*) => {
        /// The slot passes' buffers, kept per thread between functions: capacity only, a pass
        /// resets each one it uses.
        #[derive(Default)]
        struct SlotOptScratch { $($(#[$attr])* $field: $ty,)* }

        impl SlotOptScratch {
            fn bytes(&self) -> usize { 0 $(+ self.$field.bytes())* }
            fn trim(&mut self) {
                // (whatever the phase now: the run phase that filled a buffer may have ended)
                $(self.$field.leave_domain();)*
                if self.bytes() <= SCRATCH_KEEP_BYTES { return; }
                $(self.$field.free_large();)*
                if self.bytes() > SCRATCH_KEEP_BYTES { *self = Self::default(); }
            }
            #[cfg(test)]
            fn hold_each(&mut self, bytes: usize) { $(self.$field.hold(bytes);)* }
        }
    };
}

slot_opt_scratch! {
    // per slot
    /// split_wide_slot_accesses: 0 unseen, else its accesses' width; 254: several, 255: left alone
    width: Vec<u8>,
    ranges: SiteLists<(i64, i64)>,
    relevant: Vec<bool>,
    used: Vec<bool>,
    tracked: Vec<bool>,
    nc_only: Vec<bool>,
    read: Vec<bool>,
    nout: Vec<u32>,
    span: Vec<SlotSpan>,
    out: Vec<SlotOut>,
    esc: Vec<bool>,
    indirect: Vec<bool>,
    esc_pts: SiteLists<(u32, u32)>,
    acc: SiteLists<u32>,
    of_slot: SiteLists<u32>,
    accessed: SiteLists<(u32, u32, u8)>,
    sret_call: Vec<(u32, u32)>,
    base: Vec<u32>,
    gran: Vec<i64>,
    nbits: Vec<i64>,
    forward_to: Vec<(u32, Option<u32>, i64)>,
    move_to: Vec<(u32, i64)>,
    // per vreg
    der: Vec<u32>,
    der_read: Vec<bool>,
    sret_off: Vec<Option<i64>>,
    ndef: Vec<u32>,
    kind: Vec<u8>,
    consts: Vec<Option<i64>>,
    // per block
    reach: Vec<bool>,
    dirty: Vec<bool>,
    all_true: Vec<bool>,
    unknown_mem: Vec<bool>,
    cand_read: Vec<bool>,
    dead_blk: Vec<bool>,
    order: Vec<u32>,
    runs: Vec<(u32, u32)>,
    starts: Vec<u32>,
    branch: Vec<Option<(u32, bool)>>,
    known_in: Vec<[u8; SLOT_CONDS]>,
    known_out: Vec<Option<[u8; SLOT_CONDS]>>,
    from_b: StampSet,
    to_cb: StampSet,
    after_sret: StampSet,
    seen: StampSet,
    reads_entry: StampSet,
    // bits
    live_in: Vec<u64>,
    cur: Vec<u64>,
    tmp: Vec<u64>,
    written: Vec<u64>,
    // lists
    work: Vec<u32>,
    near_todo: Vec<(u32, u32)>,
    touched: Vec<u32>,
    removed: Vec<u32>,
    steps: Vec<(VReg, VReg, i64)>,
    /// (block, first byte, end) of the result buffer's accesses
    sret_acc: Vec<(u32, i64, i64)>,
    forwards: Vec<SlotForward>,
    evs: Vec<(u32, u32, u8)>,
    repl: Vec<SlotForward>,
    moves: Vec<SlotMove>,
    dels: Vec<(u32, u32)>,
    selfs: Vec<(u32, u32)>,
    cands: Vec<CoalCand>,
    bad: Vec<bool>,
    nc_rd: Vec<NcRange>,
    nc_wr: Vec<NcRange>,
    conds: Vec<SlotCond>,
    /// (instruction, its effects' start and end)
    events: Vec<(u32, usize, usize)>,
    effects: Vec<(u8, CondEff)>,
    effs: Vec<CondEff>,
    facts: Vec<[u8; SLOT_CONDS]>,
}

/// The one block a slot is accessed in, from its first access to the last.
#[derive(Clone, Copy)]
struct SlotSpan { block: u32, first: u32, last: u32, state: u8 }

impl SlotSpan {
    /// not accessed
    const EMPTY: u8 = 0;
    const ONE: u8 = 1;
    /// accessed in several blocks
    const MANY: u8 = 2;
    const NONE: SlotSpan = SlotSpan { block: 0, first: 0, last: 0, state: Self::EMPTY };

    /// The next access, at instruction `at` of `block`.
    #[inline]
    fn touch(&mut self, block: u32, at: u32) {
        match self.state {
            Self::EMPTY => *self = SlotSpan { block, first: at, last: at, state: Self::ONE },
            Self::ONE if self.block == block => self.last = at,
            _ => self.state = Self::MANY,
        }
    }
}

/// The whole copy out of a slot: where it is, and the slot (u32::MAX: no such copy) and offset its
/// `n` bytes go to.
#[derive(Clone, Copy)]
struct SlotOut { bi: u32, ii: u32, to: u32, n: u32, off: i64 }

impl SlotOut {
    const NONE: SlotOut = SlotOut { bi: 0, ii: 0, to: u32::MAX, n: 0, off: 0 };
}

/// Slot `from` is built at `off` of slot `to`, and the copy at (bi, ii) goes.
#[derive(Clone, Copy)]
struct SlotMove { from: u32, to: u32, bi: u32, ii: u32, off: i64 }

/// Reads of slot `to` (all of them, or those inside its first `n` bytes when `partial`) read slot
/// `from` at `off` instead, as the copy at (bi, ii) filled it.
#[derive(Clone, Copy)]
struct SlotForward { to: u32, from: u32, bi: u32, ii: u32, n: u32, partial: bool, off: i64 }

/// A candidate of coalesce_slot_copies: the copy at (bi, ii) of slot `bs` into `cs`; `small`
/// occupies `large[off..off + small.size]`.
#[derive(Clone, Copy)]
struct CoalCand { bi: u32, ii: u32, bs: u32, cs: u32, small: u32, large: u32, off: i64 }

/// (block, instruction, slot, lo, hi): bytes of a tracked slot a nocapture call may access; hi =
/// i64::MAX: anywhere in the slot.
type NcRange = (u32, u32, u32, i64, i64);

const _: () = {
    use std::mem::needs_drop;
    assert!(size_of::<SlotSpan>() == 16 && !needs_drop::<SlotSpan>());
    assert!(size_of::<SlotOut>() == 24 && !needs_drop::<SlotOut>());
    assert!(size_of::<SlotMove>() == 24 && !needs_drop::<SlotMove>());
    assert!(size_of::<SlotForward>() == 32 && !needs_drop::<SlotForward>());
    assert!(size_of::<CoalCand>() == 32 && !needs_drop::<CoalCand>());
    assert!(size_of::<NcRange>() == 32 && !needs_drop::<NcRange>());
    assert!(size_of::<SlotCond>() <= 32 && !needs_drop::<SlotCond>());
    assert!(size_of::<CondEff>() <= 16 && !needs_drop::<CondEff>());
};

/// The ranges `list` (sorted) has for the instruction `i` at (bi, ii): only a call has any.
#[inline]
fn nc_at<'a>(list: &'a [NcRange], i: &Inst, bi: usize, ii: usize) -> &'a [NcRange] {
    if list.is_empty() || !i.is_call() { return &[]; }
    let at = (bi as u32, ii as u32);
    let from = &list[list.partition_point(|r| (r.0, r.1) < at)..];
    &from[..from.partition_point(|r| (r.0, r.1) == at)]
}

relax_session::memo_local! {
    static SLOT_OPT_SCRATCH: std::cell::Cell<Option<Box<SlotOptScratch>>>;
}

/// The thread's scratch for one pass over one function. It is out of its cell meanwhile: a
/// compilation nested in this one starts from a fresh scratch.
struct SlotOpt {
    value: Option<Box<SlotOptScratch>>,
    keep: bool,
}

impl SlotOpt {
    fn take(f: &Func) -> Self {
        let value = SLOT_OPT_SCRATCH.try_with(|s| s.take()).ok().flatten();
        let value = value.unwrap_or_else(|| relax_base::zone_alloc::kept_with(Box::default));
        Self { value: Some(value), keep: f.vregs.len().max(f.blocks.len()).max(f.slots.len()) <= 65536 }
    }

    fn get(&mut self) -> &mut SlotOptScratch {
        self.value.as_deref_mut().unwrap()
    }
}

impl Drop for SlotOpt {
    fn drop(&mut self) {
        if !self.keep || std::thread::panicking() { return; }
        if let Some(v) = &mut self.value { v.trim(); }
        let _ = SLOT_OPT_SCRATCH.try_with(|s| s.set(self.value.take()));
    }
}

/// Blocks reachable from the entry, into `reach`. `forward`: no edge goes back (`forward_only`),
/// so one sweep in block order finds them all.
fn reach_into(f: &Func, forward: bool, reach: &mut Vec<bool>) {
    reset_kept(reach, f.blocks.len(), false);
    if !forward {
        reach.copy_from_slice(&reachable(f));
        return;
    }
    reach[0] = true;
    for (bi, b) in f.blocks.headers().iter().enumerate() {
        if reach[bi] { b.term.for_succs(&f.ops, |t| reach[t as usize] = true); }
    }
}

/// Removes the instructions at `dels`.
fn remove_sites(f: &mut Func, dels: &mut [(u32, u32)]) {
    dels.sort_unstable_by(|x, y| y.cmp(x));
    for &mut (bi, ii) in dels { f.blocks.at_mut(bi as usize).remove(ii as usize); }
}

#[derive(Clone, Copy)]
enum SlotDest {
    Local(u32),
    Result(VReg),
}

// Redirect whole slots at their roots. Number fresh registers in instruction
// order, then make room for all displacements in one move per block.
fn redirect_slot_addrs(f: &mut Func, dest: impl Fn(u32) -> Option<(SlotDest, i64)>) {
    let mut extra = Vec::new();
    for bi in 0..f.blocks.len() {
        if !f.blocks[bi].may_have(op::SLOT_ADDR) { continue; }
        for k in 0..f.blocks.insts(bi).len() {
            let Inst::SlotAddr(d, s) = f.blocks.insts(bi)[k] else { continue };
            let Some((base, off)) = dest(s) else { continue };
            let inst = match base {
                SlotDest::Result(p) if off == 0 => Inst::Mov(d, p),
                SlotDest::Result(p) => Inst::IBinI(IOp::Add, U64, d, p, off),
                SlotDest::Local(t) if off == 0 => Inst::SlotAddr(d, t),
                SlotDest::Local(t) => {
                    let root = f.vreg(Cls::I);
                    extra.push((k, Inst::IBinI(IOp::Add, U64, d, root, off)));
                    Inst::SlotAddr(root, t)
                }
            };
            f.blocks.at_mut(bi).set(k, inst);
        }
        if !extra.is_empty() { f.blocks.at_mut(bi).insert_after(extra.drain(..).rev()); }
    }
}

/// Labels that no control-flow edge lowers: a block reaches only blocks with its own label or a
/// higher one, so a search towards some blocks can stop above the highest of theirs. Blocks
/// between a loop's ends in reverse postorder share one label.
fn flow_labels(f: &Func) -> Vec<u32> {
    let (order, _) = relax_backend::frame::reachable_rpo(f);
    // Blocks nothing reaches lead into the others and stay below them.
    let mut at = vec![0u32; f.blocks.len()];
    for (k, &b) in (1..).zip(&order) { at[b as usize] = k; }
    let mut labels = vec![0u32; f.blocks.len()];
    let mut label = order.len() as u32;
    // the earliest block an edge from here or later goes back to
    let mut back = u32::MAX;
    for &b in order.iter().rev() {
        let k = at[b as usize];
        labels[b as usize] = label;
        back = f.blocks[b as usize].term.succs(&f.ops).map(|s| at[s as usize]).fold(back, u32::min);
        if back >= k { label -= 1; }
    }
    labels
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
    let mut guard = None;
    let mut any = false;
    // a chain resolves one link per round
    for _round in 0..8 {
        let fresh;
        let SlotScan { vs, esc, writes, rd_end, whole, ret_call, dynamic, accesses, .. } = match initial_scan.take() {
            Some(sc) => sc,
            None if any && !has_copy(f) => break,
            None => { fresh = slot_scan(f); &fresh }
        };
        if !whole.iter().flatten().any(|&(_, _, s)| !esc[s as usize] || ret_call[s as usize].is_some()) {
            break;
        }
        let SlotOptScratch { relevant, used, accessed: events, forwards: candidates, repl, seen, reads_entry, evs, work, forward_to: to, dels, .. } = guard.get_or_insert_with(|| SlotOpt::take(f)).get();
        let sl = |v: VReg| vs[v.0 as usize].0;
        const NONE: u32 = u32::MAX;
        // A runtime offset starts with an add of a slot address, so the
        // scan marks that slot escaped. Only a single full write can feed
        // such reads. Delay the dynamic address walk until one qualifies.
        let mut dynr = None;
        ready_kept(candidates);
        reset_kept(relevant, ns, false);
        for (b, &candidate) in whole.iter().enumerate() {
            let Some((cb, ci, a)) = candidate else { continue };
            if esc[a as usize] && ret_call[a as usize].is_none() { continue; }
            let Inst::Copy(_, src, n) = f.blocks.insts(cb)[ci] else { unreachable!() };
            let partial = writes[b] != 1;
            if esc[b] {
                if !*dynamic || partial || n < f.slots[b].size
                    || dynr.get_or_insert_with(|| dyn_read_slots(f, vs))[b].is_none() { continue; }
            } else if !partial && rd_end[b] > n as i64 {
                continue;
            }
            candidates.push(SlotForward { to: b as u32, from: a, bi: cb as u32, ii: ci as u32, n, partial, off: vs[src.0 as usize].1 });
            relevant[b] = true;
            relevant[a as usize] = true;
        }
        if candidates.is_empty() { break; }
        // Constant byte extent of an access; indexed accesses cannot be split safely.
        let extent = |vregs: &[VRegInfo], i: &Inst, write: bool| -> Option<(i64, i64)> {
            let (base, off, n) = match (i, write) {
                (Inst::Load(m, _, base, off), false) | (Inst::Store(m, base, off, _), true) => (*base, *off as i64, mem_size(*m) as i64),
                (Inst::VLoad(v, base, off), false) | (Inst::VStore(base, off, v), true) => (*base, *off as i64, vec_bytes(vregs, *v)),
                (Inst::Copy(d, s, n), _) => (if write { *d } else { *s }, 0, *n as i64),
                _ => return None,
            };
            let start = vs[base.0 as usize].1.checked_add(off)?;
            Some((start, start.checked_add(n)?))
        };
        // One list per slot in a flat buffer, writes (1) and reads (2). The candidate's events are
        // put in program order together below.
        events.reset(ns);
        for (s, reads) in dynr.iter().flatten().enumerate() {
            if !relevant[s] { continue; }
            if let Some(reads) = reads {
                for &(bi, ii) in reads { events.push(s, (bi, ii, 2)); }
            }
        }
        for &(bi, ii) in accesses {
            let i = &f.blocks.insts(bi as usize)[ii as usize];
            let (r, w) = match i {
                Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::StoreX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskStore(base, ..) => (NONE, sl(*base)),
                Inst::Copy(d, s2, _) => (sl(*s2), sl(*d)),
                Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::LoadX(_, _, base, ..) | Inst::VLoadX(_, base, ..) | Inst::VMaskLoad(_, base, ..) => (sl(*base), NONE),
                _ => continue,
            };
            if r != NONE && relevant[r as usize] {
                events.push(r as usize, (bi, ii, 2));
            }
            if w != NONE && relevant[w as usize] {
                events.push(w as usize, (bi, ii, 1));
            }
        }
        for (s, call) in ret_call.iter().enumerate() {
            if !relevant[s] { continue; }
            if let Some((bi, ii)) = *call {
                events.push(s, (bi as u32, ii as u32, 1));
            }
        }
        // one candidate per source slot per round (a copy of A into B and C both forwarded
        // keeps the analysis of A's writes simple)
        reset_kept(used, ns, false);
        ready_kept(repl);
        let nb = f.blocks.len();
        ready_kept(evs);
        ready_kept(work);
        let mut labels = None;
        for &cand in candidates.iter() {
            let SlotForward { to: b, from: a, bi: cb, ii: ci, n, partial, .. } = cand;
            let b = b as usize;
            if used[a as usize] || used[b] { continue; }
            // the events that matter, per block in order: A written (1), B read (2), the copy (3)
            evs.clear();
            for (eb, ei, w) in events.iter(a as usize) {
                if w == 1 && (eb, ei) != (cb, ci) {
                    evs.push((eb, ei, 1));
                }
            }
            let nwrites = evs.len();
            let mut ok = true;
            for (eb, ei, w) in events.iter(b) {
                let w = w == 1;
                if partial {
                    if w && (eb, ei) == (cb, ci) {
                        continue;
                    }
                    let Some((start, end)) = extent(&f.vregs, &f.blocks.insts(eb as usize)[ei as usize], w) else {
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
                repl.push(cand);
                continue;
            }
            evs.push((cb, ci, 3));
            evs.sort_unstable();
            // Scan each block once, even when A is built field by field.
            // Writes that survive the copy seed the search. An incoming
            // change can reach only reads before the copy in its block.
            seen.reset(nb);
            reads_entry.reset(nb);
            work.clear();
            for block in evs.chunk_by(|x, y| x.0 == y.0) {
                let bk = block[0].0;
                let mut dirty = false;
                let mut copied = false;
                for e in block {
                    match e.2 {
                        1 => dirty = true,
                        2 if dirty => { ok = false; break; }
                        2 if !copied => { reads_entry.insert(bk as usize); }
                        3 => { dirty = false; copied = true; }
                        _ => {}
                    }
                }
                if !ok { break; }
                if dirty { work.push(bk); }
            }
            // No path leads to a read from a block above the last of them.
            let labels: &[u32] = if ok && !work.is_empty() { labels.get_or_insert_with(|| flow_labels(f)) } else { &[] };
            let last = if labels.is_empty() { None } else {
                evs.iter().filter(|e| reads_entry.has(e.0 as usize)).map(|e| labels[e.0 as usize]).max()
            };
            while let (true, Some(last)) = (ok, last) {
                let Some(x) = work.pop() else { break };
                for sx in f.blocks[x as usize].term.succs(&f.ops) {
                    if labels[sx as usize] > last || !seen.insert(sx as usize) {
                        continue;
                    }
                    if reads_entry.has(sx as usize) {
                        ok = false;
                        break;
                    }
                    if sx != cb { work.push(sx); }
                }
            }
            if ok {
                used[a as usize] = true;
                used[b] = true;
                repl.push(cand);
            }
        }
        if repl.is_empty() {
            break;
        }
        reset_kept(to, ns, (NONE, None, 0));
        ready_kept(dels);
        for r in repl.iter() {
            to[r.to as usize] = (r.from, r.partial.then_some(r.n), r.off);
            dels.push((r.bi, r.ii));
        }
        remove_sites(f, dels);
        for d in f.aux_if().into_iter().flat_map(|a| &mut a.dbg) {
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
        if repl.iter().all(|r| !r.partial) {
            redirect_slot_addrs(f, |s| {
                let (a, _, off) = to[s as usize];
                (a != NONE).then_some((SlotDest::Local(a), off))
            });
        } else {
            for bi in 0..nb {
                if !f.blocks[bi].may_have(op::SLOT_ADDR | op::LOAD | op::COPY) { continue; }
                let (insts, pos) = f.blocks.at_mut(bi).take();
                for (ii, mut i) in insts.into_iter().enumerate() {
                    // Rebase the root once. All derived addresses, including indexed reads,
                    // then carry the payload offset without changing their own displacement.
                    if let Inst::SlotAddr(d, b) = i {
                        if let (a, None, src_off) = to[b as usize] {
                            if src_off == 0 {
                                if a != NONE { i = Inst::SlotAddr(d, a); }
                            } else {
                                let root = f.vreg(Cls::I);
                                f.blocks.at_mut(bi).push(Inst::SlotAddr(root, a), pos[ii]);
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
                                    f.blocks.at_mut(bi).push(Inst::SlotAddr(t, a), pos[ii]);
                                    *base = t;
                                    let off = src_off.wrapping_add(off);
                                    if off != 0 {
                                        let t2 = f.vreg(Cls::I);
                                        f.blocks.at_mut(bi).push(Inst::IBinI(IOp::Add, U64, t2, t, off), pos[ii]);
                                        *base = t2;
                                    }
                                }
                            }
                        }
                    }
                    f.blocks.at_mut(bi).push(i, pos[ii]);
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
    stores_for_copies_with_scan(f, None)
}

pub fn stores_for_copies_with_scan(f: &mut Func, scan: Option<&SlotScan>) -> bool {
    stores_for_copies_limited(f, 4096, 16, false, scan)
}

fn stores_for_copies_limited(f: &mut Func, max_bytes: u32, max_stores: usize, sole_read: bool, scan: Option<&SlotScan>) -> bool {
    // (only a copy out of a known slot qualifies, and a scan lists those)
    if f.slots.is_empty() || !scan.map_or_else(|| has_copy(f), |sc| !sc.copies.is_empty()) {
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
        while ii < f.blocks.insts(bi).len() {
            let Inst::Copy(d, t, n) = f.blocks.insts(bi)[ii] else { ii += 1; continue };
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
                let i = &f.blocks.insts(bi)[j];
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
                for_defs(&f.ops, i, |x| defs.push(x));
            }
            if !ok {
                ii += 1;
                continue;
            }
            taken.sort_by_key(|x| x.0);
            let k = taken.len();
            let pos = f.blocks.pos(bi).at(ii);
            f.blocks.at_mut(bi).splice(ii..ii + 1, taken.into_iter().map(|x| x.1), pos);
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
    const ODD: u8 = 255;
    const MIXED: u8 = 254;
    let mut guard = None;
    let mut any = false;
    for _round in 0..3 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        let ns = f.slots.len();
        if sc.accesses.is_empty() { break; }
        let SlotOptScratch { width: widths, ranges: acc, .. } = guard.get_or_insert_with(|| SlotOpt::take(f)).get();
        // per slot: the width of its direct accesses, or that they have several; slots touched any
        // other way (vector or indexed accesses) are left alone
        ready_kept(widths).extend(sc.esc.iter().map(|&e| if e { ODD } else { 0 }));
        let at = |v: VReg| sc.vs[v.0 as usize];
        for &(bi, ii) in &sc.accesses {
            match &f.blocks.insts(bi as usize)[ii as usize] {
                Inst::Load(m, _, base, _) | Inst::Store(m, base, ..) => {
                    let first = &mut widths[at(*base).0 as usize];
                    let width = mem_size(*m) as u8;
                    if *first == 0 {
                        *first = width;
                    } else if *first != width && *first != ODD {
                        *first = MIXED;
                    }
                }
                Inst::VLoad(_, base, _) | Inst::VStore(base, ..) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) => {
                    widths[at(*base).0 as usize] = ODD;
                }
                _ => {}
            }
        }
        if !widths.contains(&MIXED) { break; }
        // the (offset, size) of their direct accesses that may cut one of at most 8 bytes: narrower
        // ones, pushed last first so that a list runs in the order of the body
        acc.reset(ns);
        for &(bi, ii) in sc.accesses.iter().rev() {
            if let Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) = &f.blocks.insts(bi as usize)[ii as usize] {
                let ((sl, o), n) = (at(*base), mem_size(*m) as i64);
                if n < 8 && widths[sl as usize] == MIXED { acc.push(sl as usize, (o + *off as i64, n)); }
            }
        }
        // is a wide access (offset, size) of this slot cut by another access inside one half?
        let cut = |sl: usize, o: i64, n: i64| -> bool {
            let h = n / 2;
            acc.iter(sl).any(|(ao, an)| an < n && ao >= o && ao + an <= o + n && (ao + an <= o + h || ao >= o + h))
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
                sl != NONE && widths[sl as usize] == MIXED && cut(sl as usize, o + off as i64, mem_size(m) as i64)
            };
            if !ops.iter().any(|&(_, k)| wide(&f.blocks.insts(bi)[k as usize])) {
                continue;
            }
            let (old, oldp) = f.blocks.at_mut(bi).take();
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
            f.blocks.at_mut(bi).replace(&ins, &if keep_pos { pos } else { Vec::new() });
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
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    // A copy must read an Addr through a chain of moves and literal
    // offsets. Resolve that small graph before tracking stack addresses
    // and their variable offsets, which most bodies do not need here.
    let mut sym = vec![None; nv];
    let mut slots = Vec::new();
    let mut derived = Vec::new();
    let mut copies = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |v| ndef[v.0 as usize] += 1);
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
    let dom = DomTree::build(f);
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_uses(&f.ops, i, |v| {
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
                    if !dom.reaches_and_dominates(cb as u32, bi as u32) || (bi == cb && ii <= ci) {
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
        term_uses(&f.ops, &b.term, &mut tu);
        for v in &tu {
            if root[v.0 as usize] != NONE {
                bad[root[v.0 as usize] as usize] = true;
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        let mut removed = Vec::new();
        for (ii, i) in b.insts_mut().iter_mut().enumerate() {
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
            b.remove(ii);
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
    if f.slots.is_empty() || initial_scan.is_none() && !f.blocks.insts_with(op::LOAD).any(|i| matches!(i, Inst::Load(..) | Inst::VLoad(..))) {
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
    let may_write = |vregs: &[VRegInfo], i: &Inst, a: &At, k: i64| -> bool {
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
            let (m, d, base, off) = match f.blocks.insts(bi)[li] {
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
                let i = &f.blocks.insts(bi)[j];
                // the write that made these bytes
                let src = match i {
                    // (a vector store of the load's class: the same bytes)
                    Inst::VStore(b2, off2, v) if m == SROA_V128 && f.cls(*v) == f.cls(d) && vs[b2.0 as usize].0 == cur.slot && vs[b2.0 as usize].1 + *off2 as i64 == cur.soff => {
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
                        for x in &f.blocks.insts(bi)[j + 1..li] {
                            for_defs(&f.ops, x, |y| later |= y == v);
                        }
                        if !later {
                            value = Some(v);
                        }
                        break;
                    }
                    Some(Ok(nat)) => {
                        // the copy's source, unless it changes (memory or pointer) before the load
                        let mut bad = false;
                        for x in &f.blocks.insts(bi)[j + 1..li] {
                            if nat.slot == NONE {
                                for_defs(&f.ops, x, |y| bad |= y == nat.ptr);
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
                f.blocks.at_mut(bi).set(li, ni);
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
                    f.blocks.at_mut(bi).set(li, if m == SROA_V128 {
                        Inst::VLoad(d, cur.ptr, cur.off as i32)
                    } else {
                        Inst::Load(m, d, cur.ptr, cur.off as i32)
                    });
                }
            }
        }
        if !ins.is_empty() {
            let mut blk = f.blocks.at_mut(bi);
            for (li, sa, ld) in ins.drain(..).rev() {
                blk.set(li, ld);
                let p = blk.pos().at(li);
                blk.insert(li, sa, p);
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
        matches!(b.term, Term::Unreachable) && b.may_have(op::CALL) && b.insts.iter().any(|i| matches!(i, any_call!())));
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
        let mut b = f.blocks.at_mut(ops[0].0 as usize);
        let dead_store = |i: &Inst| match i {
            Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::Copy(base, ..) => dead(*base),
            _ => false,
        };
        let drop_stores = if shifted { b.insts().iter().any(dead_store) } else { ops.iter().any(|&(_, k)| dead_store(&b.insts()[k as usize])) };
        if !drop_stores { continue; }
        b.retain(|_, i| !dead_store(i));
    }
    true
}

/// The vregs holding addresses into a slot (its SlotAddr and moves / adds of it, constant or
/// variable offsets), when every use of them is the address of a load, store or copy or makes
/// another such address: None when the address leaks (stored, passed, returned, compared, ...).
/// One walk of the body serves every slot asked about.
struct SlotAddrs {
    /// Per slot, the vregs its address is taken in.
    roots: SiteLists<u32>,
    /// Per vreg, the address each move or add makes of it, and the add's other operand.
    made: SiteLists<(u32, u32)>,
    /// Used as anything but an address.
    leaks: Vec<bool>,
    /// The query that last reached a vreg.
    mark: Vec<u32>,
    query: u32,
    work: Vec<u32>,
}

impl SlotAddrs {
    fn new(f: &Func) -> Self {
        const NONE: u32 = u32::MAX;
        let nv = f.vregs.len();
        let (mut roots, mut made, mut leaks) = (SiteLists::new(f.slots.len()), SiteLists::new(nv), vec![false; nv]);
        let mut leak = |v: VReg| leaks[v.0 as usize] = true;
        for b in &f.blocks {
            for i in b.insts {
                match *i {
                    Inst::SlotAddr(d, s) => roots.push(s as usize, d.0),
                    Inst::Mov(d, a) | Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) => made.push(a.0 as usize, (d.0, NONE)),
                    Inst::IBin(IOp::Add, _, d, a, x) => {
                        made.push(a.0 as usize, (d.0, x.0));
                        made.push(x.0 as usize, (d.0, a.0));
                    }
                    Inst::Load(..) | Inst::VLoad(..) | Inst::Copy(..) => {}
                    Inst::LoadX(_, _, _, x, _, _) | Inst::VLoadX(_, _, x, _, _) => leak(x),
                    Inst::Store(_, _, _, v) | Inst::VStore(_, _, v) => leak(v),
                    Inst::StoreX(_, _, x, _, _, v) | Inst::VStoreX(_, x, _, _, v) => { leak(x); leak(v); }
                    _ => for_uses(&f.ops, i, &mut leak),
                }
            }
            b.term.for_uses(&f.ops, &mut leak);
        }
        Self { roots, made, leaks, mark: vec![0; nv], query: 0, work: Vec::new() }
    }

    /// Whether the vreg holds an address into slot `s`; None when the address leaks.
    fn of(&mut self, s: u32) -> Option<impl Fn(VReg) -> bool + '_> {
        self.query += 1;
        let Self { roots, made, leaks, mark, query, work } = self;
        let q = *query;
        work.clear();
        work.extend(roots.iter(s as usize));
        for &v in work.iter() { mark[v as usize] = q; }
        while let Some(v) = work.pop() {
            if leaks[v as usize] { return None; }
            for (d, other) in made.iter(v as usize) {
                // The sum of two addresses into the slot is no address.
                if mark.get(other as usize) == Some(&q) { return None; }
                if mark[d as usize] != q {
                    mark[d as usize] = q;
                    work.push(d);
                }
            }
        }
        Some(move |v: VReg| mark[v.0 as usize] == q)
    }
}

/// Vregs defined once, as a parameter or by moves and constant offsets of one (pointers into
/// memory that existed before this frame did).
fn param_based_vregs(f: &Func) -> Vec<bool> {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut pb = vec![false; nv];
    for p in &f.params {
        if ndef[p.vreg.0 as usize] == 1 && f.cls(p.vreg) == Cls::I {
            pb[p.vreg.0 as usize] = true;
        }
    }
    loop {
        let mut grew = false;
        for b in &f.blocks {
            for i in b.insts {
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
    let mut guard = None;
    let mut any = false;
    for _round in 0..8 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None if any && !has_copy(f) => break,
            None => { fresh = slot_scan(f); &fresh }
        };
        let vs = &sc.vs;
        let ns = f.slots.len();
        let sl = |v: VReg| vs[v.0 as usize].0;
        if !sc.copies.iter().any(|&(bi, ii)| {
            let Inst::Copy(d, src, n) = f.blocks.insts(bi)[ii] else { unreachable!() };
            let (bs, cs) = (sl(src), sl(d));
            cs != NONE && bs != cs && !sc.esc[bs as usize] && sc.reads[bs as usize] == 1
                && vs[src.0 as usize].1 == 0 && n == f.slots[bs as usize].size
        }) { break; }
        let SlotOptScratch { span, out: the_copy, used, moves: repl, move_to: to, dels, .. } = guard.get_or_insert_with(|| SlotOpt::take(f)).get();
        // per slot: the block and index range of its accesses (first, last), or many blocks
        reset_kept(span, ns, SlotSpan::NONE);
        reset_kept(the_copy, ns, SlotOut::NONE);
        for &(bi, ii) in &sc.accesses {
            let i = &f.blocks.insts(bi as usize)[ii as usize];
            let mut touch = |v: VReg, ii: u32| {
                let s = sl(v);
                if s == NONE {
                    return;
                }
                span[s as usize].touch(bi, ii);
            };
            match i {
                Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _) | Inst::LoadX(_, _, base, ..) | Inst::VLoadX(_, base, ..) | Inst::Store(_, base, ..) | Inst::VStore(base, ..) | Inst::StoreX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) => touch(*base, ii),
                Inst::Copy(d, s2, n) => {
                    touch(*d, ii);
                    touch(*s2, ii);
                    let (bs, cs) = (sl(*s2), sl(*d));
                    if bs != NONE && cs != NONE && bs != cs && vs[s2.0 as usize].1 == 0 && *n == f.slots[bs as usize].size {
                        the_copy[bs as usize] = SlotOut { bi, ii, to: cs, n: *n, off: vs[d.0 as usize].1 };
                    }
                }
                _ => {}
            }
        }
        reset_kept(used, ns, false);
        let mut param_based: Option<Vec<bool>> = None;
        let mut addrs: Option<SlotAddrs> = None;
        ready_kept(repl);
        for b in 0..ns {
            let SlotOut { bi: cb, ii: ci, to: c, n, off: o } = the_copy[b];
            if c == NONE { continue; }
            if sc.esc[b] || sc.reads[b] != 1 || used[b] || used[c as usize] {
                continue;
            }
            let SlotSpan { block, first, last, state } = span[b];
            if state != SlotSpan::ONE || block != cb || last != ci || o < 0 || o + n as i64 > f.slots[c as usize].size as i64 {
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
            // nothing touches C's bytes [o, o+n) from B's first access up to the copy
            let window = &f.blocks.insts(cb as usize)[first as usize..ci as usize];
            let hit = |v: VReg, off: i64, k: i64| -> bool {
                let (s, so) = vs[v.0 as usize];
                s == c && so + off < o + n as i64 && o < so + off + k
            };
            if window.iter().any(|i| match i {
                Inst::Load(m, _, base, off) | Inst::Store(m, base, off, _) => hit(*base, *off as i64, mem_size(*m) as i64),
                Inst::VLoad(v, base, off) | Inst::VStore(base, off, v) | Inst::VMaskLoad(v, base, off, ..) | Inst::VMaskStore(base, off, v, ..) => hit(*base, *off as i64, vec_bytes(&f.vregs, *v)),
                Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) | Inst::VLoadX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VGather(_, base, _) | Inst::VTbl(_, base, ..) => sl(*base) == c,
                Inst::Copy(d, s2, k) => hit(*d, 0, *k as i64) || hit(*s2, 0, *k as i64),
                _ => false,
            }) {
                continue;
            }
            // C "escapes" only through address arithmetic slot_scan does not follow (a variable
            // index: `simd_body.v.x.get(lane)` in a loop) and never leaks to memory, a call or a
            // return: no other pointer can see it, only the derived addresses
            if sc.esc[c as usize] {
                if let Some(derived) = addrs.get_or_insert_with(|| SlotAddrs::new(f)).of(c) {
                    // an access through a derived address of unknown offset may touch any byte of C
                    let unknown = |v: VReg| derived(v) && sl(v) != c;
                    if window.iter().any(|i| match i {
                        Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..) | Inst::VLoadX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VMaskLoad(_, base, ..) | Inst::VMaskStore(base, ..) => unknown(*base),
                        Inst::Copy(d, s2, _) => unknown(*d) || unknown(*s2),
                        _ => false,
                    }) {
                        continue;
                    }
                } else {
                    let pb = param_based.get_or_insert_with(|| param_based_vregs(f));
                    let unseen = window.iter().all(|i| match i {
                        Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::VLoad(_, base, _) | Inst::VStore(base, _, _) | Inst::LoadX(_, _, base, ..) | Inst::StoreX(_, base, ..)
                            | Inst::VLoadX(_, base, ..) | Inst::VStoreX(base, ..) | Inst::VGather(_, base, _) | Inst::VTbl(_, base, ..) => sl(*base) != NONE || pb[base.0 as usize],
                        i => !relax_backend::passes::is_mem_effect(i),
                    });
                    if !unseen {
                        continue;
                    }
                }
            }
            used[b] = true;
            used[c as usize] = true;
            repl.push(SlotMove { from: b as u32, to: c, bi: cb, ii: ci, off: o });
        }
        if repl.is_empty() {
            break;
        }
        reset_kept(to, ns, (NONE, 0));
        ready_kept(dels);
        for r in repl.iter() {
            // The redirected address can precede the destination's original
            // SlotAddr. Neither definition now starts a fresh lifetime.
            f.slots[r.to as usize].set_born(false);
            to[r.from as usize] = (r.to, r.off);
            dels.push((r.bi, r.ii));
        }
        remove_sites(f, dels);
        redirect_slot_addrs(f, |s| {
            let (c, off) = to[s as usize];
            (c != NONE).then_some((SlotDest::Local(c), off))
        });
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
    // Addresses wrap at the pointer width: only offsets below it are distinct bytes.
    let wasm32 = options.target.starts_with("wasm32-");
    let addr_limit = if wasm32 { 1i64 << 32 } else { i64::MAX };
    let mut any = forward_param_copies(options, f, min, initial_scan);
    if any { initial_scan = None; }
    let mut guard = None;
    for _round in 0..8 {
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None if any && !has_copy(f) => break,
            None => { fresh = slot_scan(f); &fresh }
        };
        // The source must name one whole slot at offset zero, and the
        // destination another slot or a derived result-buffer address.
        if !sc.copies.iter().any(|&(bi, ii)| {
            let Inst::Copy(d, src, n) = f.blocks.insts(bi)[ii] else { unreachable!() };
            let (s, off) = sc.vs[src.0 as usize];
            n >= min && off == 0 && n == f.slots[s as usize].size
                && (f.sret().is_some() || sc.vs[d.0 as usize].0 != NONE && sc.vs[d.0 as usize].0 != s)
        }) { break; }
        let SlotOptScratch {
            der, indirect, der_read, esc, esc_pts, acc, read, out, nout, used, sret_off, ndef, steps, sret_acc, unknown_mem, touched, all_true,
            from_b, to_cb, after_sret, work: st, moves: repl, move_to: to, dels, ..
        } = guard.get_or_insert_with(|| SlotOpt::take(f)).get();
        if !slot_origins_into(f, f.sret(), der, indirect, der_read) { return any; }
        ready_kept(esc).extend_from_slice(indirect);
        slot_escapes(f, &*der, |s, _, _| esc[s] = true);
        let mut esc_pts_known = false;
        let ns = f.slots.len();
        // Track the result like one extra slot. Its known offsets prove
        // destinations, but any possible alias can overwrite those bytes.
        let result = |v: VReg| der[v.0 as usize] == ns as u32;
        let nb = f.blocks.len();
        // values that are the result buffer plus a constant (single definitions)
        if let Some(p) = f.sret() {
            reset_kept(sret_off, f.vregs.len(), None);
            reset_kept(ndef, f.vregs.len(), 0);
            for pp in &f.params {
                ndef[pp.vreg.0 as usize] += 1;
            }
            ready_kept(steps);
            for b in &f.blocks {
                for i in b.insts {
                    for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
                    match *i {
                        Inst::Mov(d, s) if result(d) => steps.push((d, s, 0)),
                        Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, s, k) if result(d) => steps.push((d, s, k)),
                        _ => {}
                    }
                }
            }
            if ndef[p.0 as usize] == 1 {
                sret_off[p.0 as usize] = Some(0);
                steps.retain(|s| ndef[s.0.0 as usize] == 1);
                let mut left = usize::MAX;
                while steps.len() < left {
                    left = steps.len();
                    steps.retain(|&(d, s, k)| {
                        let Some(base) = sret_off[s.0 as usize] else { return true };
                        sret_off[d.0 as usize] = base.checked_add(k).filter(|o| !wasm32 || (0..addr_limit).contains(o));
                        false
                    });
                }
            }
        }
        // A fixed load or store can touch a different result field. A
        // computed alias, call, or other unclassified use covers the buffer.
        let sret_access = |i: &Inst| {
            if matches!(i, Inst::Mov(..) | Inst::IBinI(IOp::Add, ..)) {
                let mut known = false;
                for_defs(&f.ops, i, |d| known |= sret_off[d.0 as usize].is_some());
                if known { return None; }
            }
            let mut used = false;
            for_uses(&f.ops, i, |v| used |= result(v));
            if !used { return None; }
            let (base, off, width) = match *i {
                Inst::Load(m, _, p, k) => (p, k, i64::from(mem_size(m))),
                Inst::Store(m, p, k, v) if !result(v) => (p, k, i64::from(mem_size(m))),
                Inst::VLoad(v, p, k) | Inst::VStore(p, k, v) => (p, k, vec_bytes(&f.vregs, v)),
                _ => return Some(0..i64::MAX),
            };
            let at = sret_off[base.0 as usize].and_then(|b| b.checked_add(i64::from(off)));
            Some(match at {
                Some(at) if at >= 0 && at <= addr_limit - width => at..at + width,
                _ => 0..i64::MAX,
            })
        };
        // Filled once per round, independently of the candidate's field.
        let mut sret_acc_known = false;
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
        acc.reset(ns);
        reset_kept(read, ns, false);
        reset_kept(out, ns, SlotOut::NONE);
        reset_kept(nout, ns, 0);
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
        reset_kept(unknown_mem, nb, false);
        ready_kept(touched);
        for (bi, b) in f.blocks.iter().enumerate() {
            for (ii, i) in b.insts.iter().enumerate() {
                // Computing an address is no access to the slot.
                if matches!(i, Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBin(IOp::Add, ..) | Inst::IBinI(IOp::Add, ..) | Inst::IBinI(IOp::Shl, ..)) { continue; }
                touched.clear();
                for_uses(&f.ops, i, |v| {
                    let d = one(v);
                    if d != NONE {
                        if acc.first(d as usize) != Some(bi as u32) { acc.push(d as usize, bi as u32); }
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
                        for &t in touched.iter() { nout[t as usize] += 2; }
                    }
                    Inst::Copy(d, s2, n) => {
                        let (bs, cs) = (one(*s2), one(*d));
                        if bs != NONE {
                            let (ss, so) = sc.vs[s2.0 as usize];
                            if cs != NONE && bs != cs && ss == bs && so == 0 && *n == f.slots[bs as usize].size && sc.vs[d.0 as usize].0 == cs {
                                out[bs as usize] = SlotOut { bi: bi as u32, ii: ii as u32, to: cs, n: *n, off: sc.vs[d.0 as usize].1 };
                                nout[bs as usize] += 1;
                            } else if cs == NONE && ss == bs && so == 0 && *n == f.slots[bs as usize].size && f.sret().is_some() && sret_off[d.0 as usize].is_some() {
                                out[bs as usize] = SlotOut { bi: bi as u32, ii: ii as u32, to: SRET, n: *n, off: sret_off[d.0 as usize].unwrap() };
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
                        if let Some(call @ CallRef { callee: Callee::Fn(_), args, .. }) = f.ops.as_call(i) {
                            if let Some(a0) = args.first() {
                                let d = one(*a0);
                                if d != NONE && call.sret() && sc.vs[a0.0 as usize] == (d, 0) && !args[1..].iter().any(|x| one(*x) == d) {
                                    wonly = d;
                                }
                            }
                        }
                        // loads through it, calls taking it, compares...: a read
                        for &t in touched.iter() {
                            if t != wonly {
                                read[t as usize] = true;
                            }
                        }
                    }
                }
            }
        }
        if !out.iter().enumerate().any(|(s, a)| a.to != NONE && nout[s] == 1 && !esc[s] && f.slots[s].size >= min) {
            break;
        }
        // terminators using a slot address: a read
        for b in f.blocks.headers() {
            b.term.for_uses(&f.ops, |v| {
                let d = one(v);
                if d != NONE { read[d as usize] = true; }
            });
        }
        let mut preds: Option<PredGraph> = None;
        let forward = forward_only(f);
        reset_kept(used, ns, false);
        // one slot into the result buffer per round: sret_blocks / sret_access describe the
        // buffer's accesses before this round, so a second slot moved into it in the same round
        // is not checked against the first one's live range (png's decode_into_inner: two
        // results built on overlapping paths, one freed the other's Vec)
        let mut sret_taken = f.sret().is_some() && esc[ns];
        ready_kept(repl);
        ready_kept(st);
        let mut labels = None;
        for b in 0..ns {
            let SlotOut { bi, ii, to: c, n, off: o } = out[b];
            if c == NONE { continue; }
            let (cb, ci) = (bi as usize, ii as usize);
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
            if o % i64::from(f.slots[b].align().max(1)) != 0 { continue; }
            if !to_sret && (used[c as usize] || o > i64::from(f.slots[c as usize].size) - i64::from(n)) {
                continue;
            }
            let uses_slot = |i: &Inst, t: u32| -> bool {
                if matches!(i, Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBin(IOp::Add, ..) | Inst::IBinI(IOp::Add, ..) | Inst::IBinI(IOp::Shl, ..)) {
                    return false;
                }
                let mut x = false;
                for_uses(&f.ops, i, |v| x |= one(v) == t);
                x
            };
            // the copy is B's last access
            if f.blocks.insts(cb)[ci + 1..].iter().any(|i| uses_slot(i, b as u32)) {
                continue;
            }
            // The access lists start at the last block and include the copy.
            // In a forward CFG, successors strictly follow that block.
            if !forward || acc.first(b) != Some(cb as u32) {
                let labels: &[u32] = labels.get_or_insert_with(|| flow_labels(f));
                let last = acc.iter(b).map(|x| labels[x as usize]).max().unwrap_or(0);
                from_b.reset(nb);
                st.push(cb as u32);
                while let Some(x) = st.pop() {
                    for s in f.blocks[x as usize].term.succs(&f.ops) {
                        if labels[s as usize] <= last && from_b.insert(s as usize) { st.push(s); }
                    }
                }
                if acc.iter(b).any(|x| from_b.has(x as usize)) { continue; }
            }
            // B's live region before the copy
            // The copy cannot be on a cycle (it would reach its own access).
            // When all accesses are here the region contains this block alone.
            let local = acc.is_singleton(b);
            // (an indirectly exposed C escapes early on any path: c_esc needs no closure)
            if (to_sret && !local) || (!to_sret && esc[c as usize] && !indirect[c as usize]) {
                // B is live wherever a path leads from one of its accesses to another one (not only
                // to the copy): a read of B on a path that never reaches the copy still needs B's
                // bytes. `Result<&T, E>::cloned` (O3, by-value self moved into the result
                // buffer for the Err path's copy): the Ok path read the &T from self after the
                // inlined T::clone had written the Ok payload over it.
                let preds = preds.get_or_insert_with(|| PredGraph::new(f, reset_kept(all_true, nb, true)));
                to_cb.reset(nb);
                for x in acc.iter(b) {
                    if to_cb.insert(x as usize) { st.push(x); }
                }
                while let Some(x) = st.pop() {
                    for &p in &preds[x as usize] {
                        if to_cb.insert(p as usize) { st.push(p); }
                    }
                }
            }
            // Writing B directly into C changes C even on paths that bypass
            // the copy. Follow them through joins until the copy kills the
            // difference. The result buffer has a separate exit check below.
            if !local {
                from_b.reset(nb);
                for x in acc.iter(b) {
                    from_b.insert(x as usize);
                    st.push(x);
                }
                while let Some(x) = st.pop() {
                    if x as usize == cb { continue; }
                    for s in f.blocks[x as usize].term.succs(&f.ops) {
                        if (!to_sret || to_cb.has(s as usize)) && from_b.insert(s as usize) { st.push(s); }
                    }
                }
            }
            // An earlier escape can expose C through another pointer. The copy
            // block cannot be revisited, so later escapes in it do not count.
            let c_esc = !to_sret && esc[c as usize] && (indirect[c as usize] || {
                if !std::mem::replace(&mut esc_pts_known, true) {
                    esc_pts.reset(esc.len());
                    slot_escapes(f, &*der, |s, bi, ii| esc_pts.push(s, (bi as u32, ii as u32)));
                }
                esc_pts.iter(c as usize).any(|(pb, pi)| if pb as usize == cb { (pi as usize) < ci } else { to_cb.has(pb as usize) })
            });
            let live = |x: usize| x != cb && from_b.has(x);
            let mut clash = !local && !to_sret && (acc.iter(c as usize).any(|x| live(x as usize))
                || c_esc && unknown_mem.iter().enumerate().any(|(x, &unknown)| unknown && live(x)));
            let Some(limit) = o.checked_add(i64::from(n)).filter(|&l| l <= addr_limit) else { continue };
            let overlaps = |r: &std::ops::Range<i64>| r.start < limit && o < r.end;
            if to_sret && f.blocks.insts(cb)[..ci].iter().filter_map(sret_access).any(|r| overlaps(&r)) {
                continue;
            }
            if to_sret && !local {
                if !std::mem::replace(&mut sret_acc_known, true) {
                    ready_kept(sret_acc);
                    for (bi, b) in f.blocks.iter().enumerate() {
                        sret_acc.extend(b.insts.iter().filter_map(sret_access).map(|r| (bi as u32, r.start, r.end)));
                        let mut used = false;
                        b.term.for_uses(&f.ops, |v| used |= result(v));
                        if used { sret_acc.push((bi as u32, 0, i64::MAX)); }
                    }
                }
                let prior = sret_acc.iter().filter_map(|&(x, from, to)| (x as usize != cb && to_cb.has(x as usize) && overlaps(&(from..to))).then_some(x as usize));
                if prior.clone().any(live) { continue; }
                // A path bypassing the copy must not overwrite previously
                // initialized result bytes. Only overlapping accesses can
                // observe a difference, including on an unwind edge.
                st.extend(prior.map(|x| x as u32));
            }
            if !st.is_empty() {
                let labels: &[u32] = labels.get_or_insert_with(|| flow_labels(f));
                let last = acc.iter(b).map(|x| labels[x as usize]).max().unwrap_or(0);
                after_sret.reset(nb);
                while let Some(x) = st.pop() {
                    if labels[x as usize] > last || !after_sret.insert(x as usize) { continue; }
                    st.extend(f.blocks[x as usize].term.succs(&f.ops));
                }
                // Whether such an access has a path to a function exit that
                // does not pass cb. Marks are dropped as the search uses them.
                st.extend(acc.iter(b).filter(|&x| x as usize != cb && after_sret.has(x as usize)));
                if !st.is_empty() {
                    after_sret.reset(nb);
                    while let Some(x) = st.pop() {
                        if x as usize == cb || !after_sret.insert(x as usize) { continue; }
                        let mut succs = f.blocks[x as usize].term.succs(&f.ops).peekable();
                        if succs.peek().is_none() {
                            clash = true;
                            st.clear();
                            break;
                        }
                        st.extend(succs);
                    }
                }
            }
            if !clash && !to_sret {
                // in cb, from the block start (B may be live there) to the copy
                for i in &f.blocks.insts(cb)[..ci] {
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
            repl.push(SlotMove { from: b as u32, to: c, bi, ii, off: o });
        }
        if repl.is_empty() {
            break;
        }
        reset_kept(to, ns, (NONE, 0));
        ready_kept(dels);
        for &SlotMove { from: b, to: c, bi, ii, off } in repl.iter() {
            to[b as usize] = (c, off);
            dels.push((bi, ii));
            if c != SRET {
                let al = f.slots[b as usize].align().max(f.slots[c as usize].align());
                f.slots[c as usize].set_align(al);
                // A call writing the prefix cannot kill the untouched tail.
                let source = &f.slots[b as usize];
                if !sc.call_args[b as usize].is_empty() && (!source.ret() || source.size != f.slots[c as usize].size) {
                    f.slots[c as usize].set_ret(false);
                }
            }
        }
        let sret = f.sret();
        remove_sites(f, dels);
        redirect_slot_addrs(f, |s| {
            let (c, off) = to[s as usize];
            (c != NONE).then(|| (if c == SRET { SlotDest::Result(sret.unwrap()) } else { SlotDest::Local(c) }, off))
        });
        any = true;
    }
    any
}

/// Drops slots no SlotAddr refers to any more (forwarding and colouring leave them behind;
/// codegen lays out every slot of the function) and renumbers the rest. Returns bytes freed.
pub fn compact_slots(f: &mut Func) -> u64 {
    let ns = f.slots.len();
    if ns == 0 { return 0; }
    let mut scratch = SlotOpt::take(f);
    let map = reset_kept(&mut scratch.get().base, ns, u32::MAX);
    for i in f.blocks.insts_with(op::SLOT_ADDR) {
        if let Inst::SlotAddr(_, s) = i { map[*s as usize] = 0; }
    }
    if !map.contains(&u32::MAX) { return 0; }
    let mut next = 0;
    let mut s = 0;
    let mut freed = 0u64;
    f.slots.retain(|slot| {
        let keep = map[s] != u32::MAX;
        if keep {
            map[s] = next;
            next += 1;
        } else {
            freed += slot.size as u64;
        }
        s += 1;
        keep
    });
    redirect_slot_addrs(f, |s| Some((SlotDest::Local(map[s as usize]), 0)));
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
                _ if let Some(call) = f.ops.as_call(i) => {
                    let sret = call.sret() && matches!(call.callee, Callee::Fn(_));
                    for &arg in call.args.iter().skip(usize::from(sret)) {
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
        if let Some(values) = f.ops.as_ret(&b.term) {
            for &v in values { visit(v, bi, b.insts.len()); }
        }
    }
}

/// Values derived from stack slot addresses: `der[v]` = the slot v points into (u32::MAX none,
/// u32::MAX - 1 several), through moves, address arithmetic (any index), selects and call
/// results of calls taking it; `esc[s]`: s's address is stored, passed, returned, a
/// parameter, or mixed with another slot's. None when the fixpoint does not settle.
pub(crate) fn slot_derivation(f: &Func) -> Option<(Vec<u32>, Vec<bool>)> {
    let (mut der, mut esc) = (Vec::new(), Vec::new());
    if !slot_origins_into(f, None, &mut der, &mut esc, &mut Vec::new()) { return None; }
    slot_escapes(f, &der, |s, _, _| esc[s] = true);
    Some((der, esc))
}

/// Keep ambiguous origins separate from escapes at particular instructions.
/// A register can name different slots on different incoming paths, even
/// when neither definition has a register operand.
/// False: no fixpoint in the bound.
fn slot_origins_into(f: &Func, result: Option<VReg>, der: &mut Vec<u32>, esc: &mut Vec<bool>, read: &mut Vec<bool>) -> bool {
    const NONE: u32 = u32::MAX;
    const MULTI: u32 = u32::MAX - 1;
    let ns = f.slots.len();
    let nv = f.vregs.len();
    reset_kept(der, nv, NONE);
    reset_kept(esc, ns + usize::from(result.is_some()), false);
    if let Some(p) = result { der[p.0 as usize] = ns as u32; }
    let join = |a: u32, b: u32, esc: &mut [bool]| -> u32 {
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
    reset_kept(read, nv, false);
    while changed && rounds < 16 {
        changed = false;
        if rounds != 0 { read.fill(false); }
        rounds += 1;
        for b in &f.blocks {
            for i in b.insts {
                let src = match i {
                    Inst::SlotAddr(_, s) => *s,
                    Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VMaskLoad(..) | Inst::AtomicLoad(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) | Inst::VConst(..) => NONE,
                    // stores, copies: no result (their operands are not joined)
                    Inst::Store(..) | Inst::VStore(..) | Inst::StoreX(..) | Inst::VStoreX(..) | Inst::VMaskStore(..) | Inst::Copy(..) => NONE,
                    _ => {
                        let mut has_def = false;
                        for_defs(&f.ops, i, |_| has_def = true);
                        if !has_def {
                            continue;
                        }
                        let mut s = NONE;
                        for_uses(&f.ops, i, |v| {
                            read[v.0 as usize] = true;
                            let d = der[v.0 as usize];
                            if d != NONE {
                                s = join(s, d, esc);
                            }
                        });
                        s
                    }
                };
                if src == NONE {
                    continue;
                }
                for_defs(&f.ops, i, |d| {
                    let old = der[d.0 as usize];
                    let new = join(old, src, esc);
                    if new != old {
                        der[d.0 as usize] = new;
                        changed |= read[d.0 as usize] || rounds == 16;
                    }
                });
            }
        }
    }
    if changed { return false; }
    for &p in &f.params {
        if Some(p.vreg) != result {
            if let Some(e) = esc.get_mut(der[p.vreg.0 as usize] as usize) { *e = true; }
        }
    }
    true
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
/// redefines its operands, so the moved load reads the same value. What only turns the loaded value
/// into the one read there moves with it (a big-endian field's byte swap and shift: the end of a
/// range record a binary search loads next to its start, and needs only past the start).
/// RELAX_OPT=-sinkchain: loads alone.
pub fn sink_loads_to_successor(f: &mut Func) -> bool {
    sink_loads_to_successor_with_analysis(f, &mut FuncAnalysis::new())
}

/// The loads move between blocks: instructions only.
pub fn sink_loads_to_successor_with_analysis(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    // the join a flag was tested in may be split between its predecessors only by now
    let tests = fold_known_branches(f);
    if tests {
        // (the stores only the arms that went read, and what computed them)
        dead_slot_stores(f);
        dce(f);
        thread_jumps(f);
        merge_blocks(f);
        a.apply(PassMut::Cfg);
    }
    let slots = sink_slot_loads(f, a);
    a.apply_if(slots, PassMut::InstsOnly);
    let changed = sink_loads_to_successor_in(f, a);
    a.apply_if(changed, PassMut::InstsOnly) | slots | tests
}

/// Blocks one load's uses may be apart from it.
const SLOT_SINK_BLOCKS: usize = 32;

/// A load of a slot that keeps its bytes moves past the calls between it and its uses: a call's
/// result read out of its buffer, an allocation, then the stores into the box
/// (`Box::new(f(x))`). The registers would hold the words over the call, spilled or in registers
/// the prologue saves, while the buffer holds them anyway: rustc reads it after the allocation.
///
/// The load's block dominates every use, no use's block leads to another one without passing the
/// load again (so a path still loads once), and nothing on the way from the load to a use may write
/// the slot: its address goes only to loads, stores, copies and calls that keep no pointer to it.
/// RELAX_OPT=-slotsink.
fn sink_slot_loads(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if relax_backend::stats::opt_env_off("-slotsink") || f.slots.is_empty()
        || !f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, any_call!()))) { return false; }
    let sc = slot_scan(f);
    let (nv, ns, nb) = (f.vregs.len(), f.slots.len(), f.blocks.len());
    const NONE: u32 = u32::MAX;
    let slot_of = |v: VReg| sc.vs[v.0 as usize].0;
    let private: Vec<bool> = (0..ns).map(|s| !sc.esc_other[s] && sc.call_args[s].iter().all(|&(b, i, k)| {
        let Some(call) = f.ops.as_call(&f.blocks.insts(b)[i]) else { return false };
        k == 0 && call.sret() && matches!(call.callee, Callee::Fn(_)) || sroa_nocapture(call.callee, k as usize)
    })).collect();
    // loads of private slots, by result
    let mut cand = vec![NONE; nv];
    let mut loads: Vec<(u32, u32, u32)> = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            let (Inst::Load(_, d, base, _) | Inst::VLoad(d, base, _)) = *i else { continue };
            let s = slot_of(base);
            if s != NONE && private[s as usize] {
                cand[d.0 as usize] = loads.len() as u32;
                loads.push((bi as u32, ii as u32, s));
            }
        }
    }
    if loads.is_empty() { return false; }
    // per load the first use in each block (the terminator's comes last), and its definitions
    let mut ndef = vec![0u32; loads.len()];
    let mut uses: Vec<Vec<(u32, u32)>> = vec![Vec::new(); loads.len()];
    for p in &f.params { if cand[p.vreg.0 as usize] != NONE { ndef[cand[p.vreg.0 as usize] as usize] += 1; } }
    // writes of a slot and calls, by block
    let mut writes: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nb];
    let mut calls: Vec<Vec<u32>> = vec![Vec::new(); nb];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut read = |u: VReg, at: u32| {
            let l = cand[u.0 as usize];
            if l != NONE && uses[l as usize].last().is_none_or(|x| x.0 != bi as u32) { uses[l as usize].push((bi as u32, at)); }
        };
        for (ii, i) in b.insts.iter().enumerate() {
            i.for_uses_defs(&f.ops, |u| read(u, ii as u32), |d| if cand[d.0 as usize] != NONE { ndef[cand[d.0 as usize] as usize] += 1; });
            match i {
                _ if let Some(CallRef { args, .. }) = f.ops.as_call(i) => {
                    calls[bi].push(ii as u32);
                    for v in args { if slot_of(*v) != NONE { writes[bi].push((slot_of(*v), ii as u32)); } }
                }
                Inst::Store(_, base, ..) | Inst::StoreX(_, base, ..) | Inst::VStore(base, ..) | Inst::VStoreX(base, ..)
                    | Inst::VMaskStore(base, ..) | Inst::Copy(base, ..) if slot_of(*base) != NONE => writes[bi].push((slot_of(*base), ii as u32)),
                Inst::StorageDead(s) => writes[bi].push((*s, ii as u32)),
                _ => {}
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for &u in &tu { read(u, b.insts.len() as u32); }
    }
    let mut preds: Option<PredGraph> = None;
    let mut moves: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
    for (l, &(lb, li, s)) in loads.iter().enumerate() {
        if ndef[l] != 1 || uses[l].is_empty() { continue; }
        let to = &uses[l];
        let written = |b: u32, from: u32, until: u32| writes[b as usize].iter().any(|w| w.0 == s && w.1 >= from && w.1 < until);
        let called = |b: u32, from: u32, until: u32| calls[b as usize].iter().any(|&c| c >= from && c < until);
        if to.iter().any(|&(b, _)| b == lb) {
            // read where it is loaded: past the calls in between
            let &[(_, at)] = &to[..] else { continue };
            if at > li && called(lb, li + 1, at) && !written(lb, li + 1, at) { moves.push((l, to.clone())); }
            continue;
        }
        let end = f.blocks.insts(lb as usize).len() as u32;
        if written(lb, li + 1, end) || to.iter().any(|&(b, at)| written(b, 0, at)) { continue; }
        let depth = a.loop_depths(f);
        if to.iter().any(|&(b, _)| depth[b as usize] > depth[lb as usize]) { continue; }
        let dom = a.dom(f);
        if !to.iter().all(|&(b, _)| dom.dominates(lb, b)) { continue; }
        let preds = preds.get_or_insert_with(|| PredGraph::new(f, &vec![true; nb]));
        // the blocks on the ways from the load to its uses
        let mut between: Vec<u32> = Vec::new();
        let mut open: Vec<u32> = to.iter().map(|u| u.0).collect();
        let mut ok = true;
        while let Some(b) = open.pop().filter(|_| ok) {
            for &p in &preds[b as usize] {
                if p == lb || between.contains(&p) { continue; }
                ok &= dom.dominates(lb, p) && !to.iter().any(|u| u.0 == p) && !written(p, 0, u32::MAX) && between.len() < SLOT_SINK_BLOCKS;
                between.push(p);
                open.push(p);
            }
        }
        if ok && (called(lb, li + 1, end) || between.iter().any(|&b| called(b, 0, u32::MAX)) || to.iter().any(|&(b, at)| called(b, 0, at))) {
            moves.push((l, to.clone()));
        }
    }
    if moves.is_empty() { return false; }
    // arrivals by block and by the calls in front of them: one group, in front of its first use
    let mut arrive: Vec<(u32, u32, u32, usize)> = Vec::new();
    for (l, to) in &moves {
        for &(b, at) in to {
            let mut at = at;
            // (a call that ends the block stays last)
            if matches!(f.blocks[b as usize].term, Term::Invoke(..)) { at = at.min(f.blocks.insts(b as usize).len() as u32 - 1); }
            arrive.push((b, calls[b as usize].iter().filter(|&&c| c < at).count() as u32, at, *l));
        }
    }
    arrive.sort_unstable();
    let mut first: Vec<(u32, u32, usize)> = Vec::new();
    for g in arrive.chunk_by(|x, y| (x.0, x.1) == (y.0, y.1)) {
        let mut ls: Vec<usize> = g.iter().map(|x| x.3).collect();
        ls.sort_unstable();
        first.extend(ls.into_iter().map(|l| (g[0].0, g[0].2, l)));
    }
    let taken: Vec<(Inst, u64)> = loads.iter().map(|&(b, i, _)| (f.blocks.insts(b as usize)[i as usize].clone(), f.blocks.pos(b as usize).at(i as usize))).collect();
    let gone: FxHashSet<(u32, u32)> = moves.iter().map(|(l, _)| (loads[*l].0, loads[*l].1)).collect();
    let mut dirty: Vec<u32> = first.iter().map(|x| x.0).chain(gone.iter().map(|g| g.0)).collect();
    dirty.sort_unstable();
    dirty.dedup();
    for b in dirty {
        let mut blk = f.blocks.at_mut(b as usize);
        let (insts, pos) = blk.take();
        let n = insts.len() as u32;
        let mut old = insts.into_iter().zip(pos);
        for k in 0..=n {
            for x in first.iter().filter(|x| x.0 == b && x.1 == k) {
                blk.push(taken[x.2].0.clone(), taken[x.2].1);
            }
            let Some((i, p)) = old.next() else { break };
            if !gone.contains(&(b, k)) {
                blk.push(i, p);
            }
        }
    }
    // each copy of a load its own register: values with one definition stay visible to later passes
    for (l, to) in &moves {
        let mut d = VReg(0);
        for_defs(&f.ops, &taken[*l].0, |x| d = x);
        for &(b, _) in &to[1..] {
            let t = f.vreg(f.cls(d));
            let mut blk = f.blocks.at_mut(b as usize);
            for i in &mut *blk.insts_mut() { i.vregs_mut(&mut f.ops, |v| if *v == d { *v = t; }); }
            blk.term.vregs_mut(&mut f.ops, |v| if *v == d { *v = t; });
        }
    }
    true
}

fn sink_loads_to_successor_in(f: &mut Func, a: &mut FuncAnalysis) -> bool {
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(_, t, e) if t != e)
        && b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::LoadX(..)))) { return false; }
    let nv = f.vregs.len();
    let nb = f.blocks.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut npred = vec![0u32; nb];
    for b in &f.blocks {
        for s in b.term.succs(&f.ops) { npred[s as usize] += 1; }
    }
    let chains = !relax_backend::stats::opt_env_off("-sinkchain");
    let dom = a.dom(f);
    let nodes = &dom.nodes;
    // A dominator subtree contains all uses iff it covers both extremes
    // of their DFS intervals. An unreachable use precludes sinking.
    let mut bounds = vec![(u32::MAX, 0u32); nv];
    let mut nuse = vec![0u32; nv];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut read = |u: VReg| {
            nuse[u.0 as usize] += 1;
            let (lo, hi) = &mut bounds[u.0 as usize];
            *lo = (*lo).min(nodes[bi].pre);
            *hi = (*hi).max(if nodes[bi].pre == u32::MAX { u32::MAX } else { nodes[bi].post });
        };
        for i in b.insts {
            i.for_uses_defs(&f.ops, &mut read, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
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
        let b = f.blocks.at(bi);
        if !b.insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::LoadX(..))) { continue; }
        // A definition can also be used in its own block on a cycle.
        for i in b.insts { i.for_uses(&f.ops, |u| local[u.0 as usize] = bi); }
        if let Term::Branch(c, ..) = b.term { local[c.0 as usize] = bi; }
        let mut remove = Vec::new();
        // instructions on their way from a load to the successor, by the register they read
        let mut open: Vec<(VReg, usize, Vec<usize>)> = Vec::new();
        for (k, i) in b.insts.iter().enumerate().rev() {
            if is_mem_effect(i) { break; }
            let step = match *i {
                Inst::IBit(_, d, x) | Inst::Conv(Conv::IntToInt(_), d, x) => Some((d, x)),
                Inst::IBinI(op, _, d, x, _) if !matches!(op, IOp::Div | IOp::Rem) => Some((d, x)),
                _ => None,
            };
            if let Some((d, x)) = step.filter(|&(d, x)| chains && d != x && ndef[d.0 as usize] == 1 && ndef[x.0 as usize] == 1 && nuse[x.0 as usize] == 1) {
                let (lo, hi) = bounds[d.0 as usize];
                let on = if let Some(n) = open.iter().position(|o| o.0 == d) {
                    Some(open.swap_remove(n))
                } else if local[d.0 as usize] != bi && lo != u32::MAX && hi != u32::MAX {
                    [t as usize, e as usize].into_iter().find(|&s| s != bi && npred[s] == 1 && nodes[s].pre <= lo && hi <= nodes[s].post).map(|s| (d, s, Vec::new()))
                } else {
                    None
                };
                if let Some((_, s, mut on)) = on {
                    on.push(k);
                    open.push((x, s, on));
                }
            }
            let cand = match *i {
                Inst::Load(_, d, base, _) => Some((d, [base, base])),
                Inst::LoadX(_, d, base, idx, _, _) => Some((d, [base, idx])),
                _ => None,
            };
            if let Some((d, ops)) = cand {
                let dv = d.0 as usize;
                let (lo, hi) = bounds[dv];
                if let Some(n) = open.iter().position(|o| o.0 == d) {
                    let (_, s, on) = open.swap_remove(n);
                    if !ops.iter().any(|v| later[v.0 as usize] == bi) { remove.extend(on.into_iter().chain([k]).map(|k| (k, s))); }
                } else if ndef[dv] == 1 && local[dv] != bi && lo != u32::MAX && hi != u32::MAX
                    && !ops.iter().any(|v| later[v.0 as usize] == bi) {
                    if let Some(s) = [t as usize, e as usize].into_iter().find(|&s|
                        s != bi && npred[s] == 1 && nodes[s].pre <= lo && hi <= nodes[s].post) {
                        remove.push((k, s));
                    }
                }
            }
            i.for_defs(&f.ops, |x| later[x.0 as usize] = bi);
        }
        remove.sort_unstable_by_key(|r| std::cmp::Reverse(r.0));
        for &(k, s) in &remove {
            let p = f.blocks.pos(bi).at(k);
            let i = f.blocks.at_mut(bi).remove(k);
            arrivals[s].push((i, p));
            changed = true;
        }
    }
    for (b, incoming) in arrivals.into_iter().enumerate() {
        if !incoming.is_empty() {
            // (collected backwards per source block: reversed back into program order)
            let (insts, pos): (Vec<_>, Vec<_>) = incoming.into_iter().rev().unzip();
            f.blocks.at_mut(b).splice_with(0..0, &insts, &pos);
        }
    }
    changed
}

/// Value numbers of a symbolic walk (`WalkState::step`): one number per expression over the
/// numbers of its operands, and the constant a number stands for.
#[derive(Default)]
struct WalkValues {
    of: FxHashMap<[u64; 5], u32>,
    k: Vec<Option<K>>,
    /// for the result of an `==` / `!=` compare: (it is `==`, its two operands)
    eq: FxHashMap<u32, (bool, u32, u32)>,
}

impl WalkValues {
    fn node(&mut self, key: [u64; 5], k: Option<K>) -> u32 {
        let all = &mut self.k;
        *self.of.entry(key).or_insert_with(|| { all.push(k); all.len() as u32 - 1 })
    }
    fn fresh(&mut self) -> u32 {
        self.k.push(None);
        self.k.len() as u32 - 1
    }
    fn constant(&mut self, k: K) -> u32 {
        let key = match k {
            K::I(v) => [1, v as u64, 0, 0, 0],
            K::F(b, w) => [2, b, w as u64, 0, 0],
            K::A(_) => return self.fresh(),
        };
        self.node(key, Some(k))
    }
}

/// What holds at one point of a path through the function: what each register read or written so
/// far holds, and what the branches taken said of those values.
#[derive(Clone, Default)]
struct WalkState {
    val: FxHashMap<u32, u32>,
    /// (value, the equal value it reads as), each found through the pairs before it
    same: Vec<(u32, u32)>,
    /// conditions a branch taken decided: (condition, it is nonzero)
    facts: Vec<(u32, bool)>,
    /// changes with every instruction that may write memory: loads agree within one only
    epoch: u64,
}

/// What a walk knows of the registers and the memory it did not see written.
struct WalkEntry<'a> {
    /// `v` holds one value wherever the walks compared with each other read it before writing it
    fixed: &'a dyn Fn(VReg) -> bool,
    /// loads through `v` read memory nothing in the function writes
    unwritten: &'a dyn Fn(VReg) -> bool,
}

impl WalkState {
    fn rep(&self, mut x: u32) -> u32 {
        for &(a, b) in &self.same {
            if x == a { x = b; }
        }
        x
    }
    fn konst(&self, vals: &WalkValues, x: u32) -> Option<K> {
        vals.k[self.rep(x) as usize]
    }
    fn read(&mut self, vals: &mut WalkValues, w: &WalkEntry, v: VReg) -> u32 {
        *self.val.entry(v.0).or_insert_with(|| if (w.fixed)(v) { vals.node([0, v.0 as u64, 0, 0, 0], None) } else { vals.fresh() })
    }
    /// Which way a branch on `c` goes here, when what came before decides it.
    fn decided(&self, vals: &WalkValues, c: u32) -> Option<bool> {
        if let Some(K::I(k)) = self.konst(vals, c) { return Some(k != 0); }
        let c = self.rep(c);
        self.facts.iter().find(|f| self.rep(f.0) == c).map(|f| f.1)
    }
    /// A branch on `c` went the way of `taken`.
    fn assume(&mut self, vals: &mut WalkValues, c: u32, taken: bool) {
        self.facts.push((c, taken));
        let pair = match vals.eq.get(&c) {
            Some(&(eq, a, b)) => (eq == taken).then_some((a, b)),
            None if !taken => Some((c, vals.constant(K::I(0)))),
            None => None,
        };
        if let Some((a, b)) = pair {
            let (a, b) = (self.rep(a), self.rep(b));
            if a != b { self.same.push(if vals.k[a as usize].is_some() { (b, a) } else { (a, b) }); }
        }
    }
    /// Runs `i`. False when it does more than compute its results.
    fn step(&mut self, vals: &mut WalkValues, f: &Func, w: &WalkEntry, i: &Inst) -> bool {
        if let Inst::Mov(d, s) = *i {
            let x = self.read(vals, w, s);
            self.val.insert(d.0, x);
            return true;
        }
        if is_mem_effect(i) || matches!(i, Inst::Coverage { .. } | Inst::StorageDead(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..)) {
            // (a number no expression has: the epoch)
            self.epoch = 1 + vals.fresh() as u64;
            for_defs(&f.ops, i, |d| { self.val.insert(d.0, vals.fresh()); });
            return false;
        }
        let mut def = None;
        for_defs(&f.ops, i, |d| def = Some(d));
        let Some(d) = def else { return false };
        let mut uses = [0u32; 4];
        let mut n = 0;
        for_uses(&f.ops, i, |u| {
            if n < 4 { uses[n] = self.read(vals, w, u); }
            n += 1;
        });
        let k = |j: usize| self.konst(vals, uses[j]);
        let same = |a: usize, b: usize| self.rep(uses[a]) == self.rep(uses[b]);
        let ordered = |c: Cond| matches!(c, Cond::Eq | Cond::Le | Cond::Ge) as i64;
        // an operand passed through, or a constant
        let mut through = None;
        let folded = match *i {
            Inst::Iconst(_, x) => Some(K::I(x)),
            Inst::Fconst(_, b, w) => Some(K::F(b, w)),
            Inst::IBin(op, it, ..) => match (k(0), k(1)) {
                (Some(K::I(a)), Some(K::I(b))) => fold_ibin(op, it, a, b).map(K::I),
                _ if op == IOp::Sub && same(0, 1) => Some(K::I(0)),
                (_, Some(K::I(0))) if it.bits == 64 && matches!(op, IOp::Add | IOp::Sub | IOp::Or | IOp::Xor) => { through = Some(uses[0]); None }
                (Some(K::I(0)), _) if it.bits == 64 && matches!(op, IOp::Add | IOp::Or | IOp::Xor) => { through = Some(uses[1]); None }
                _ => None,
            },
            Inst::IBinI(op, it, _, _, b) => match k(0) {
                Some(K::I(a)) => fold_ibin(op, it, a, b).map(K::I),
                _ => None,
            },
            Inst::ICmp(c, signed, ..) => match (k(0), k(1)) {
                (Some(K::I(a)), Some(K::I(b))) => Some(K::I(cmp_i(c, signed, a, b) as i64)),
                _ if same(0, 1) => Some(K::I(ordered(c))),
                _ => None,
            },
            Inst::ICmpI(c, signed, _, _, b) => match k(0) {
                Some(K::I(a)) => Some(K::I(cmp_i(c, signed, a, b) as i64)),
                _ => None,
            },
            Inst::FCmp(c, wide, ..) => match (k(0), k(1)) {
                (Some(K::F(a, _)), Some(K::F(b, _))) => Some(K::I(cmp_f(c, fval(a, wide), fval(b, wide)) as i64)),
                _ => None,
            },
            Inst::Conv(c, ..) => k(0).filter(|k| !matches!(k, K::A(_))).and_then(|k| fold_conv(c, k)),
            Inst::Sel(..) => {
                match k(0) {
                    Some(K::I(c)) => through = Some(uses[if c != 0 { 1 } else { 2 }]),
                    _ if same(1, 2) => through = Some(uses[1]),
                    _ => {}
                }
                None
            }
            _ => None,
        };
        let x = if let Some(x) = through {
            x
        } else if let Some(k) = folded {
            vals.constant(k)
        } else {
            // the expression over the operands' numbers, and for a load the memory it reads
            let mut numbered = i.clone();
            let mut at = 0;
            let mut first = true;
            numbered.own_vregs_mut(|v| {
                if first { first = false; } else { *v = VReg(uses[at.min(3)]); at += 1; }
            });
            let cls = f.cls(d) as u64;
            let key = match (i, cse_key(&numbered)) {
                (Inst::SlotAddr(_, s), _) => Some([3, *s as u64, 0, 0, 0]),
                (Inst::Sel(..), _) => Some([4 | cls << 8, uses[0] as u64, uses[1] as u64, uses[2] as u64, 0]),
                (Inst::Load(_, _, base, _) | Inst::VLoad(_, base, _), Some(key)) => {
                    let epoch = if (w.unwritten)(*base) { u64::MAX } else { self.epoch };
                    Some([5 | cls << 8, key[0], key[1], key[2], epoch])
                }
                (_, Some(key)) => Some([6 | cls << 8, key[0], key[1], key[2], 0]),
                _ => None,
            };
            let x = match key {
                Some(key) if n <= 4 => vals.node(key, None),
                _ => vals.fresh(),
            };
            match *i {
                Inst::ICmp(c @ (Cond::Eq | Cond::Ne), ..) => { vals.eq.insert(x, (c == Cond::Eq, uses[0], uses[1])); }
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), _, _, _, b) => {
                    let b = vals.constant(K::I(b));
                    vals.eq.insert(x, (c == Cond::Eq, uses[0], b));
                }
                _ => {}
            }
            x
        };
        self.val.insert(d.0, x);
        true
    }
}

/// Where a value a path returns can be had where the path starts.
#[derive(Clone, Copy, PartialEq)]
enum ExitValue {
    Const(K),
    Reg(VReg),
}

/// The blocks and instructions one early exit's walk may go through.
const EXIT_BLOCKS: usize = 16;
const EXIT_INSTS: usize = 64;

/// The edge a function takes when a list is empty returns at once, when all it still did was to
/// compute and test: `if ptr == end` before a rotated loop, then the total (still 0.0) against
/// 0.0, the same `ptr == end` in front of the next loop over the same list, and so on to the
/// `Ret`. The walk from the edge knows that the two sides are equal, so later tests of them fold;
/// a test it cannot fold (which of two loops comes next) goes both ways, and both must return the
/// same. No store, call or loop may be on the way. A path that is only tests and a return makes no
/// frame (the back ends' late frames): rustc's `if list.is_empty() { return }`.
/// RELAX_OPT=-earlyexit.
pub fn early_exits(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-earlyexit") || f.blocks.len() < 4 || forward_only(f) { return false; }
    let reach = reachable(f);
    let depth = relax_backend::regalloc::loop_depths(f, &reach);
    if depth.iter().all(|&d| d == 0) { return false; }
    let preds = PredGraph::new(f, &reach);
    let mut changed = false;
    for g in 0..preds.len() {
        let Term::Branch(cv, t, e) = f.blocks[g].term else { continue };
        if !reach[g] || depth[g] != 0 || t == e { continue; }
        let mut test = None;
        for i in f.blocks.insts(g).iter().rev() {
            let mut d = false;
            for_defs(&f.ops, i, |x| d |= x == cv);
            if d {
                test = Some(i);
                break;
            }
        }
        let equal = match test {
            Some(Inst::ICmp(Cond::Eq, ..) | Inst::ICmpI(Cond::Eq, ..)) => true,
            Some(Inst::ICmp(Cond::Ne, ..) | Inst::ICmpI(Cond::Ne, ..)) => false,
            _ => continue,
        };
        let to = if equal { t } else { e };
        // A successful walk must reach another test before returning or
        // encountering an effect. Reject obvious dead ends before numbering values.
        let first = f.blocks.at(to as usize);
        if !matches!(first.term, Term::Jump(_) | Term::Branch(..)) || first.insts.len() > EXIT_INSTS
            || first.insts.iter().any(is_mem_effect) { continue; }
        // the straight way into the test: what it computed, the tests it passed
        let mut way = vec![g as u32];
        while way.len() < 8 {
            let &[p] = &preds[way[way.len() - 1] as usize][..] else { break };
            if way.contains(&p) || way[way.len() - 1] == 0 { break; }
            way.push(p);
        }
        let mut vals = WalkValues::default();
        let entry = WalkEntry { fixed: &|_| true, unwritten: &|_| false };
        let mut st = WalkState::default();
        for k in (0..way.len()).rev() {
            let b = f.blocks.at(way[k] as usize);
            for i in b.insts { st.step(&mut vals, f, &entry, i); }
            let next = if k == 0 { to } else { way[k - 1] };
            if let Term::Branch(c, t, e) = b.term {
                if t != e {
                    let c = st.read(&mut vals, &entry, c);
                    st.assume(&mut vals, c, next == t);
                }
            }
        }
        let start: Vec<(u32, u32)> = {
            let mut v: Vec<_> = st.val.iter().map(|(r, x)| (*r, *x)).collect();
            v.sort_unstable();
            v
        };
        // every way on from the edge, to its return
        let mut found: Option<Vec<ExitValue>> = None;
        let (mut blocks, mut insts, mut tests) = (0, 0, 0);
        let mut work = vec![(to, st, vec![g as u32])];
        let mut ok = true;
        'walk: while let Some((b, mut st, mut seen)) = work.pop() {
            blocks += 1;
            insts += f.blocks.insts(b as usize).len();
            if seen.contains(&b) || blocks > EXIT_BLOCKS || insts > EXIT_INSTS {
                ok = false;
                break;
            }
            seen.push(b);
            for i in f.blocks.insts(b as usize) {
                if !st.step(&mut vals, f, &entry, i) {
                    ok = false;
                    break 'walk;
                }
            }
            match &f.blocks[b as usize].term {
                Term::Jump(t) => work.push((*t, st, seen)),
                Term::Branch(c, t, e) => {
                    tests += 1;
                    let c = st.read(&mut vals, &entry, *c);
                    match st.decided(&vals, c) {
                        Some(way) => work.push((if way { *t } else { *e }, st, seen)),
                        None => {
                            let mut other = st.clone();
                            st.assume(&mut vals, c, true);
                            other.assume(&mut vals, c, false);
                            work.push((*t, st, seen.clone()));
                            work.push((*e, other, seen));
                        }
                    }
                }
                _ if let Some(rs) = f.ops.as_ret(&f.blocks[b as usize].term) => {
                    let mut out = Vec::with_capacity(rs.len());
                    for r in rs {
                        let x = st.read(&mut vals, &entry, *r);
                        let at = st.rep(x);
                        out.push(match st.konst(&vals, x) {
                            Some(k) => ExitValue::Const(k),
                            None => match start.iter().find(|(r2, y)| st.rep(*y) == at && f.vregs[*r2 as usize].cls() == f.cls(*r)) {
                                Some((r2, _)) => ExitValue::Reg(VReg(*r2)),
                                None => {
                                    ok = false;
                                    break 'walk;
                                }
                            },
                        });
                    }
                    if found.as_ref().is_some_and(|x| *x != out) {
                        ok = false;
                        break;
                    }
                    found = Some(out);
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        let Some(values) = found.filter(|_| ok && tests > 0) else { continue };
        let bare = f.blocks.iter().position(|b| b.insts.is_empty() && matches!(f.ops.as_ret(&b.term), Some(r) if r.is_empty()));
        let exit = match bare {
            Some(b) if values.is_empty() => b as u32,
            _ => {
                let (pos, count) = (f.blocks.term_pos(g), f.blocks.count(to as usize));
                let b = f.block();
                let regs: Vec<VReg> = values.iter().map(|v| match *v {
                    ExitValue::Reg(r) => r,
                    ExitValue::Const(k) => {
                        let r = f.vreg(match k { K::F(_, true) => Cls::F64, K::F(_, false) => Cls::F32, _ => Cls::I });
                        f.blocks.at_mut(b as usize).push(const_inst(r, k), pos);
                        r
                    }
                }).collect();
                let mut out = f.blocks.at_mut(b as usize);
                out.term = f.ops.ret(regs);
                out.set_term_pos(pos);
                out.set_count(count);
                b
            }
        };
        retarget(&mut f.blocks[g].term, to, exit);
        changed = true;
    }
    changed
}

/// The `noalias` parameters whose memory nothing in the function can write: no store goes through
/// an address computed from one, and none is stored, or handed to a call.
fn unwritten_params(options: &relax_session::Options, f: &Func, ndef: &[u32]) -> Vec<VReg> {
    let ps: Vec<VReg> = f.noalias().filter(|p| ndef[p.0 as usize] == 1).take(64).collect();
    if ps.is_empty() || no_noalias(options) { return Vec::new(); }
    let mut held = vec![0u64; f.vregs.len()];
    for (k, p) in ps.iter().enumerate() { held[p.0 as usize] = 1 << k; }
    let mut written = 0;
    loop {
        let mut changed = false;
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            // what memory holds was computed from none of them, as long as none is stored
            if matches!(i, Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::AtomicLoad(..)) { continue; }
            let mut m = 0;
            for_uses(&f.ops, i, |u| m |= held[u.0 as usize]);
            if m == 0 { continue; }
            match i {
                Inst::Copy(to, ..) => written |= held[to.0 as usize],
                i if is_mem_effect(i) => written |= m,
                _ => {}
            }
            for_defs(&f.ops, i, |d| {
                changed |= m & !held[d.0 as usize] != 0;
                held[d.0 as usize] |= m;
            });
        }
        if !changed { break; }
    }
    ps.into_iter().enumerate().filter(|(k, _)| written >> k & 1 == 0).map(|(_, p)| p).collect()
}

/// Slots filled by one `Copy` of at least `min` bytes out of memory behind a parameter nothing in
/// the function writes (`unwritten_params`): `let t = self.table; t.get(g)`. A slot only read at
/// constant offsets inside the copy reads the source instead, and the copy goes. Any other slot
/// keeps its copy, made where its first uses are when the function's other paths do without it.
fn forward_param_copies(options: &relax_session::Options, f: &mut Func, min: u32, scan: Option<&SlotScan>) -> bool {
    let large = |i: &Inst| matches!(i, Inst::Copy(_, _, n) if *n >= min);
    if f.noalias().next().is_none() || !f.blocks.insts_with(op::COPY).any(large) { return false; }
    let fresh;
    let SlotScan { vs, esc, writes, esc_other, accesses, .. } = match scan {
        Some(sc) => sc,
        None => { fresh = slot_scan(f); &fresh }
    };
    const NONE: u32 = u32::MAX;
    let mut copies: Vec<(u32, usize, usize, VReg, VReg, i64)> = Vec::new();
    for &(bi, ii) in accesses {
        let (bi, ii) = (bi as usize, ii as usize);
        if let Inst::Copy(d, src, n) = f.blocks.insts(bi)[ii] {
            let (s, off) = vs[d.0 as usize];
            if n >= min && s != NONE && off == 0 && !esc_other[s as usize] && vs[src.0 as usize].0 == NONE {
                copies.push((s, bi, ii, d, src, i64::from(n)));
            }
        }
    }
    if copies.is_empty() { return false; }
    let ndef = def_counts(f);
    let steady = unwritten_params(options, f, &ndef);
    if steady.is_empty() { return false; }
    // the parameter each source is a constant step from
    let mut from: DenseVRegMap<VReg> = DenseVRegMap::default();
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        if let Inst::Mov(d, x) | Inst::IBinI(IOp::Add, U64, d, x, _) = *i {
            if ndef[d.0 as usize] == 1 { from.insert(d, x); }
        }
    }
    copies.retain(|&(.., src, _)| {
        let mut v = src;
        for _ in 0..4 {
            if steady.contains(&v) { return true; }
            let Some(&x) = from.get(v) else { break };
            v = x;
        }
        false
    });
    if copies.is_empty() { return false; }
    // The uses of each slot, its copies among them. A 32-bit add of a slot's address is no address
    // of that slot (slot_scan follows adds of any width): such a slot is left alone.
    let mut uses = SiteLists::new(f.slots.len());
    let mut filled = vec![false; f.slots.len()];
    for c in &copies { filled[c.0 as usize] = true; }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            match *i {
                Inst::Mov(d, _) if vs[d.0 as usize].0 != NONE => continue,
                Inst::IBinI(IOp::Add, it, d, ..) if vs[d.0 as usize].0 != NONE => {
                    if it.bits != 64 { filled[vs[d.0 as usize].0 as usize] = false; }
                    continue;
                }
                _ => {}
            }
            for_uses(&f.ops, i, |u| {
                let s = vs[u.0 as usize].0;
                if s != NONE && filled[s as usize] && uses.iter(s as usize).next() != Some((bi, ii)) { uses.push(s as usize, (bi, ii)); }
            });
        }
    }
    copies.retain(|c| filled[c.0 as usize]);
    if copies.is_empty() { return false; }
    let dom = DomTree::build(f);
    // Only a copy in front of every other use can go, so at most one per slot: the one in front of
    // the slot's other copies.
    let mut first = vec![usize::MAX; f.slots.len()];
    for (k, c) in copies.iter().enumerate() {
        let best = &mut first[c.0 as usize];
        if dom.nodes[c.1].pre != u32::MAX && (*best == usize::MAX || dom.before((c.1 as u32, c.2), (copies[*best].1 as u32, copies[*best].2))) { *best = k; }
    }
    let mut gone: Vec<(usize, usize)> = Vec::new();
    let mut dropped: Vec<u32> = Vec::new();
    let mut placed: Vec<(usize, usize, Inst)> = Vec::new();
    let mut reads: FxHashMap<(usize, usize), (VReg, i64)> = FxHashMap::default();
    let mut at: Vec<(usize, usize)> = Vec::new();
    for (k, &(s, cb, ci, d, src, n)) in copies.iter().enumerate() {
        let si = s as usize;
        if first[si] != k { continue; }
        at.clear();
        at.extend(uses.iter(si).filter(|&u| u != (cb, ci)));
        if at.is_empty() || !at.iter().all(|&(b, i)| dom.nodes[b].pre != u32::MAX && dom.before((cb as u32, ci), (b as u32, i))) { continue; }
        let inside = |&(b, i): &(usize, usize)| {
            let (base, off, len) = match f.blocks.insts(b)[i] {
                Inst::Load(m, _, base, off) => (base, i64::from(off), i64::from(mem_size(m))),
                Inst::VLoad(v, base, off) => (base, i64::from(off), vec_bytes(&f.vregs, v)),
                Inst::Copy(to, base, len) if vs[to.0 as usize].0 != s => (base, 0, i64::from(len)),
                _ => return None,
            };
            let start = vs[base.0 as usize].1.checked_add(off)?;
            (start >= 0 && start.checked_add(len)? <= n && i32::try_from(start).is_ok()).then_some(start)
        };
        if !esc[si] && writes[si] == 1 {
            let starts: Option<Vec<i64>> = at.iter().map(inside).collect();
            if let Some(starts) = starts {
                gone.push((cb, ci));
                dropped.push(s);
                reads.extend(at.iter().copied().zip(starts.into_iter().map(|o| (src, o))));
                continue;
            }
        }
        // one block in front of every use, on some of the paths from the copy, that runs once
        let mut to = at[0].0 as u32;
        for &(b, _) in &at { while !dom.dominates(to, b as u32) { to = dom.idom(to); } }
        let ub = to as usize;
        if ub == cb || dom_joins(f, &dom, cb as u32, to) || reaches_itself(f, to) { continue; }
        let end = f.blocks.insts(ub).len();
        let k = match at.iter().filter(|u| u.0 == ub).map(|u| u.1).min() {
            Some(k) => k,
            None if matches!(f.blocks[ub].term, Term::Invoke(..)) => end - 1,
            None => end,
        };
        gone.push((cb, ci));
        placed.push((ub, k, Inst::Copy(d, src, n as u32)));
    }
    if gone.is_empty() { return false; }
    for (&(b, k), &(src, start)) in &reads {
        let new = match f.blocks.insts(b)[k] {
            Inst::Load(m, d, ..) => Inst::Load(m, d, src, start as i32),
            Inst::VLoad(v, ..) => Inst::VLoad(v, src, start as i32),
            Inst::Copy(to, _, len) if start == 0 => Inst::Copy(to, src, len),
            Inst::Copy(to, _, len) => {
                let t = f.vreg(Cls::I);
                placed.push((b, k, Inst::IBinI(IOp::Add, U64, t, src, start)));
                Inst::Copy(to, t, len)
            }
            _ => unreachable!(),
        };
        f.blocks.at_mut(b).set(k, new);
    }
    for d in f.aux_if().into_iter().flat_map(|a| &mut a.dbg) {
        if let DbgLoc::Slot(slot, _) = &mut d.loc {
            if dropped.contains(slot) { *slot = NONE; }
        }
    }
    let pos = |f: &Func, b: usize, k: usize| f.blocks.pos(b).get(k).unwrap_or_else(|| f.blocks.term_pos(b));
    let mut edits: Vec<(usize, usize, Option<Inst>)> = gone.into_iter().map(|(b, k)| (b, k, None)).collect();
    edits.extend(placed.into_iter().map(|(b, k, i)| (b, k, Some(i))));
    // from the back; at one place the removal goes first
    edits.sort_by_key(|(b, k, i)| std::cmp::Reverse((*b, *k, i.is_none())));
    for (b, k, i) in edits {
        match i {
            Some(i) => { let p = pos(f, b, k); f.blocks.at_mut(b).insert(k, i, p); }
            None => { f.blocks.at_mut(b).remove(k); }
        }
    }
    true
}

/// Whether every path from `a` passes `b`, which `a` dominates, as far as its dominator tree shows:
/// no branch between them leaves for elsewhere.
fn dom_joins(f: &Func, dom: &DomTree, a: u32, b: u32) -> bool {
    let mut at = a;
    for _ in 0..f.blocks.len() {
        if at == b { return true; }
        let mut next = f.blocks[at as usize].term.succs(&f.ops);
        let (Some(s), None) = (next.next(), next.next()) else { return false };
        if !dom.dominates(a, s) { return false; }
        at = s;
    }
    false
}

/// Whether a path leads from block `b` back to it.
fn reaches_itself(f: &Func, b: u32) -> bool {
    let mut seen = vec![false; f.blocks.len()];
    let mut work = vec![b];
    while let Some(x) = work.pop() {
        for s in f.blocks[x as usize].term.succs(&f.ops) {
            if s == b { return true; }
            if !std::mem::replace(&mut seen[s as usize], true) { work.push(s); }
        }
    }
    false
}

/// Whether `v` is read on a path from block `s`'s start before a definition.
fn read_from(f: &Func, v: VReg, s: u32) -> bool {
    let mut seen = vec![false; f.blocks.len()];
    let mut work = vec![s];
    let mut tu = Vec::new();
    'blocks: while let Some(b) = work.pop() {
        if std::mem::replace(&mut seen[b as usize], true) { continue; }
        let blk = f.blocks.at(b as usize);
        for i in blk.insts {
            let (mut used, mut killed) = (false, false);
            for_uses(&f.ops, i, |u| used |= u == v);
            if used { return true; }
            for_defs(&f.ops, i, |d| killed |= d == v);
            if killed { continue 'blocks; }
        }
        term_uses(&f.ops, &blk.term, &mut tu);
        if tu.contains(&v) { return true; }
        work.extend(blk.term.succs(&f.ops));
    }
    false
}

/// What a branch tests, as far as two branches can be told apart at a glance.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tested {
    Reg(VReg),
    Loaded(Mem, VReg, i32),
}

/// The blocks between `h` and the join `j` it immediately dominates, and every way through them.
/// None for more than a few, or a loop.
fn ways_through(f: &Func, preds: &PredGraph, h: u32, j: u32) -> Option<Vec<Vec<u32>>> {
    let mut region = vec![h];
    let mut work = vec![j];
    while let Some(b) = work.pop() {
        for &p in &preds[b as usize] {
            if p == j { return None; }
            if !region.contains(&p) {
                region.push(p);
                work.push(p);
                if region.len() > 8 { return None; }
            }
        }
    }
    let mut ways = Vec::new();
    let mut open = vec![vec![h]];
    while let Some(way) = open.pop() {
        for s in f.blocks[way[way.len() - 1] as usize].term.succs(&f.ops) {
            if s == j {
                ways.push(way.clone());
            } else if way.contains(&s) {
                return None;
            } else if region.contains(&s) {
                let mut w = way.clone();
                w.push(s);
                open.push(w);
            }
        }
        if ways.len() + open.len() > 4 { return None; }
    }
    ways.sort_unstable();
    Some(ways)
}

/// A decision made again: `match self { Inline { len, .. } => .., Heap { len, .. } => .. }` in an
/// accessor called twice for one unchanged value loads and tests the tag twice, takes the same
/// arm twice, and has the same length after it. The second one becomes the first one's results.
///
/// `h1` and `h2` branch on the same thing, and the join `j1` of the first's arms is passed on every
/// way to `h2`. For each way through the first, a walk from `h2` that knows what that way tested
/// must find every one of its own tests decided, store nothing and reach the second's join; what
/// is read there of the second's registers must be what registers of the first hold, set nowhere
/// else (so they still hold it). Loads count as equal through a parameter nothing in the function
/// writes (`unwritten_params`). A test that ends in a panic is decided too: past the first join, it
/// passed.
///
/// A second decision in a loop the first is not in also takes values the first did not compute (the
/// pointer of the inline or heap words, where the first only asked for the length): they are
/// computed at the end of the first's arms.
/// RELAX_OPT=-redecide.
pub fn repeated_decisions(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-redecide") || f.blocks.len() < 8 { return false; }
    let mut changed = false;
    while repeated_decision(options, f) { changed = true; }
    if changed {
        crate::loops::clear_unreachable(f);
        // (the second decisions' own loads and compares)
        dce(f);
        live_dce(f);
        relayout(f);
    }
    changed
}

fn repeated_decision(options: &relax_session::Options, f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let mut analysis = FuncAnalysis::new();
    let reach = analysis.reachable(f);
    let mut ndef = vec![0u32; nv];
    let mut def_at = vec![(0u32, 0usize); nv];
    for p in &f.params { ndef[p.vreg.0 as usize] += 1; }
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, ii);
            });
        }
    }
    let is_param = |v: VReg| f.is_param(v);
    let def1 = |v: VReg| (ndef[v.0 as usize] == 1 && !is_param(v)).then(|| &f.blocks.insts(def_at[v.0 as usize].0 as usize)[def_at[v.0 as usize].1]);
    let tested = |v: VReg| match def1(v) {
        Some(&Inst::Load(m, _, base, off)) => Tested::Loaded(m, base, off),
        _ => Tested::Reg(v),
    };
    // branches by what they test
    let mut groups: FxHashMap<(Tested, u64, i64), Vec<u32>> = FxHashMap::default();
    let mut repeats = false;
    for (bi, b) in f.blocks.iter().enumerate().filter(|(bi, _)| reach[*bi]) {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e { continue; }
        let key = match def1(c) {
            Some(&Inst::ICmpI(cond, signed, _, x, k)) => (tested(x), 1 + ((cond as u64) << 8 | signed as u64), k),
            _ => (tested(c), 0, 0),
        };
        let all = groups.entry(key).or_default();
        all.push(bi as u32);
        repeats |= all.len() > 1;
    }
    if !repeats { return false; }
    let (preds, dom) = analysis.preds_dom(f);
    let mut joins: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for j in (1..f.blocks.len()).filter(|&j| preds[j].len() > 1) { joins.entry(dom.idom(j as u32)).or_default().push(j as u32); }
    // each decision with the nearest few made before it on the same thing
    let mut pairs = Vec::new();
    for all in groups.values().filter(|v| v.len() > 1) {
        let mut tests = vec![false; f.blocks.len()];
        for &h in all { tests[h as usize] = true; }
        for &h2 in all.iter().filter(|h| joins.contains_key(h)) {
            let (mut h1, mut near) = (h2, 0);
            while h1 != 0 && near < 4 {
                h1 = dom.idom(h1);
                if !tests[h1 as usize] { continue; }
                let Some(js) = joins.get(&h1) else { continue };
                for &j1 in js.iter().filter(|&&j1| dom.dominates(j1, h2)) {
                    pairs.push((h2, h1, j1));
                    near += 1;
                }
            }
        }
    }
    if pairs.is_empty() { return false; }
    // (stable: the nearest first)
    pairs.sort_by_key(|p| dom.nodes[p.0 as usize].pre);
    let depth = std::cell::OnceCell::new();
    let steady = unwritten_params(options, f, &ndef);
    let (root, ..) = noalias_roots(f, &ndef);
    let unwritten = |v: VReg| steady.iter().any(|p| root[v.0 as usize] == 1u64 << 40 | p.0 as u64);
    for (h2, h1, j1) in pairs {
        let Some(ways) = ways_through(f, preds, h1, j1) else { continue };
        // set before the first decision, and nowhere else
        let before = |v: VReg| ndef[v.0 as usize] == 1 && (is_param(v) || def_at[v.0 as usize].0 != h1 && dom.dominates(def_at[v.0 as usize].0, h1));
        let entry = WalkEntry { fixed: &before, unwritten: &unwritten };
        let mut vals = WalkValues::default();
        // registers only the first decision sets
        let mut inside: FxHashMap<u32, u32> = FxHashMap::default();
        let mut region: Vec<u32> = ways.iter().flatten().copied().collect();
        region.sort_unstable();
        region.dedup();
        for &b in &region {
            for i in f.blocks.insts(b as usize) { for_defs(&f.ops, i, |d| *inside.entry(d.0).or_default() += 1); }
        }
        let held = |v: VReg| inside.get(&v.0) == Some(&ndef[v.0 as usize]);
        let mut firsts = Vec::new();
        for way in &ways {
            let mut st = WalkState::default();
            for (k, &b) in way.iter().enumerate() {
                for i in f.blocks.insts(b as usize) { st.step(&mut vals, f, &entry, i); }
                if let Term::Branch(c, t, e) = f.blocks[b as usize].term {
                    if t != e {
                        let c = st.read(&mut vals, &entry, c);
                        st.assume(&mut vals, c, way.get(k + 1).copied().unwrap_or(j1) == t);
                    }
                }
            }
            st.val.retain(|v, _| held(VReg(*v)) || before(VReg(*v)));
            // (what was written since is not known)
            st.epoch = 1 + vals.fresh() as u64;
            firsts.push(st);
        }
        for &j2 in &joins[&h2] {
            let mut seconds: Vec<(WalkState, Vec<(u32, usize)>)> = Vec::new();
            for first in &firsts {
                let mut st = first.clone();
                let mut ran = Vec::new();
                let mut b = h2;
                let done = loop {
                    if ran.len() > 32 { break false; }
                    let mut pure = true;
                    for (ii, i) in f.blocks.insts(b as usize).iter().enumerate() {
                        pure &= st.step(&mut vals, f, &entry, i);
                        ran.push((b, ii));
                    }
                    if !pure && b != h2 { break false; }
                    let next = match f.blocks[b as usize].term {
                        Term::Jump(t) => t,
                        Term::Branch(c, t, e) => {
                            let c = st.read(&mut vals, &entry, c);
                            match st.decided(&vals, c) {
                                Some(way) => if way { t } else { e },
                                None => break false,
                            }
                        }
                        _ => break false,
                    };
                    if next == j2 { break true; }
                    if next == h2 || !dom.dominates(h2, next) { break false; }
                    b = next;
                };
                if !done { break; }
                seconds.push((st, ran));
            }
            if seconds.len() != ways.len() { continue; }
            // what the second decision sets and the code after it reads
            let mut out: Vec<VReg> = Vec::new();
            for &(b, ii) in seconds.iter().flat_map(|s| &s.1).filter(|r| r.0 != h2) {
                for_defs(&f.ops, &f.blocks.insts(b as usize)[ii], |d| if !out.contains(&d) { out.push(d); });
            }
            out.retain(|&v| read_from(f, v, j2));
            let mut moves: Vec<(VReg, Result<ExitValue, usize>)> = Vec::new();
            let mut missing: Vec<VReg> = Vec::new();
            for &v in &out {
                let at = |k: usize, r: u32| seconds[k].0.val.get(&r).map(|x| seconds[k].0.rep(*x));
                let first_const = at(0, v.0).and_then(|x| vals.k[x as usize]);
                if let Some(k) = first_const.filter(|_| (1..ways.len()).all(|n| at(n, v.0) == at(0, v.0))) {
                    moves.push((v, Ok(ExitValue::Const(k))));
                    continue;
                }
                let mut same: Vec<u32> = firsts[0].val.keys().copied().filter(|&r| f.vregs[r as usize].cls() == f.cls(v)
                    && (0..ways.len()).all(|n| firsts[n].val.get(&r).is_some_and(|x| at(n, v.0) == Some(seconds[n].0.rep(*x))))).collect();
                same.sort_unstable();
                match same.first() {
                    Some(&r) => moves.push((v, Ok(ExitValue::Reg(VReg(r))))),
                    None => {
                        moves.push((v, Err(missing.len())));
                        missing.push(v);
                    }
                }
            }
            let mut arms: Vec<(u32, Vec<Inst>)> = Vec::new();
            let mut fresh: Vec<Cls> = Vec::new();
            if !missing.is_empty() {
                // computed at the end of each arm, where only that way goes
                let ends_alone = (0..ways.len()).all(|n| {
                    let end = ways[n][ways[n].len() - 1];
                    matches!(f.blocks[end as usize].term, Term::Jump(_)) && ways.iter().filter(|w| w.contains(&end)).count() == 1
                });
                if !ends_alone || missing.len() > 2 { continue; }
                let depth = depth.get_or_init(|| relax_backend::regalloc::loop_depths(f, &reachable(f)));
                if depth[h2 as usize] <= depth[h1 as usize] { continue; }
                fresh.extend(missing.iter().map(|v| f.cls(*v)));
                let readable = |base: VReg, off: i64, size: i64| {
                    // (`base` is an unwritten parameter plus a constant)
                    let (mut v, mut at) = (base, off);
                    while let Some(i) = def1(v) {
                        match *i {
                            Inst::Mov(_, s) => v = s,
                            Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, _, s, k) => { v = s; at += k; }
                            _ => return false,
                        }
                    }
                    steady.contains(&v) && at >= 0 && f.deref_of(v).is_some_and(|n| at + size <= n as i64)
                };
                let mut fits = true;
                for (n, (_, ran)) in seconds.iter().enumerate() {
                    // the instructions the missing values need, last first
                    let mut need: Vec<VReg> = missing.clone();
                    let mut take: Vec<&Inst> = Vec::new();
                    for &(b, ii) in ran.iter().rev() {
                        let i = &f.blocks.insts(b as usize)[ii];
                        let mut hit = false;
                        for_defs(&f.ops, i, |d| hit |= need.contains(&d));
                        if !hit { continue; }
                        for_defs(&f.ops, i, |d| need.retain(|x| *x != d));
                        for_uses(&f.ops, i, |u| if !need.contains(&u) { need.push(u); });
                        take.push(i);
                    }
                    // an address or constant computed once, between the two decisions
                    while let Some(n) = need.iter().position(|&v| !before(v) && !held(v)) {
                        let v = need.swap_remove(n);
                        let Some(i) = def1(v).filter(|i| dom.dominates(j1, def_at[v.0 as usize].0) && matches!(i, Inst::IBinI(IOp::Add | IOp::Sub, ..) | Inst::Iconst(..) | Inst::SlotAddr(..) | Inst::Addr(..))) else {
                            fits = false;
                            break;
                        };
                        // (it goes before every reader)
                        take.retain(|t| !std::ptr::eq(*t, i));
                        for_uses(&f.ops, i, |u| if !need.contains(&u) { need.push(u); });
                        take.push(i);
                        if take.len() > 6 { break; }
                    }
                    take.reverse();
                    fits &= take.len() <= 6 && need.iter().all(|&v| before(v) || held(v) && firsts[n].val.contains_key(&v.0));
                    let mut names: FxHashMap<u32, u32> = FxHashMap::default();
                    let mut insts = Vec::new();
                    for i in take {
                        fits &= match *i {
                            Inst::Load(m, _, base, off) => unwritten(base) && readable(base, off as i64, mem_size(m) as i64),
                            Inst::Mov(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::SlotAddr(..) | Inst::Conv(Conv::IntToInt(_), ..) => true,
                            Inst::IBin(op, ..) | Inst::IBinI(op, ..) => !matches!(op, IOp::Div | IOp::Rem),
                            _ => false,
                        };
                        let mut copy = i.clone();
                        let mut d = VReg(u32::MAX);
                        for_defs(&f.ops, i, |x| d = x);
                        let to = (nv + fresh.len()) as u32;
                        fresh.push(f.cls(d));
                        let mut first = true;
                        copy.own_vregs_mut(|v| {
                            if first { first = false; *v = VReg(to); } else if let Some(x) = names.get(&v.0) { *v = VReg(*x); }
                        });
                        names.insert(d.0, to);
                        insts.push(copy);
                    }
                    for (k, v) in missing.iter().enumerate() {
                        insts.push(Inst::Mov(VReg((nv + k) as u32), VReg(names.get(&v.0).copied().unwrap_or(v.0))));
                    }
                    if !fits { break; }
                    arms.push((ways[n][ways[n].len() - 1], insts));
                }
                if !fits { continue; }
            }
            for c in fresh { f.vreg(c); }
            for (b, insts) in arms {
                let mut b = f.blocks.at_mut(b as usize);
                b.extend(insts, b.term_pos());
            }
            let mut b = f.blocks.at_mut(h2 as usize);
            for (v, from) in moves {
                b.push(match from {
                    Ok(ExitValue::Const(k)) => const_inst(v, k),
                    Ok(ExitValue::Reg(r)) => Inst::Mov(v, r),
                    Err(k) => Inst::Mov(v, VReg((nv + k) as u32)),
                }, b.term_pos());
            }
            b.term = Term::Jump(j2);
            return true;
        }
    }
    false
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
    let decided = repeated_decisions(options, f);
    let left = early_exits(options, f);
    fold_empty_compares(options, f) || decided || left
}

fn fold_empty_compares(options: &relax_session::Options, f: &mut Func) -> bool {
    if opt_off(options, "-emptytest") {
        return false;
    }
    if !f.blocks.iter().any(|b| matches!(b.term, Term::Branch(..))
        && b.insts.iter().any(|i| matches!(i, Inst::ICmp(Cond::Eq | Cond::Ne, ..)))) { return false; }
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    // where each vreg's last definition is: (block, instruction)
    let mut def_at = vec![(u32::MAX, u32::MAX); nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
                ndef[d.0 as usize] += 1;
                def_at[d.0 as usize] = (bi as u32, ii as u32);
            });
        }
    }
    let mut npred = vec![0u32; f.blocks.len()];
    let mut pred1 = vec![u32::MAX; f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.succs(&f.ops) {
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
        let Some(ci) = f.blocks.insts(g).iter().rposition(|i| {
            let mut d = false;
            for_defs(&f.ops, i, |x| d |= x == cv);
            d
        }) else {
            continue;
        };
        let Inst::ICmp(cond @ (Cond::Eq | Cond::Ne), _, _, x, y) = f.blocks.insts(g)[ci] else { continue };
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
                    for_defs(&f.ops, &f.blocks.insts(blk)[j], |x| d |= x == v);
                    if d {
                        found = Some(j);
                        break;
                    }
                }
                match found {
                    Some(j) => match f.blocks.insts(blk)[j] {
                        Inst::Mov(_, w) => {
                            v = w;
                            at = j;
                        }
                        _ => return (ndef[v.0 as usize] == 1).then_some(v),
                    },
                    None if blk == g && chain_p => {
                        blk = p as usize;
                        at = f.blocks.insts(blk).len();
                    }
                    None => return (ndef[v.0 as usize] == 1).then_some(v),
                }
            }
            None
        };
        let (Some(xr), Some(yr)) = (resolve(x), resolve(y)) else { continue };
        // the one definition of a value that is no parameter
        let def1 = |v: VReg| -> Option<&Inst> {
            let (b, k) = def_at[v.0 as usize];
            (ndef[v.0 as usize] == 1 && b != u32::MAX).then(|| &f.blocks.insts(b as usize)[k as usize])
        };
        // one side is the other plus a difference
        let diff = |a: VReg, b: VReg| -> Option<VReg> {
            match def1(b) {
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
            match def1(v) {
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
        if let Some(&Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, d, s)) = def1(dv) {
            let small = match def1(d) {
                Some(&Inst::IBin(IOp::Sub, _, _, a, b)) => zext(a).max(zext(b)) + 1,
                _ => zext(d),
            };
            if (1..=31).contains(&s) && small + s as u32 <= 64 {
                lhs = d;
            }
        }
        // (a narrower difference is zero for other indices too; an index defined again after the
        // subtraction no longer is the one subtracted)
        if let Some(&Inst::IBin(IOp::Sub, IntTy { bits: 64, .. }, _, a, b)) = def1(lhs) {
            if ndef[a.0 as usize] == 1 && ndef[b.0 as usize] == 1 {
                lhs = a;
                rhs = Some(b);
            }
        }
        if lhs == dv && rhs.is_none() {
            // nothing gained over the pointers
            continue;
        }
        f.blocks.at_mut(g).set(ci, match rhs {
            Some(b) => Inst::ICmp(cond, false, cv, lhs, b),
            None => Inst::ICmpI(cond, false, cv, lhs, 0),
        });
        changed = true;
        // the arithmetic only the other edge reads moves onto it
        let into = f.blocks.len();
        added |= sink_to_edge(f, g, if chain_p { Some(p as usize) } else { None });
        // (out of these two, into a successor or a new block)
        for b in [g, p as usize, t as usize, e as usize, into] {
            if b >= f.blocks.len() { continue; }
            for (ii, i) in f.blocks.insts(b).iter().enumerate() {
                for_defs(&f.ops, i, |d| def_at[d.0 as usize] = (b as u32, ii as u32));
            }
        }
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
        term_uses(&f.ops, &f.blocks[g].term, &mut tu);
        let mut needed: Vec<VReg> = tu.clone();
        let mut later: Vec<VReg> = Vec::new();
        let mut moved: Vec<(usize, usize)> = Vec::new();
        for blk in std::iter::once(g).chain(p) {
            for k in (0..f.blocks.insts(blk).len()).rev() {
                let i = &f.blocks.insts(blk)[k];
                if let Some((d, ops)) = pure(i) {
                    let ok = !needed.contains(&d)
                        && !later.contains(&d)
                        && !ops.contains(&d)
                        && !ops.iter().any(|o| later.contains(o))
                        && !read_from(f, d, other);
                    if ok {
                        moved.push((blk, k));
                        continue;
                    }
                }
                for_uses(&f.ops, i, |u| needed.push(u));
                for_defs(&f.ops, i, |x| later.push(x));
            }
        }
        // only arithmetic that reads a value of the blocks (not a lone copy) is worth a block
        if !moved.iter().any(|&(b, k)| !matches!(f.blocks.insts(b)[k], Inst::Mov(..))) {
            continue;
        }
        // program order: p's before g's, each block's ascending
        moved.sort_by_key(|&(b, k)| (b != p.unwrap_or(usize::MAX), k));
        let mut insts = Vec::new();
        let mut pos = Vec::new();
        for &(b, k) in &moved {
            insts.push(f.blocks.insts(b)[k].clone());
            pos.push(f.blocks.pos(b).at(k));
        }
        for &(b, k) in moved.iter().rev() {
            f.blocks.at_mut(b).remove(k);
        }
        let preds_to = f.blocks.iter().filter(|b| b.term.succs(&f.ops).any(|s| s == to)).count();
        if preds_to == 1 {
            f.blocks.at_mut(to as usize).splice_with(0..0, &insts, &pos);
            return false;
        }
        let nb = f.blocks.len() as u32;
        let (term_pos, count) = (f.blocks.term_pos(g), f.blocks.count(to as usize));
        f.blocks.push(BlockBuf { insts, pos, term: Term::Jump(to), term_pos, count });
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
        ndef[p.vreg.0 as usize] += 1;
    }
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            i.for_uses_defs(&f.ops, |u| {
                nuse[u.0 as usize] += 1;
                use_blk[u.0 as usize] = bi as u32;
            }, |d| ndef[d.0 as usize] += 1);
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
            use_blk[u.0 as usize] = u32::MAX - 1;
        }
    }
    let mut npred = vec![0u32; nb];
    let mut pred1 = vec![u32::MAX; nb];
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.succs(&f.ops) {
            npred[s as usize] += 1;
            pred1[s as usize] = bi as u32;
        }
    }
    let mut changed = false;
    for bi in 0..nb {
        let mut k = 0;
        while k < f.blocks.insts(bi).len() {
            let (d, ops) = match f.blocks.insts(bi)[k] {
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
            for j in k + 1..f.blocks.insts(bi).len() {
                for_defs(&f.ops, &f.blocks.insts(bi)[j], |x| ok &= !ops.contains(&x));
            }
            // ... nor before the use there
            let ubk = ub as usize;
            let mut at = None;
            for (j, ins) in f.blocks.insts(ubk).iter().enumerate() {
                let mut used = false;
                for_uses(&f.ops, ins, |u| used |= u == d);
                if used {
                    at = Some(j);
                    break;
                }
                for_defs(&f.ops, ins, |x| ok &= !ops.contains(&x));
            }
            let Some(at) = at else {
                k += 1;
                continue;
            };
            if !ok {
                k += 1;
                continue;
            }
            let p = f.blocks.pos(bi).at(k);
            let i = f.blocks.at_mut(bi).remove(k);
            f.blocks.at_mut(ubk).insert(at, i, p);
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
        f.blocks.at_mut(b as usize).set_insts(insts, 0);
        f.blocks[b as usize].term = term;
    }

    #[test]
    fn known_branches_nested_backedges_take_linear_work() {
        // Each latch widens its own header once. The header overwrites the flag,
        // so none of the intervening blocks need another visit.
        for n in [32u32, 1024] {
            let mut f = Func::new("nested_flags".into(), 0);
            let flag = f.vreg(Cls::I);
            let test = 2 * n + 1;
            for _ in 0..test + 3 { f.block(); }
            for b in 0..=n {
                fill(&mut f, b, vec![Inst::Iconst(flag, 0)], Term::Jump(b + 1));
            }
            for b in n + 1..test {
                let c = f.vreg(Cls::I);
                f.params.push(c.into());
                fill(&mut f, b, vec![Inst::Iconst(flag, 1)], Term::Branch(c, test - b, b + 1));
            }
            fill(&mut f, test, vec![], Term::Branch(flag, test + 1, test + 2));
            fill(&mut f, test + 1, vec![], Term::Ret0);
            fill(&mut f, test + 2, vec![], Term::Unreachable);
            let mut index = vec![u32::MAX; f.vregs.len()];
            index[flag.0 as usize] = 0;
            let steps: Vec<_> = f.blocks.iter().map(|b| if b.insts.is_empty() { vec![] } else { vec![0] }).collect();
            let order = relax_backend::frame::block_rpo(&f);
            let mut probes = 0;
            assert!(fold_known_group(&mut f, &index, 1, &steps, &order, &mut probes));
            assert_eq!(f.blocks[test as usize].term, Term::Jump(test + 1));
            assert!(probes <= order.len() + n as usize, "{probes} probes for {n} backedges");
        }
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
            f.params.push(x.into());
            f.push_ret(Cls::I);
            for _ in 0..3 { f.block(); }
            fill(&mut f, 0, vec![Inst::IBinI(IOp::And, T64, m, x, 255)], Term::Jump(2));
            fill(&mut f, 1, vec![if wide { Inst::Mov(r, d) } else { Inst::IBinI(IOp::And, T64, r, d, 127) }], Term::Ret1(r));
            fill(&mut f, 2, vec![Inst::Mov(d, m)], Term::Jump(1));
            f.verify().unwrap();
            drop_undemanded_masks(&Default::default(), &mut f);
            assert_eq!(matches!(f.blocks.insts(0)[0], Inst::Mov(..)), !wide);
        }
    }

    #[test]
    fn inline_cycle_check_matches_loop_depths() {
        let mut f = Func::new("loop".into(), 0);
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        for _ in 0..5 { f.block(); }
        fill(&mut f, 0, vec![], Term::Branch(p, 1, 2));
        fill(&mut f, 1, vec![], Term::Jump(3));
        fill(&mut f, 2, vec![], Term::Jump(1));
        fill(&mut f, 4, vec![], Term::Jump(4)); // unreachable
        for term in [Term::Ret0, Term::Jump(3), Term::Jump(2), Term::Jump(1)] {
            f.blocks[3].term = term;
            let depths = relax_backend::regalloc::loop_depths(&f, &reachable(&f));
            assert_eq!(has_back_edge(&f), depths.iter().any(|&d| d != 0));
        }
    }

    #[test]
    fn inline_metadata_keeps_cold_recursion_specific_to_the_slot() {
        let mut f = Func::new("shared".into(), 0);
        let c = f.vreg(Cls::I);
        f.params.push(c.into());
        for _ in 0..3 { f.block(); }
        fill(&mut f, 0, vec![], Term::Branch(c, 1, 2));
        fill(&mut f, 1, vec![], Term::Ret0);
        let call = f.ops.call(Callee::Fn(7), [c], []);
        fill(&mut f, 2, vec![call], Term::Unreachable);
        let meta = CalleeMeta::new(&f);
        let opts = relax_session::Options::default();
        for id in [8, 7, 8] {
            let site = meta.site(&f, id);
            assert_eq!(site.leaf, callee_shape(&f, id).0);
            assert_eq!(site.calls, inline_call_count(&f));
            assert_eq!(meta.inst_count, inline_inst_count(&f));
            assert_eq!(meta.blocks, inline_block_count(&f));
            let rule = site_rule(&opts, &f, id, 1, 0, 0, false, false, false, false, 0, 0, false, 0, &InlineLimits::tier1(), &meta);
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
        assert!(matches!(g.blocks.insts(0)[..], [Inst::Iconst(_, 13)]));
        assert!(matches!(f.blocks.insts(0)[..], [Inst::IBinI(..)]));
    }

    #[test]
    fn inline_decision_parity_on_chain() {
        let options = relax_session::Options::default();
        let mut caller = Func::new("caller".into(), 0);
        let again = caller.vreg(Cls::I);
        caller.params.push(again.into());
        for _ in 0..3 { caller.block(); }
        fill(&mut caller, 0, vec![], Term::Jump(1));
        let pos = |id: u32| 10 + u64::from(id);
        let ids = [1, 6, 0, 3, 5, 4];
        let calls = ids.iter().map(|&id| caller.ops.call(Callee::Fn(id), [], [])).collect();
        fill(&mut caller, 1, calls, Term::Branch(again, 1, 2));
        caller.blocks.at_mut(1).set_all_pos(ids.iter().copied().map(pos));
        fill(&mut caller, 2, vec![], Term::Ret0);
        caller.verify().unwrap();

        let leaf = body1(0, &|_, _| (vec![], vec![]));
        let raw = body1(0, &|f, _| (vec![Inst::Iconst(f.vreg(Cls::I), 1)], vec![]));
        let wrong = body1(1, &|_, p| (vec![Inst::Mov(p[0], p[0])], vec![]));
        let get = |id| {
            let (f, attrs) = match id {
                1 => (&leaf, ATTR_CHAIN),
                0 => (&raw, ATTR_CHAIN),
                4 | 5 => (&wrong, 0),
                6 => (&leaf, 0),
                _ => return None,
            };
            Some((f as *const Func, attrs))
        };
        // Reproduce the baseline RIR from the two accepted splices, including their
        // inline contexts and caller continuations, independently of queue ordering.
        let mut expected = caller.clone();
        let cont = expected.blocks.len();
        inline_site(&mut expected, 1, 0, &leaf, &[], &[], &|_| false);
        inline_site(&mut expected, cont, 0, &leaf, &[], &[], &|_| false);
        let baseline = [(0, WHY_RECURSIVE), (3, WHY_NO_BODY)];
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
                totals.hot_left = 4;
                for (id, why, sz) in [(0, 2, 1), (3, 1, 0), (4, 4, 1), (5, 4, 1)] {
                    totals.reject(if id == 3 { "fn#3".into() } else { leaf.name().into() }, why, Some(sz));
                }
            }
            let remarks = std::mem::take(&mut stats.remarks);
            assert_eq!(stats, totals);
            let mut structural = Vec::new();
            let mut ordinary = Vec::new();
            for r in remarks {
                if matches!(r.why, WHY_NO_BODY | WHY_RECURSIVE) {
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
            let depths = relax_backend::regalloc::loop_depths(&f, &reachable(&f));
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, inst) in b.insts.iter().enumerate() {
                    let Some(CallRef { callee: Callee::Fn(id), .. }) = f.ops.as_call(inst) else { continue };
                    let why = if get(id).is_none() { WHY_NO_BODY } else if id == 0 { WHY_RECURSIVE } else { continue };
                    surviving.push((b.pos().at(ii), id, why, depths[bi] != 0));
                }
            }
            surviving.sort_unstable();
            assert_eq!(structural, surviving, "one remark per surviving structural rejection");
        }
    }

    #[test]
    fn loop_chain_memoizes_closed_cycles() {
        let adapter = |calls: &[u32]| body1(0, &|_, _| {
            (calls.iter().map(|&c| OpPool::default().call(Callee::Fn(c), [], [])).collect(), vec![])
        });
        let mut kernel = body1(1, &|_, _| (vec![], vec![]));
        kernel.block();
        kernel.blocks[0].term = Term::Branch(kernel.params[0].vreg, 0, 1);
        kernel.blocks[1].term = Term::Ret0;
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
            f.slots[sl as usize].set_arg(true);
            let (inner, local) = (f.vreg(Cls::I), f.vreg(Cls::I));
            (vec![Inst::IBinI(IOp::Add, T64, inner, ps[0], 8), Inst::SlotAddr(local, sl)], vec![inner, local])
        });
        let sink = body1(3, &|_, _| (vec![], vec![]));
        for active in [true, false] {
            let mut f = Func::new("caller".into(), 0);
            let sl = f.slot(24, 8);
            let other = f.slot(8, 8);
            f.slots[sl as usize].set_arg(active);
            f.slots[other as usize].set_arg(active);
            let [addr, copy, arg, p, q, d, other_addr, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.block();
            f.block();
            let call = f.ops.call(Callee::Fn(1), [arg], [p, q]);
            fill(&mut f, 0, vec![Inst::SlotAddr(addr, sl), Inst::Mov(copy, addr),
                Inst::IBinI(IOp::Or, T64, arg, copy, 0), call], Term::Jump(1));
            let call1 = f.ops.call(Callee::Fn(2), [p, d, sum], []);
            fill(&mut f, 1, vec![Inst::IBinI(IOp::Add, T64, d, q, 8), Inst::SlotAddr(other_addr, other),
                Inst::IBin(IOp::Add, T64, sum, other_addr, d), call1], Term::Ret0);
            let mut oracle = f.clone();
            let mut st = ArgSlotTracker::new(&f);
            let flags = |f: &Func| f.slots.iter().map(|s| s.arg()).collect::<Vec<_>>();
            inline_site(&mut oracle, 0, 3, &callee, &[arg], &[p, q], &|_| false);
            inline_site_with_tracker(&mut f, 0, 3, &callee, &[arg], &[p, q], &|_| false, Some(&mut st));
            assert_eq!(flags(&f), flags(&oracle));
            assert_eq!(flags(&f), [false, active, true]);
            assert_eq!(st.live_slot(&f, d), 2, "the returned slot reaches an existing downstream block");
            assert_eq!(st.live_slot(&f, p), u32::MAX, "released slot tags cannot propagate");
            inline_site(&mut oracle, 1, 3, &sink, &[p, d, sum], &[], &|_| false);
            inline_site_with_tracker(&mut f, 1, 3, &sink, &[p, d, sum], &[], &|_| false, Some(&mut st));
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
        f.set_params(ps.clone());
        let b0 = f.block();
        let (insts, ret) = make(&mut f, &ps);
        f.set_rets(ret.iter().map(|v| f.cls(*v)).collect::<Vec<_>>());
        let ret = f.ops.ret(ret);
        fill(&mut f, b0, insts, ret);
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
            let call = f.ops.call(Callee::Fn(7), [ptr, p[2], p[63]], []);
            let call2 = f.ops.call(Callee::Indirect(p[5]), [], []);
            let call3 = f.ops.call(Callee::Fn(8), [p[64]], []);
            (vec![
                f.ops.call(Callee::Fn(7), [p[0], p[2], p[63]], []),
                Inst::IBinI(IOp::Add, T64, ptr, p[0], 8),
                call,
                Inst::Sel(val, p[1], p[2], p[3]),
                Inst::Store(word, p[1], 0, val),
                Inst::AtomicStore(word, AtomOrd::Relaxed, p[1], p[4]),
                call2,
                call3,
            ], vec![p[63]])
        });
        let (escaped, calls) = params_nocapture_local(&f);
        assert_eq!(escaped, (1 << 63) | 0b111100);
        assert!(matches!(calls[..], [(0, Callee::Fn(7), 0)]));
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
            matches!(c, Callee::Fn(7)) && j == 0
        }));
        assert_eq!(count.get(), 1);
        assert!(!param_nocapture(&f, 64, &|_, _| false));
        assert!(param_nocapture(&f, 64, &|c, j| matches!(c, Callee::Fn(8)) && j == 0));
        assert!(!param_nocapture(&f, 65, &|_, _| true));
    }

    #[test]
    fn extent_query_defers_calls_and_follows_returned_pointers() {
        let mut f = body1(2, &|f, p| {
            let x = f.vreg(Cls::I);
            let call = f.ops.call(Callee::Fn(7), [p[0]], []);
            (vec![
                f.ops.call(Callee::Fn(7), [p[0]], [x]),
                call,
                Inst::Store(Mem::Int(8, false), p[1], 0, p[0]),
            ], vec![])
        });
        assert_eq!(param_escape(&f, 0, &|_, _| panic!("local escape")), None);
        let Some(CallRef { rets, .. }) = f.ops.as_call(&f.blocks.insts(0)[0]) else { unreachable!() };
        let x = rets[0];
        f.blocks.at_mut(0).set(2, Inst::Store(Mem::Int(8, false), f.params[1].vreg, 0, x));
        let count = std::cell::Cell::new(0);
        assert_eq!(param_escape(&f, 0, &|_, _| {
            count.set(count.get() + 1);
            Some((true, None))
        }), None);
        assert_eq!(count.get(), 1);
        assert_eq!(param_escape(&f, 0, &|_, _| Some((false, None))), Some((false, None)));
    }

    #[test]
    fn nocapture_unions_origins_across_definitions() {
        let f = body1(3, &|f, p| {
            let x = f.vreg(Cls::I);
            let call = f.ops.call(Callee::Fn(7), [x], []);
            (vec![
                Inst::Mov(x, p[0]),
                f.ops.call(Callee::Fn(7), [x], []),
                Inst::Mov(x, p[1]),
                call,
            ], vec![])
        });
        let check = |f: &Func, mask| summarize_body(f,
            &|_| IpSummary { nocapture_mask: mask, ..IpSummary::UNKNOWN },
            &|_| IpSummary::UNKNOWN, &|_| true).nocapture_mask;
        assert_eq!(check(&f, 0), 0b100);
        assert_eq!(check(&f, 1), 0b111);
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
                let d = if matches!(x, Inst::VStoreX(..)) { f.vregs[d.0 as usize] = Cls::V128.into(); None } else { Some(d) };
                (vec![x], d.into_iter().collect())
            });
            let s = summary(&f);
            let tls = matches!(f.blocks.insts(0)[0], Inst::TlsAddr(..));
            assert_eq!(s.flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN | if tls { IP_READONLY } else { 0 }, "{:?}", f.blocks.insts(0)[0]);
        }
        let f = body1(0, &|f, _| (vec![Inst::Coverage(f.ops.new_coverage(0, 1, Sym::new(4)))], vec![]));
        assert_eq!(summary(&f).flags, IP_VALID | IP_NOUNWIND | IP_WILLRETURN, "a coverage probe is an effect");
        // a side-effect-free loop: it may never return
        let mut f = Func::new("spin".into(), 0);
        let (x, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([x]);
        f.set_rets([Cls::I]);
        let (b0, b1, b2) = (f.block(), f.block(), f.block());
        fill(&mut f, b0, vec![], Term::Jump(b1));
        fill(&mut f, b1, vec![Inst::ICmpI(Cond::Lt, false, c, x, 5)], Term::Branch(c, b1, b2));
        fill(&mut f, b2, vec![], Term::Ret1(x));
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
        let mut f = body1(2, &|f, p| (vec![Inst::Store(Mem::Int(8, false), p[0], 0, p[1]), f.ops.call(Callee::Fn(9), [], [])], vec![]));
        assert_eq!(summary(&f).flags, IP_VALID, "unhinted: a store and an unknown call");
        f.aux_mut().hints = relax_base::hints::RelaxHints::PURE;
        assert_eq!(summary(&f).flags, IP_VALID | IP_PURE | IP_READONLY | IP_WILLRETURN, "the hint gives pure, readonly and willreturn; the panic still unwinds, so nothing speculates it");
        // a result returned in memory is written to the caller's buffer, hint or not
        f.set_sret(Some(f.params[0].vreg));
        assert_eq!(summary(&f).flags, IP_VALID | IP_WILLRETURN, "an sret body is never pure or readonly");
        // calls: the callee's summary carries over
        let caller = |c: Callee| body1(1, &|f, p| {
            let r = f.vreg(Cls::F64);
            (vec![f.ops.call(c, [p[0]], [r])], vec![])
        });
        let sub = |id: u32| if id == 3 { IpSummary { flags: ALL, ..IpSummary::UNKNOWN } } else { IpSummary::UNKNOWN };
        let with = |f: &Func| summarize_body(f, &sub, &|_| IpSummary::UNKNOWN, &|id| id == 3).flags;
        assert_eq!(with(&caller(Callee::Fn(3))), ALL, "only a speculatable callee");
        assert_eq!(with(&caller(Callee::Fn(4))), IP_VALID, "an unknown callee that may unwind");
        let host = |math: bool, unwinds: bool| body1(1, &|f, p| {
            let r = f.vreg(Cls::F64);
            let sig = f.ops.new_csig(CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false))], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds, math });
            (vec![f.ops.call(Callee::CHost(Sym::new(5), sig), [p[0]], [r])], vec![])
        });
        assert_eq!(with(&host(true, false)), ALL, "a libm math function");
        assert_eq!(with(&host(false, false)), IP_VALID | IP_NOUNWIND, "any other C function");
        assert_eq!(with(&host(false, true)), IP_VALID, "a C-unwind function");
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
            trap.set_rets(rets);
            for hints in [RelaxHints::default(), RelaxHints::PURE] {
                trap.aux_mut().hints = hints;
                assert_eq!(summary(&trap).flags, TRAP, "no reachable return, even with a pure hint");
            }
        }
        let leaf = summary(&trap);
        let mut wrapper = Func::new("wrapper".into(), 8);
        wrapper.set_rets([Cls::I]);
        let entry = wrapper.block();
        let call = wrapper.ops.call(Callee::Fn(7), [], []);
        fill(&mut wrapper, entry, vec![call], Term::Unreachable);
        let wrapper_summary = |f: &Func| summarize_body(f, &|id| { assert_eq!(id, 7); leaf }, &|_| IpSummary::UNKNOWN, &|id| id == 7);
        let wrapped = wrapper_summary(&wrapper);
        assert_eq!(wrapped.flags, TRAP, "closure calling the trap");
        wrapper.set_rets([]);
        wrapper.blocks[entry as usize].term = Term::Ret0;
        assert_eq!(wrapper_summary(&wrapper).flags, TRAP, "the callee alone prevents speculation and deletion");

        let mut f = body1(1, &|_, p| (vec![], vec![p[0]]));
        let p = f.params[0];
        let (ret, cold) = (f.block(), f.block());
        fill(&mut f, cold, vec![], Term::Unreachable);
        fill(&mut f, ret, vec![], Term::Ret1(p.vreg));
        let dead = summary(&f);
        assert!(dead.is_willreturn() && dead.is_speculatable(), "dead trap after return: {dead:?}");
        f.blocks[0].term = Term::Branch(p.vreg, ret, cold);
        assert_eq!(summary(&f).flags, TRAP, "conditional trap");
        f.aux_mut().hints = RelaxHints::PURE;
        assert_eq!(summary(&f).flags, TRAP | IP_WILLRETURN, "the hint cannot make the trap speculatable");
        f.aux_mut().hints = RelaxHints::default();
        f.blocks[cold as usize].term = Term::Resume;
        assert_eq!(summary(&f).flags, TRAP & !IP_NOUNWIND, "the other path resumes unwinding");

        // An invariant call with an unused result, executed only on the loop's cold edge.
        let mut f = Func::new("loop".into(), 9);
        let (again, v) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(again.into());
        let (pre, header, cold, exit) = (f.block(), f.block(), f.block(), f.block());
        fill(&mut f, pre, vec![], Term::Jump(header));
        fill(&mut f, header, vec![], Term::Branch(again, cold, exit));
        let call = f.ops.call(Callee::Fn(8), [], [v]);
        fill(&mut f, cold, vec![call], Term::Jump(header));
        fill(&mut f, exit, vec![], Term::Ret0);
        f.aux_mut().call_summaries.push((8, wrapped));
        f.verify().unwrap();
        let has_call = |f: &Func, b: u32| f.blocks.insts(b as usize).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(8), .. })));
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
                    f.params.push(v.into());
                    Inst::VStore(addr, 0, v)
                } else {
                    Inst::VLoad(v, addr, 0)
                };
                fill(&mut f, entry, vec![Inst::SlotAddr(addr, slot), access], Term::Ret0);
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
            f.set_params([x]);
            f.set_rets([Cls::I]);
            let (b0, b1, b2) = (f.block(), f.block(), f.block());
            fill(&mut f, b0, vec![], Term::Branch(x, b1, b2));
            fill(&mut f, b1, vec![Inst::Iconst(ra, a)], Term::Ret1(ra));
            fill(&mut f, b2, vec![Inst::Iconst(rb, b)], Term::Ret1(rb));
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
                f.mark(d, NONNULL);
            }
            if let Some((lo, hi)) = ranged {
                f.add_range(d, bytes, lo, hi);
            }
            rr(&f)
        };
        assert_eq!(load(8, true, None), (None, true), "a load of a field that cannot be null");
        assert_eq!(load(8, false, None), (None, false), "any other pointer-sized load");
        assert_eq!(load(4, false, Some((0, 0x10FFFF))), (Some((4, 0, 0x10FFFF)), false), "a char");
        assert_eq!(load(1, false, None), (Some((1, 0, 255)), false), "a byte");
        // a callee's result carries its facts
        let sub = |id: u32| if id == 3 { IpSummary { flags: IP_VALID | IP_NONNULL_RET | IP_HAS_RANGE, ret_bytes: 1, ret_lo: 1, ret_hi: 9, ..IpSummary::UNKNOWN } } else { IpSummary::UNKNOWN };
        let f = body1(0, &|f, _| {
            let r = f.vreg(Cls::I);
            (vec![f.ops.call(Callee::Fn(3), [], [r])], vec![r])
        });
        let s = summarize_body(&f, &sub, &|_| IpSummary::UNKNOWN, &|_| true);
        assert_eq!((s.return_range(), s.is_nonnull_ret()), (Some((1, 1, 9)), true), "the callee's own result");
        // an sret body has no result to speak of
        let mut f = body1(1, &|f, p| {
            let c = f.vreg(Cls::I);
            (vec![Inst::ICmpI(Cond::Lt, false, c, p[0], 5)], vec![c])
        });
        f.set_sret(Some(f.params[0].vreg));
        assert_eq!(rr(&f), (None, false), "sret");
        // inlining a body merges its summaries into the host's, sorted, by `IpSummary::meet`
        let a = IpSummary { flags: IP_VALID | IP_PURE | IP_READONLY | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b11, ret_lo: 2, ret_hi: 5, ..IpSummary::UNKNOWN };
        let b = IpSummary { flags: IP_VALID | IP_READONLY | IP_NOUNWIND | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b10, ret_lo: 4, ret_hi: 9, ..IpSummary::UNKNOWN };
        assert_eq!(a.meet(b), IpSummary { flags: IP_VALID | IP_READONLY | IP_HAS_RANGE, ret_bytes: 1, nocapture_mask: 0b10, ret_lo: 2, ret_hi: 9, ..IpSummary::UNKNOWN });
        assert_eq!(a.meet(IpSummary { ret_bytes: 2, ..b }).return_range(), None, "ranges of two widths: none");
        let callee = {
            let mut c = body1(1, &|f, p| {
                let r = f.vreg(Cls::I);
                (vec![f.ops.call(Callee::Fn(2), [p[0]], [r])], vec![r])
            });
            c.aux_mut().call_summaries = vec![(2, b), (7, a)];
            c
        };
        let mut host = body1(1, &|f, p| {
            let r = f.vreg(Cls::I);
            (vec![f.ops.call(Callee::Fn(1), [p[0]], [r])], vec![r])
        });
        host.aux_mut().call_summaries = vec![(2, a), (9, a)];
        inline_site(&mut host, 0, 0, &callee, &[VReg(0)], &[VReg(1)], &|_| false);
        host.verify().unwrap();
        assert_eq!(host.aux().call_summaries, vec![(2, a.meet(b)), (7, a), (9, a)]);
    }

    fn slot_copy_fixture(ret: bool) -> (Func, [VReg; 5]) {
        let mut f = Func::new("slot_copy".into(), 0);
        let (sa, sb) = (f.slot(16, 8), f.slot(24, 8));
        f.slots[sa as usize].set_ret(ret);
        let regs = std::array::from_fn(|_| f.vreg(Cls::I));
        let [a, b, k, x, y] = regs;
        f.params.push(k.into());
        f.set_rets([Cls::I, Cls::I]);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb),
            if ret { f.ops.call(Callee::Fn(7), [a], []) } else { Inst::Store(Mem::Int(8, false), a, 0, k) },
            Inst::Copy(b, a, 16),
            Inst::Load(Mem::Int(8, false), x, b, 0), Inst::Load(Mem::Int(8, false), y, b, 8),
        ], 0);
        f.blocks[0].term = Term::Ret2([x, y]);
        (f, regs)
    }

    #[test]
    fn size_forwards_four_stores_only_for_a_single_read() {
        let (mut f, [a, b, k, x, _]) = slot_copy_fixture(false);
        f.blocks.at_mut(0).splice(2..3, (0..4).map(|i| Inst::Store(Mem::Int(4, false), a, i * 4, k)), 0);
        let mut shared = f.clone();
        shared.blocks.at_mut(0).push(Inst::Load(Mem::Int(4, false), x, a, 0), 0);
        assert!(!stores_for_copies_limited(&mut shared, 16, 4, true, None));
        assert!(!stores_for_copies_limited(&mut f, 16, 3, true, None));
        assert!(stores_for_copies_limited(&mut f, 16, 4, true, None));
        assert!(dead_slot_stores(&mut f));
        let insts = f.blocks.insts(0);
        assert_eq!(insts.len(), f.blocks.pos(0).len());
        assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Store(_, d, ..) if *d == b)).count(), 4);
        assert!(!insts.iter().any(|i| matches!(i, Inst::Store(_, d, ..) if *d == a)));
    }

    #[test]
    fn dead_slot_stores_refresh_backedges_and_keep_cross_word_reads() {
        let mut f = Func::new("loop_store".into(), 0);
        let s = f.slot(128, 8);
        let [base, cond, x] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(cond.into());
        f.push_ret(Cls::I);
        for _ in 0..5 { f.block(); }
        let m = Mem::Int(8, false);
        f.blocks.at_mut(0).replace(&vec![Inst::SlotAddr(base, s), Inst::Store(m, base, 60, cond)], &vec![1, 2]);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::Load(m, x, base, 60)], 3);
        f.blocks[1].term = Term::Branch(cond, 2, 3);
        f.blocks.at_mut(2).replace(&vec![
            Inst::Store(m, base, 60, cond), Inst::Store(m, base, 60, x),
            Inst::Store(m, base, 12, x), Inst::Store(m, base, 80, x),
        ], &vec![4, 5, 6, 7]);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret1(x);
        f.blocks.at_mut(4).set_insts(vec![Inst::Store(m, base, 60, cond)], 8);
        f.blocks[4].term = Term::Jump(4);
        assert!(dead_slot_stores(&mut f));
        assert_eq!(f.blocks.pos(0), [1, 2]);
        assert_eq!(f.blocks.pos(2), [5]);
        assert!(matches!(f.blocks.insts(2)[..], [Inst::Store(_, _, 60, v)] if v == x));
        assert_eq!(f.blocks.pos(4), [8]);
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
            f.blocks.at_mut(0).extend([
                Inst::Fconst(fp, 0, false), Inst::VSplat(vec, fp), Inst::Iconst(k, 2),
                Inst::Store(Mem::Int(4, false), a, 0, k),
            ], 0);
            f.blocks[0].term = Term::Jump(0);
            assert_eq!(Mask::scan(&f).0, expected | Mask::HAS_LOOP | Mask::HAS_FLOAT | Mask::HAS_VEC
                | Mask::HAS_BYTE_STORE | Mask::HAS_MULTI_DEF);
        }
    }

    /// The slot tests' bodies and the pass oracle's.
    fn slot_corpus() -> Vec<Func> {
        let mut all: Vec<Func> = [false, true].into_iter().map(|ret| slot_copy_fixture(ret).0).collect();
        // a value built field by field, moved twice, one copy of it partial
        let (mut f, [a, b, k, x, _]) = slot_copy_fixture(false);
        let c = f.slot(24, 8);
        let to = f.vreg(Cls::I);
        f.blocks.at_mut(0).splice(2..3, (0..4).map(|i| Inst::Store(Mem::Int(4, false), a, i * 4, k)), 0);
        f.blocks.at_mut(0).extend([Inst::SlotAddr(to, c), Inst::Copy(to, b, 8), Inst::Load(Mem::Int(8, false), x, to, 0)], 0);
        all.push(f);
        all.extend(crate::pass_oracle_tests::all_fixtures().into_iter().map(|x| x.func));
        all
    }

    /// Counts a thread's heap allocations while `counted` runs on it. The heap underneath is the
    /// loader's, routed by phase.
    struct Counting;

    thread_local! {
        static ALLOCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    // SAFETY: every call goes to the loader's heap unchanged; the counter is a plain cell that allocates nothing.
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            let _ = ALLOCS.try_with(|n| n.set(n.get().wrapping_add(1)));
            // SAFETY: the caller's contract.
            unsafe { relax_base::memstat::Counting.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            // SAFETY: the caller's contract.
            unsafe { relax_base::memstat::Counting.dealloc(p, l) }
        }
        /// (the loader's own: a kept block grown in the compiler phase stays on the kept heap)
        unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, size: usize) -> *mut u8 {
            let _ = ALLOCS.try_with(|n| n.set(n.get().wrapping_add(1)));
            // SAFETY: the caller's contract.
            unsafe { relax_base::memstat::Counting.realloc(p, l, size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    fn counted<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = ALLOCS.with(|n| n.get());
        let r = f();
        (r, ALLOCS.with(|n| n.get()).wrapping_sub(before))
    }

    /// A random body over slots: values built and moved on, partial and indexed accesses, result
    /// buffers, calls that keep or only borrow an address, drop flags, tags, with or without loops.
    fn random_slot_body(seed: u64) -> Func {
        let mut rng = (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = |n: usize| { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; (rng >> 20) as usize % n };
        let mut f = Func::new(format!("slots{seed}"), 0);
        let [p, x, flag] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, x]);
        f.mark(p, NOALIAS);
        f.push_ret(Cls::I);
        if next(3) == 0 { f.set_sret(Some(p)); }
        let scale = if seed % 11 == 10 { 12 } else { 1 };
        let nb = 1 + next(6 * scale);
        let forward = next(3) != 0;
        let word = Mem::Int(8, false);
        let mut entry = vec![Inst::Iconst(flag, 0)];
        // an address and its offset per slot, twice
        let mut slots: Vec<(u32, [(VReg, i64); 2])> = Vec::new();
        for k in 0..2 + next(5 * scale) {
            let size = [8, 16, 16, 24, 24, 32, 40, 320][next(8)];
            let s = f.slot(size, 8);
            f.slots[s as usize].set_ret(next(4) == 0);
            f.slots[s as usize].set_arg(next(6) == 0);
            let (a, b, off) = (f.vreg(Cls::I), f.vreg(Cls::I), 8 * next(size as usize / 8) as i64);
            entry.extend([Inst::SlotAddr(a, s), Inst::IBinI(IOp::Add, T64, b, a, off)]);
            slots.push((size, [(a, 0), (b, off)]));
            if next(2) == 0 { f.aux_mut().dbg.push(DbgVar { ctx: 0, local: k as u32, loc: DbgLoc::Slot(s, 0), k: Vec::new() }); }
        }
        let extent = Some(Access { read: (0, 8), write: (8, 16) });
        f.aux_mut().nocapture.extend([(Callee::Fn(8), 0, false, None), (Callee::Fn(9), 0, false, extent)]);
        for _ in 0..nb { f.block(); }
        for b in 0..nb {
            let mut code = std::mem::take(&mut entry);
            for _ in 0..1 + next(6) {
                let (size, at) = slots[next(slots.len())];
                let (base, off) = at[next(2)];
                let left = i64::from(size) - off;
                match next(20) {
                    0..=2 => {
                        let n = [1, 2, 4, 8][next(4)];
                        code.push(Inst::Store(Mem::Int(n, false), base, n as i32 * next(left as usize / n as usize) as i32, x));
                    }
                    3 | 4 => {
                        let n = [4, 8][next(2)];
                        code.push(Inst::Load(Mem::Int(n, false), f.vreg(Cls::I), base, n as i32 * next(left as usize / n as usize) as i32));
                    }
                    5..=9 => {
                        // built, then moved on
                        if next(3) != 0 { code.extend((0..size as i32 / 8).map(|k| Inst::Store(word, at[0].0, 8 * k, x))); }
                        let (to_size, to) = slots[next(slots.len())];
                        let (to, to_off) = to[next(2)];
                        let mut n = i64::from(size).min(i64::from(to_size) - to_off);
                        // (within one slot: onto itself, or apart)
                        if at.iter().any(|a| a.0 == to) && to_off != 0 { n = n.min(to_off); }
                        code.push(Inst::Copy(to, at[0].0, if next(4) == 0 { 8 } else { n as u32 }));
                    }
                    10 if left >= 16 => {
                        let v = f.vreg(Cls::V128);
                        code.extend([Inst::VLoad(v, base, 0), Inst::VStore(at[0].0, 0, v)]);
                    }
                    11 => code.push(f.ops.call_with(Callee::Fn(7), CALL_SRET, &[at[0].0], &[])),
                    12 => code.push(f.ops.call(Callee::Fn([5, 8, 9, 9][next(4)]), [base], [])),
                    13 => code.push(if next(2) == 0 { Inst::StoreX(word, base, x, 3, 0, x) } else { Inst::LoadX(word, f.vreg(Cls::I), base, x, 3, 0) }),
                    14 => {
                        let d = f.vreg(Cls::I);
                        code.extend([Inst::IBin(IOp::Add, T64, d, at[0].0, x), Inst::Load(word, f.vreg(Cls::I), d, 0)]);
                    }
                    15 | 16 => {
                        let q = f.vreg(Cls::I);
                        code.push(Inst::IBinI(IOp::Add, T64, q, p, 8 * next(3) as i64));
                        code.push(if next(3) == 0 { Inst::Copy(at[0].0, q, size) } else { Inst::Copy(q, at[0].0, size) });
                    }
                    17 => {
                        let k = f.vreg(Cls::I);
                        code.extend([Inst::Iconst(k, next(2) as i64), Inst::Store(word, at[0].0, 0, k)]);
                    }
                    18 => code.push(Inst::Iconst(flag, next(2) as i64)),
                    19 if next(4) == 0 => code.push(Inst::Store(word, p, 0, base)),
                    _ => {}
                }
            }
            let mut to = || if forward { b + 1 + next(nb - b - 1) } else { 1 + next(nb - 1) } as u32;
            let term = if b + 1 == nb { Term::Ret1(x) } else {
                let (t, e) = (to(), to());
                match next(6) {
                    0 | 1 => Term::Jump(t),
                    2 | 3 => Term::Branch(flag, t, e),
                    4 => {
                        let (l, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
                        let tag = slots[next(slots.len())].1[0].0;
                        code.extend([Inst::Load(word, l, tag, 0), Inst::ICmpI(if next(2) == 0 { Cond::Eq } else { Cond::Ne }, true, c, l, 1)]);
                        Term::Branch(c, t, e)
                    }
                    _ => Term::Branch(x, t, e),
                }
            };
            let pos = (0..code.len() as u64).map(|k| (b as u64) << 8 | k).collect::<Vec<_>>();
            f.blocks.at_mut(b).replace(&code, &pos);
            f.blocks[b].term = term;
        }
        f.verify().unwrap();
        f
    }

    type SlotPass = fn(&relax_session::Options, &mut Func, Option<&SlotScan>) -> bool;
    const SLOT_PASSES: [SlotPass; 6] = [
        |_, f, sc| dead_slot_stores_with_scan(f, sc),
        |_, f, sc| forward_slot_dests_with_scan(f, sc),
        |o, f, sc| forward_slot_dests_x_with_scan(o, f, 16, sc),
        |_, f, sc| coalesce_slot_copies_with_scan(f, true, sc),
        |_, f, sc| split_wide_slot_accesses_with_scan(f, sc),
        |_, f, sc| forward_slot_copies_with_scan(f, sc),
    ];

    fn same_slot_body(a: &Func, b: &Func) -> bool {
        a.same_body_mapped(&mut |x| x, b, &mut |x| x) && a.dump() == b.dump() && (0..a.blocks.len()).all(|k| a.blocks.pos(k) == b.blocks.pos(k))
    }

    #[test]
    fn slot_cleanup_scratch_reuse_bit_identical_and_zero_churn() {
        let mut bodies = slot_corpus();
        bodies.extend((0..120).map(random_slot_body));
        let o = relax_session::Options::default();
        let mut edits = [0; 6];
        // each pass from every stage of the body, on the thread's scratch or a fresh one
        let mut run = |f: &Func, fresh: bool| {
            let mut f = f.clone();
            for _ in 0..2 {
                for (pass, n) in SLOT_PASSES.iter().zip(&mut edits) {
                    if fresh { SLOT_OPT_SCRATCH.with(|s| s.set(None)); }
                    let scan = slot_scan(&f);
                    *n += usize::from(pass(&o, &mut f, Some(&scan)));
                }
            }
            f.verify().unwrap();
            f
        };
        let want: Vec<Func> = bodies.iter().map(|f| run(f, true)).collect();
        let mut order: Vec<usize> = (0..bodies.len()).collect();
        let size = |&k: &usize| bodies[k].vregs.len() * bodies[k].blocks.len();
        let mut check = |order: &[usize]| for &k in order {
            let got = run(&bodies[k], false);
            assert!(same_slot_body(&got, &want[k]), "{}\n{}\n{}", bodies[k].dump(), got.dump(), want[k].dump());
        };
        check(&order);
        order.reverse();
        check(&order);
        order.sort_by_key(size);
        check(&order);
        order.reverse();
        check(&order);
        // stamps at their last value start over
        let stale = |s: &mut SlotOptScratch| for set in [&mut s.from_b, &mut s.to_cb, &mut s.after_sret, &mut s.seen, &mut s.reads_entry] {
            set.now = u32::MAX;
            set.stamp.fill(1);
        };
        for k in 0..bodies.len() {
            SLOT_OPT_SCRATCH.with(|s| {
                let mut v = s.take().unwrap();
                stale(&mut v);
                s.set(Some(v));
            });
            check(&[k]);
        }
        assert!(edits.iter().all(|&n| n > 10), "{edits:?}");
    }

    /// A value built in one slot and moved over another whose old bytes are read meanwhile: every
    /// pass looks at the copy and leaves it.
    #[test]
    fn slot_passes_allocate_nothing_on_a_warm_scratch() {
        let mut f = Func::new("kept_apart".into(), 0);
        let (sc, sd) = (f.slot(16, 8), f.slot(16, 8));
        let [x, c, d, old, lo, hi, dead] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x]);
        f.push_ret(Cls::I);
        f.block();
        f.block();
        let m = Mem::Int(8, false);
        fill(&mut f, 0, vec![
            Inst::SlotAddr(c, sc), Inst::SlotAddr(d, sd), Inst::Store(m, d, 0, x), Inst::Store(m, c, 0, x),
            Inst::Load(m, old, d, 0), Inst::Store(m, c, 8, x), Inst::Copy(d, c, 16),
        ], Term::Jump(1));
        fill(&mut f, 1, vec![Inst::Load(m, lo, d, 0), Inst::Load(m, hi, d, 8)], Term::Ret1(lo));
        f.verify().unwrap();
        let scan = slot_scan(&f);
        let o = relax_session::Options::default();
        let run = |f: &mut Func| SLOT_PASSES.map(|pass| counted(|| pass(&o, f, Some(&scan))));
        run(&mut f);
        for _ in 0..3 { assert_eq!(run(&mut f), [(false, 0); 6]); }
        // a store that goes takes no allocation either
        f.blocks.at_mut(1).extend([Inst::SlotAddr(dead, sc), Inst::Store(m, dead, 0, x)], 0);
        let scan = slot_scan(&f);
        assert_eq!(counted(|| dead_slot_stores_with_scan(&mut f, Some(&scan))), (true, 0));
    }

    #[test]
    fn slot_scratch_keeps_little_and_nests() {
        let mut set = StampSet::default();
        set.reset(3);
        assert!(!set.has(1) && set.insert(1) && !set.insert(1) && set.has(1));
        set.now = u32::MAX - 1;
        set.reset(3);
        assert!(set.now == u32::MAX && set.insert(2));
        set.reset(4);
        assert!(set.now == 1 && (0..4).all(|k| !set.has(k)));
        let mut sites = SiteLists::default();
        sites.reset(3);
        for (k, v) in [(0, 5u32), (2, 6), (0, 7)] { sites.push(k, v); }
        assert_eq!((sites.first(0), sites.first(1), sites.first(2)), (Some(7), None, Some(6)));
        assert_eq!([0, 1, 2].map(|k| (sites.is_empty(k), sites.is_singleton(k))), [(false, false), (true, false), (false, true)]);
        assert!(sites.iter(0).eq([7, 5]));
        let f = slot_copy_fixture(false).0;
        SLOT_OPT_SCRATCH.with(|s| s.set(None));
        {
            let mut outer = SlotOpt::take(&f);
            reset_kept(&mut outer.get().live_in, 1 << 20, 0);
            reset_kept(&mut outer.get().base, 100, 0);
            assert!(SlotOpt::take(&f).get().bytes() == 0, "a nested pass has a scratch of its own");
        }
        let kept = SLOT_OPT_SCRATCH.with(|s| s.take()).unwrap();
        assert!(kept.live_in.capacity() == 0 && kept.base.capacity() >= 100 && kept.bytes() <= SCRATCH_KEEP_BYTES);
        // many buffers, none of them large
        {
            let mut many = SlotOpt::take(&f);
            many.get().hold_each(SCRATCH_KEEP_LARGE);
            assert!(many.get().bytes() > SCRATCH_KEEP_BYTES);
        }
        assert_eq!(SLOT_OPT_SCRATCH.with(|s| s.take()).unwrap().bytes(), 0);
    }

    /// A pass in a program domain's run phase leaves none of that heap's buffers with the thread,
    /// and keeps the ones of the kept heap; also when the phase ends before the pass does.
    #[test]
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    fn slot_scratch_keeps_no_domain_buffer() {
        if !relax_base::zone_alloc::compiler_arena_enabled() { return; }
        for run_ends_first in [false, true] { no_domain_buffer_kept(run_ends_first); }
    }

    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android", windows))]
    fn no_domain_buffer_kept(run_ends_first: bool) {
        use relax_base::zone_alloc::{domain, domain_owns};
        let f = slot_copy_fixture(false).0;
        SLOT_OPT_SCRATCH.with(|s| s.set(None));
        reset_kept(&mut SlotOpt::take(&f).get().base, 100, 0);
        // SAFETY: no program allocator and no statics, so nothing is required of them.
        let heap = unsafe { domain::DomainHeap::new(None, (0, 0)) }.unwrap();
        let outer = domain::current();
        // SAFETY: `heap` outlives the scope, and this thread leaves it below.
        unsafe { domain::enter(&*heap) };
        let (kept, owned) = {
            let run = relax_session::phase::run();
            let mut pass = SlotOpt::take(&f);
            let s = pass.get();
            let kept = s.base.as_ptr() as usize;
            s.cur.hold(128);
            s.acc.hold(128);
            s.seen.hold(128);
            let at: [*const u8; 4] = [s.cur.as_ptr().cast(), s.acc.head.as_ptr().cast(), s.acc.sites.as_ptr().cast(), s.seen.stamp.as_ptr().cast()];
            let owned = at.map(domain_owns);
            if run_ends_first {
                drop(run);
                assert!(!relax_session::phase::in_run());
                drop(pass);
            }
            (kept, owned)
        };
        // SAFETY: the heap `current` named, still alive.
        unsafe { domain::restore(outer) };
        assert_eq!(owned, [true; 4], "the run phase allocates in the domain");
        let s = SLOT_OPT_SCRATCH.with(|s| s.take()).unwrap();
        assert_eq!((s.cur.bytes(), s.acc.bytes(), s.seen.bytes()), (0, 0, 0));
        assert!(s.base.as_ptr() as usize == kept && s.base.capacity() >= 100);
    }

    #[test]
    fn slot_span_takes_every_block_number() {
        for block in [0, 7, u32::MAX - 1, u32::MAX] {
            let mut s = SlotSpan::NONE;
            assert_eq!(s.state, SlotSpan::EMPTY);
            s.touch(block, 3);
            s.touch(block, 9);
            assert_eq!((s.block, s.first, s.last, s.state), (block, 3, 9, SlotSpan::ONE));
            s.touch(block ^ 1, 4);
            s.touch(block, 5);
            assert_eq!(s.state, SlotSpan::MANY);
        }
    }

    #[test]
    fn forward_slot_dests_sees_every_vector_access() {
        use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
        struct Regs { p: VReg, i: VReg, x: VReg, b: VReg, c: VReg, other: VReg, q: VReg, v: VReg, w: VReg, zero: VReg }
        let word = Mem::Int(8, false);
        // C holds `x`, B is filled with `y` and copied over C: (what comes before B's stores, what
        // comes between them and the copy, whether B can be built in C)
        let run = |name: &str, before: fn(&Regs) -> Vec<Inst>, between: fn(&Regs) -> Vec<Inst>, moves: bool| {
            let mut f = Func::new(name.into(), 0);
            let [p, i, x, y, b, c, other, q] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [v, w, zero, last] = std::array::from_fn(|_| f.vreg(Cls::V128));
            f.set_params([p, i, x, y]);
            let [sb, sc, so] = std::array::from_fn(|_| f.slot(16, 8));
            f.block();
            let r = Regs { p, i, x, b, c, other, q, v, w, zero };
            let mut code = vec![Inst::SlotAddr(b, sb), Inst::SlotAddr(c, sc), Inst::SlotAddr(other, so), Inst::VLoad(w, p, 0), Inst::VLoad(zero, p, 48)];
            code.extend([c, other].into_iter().flat_map(|s| [Inst::Store(word, s, 0, x), Inst::Store(word, s, 8, x)]));
            code.extend(before(&r));
            code.extend([Inst::Store(word, b, 0, y), Inst::Store(word, b, 8, y)]);
            code.extend(between(&r));
            code.extend([Inst::Copy(c, b, 16), Inst::VLoad(last, c, 0), Inst::VStore(p, 16, last), Inst::VStore(p, 32, v)]);
            fill(&mut f, 0, code, Term::Ret0);
            f.verify().unwrap();
            let mut buf: Vec<u8> = (1..=64).collect();
            buf[48..].fill(0);
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(0), Arg::I(0x1111), Arg::I(0x2222)], bufs: vec![buf], ro: Vec::new() };
            let want = eval(&f, &input);
            assert!(matches!(want, EvalOutcome::Return(..)), "{name}: {want:?}");
            f.slots[sc as usize].set_born(true);
            assert_eq!(forward_slot_dests(&mut f), moves, "{name}\n{}", f.dump());
            assert_eq!(f.slots[sc as usize].born(), !moves);
            f.verify().unwrap();
            assert_eq!(eval(&f, &input), want, "{name}\n{}", f.dump());
        };
        let none: fn(&Regs) -> Vec<Inst> = |_| Vec::new();
        run("another slot read", none, |r| vec![Inst::VLoadX(r.v, r.other, r.i, 3, 0)], true);
        run("another slot written", none, |r| vec![Inst::VStoreX(r.other, r.i, 3, 0, r.w), Inst::VLoad(r.v, r.other, 0)], true);
        run("VLoad", none, |r| vec![Inst::VLoad(r.v, r.c, 0)], false);
        run("VStore", none, |r| vec![Inst::VStore(r.c, 0, r.w), Inst::VLoad(r.v, r.other, 0)], false);
        run("VLoadX", none, |r| vec![Inst::VLoadX(r.v, r.c, r.i, 3, 0)], false);
        run("VStoreX", none, |r| vec![Inst::VStoreX(r.c, r.i, 3, 0, r.w), Inst::VLoad(r.v, r.other, 0)], false);
        run("VMaskLoad", none, |r| vec![Inst::VMaskLoad(r.v, r.c, 0, VW::S, r.x)], false);
        run("VMaskStore", none, |r| vec![Inst::VMaskStore(r.c, 0, r.w, VW::S, r.x), Inst::VLoad(r.v, r.other, 0)], false);
        run("VGather", none, |r| vec![Inst::VGather(r.v, r.c, r.zero)], false);
        run("VTbl", none, |r| vec![Inst::VTbl(r.v, r.c, r.zero, 4)], false);
        // B's first write is the indexed one: C is read after it
        run("VStoreX of the source", |r| vec![Inst::VStoreX(r.b, r.i, 3, 0, r.w), Inst::VLoad(r.v, r.c, 0)], none, false);
        // C's address went to memory and comes back as a pointer nothing is known of
        let kept: fn(&Regs) -> Vec<Inst> = |r| vec![Inst::Store(Mem::Int(8, false), r.p, 56, r.c), Inst::Load(Mem::Int(8, false), r.q, r.p, 56), Inst::Store(Mem::Int(8, false), r.p, 56, r.x)];
        run("VLoadX of an alias", kept, |r| vec![Inst::VLoadX(r.v, r.q, r.i, 3, 0)], false);
        run("VGather of an alias", kept, |r| vec![Inst::VGather(r.v, r.q, r.zero)], false);
        run("VTbl of an alias", kept, |r| vec![Inst::VTbl(r.v, r.q, r.zero, 4)], false);
    }

    #[test]
    fn promoted_cells_see_every_write_of_a_copied_slot() {
        use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
        const WORD: Mem = Mem::Int(8, false);
        // S holds `old` and is copied into D, which is also read at a runtime offset: (what comes
        // between the store and the copy, whether D's cell still takes `old` itself)
        let run = |name: &str, between: fn([VReg; 5], VReg) -> Inst, forwards: bool| {
            let mut f = Func::new(name.into(), 0);
            let [p, i, old, new, s, d, at, cell, dynamic] = std::array::from_fn(|_| f.vreg(Cls::I));
            let w = f.vreg(Cls::V128);
            f.set_params([p, i, old, new]);
            let (ss, sd) = (f.slot(16, 8), f.slot(16, 8));
            f.block();
            fill(&mut f, 0, vec![
                Inst::SlotAddr(s, ss), Inst::SlotAddr(d, sd), Inst::IBin(IOp::Add, U64, at, d, i), Inst::VLoad(w, p, 0),
                Inst::Store(WORD, s, 8, old), Inst::Store(WORD, s, 0, old), between([p, i, old, new, s], w), Inst::Copy(d, s, 16),
                Inst::Load(WORD, cell, d, 0), Inst::Load(WORD, dynamic, at, 0), Inst::Store(WORD, p, 16, cell), Inst::Store(WORD, p, 24, dynamic),
            ], Term::Ret0);
            f.verify().unwrap();
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(0), Arg::I(0x1111), Arg::I(0x2222)], bufs: vec![(1..=32).collect()], ro: Vec::new() };
            let want = eval(&f, &input);
            assert!(matches!(want, EvalOutcome::Return(..)), "{name}: {want:?}");
            assert!(promote_dyn_read_slots(&mut f), "{name}");
            f.verify().unwrap();
            assert_eq!(eval(&f, &input), want, "{name}\n{}", f.dump());
            let reloads = f.blocks.insts(0).iter().any(|i| matches!(*i, Inst::Load(_, _, b, 0) if b == d));
            assert_eq!(!reloads, forwards, "{name}\n{}", f.dump());
        };
        run("another field", |[_, _, _, new, s], _| Inst::Store(WORD, s, 8, new), true);
        run("VStoreX", |[_, i, _, _, s], w| Inst::VStoreX(s, i, 3, 0, w), false);
        run("AtomicStore", |[_, _, _, new, s], _| Inst::AtomicStore(WORD, AtomOrd::Relaxed, s, new), false);
        run("the stored register set again", |[_, _, old, new, _], _| Inst::Mov(old, new), false);
    }

    #[test]
    fn condition_fact_rules_are_monotone() {
        use cond_fact::*;
        let all = [UNREACHED, FALSE, TRUE, UNKNOWN];
        let le = |a: u8, b: u8| a == b || a == UNREACHED || b == UNKNOWN;
        for a in all {
            for b in all.into_iter().filter(|&b| le(a, b)) {
                for v in [FALSE, TRUE] { assert!(le(on_edge(a, v), on_edge(b, v)), "edge {v}: {a} {b}"); }
                for c in all {
                    assert!(le(join(a, c), join(b, c)) && le(join(c, a), join(c, b)), "join {c}: {a} {b}");
                    for e in [CondEff::Same, CondEff::Kill, CondEff::Set(false), CondEff::Set(true), CondEff::From(0), CondEff::From(1)] {
                        for j in 0..2 { assert!(le(after(&[a, c], j, e), after(&[b, c], j, e)), "{a} {b} {c}"); }
                    }
                }
            }
        }
    }

    /// Branches on one drop flag around two loops, some of them never taken: facts that fall back
    /// when a block becomes reachable would go round these loops for ever.
    #[test]
    fn contradicting_conditions_around_loops_settle() {
        use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};
        let word = Mem::Int(8, false);
        let mut f = Func::new("flag_loops".into(), 0);
        let [n, flag, sum, a, b, x] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([n]);
        f.push_ret(Cls::I);
        let (sa, sb) = (f.slot(16, 8), f.slot(16, 8));
        for _ in 0..7 { f.block(); }
        fill(&mut f, 0, vec![Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb), Inst::Iconst(flag, 1), Inst::Iconst(sum, 0)], Term::Jump(1));
        fill(&mut f, 1, vec![], Term::Branch(flag, 5, 4));
        fill(&mut f, 2, vec![], Term::Branch(flag, 4, 1));
        fill(&mut f, 3, vec![], Term::Branch(flag, 3, 2));
        fill(&mut f, 4, vec![], Term::Branch(flag, 1, 3));
        fill(&mut f, 5, vec![
            Inst::Store(word, a, 0, n), Inst::Store(word, a, 8, n), Inst::Copy(b, a, 16), Inst::Load(word, x, b, 8),
            Inst::IBin(IOp::Add, U64, sum, sum, x), Inst::IBinI(IOp::Add, U64, n, n, -1),
        ], Term::Branch(n, 2, 6));
        fill(&mut f, 6, vec![], Term::Ret1(sum));
        f.verify().unwrap();
        let input = EvalInput { args: vec![Arg::I(3)], bufs: Vec::new(), ro: Vec::new() };
        let want = eval(&f, &input);
        assert!(matches!(&want, EvalOutcome::Return(v, _) if matches!(v[..], [Val::I(6)])), "{want:?}");
        assert!(coalesce_slot_copies(&mut f, true));
        assert!(!has_copy(&f));
        f.verify().unwrap();
        assert_eq!(eval(&f, &input), want, "{}", f.dump());

        // random bodies with such loops
        let o = relax_session::Options::default();
        for seed in [20010891, 20021847] {
            let mut f = random_slot_body(seed);
            for _ in 0..3 {
                for pass in SLOT_PASSES { pass(&o, &mut f, None); }
                f.verify().unwrap();
            }
        }
    }

    #[test]
    fn a_join_leaves_no_overlapping_copy_in_an_unreachable_block() {
        for off in [0, 8] {
            let mut f = Func::new("dead_copy".into(), 0);
            let [x, a, b, to] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([x]);
            let (sa, sb) = (f.slot(24, 8), f.slot(24, 8));
            for _ in 0..2 { f.block(); }
            fill(&mut f, 0, vec![
                Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb), Inst::IBinI(IOp::Add, U64, to, b, off),
                Inst::Store(Mem::Int(8, false), a, 0, x), Inst::Copy(b, a, 24),
            ], Term::Ret0);
            fill(&mut f, 1, vec![Inst::Copy(to, a, 16)], Term::Ret0);
            f.verify().unwrap();
            assert_eq!(coalesce_slot_copies(&mut f, true), off == 0, "{}", f.dump());
            f.verify().unwrap();
        }
    }

    #[test]
    fn a_call_owning_a_slot_over_2_gib_still_meets_its_result() {
        for size in [16, 0x7fff_fff8, 0x8000_0000, 0xffff_fff0] {
            for ret in [false, true] {
                // the copy of A is the call's own argument, and A may be its result buffer
                let build = |result: bool| {
                    let mut f = Func::new("owned".into(), 0);
                    let [x, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
                    f.set_params([x]);
                    let (sa, sb) = (f.slot(size, 8), f.slot(size, 8));
                    f.slots[sa as usize].set_ret(ret && result);
                    f.slots[sb as usize].set_arg(true);
                    f.block();
                    let call = if result { f.ops.call_with(Callee::Fn(7), CALL_SRET, &[a, b], &[]) } else { f.ops.call(Callee::Fn(7), [b], []) };
                    fill(&mut f, 0, vec![Inst::SlotAddr(a, sa), Inst::SlotAddr(b, sb), Inst::Store(Mem::Int(8, false), a, 0, x), Inst::Copy(b, a, size), call], Term::Ret0);
                    f.verify().unwrap();
                    f
                };
                for result in [false, true] {
                    let mut f = build(result);
                    assert_eq!(coalesce_slot_copies(&mut f, true), !result, "{size:#x} {ret}\n{}", f.dump());
                    f.verify().unwrap();
                }
            }
        }
    }

    /// A liveness matrix too big to keep gives the same answers from memory of its own.
    #[test]
    fn oversized_slot_liveness_stays_out_of_the_scratch() {
        // five values built in the entry and copied in the last block, one word of each dead
        let build = |nb: u32| {
            let mut f = Func::new("long".into(), 0);
            let x = f.vreg(Cls::I);
            f.set_params([x]);
            f.push_ret(Cls::I);
            let m = Mem::Int(8, false);
            let (mut entry, mut last) = (Vec::new(), Vec::new());
            for _ in 0..5 {
                let (from, to) = (f.slot(256, 8), f.slot(256, 8));
                let [a, b, d] = std::array::from_fn(|_| f.vreg(Cls::I));
                entry.extend([Inst::SlotAddr(a, from), Inst::SlotAddr(b, to), Inst::Store(m, b, 8, x)]);
                entry.extend((0..32).map(|k| Inst::Store(m, a, k * 8, x)));
                last.extend([Inst::Copy(b, a, 256), Inst::Load(m, d, b, 0)]);
            }
            for b in 0..nb {
                f.block();
                f.blocks[b as usize].term = if b + 1 == nb { Term::Ret1(x) } else { Term::Jump(b + 1) };
            }
            fill(&mut f, 0, entry, Term::Jump(1));
            fill(&mut f, nb - 1, last, Term::Ret1(x));
            f.verify().unwrap();
            f
        };
        let count = |f: &Func| {
            let all = || f.blocks.iter().flat_map(|b| b.insts.iter());
            (all().filter(|i| matches!(i, Inst::Store(..))).count(), all().filter(|i| matches!(i, Inst::Copy(..))).count())
        };
        let run = |nb: u32| {
            SLOT_OPT_SCRATCH.with(|s| s.set(None));
            let mut f = build(nb);
            let dead = dead_slot_stores(&mut f);
            let after_dead = count(&f);
            let kept = SLOT_OPT_SCRATCH.with(|s| s.take()).unwrap().live_in.capacity();
            let joined = coalesce_slot_copies(&mut f, true);
            f.verify().unwrap();
            let kept = kept.max(SLOT_OPT_SCRATCH.with(|s| s.take()).unwrap().live_in.capacity());
            (kept, (dead, after_dead, joined, count(&f)))
        };
        let (small, large) = (run(8), run(4096));
        assert!(small.0 != 0 && large.0 == 0, "{} {}", small.0, large.0);
        assert_eq!(small.1, (true, (160, 5), true, (160, 0)));
        assert_eq!(large.1, small.1);
    }

    #[test]
    fn no_edge_lowers_a_flow_label() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; (rng >> 20) % n };
        let mut parted = 0;
        for _ in 0..500 {
            let nb = 1 + next(12) as u32;
            let mut f = Func::new("flow".into(), 0);
            let c = f.vreg(Cls::I);
            f.set_params([c]);
            for _ in 0..nb { f.block(); }
            for b in 0..nb {
                let mut to = || next(u64::from(nb)) as u32;
                f.blocks[b as usize].term = match to() % 3 { 0 => Term::Ret0, 1 => Term::Jump(to()), _ => Term::Branch(c, to(), to()) };
            }
            let labels = flow_labels(&f);
            for b in 0..nb as usize {
                for s in f.blocks[b].term.succs(&f.ops) { assert!(labels[b] <= labels[s as usize], "{labels:?}\n{}", f.dump()); }
            }
            parted += usize::from(labels.iter().any(|&l| l > 1));
        }
        assert!(parted > 100);
        let mut f = Func::new("line".into(), 0);
        for b in 0..4 { f.block(); f.blocks[b].term = if b < 3 { Term::Jump(b as u32 + 1) } else { Term::Ret0 }; }
        assert_eq!(flow_labels(&f), [1, 2, 3, 4]);
        f.blocks[2].term = Term::Jump(1);
        assert_eq!(flow_labels(&f), [2, 3, 3, 0]);
    }

    #[test]
    fn slot_addresses_leak_or_stay_known() {
        // (what uses the address `p` of slot 0 and the sum `q = p + x`, whether it leaks)
        let run = |last: fn([VReg; 4]) -> Vec<Inst>, leaks: bool| {
            let mut f = Func::new("addrs".into(), 0);
            let (s, t) = (f.slot(16, 8), f.slot(16, 8));
            let [x, p, q, r] = [(); 4].map(|_| f.vreg(Cls::I));
            f.set_params([x]);
            f.block();
            // the uses come before the definitions in block order
            f.block();
            f.block();
            f.blocks[0].term = Term::Jump(2);
            f.blocks.at_mut(1).set_insts(last([x, p, q, r]), 0);
            f.blocks[1].term = Term::Ret0;
            f.blocks.at_mut(2).set_insts(vec![Inst::SlotAddr(p, s), Inst::IBin(IOp::Add, U64, q, x, p)], 0);
            f.blocks[2].term = Term::Jump(1);
            let mut addrs = SlotAddrs::new(&f);
            assert!(!addrs.of(t).unwrap()(p));
            for _ in 0..2 {
                let held = addrs.of(s).map(|a| [a(x), a(p), a(q), a(r)]);
                assert_eq!(held.is_none(), leaks, "{}", f.dump());
                if let Some(h) = held { assert_eq!(h, [false, true, true, true]); }
            }
        };
        run(|[x, p, q, r]| vec![Inst::Mov(r, q), Inst::Load(Mem::Int(8, false), x, r, 0), Inst::Copy(q, p, 8)], false);
        run(|[x, _, q, r]| vec![Inst::IBinI(IOp::Sub, U64, r, q, 8), Inst::Store(Mem::Int(8, false), r, 0, x)], false);
        run(|[x, _, q, r]| vec![Inst::Mov(r, q), Inst::Store(Mem::Int(8, false), x, 0, r)], true);
        run(|[_, p, q, r]| vec![Inst::IBin(IOp::Add, U64, r, p, q)], true);
        run(|[_, p, _, r]| vec![Inst::IBin(IOp::Add, U64, r, p, p)], true);
        run(|[_, _, q, r]| vec![Inst::IBinI(IOp::Mul, U64, r, q, 2)], true);
    }

    #[test]
    fn size_slot_rounds_share_scans_without_changing_a_body() {
        let o = relax_session::Options::default();
        // every pass on its own, with a scan of its own
        let separate = |f: &mut Func| {
            let mut changed = forward_const_slots(f, None);
            changed |= merge_copy_runs(f);
            changed |= dead_slot_stores(f);
            changed |= forward_slot_dests(f);
            changed |= forward_slot_dests_x(&o, f, 16);
            changed |= coalesce_slot_copies(f, true);
            changed |= split_wide_slot_accesses(f);
            changed |= stores_for_copies_limited(f, 16, 4, true, None);
            changed |= forward_diamond_slots(f);
            changed |= forward_narrow_stores(f);
            changed |= sroa(f);
            changed |= sroa_post_inline(f);
            compact_slots(f);
            changed |= forward_slot_copies(f);
            changed | forward_slot_loads(f)
        };
        let mut edited = 0;
        for f in slot_corpus() {
            let (mut shared, mut plain) = (f.clone(), f);
            for _ in 0..3 {
                let changed = size_slot_round(&o, &mut shared, None);
                assert_eq!(changed, separate(&mut plain), "{}", plain.name());
                assert!(shared.same_body_mapped(&mut |x| x, &plain, &mut |x| x), "{}\n{}", shared.dump(), plain.dump());
                if !changed { break; }
                edited += 1;
            }
        }
        assert!(edited > 2);
    }

    #[test]
    fn a_slot_scan_serves_every_pass_until_an_edit() {
        // the address goes to a call: no pass can change the copy
        let (mut f, [a, b, ..]) = slot_copy_fixture(false);
        let call = f.ops.call(Callee::Fn(8), [a, b], []);
        f.blocks.at_mut(0).push(call, 0);
        let before = f.dump();
        let mut scan = None;
        assert!(!run_slot_pass_with_scan(&mut f, &mut scan, merge_copy_runs_with_scan));
        let first = scan.as_ref().unwrap().vs.as_ptr();
        for pass in [dead_slot_stores_with_scan as fn(&mut Func, Option<&SlotScan>) -> bool, forward_slot_dests_with_scan,
            split_wide_slot_accesses_with_scan, stores_for_copies_with_scan, sroa_post_inline_with_scan, forward_slot_copies_with_scan] {
            assert!(!run_slot_pass_with_scan(&mut f, &mut scan, pass));
            assert_eq!(scan.as_ref().unwrap().vs.as_ptr(), first);
            assert!(*scan.as_ref().unwrap() == slot_scan(&f));
        }
        assert_eq!(f.dump(), before);
        // an edit drops it, and an edit nobody reported is caught
        assert!(run_slot_pass_with_scan(&mut f, &mut scan, |f, _| { f.blocks.at_mut(0).pop(); true }));
        assert!(scan.is_none());
        assert!(!run_slot_pass_with_scan(&mut f, &mut scan, |f, _| { f.blocks.at_mut(0).pop(); false }));
        let stale = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_slot_pass_with_scan(&mut f, &mut scan, |_, _| false)));
        assert!(stale.is_err());
    }

    #[test]
    fn a_dropped_empty_slot_renumbers_the_scan() {
        // compact_slots frees no byte here, yet every slot after the empty one moves down
        let (mut f, _) = slot_copy_fixture(false);
        f.slots.insert(0, Slot::new(0, f.slots[0].align()));
        for i in &mut *f.blocks.at_mut(0).insts_mut() { if let Inst::SlotAddr(_, s) = i { *s += 1; } }
        let scan = slot_scan(&f);
        assert_eq!(compact_slots(&mut f), 0);
        assert_eq!(f.slots.len(), 2);
        assert_eq!(counted(|| compact_slots(&mut f)), (0, 0));
        assert!(scan != slot_scan(&f));
        size_slot_round(&relax_session::Options::default(), &mut f, None);
        f.verify().unwrap();
    }

    #[test]
    fn loop_promotion_reads_the_scan_an_earlier_pass_left() {
        for f in slot_corpus() {
            let (mut warm, mut cold) = (f.clone(), f);
            let mut a = FuncAnalysis::new();
            a.slot_scan(&warm);
            assert_eq!(promote_loop_memory_with_analysis(&mut warm, &mut a), promote_loop_memory(&mut cold), "{}", cold.name());
            assert!(warm.same_body_mapped(&mut |x| x, &cold, &mut |x| x), "{}", cold.name());
            a.verify_against(&warm, "promote_loop_memory").unwrap();
        }
    }

    #[test]
    fn slot_copies_forward_private_and_single_call_result_slots() {
        for ret in [false, true] {
            let (mut f, [a, b, _, _, _]) = slot_copy_fixture(ret);
            let scan = slot_scan(&f);
            assert_eq!(scan.esc[0], ret); // other slot passes still see the call escape
            assert_eq!(scan.ret_call[0], ret.then_some((0, 2)));
            let mut expected = f.blocks.insts(0).to_vec();
            expected.remove(3);
            expected[1] = Inst::SlotAddr(b, 0);
            assert!(forward_slot_copies(&mut f));
            assert_eq!(f.blocks.insts(0), expected);
            let scan = slot_scan(&f);
            assert_eq!(scan.vs[a.0 as usize], (0, 0));
            assert_eq!(scan.vs[b.0 as usize], (0, 0));
            assert!(f.blocks.insts(0).iter().filter_map(|i| match i {
                Inst::Load(_, _, base, _) => Some(scan.vs[base.0 as usize].0),
                _ => None,
            }).all(|s| s == 0));
            assert_eq!(f.blocks.insts(0).len(), f.blocks.pos(0).len());
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_keep_a_result_passed_to_two_calls() {
        let (mut f, [a, _, _, _, _]) = slot_copy_fixture(true);
        let call = f.ops.call(Callee::Fn(8), [a], []);
        f.blocks.at_mut(0).insert(3, call, 0);
        let before = f.blocks.insts(0).to_vec();
        assert!(!forward_slot_copies(&mut f));
        assert_eq!(f.blocks.insts(0), before);
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_forward_only_the_prefix_with_a_tail_store() {
        let (mut f, [a, b, k, x, y]) = slot_copy_fixture(false);
        f.blocks.at_mut(0).insert(4, Inst::Store(Mem::Int(8, false), b, 16, k), 0);
        f.blocks.at_mut(0).set(6, Inst::Load(Mem::Int(8, false), y, b, 16));
        // A source write after the forwarded read must not block the remaining tail read.
        f.blocks.at_mut(0).insert(6, Inst::Store(Mem::Int(8, false), a, 0, k), 0);
        let n = f.blocks.insts(0).len() as u64;
        f.blocks.at_mut(0).set_all_pos(0..n);
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[b.0 as usize], (1, 0));
        for (i, pos) in f.blocks.insts(0).iter().zip(f.blocks.pos(0)) {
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
        assert_eq!(f.blocks.insts(0).len(), f.blocks.pos(0).len());
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_keep_an_overwritten_prefix() {
        let (mut f, [_, b, k, _, _]) = slot_copy_fixture(false);
        f.blocks.at_mut(0).insert(4, Inst::Store(Mem::Int(8, false), b, 8, k), 0);
        let before = f.blocks.insts(0).to_vec();
        assert!(!forward_slot_copies(&mut f));
        assert_eq!(f.blocks.insts(0), before);
        f.verify().unwrap();
    }

    #[test]
    fn slot_copies_require_a_refresh_on_dirty_backedges() {
        for bypass in [false, true] {
            let (mut f, [a, _, k, x, y]) = slot_copy_fixture(false);
            for _ in 0..4 { f.block(); }
            let reads = f.blocks.insts(0)[4..].to_vec();
            f.blocks.at_mut(0).truncate(4);
            let copy = f.blocks.at_mut(0).pop().unwrap();
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).push(copy, 0);
            f.blocks[1].term = Term::Jump(2);
            f.blocks.at_mut(2).set_insts(reads, 0);
            f.blocks[2].term = Term::Jump(3);
            f.blocks.at_mut(3).set_insts(vec![Inst::Store(Mem::Int(8, false), a, 0, k), Inst::Store(Mem::Int(8, false), a, 8, k)], 0);
            f.blocks[3].term = Term::Branch(k, if bypass { 2 } else { 1 }, 4);
            f.blocks[4].term = Term::Ret2([x, y]);
            f.verify().unwrap();
            assert_eq!(forward_slot_copies(&mut f), !bypass);
            assert_eq!(f.blocks.insts(1).is_empty(), !bypass);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_load_read_counts_handle_inserted_addresses_and_terminal_escapes() {
        let (mut f, [a, b, k, x, _]) = slot_copy_fixture(false);
        f.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), b, 0, k), 0);
        f.blocks.at_mut(0).set_all_pos(0..7);
        let mut terminal = f.clone();
        let sc = slot_scan(&f);
        assert!(forward_slot_loads_with_scan(&mut f, Some(&sc)));
        assert!(f.blocks.insts(0).contains(&Inst::Mov(x, k)));
        assert!(f.blocks.insts(0).contains(&Inst::Store(Mem::Int(8, false), a, 0, k)));
        assert_eq!(f.blocks.pos(0), [0, 1, 2, 4, 5, 5]);
        assert_eq!(slot_scan(&f).reads, [1, 0]);
        f.verify().unwrap();

        terminal.blocks.at_mut(0).push(terminal.ops.call(Callee::Fn(7), [b], []), 7);
        terminal.blocks[0].term = Term::Unreachable;
        let sc = slot_scan_inner(&terminal, true);
        assert!(forward_slot_loads_with_scan(&mut terminal, Some(&sc)));
        assert!(terminal.blocks.insts(0).contains(&Inst::Store(Mem::Int(8, false), b, 0, k)));
        terminal.verify().unwrap();
    }

    #[test]
    fn forwarded_slot_loads_respect_local_walk_and_plain_sources() {
        for gap in [95, 96] {
            let (mut f, [a, _, k, x, y]) = slot_copy_fixture(false);
            f.blocks.at_mut(0).truncate(3);
            f.blocks.at_mut(0).extend((0..gap).map(|_| Inst::Iconst(y, 0)), 0);
            f.blocks.at_mut(0).push(Inst::Load(Mem::Int(8, false), x, a, 0), 0);
            assert_eq!(forward_slot_loads(&mut f), gap == 95);
            assert_eq!(f.blocks.insts(0).last() == Some(&Inst::Mov(x, k)), gap == 95);
            f.verify().unwrap();
        }
        for redefine in [false, true] {
            let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
            f.blocks.at_mut(0).set(3, Inst::Copy(b, k, 16));
            if redefine { f.blocks.at_mut(0).insert(4, Inst::Iconst(k, 0), 0); }
            assert_eq!(forward_slot_loads(&mut f), !redefine);
            assert_eq!(f.blocks.insts(0).contains(&Inst::Load(Mem::Int(8, false), x, k, 0)), !redefine);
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
                    f.blocks.at_mut(0).swap(2, 3);
                } else {
                    f.blocks.at_mut(0).insert(4, Inst::Store(Mem::Int(8, false), a, 0, k), 0);
                }
                if partial { f.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), b, 16, k), 0); }
                let before = f.blocks.insts(0).to_vec();
                assert!(!forward_slot_copies(&mut f));
                assert_eq!(f.blocks.insts(0), before);
                f.verify().unwrap();
            }
        }
    }

    #[test]
    fn slot_copies_keep_noncall_escapes_and_unmarked_call_buffers() {
        for escape in 0..4 {
            let (mut f, [a, _, k, _, _]) = slot_copy_fixture(true);
            match escape {
                0 => f.slots[0].set_ret(false),
                1 => f.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), k, 0, a), 0),
                2 => {
                    let cmp = f.vreg(Cls::I);
                    f.blocks.at_mut(0).push(Inst::ICmpI(Cond::Eq, false, cmp, a, 0), 0);
                }
                _ => f.blocks[0].term = Term::Ret2([a, k]),
            }
            let before = f.blocks.insts(0).to_vec();
            assert!(!forward_slot_copies(&mut f));
            assert_eq!(f.blocks.insts(0), before);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_keep_straddling_and_indexed_accesses() {
        for access in 0..4 {
            let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
            f.blocks.at_mut(0).insert(4, Inst::Store(Mem::Int(8, false), b, 16, k), 0);
            match access {
                0 => f.blocks.at_mut(0).set(5, Inst::Load(Mem::Int(8, false), x, b, 12)),
                1 => f.blocks.at_mut(0).set(5, Inst::LoadX(Mem::Int(8, false), x, b, k, 0, 16)),
                2 => f.blocks.at_mut(0).set(4, Inst::StoreX(Mem::Int(8, false), b, k, 0, 16, k)),
                _ => f.blocks.at_mut(0).push(Inst::Copy(k, b, 24), 0),
            }
            let before = f.blocks.insts(0).to_vec();
            assert!(!forward_slot_copies(&mut f));
            assert_eq!(f.blocks.insts(0), before);
            f.verify().unwrap();
        }
    }

    #[test]
    fn slot_copies_forward_derived_vector_and_copy_reads_with_a_tail_copy() {
        let (mut f, [_, b, k, x, _]) = slot_copy_fixture(false);
        let (field, tail, vector) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::V128));
        f.blocks.at_mut(0).splice(4..5, [
            Inst::IBinI(IOp::Add, U64, tail, b, 16), Inst::Copy(tail, k, 8),
            Inst::IBinI(IOp::Add, U64, field, b, 8), Inst::Load(Mem::Int(8, false), x, field, 0),
            Inst::VLoad(vector, b, 0), Inst::Copy(k, field, 8),
        ], 0);
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[b.0 as usize], (1, 0));
        assert_eq!(scan.vs[tail.0 as usize], (1, 16));
        for i in f.blocks.insts(0) {
            match i {
                Inst::Load(_, d, base, 0) if *d == x => assert_eq!(scan.vs[base.0 as usize], (0, 8)),
                Inst::VLoad(_, base, 0) => assert_eq!(scan.vs[base.0 as usize], (0, 0)),
                Inst::Copy(d, src, 8) if *d == k => assert_eq!(scan.vs[src.0 as usize], (0, 8)),
                Inst::Copy(d, src, 8) => assert_eq!((*d, *src), (tail, k)),
                Inst::Copy(..) => panic!("prefix copy survived"),
                _ => {}
            }
        }
        assert_eq!(f.blocks.insts(0).len(), f.blocks.pos(0).len());
        f.verify().unwrap();
    }

    #[test]
    fn dests_x_moves_one_slot_per_round_into_the_result_buffer() {
        // two results built side by side, each returned on its own path: only one may be built
        // in the caller's buffer, or the second's stores overwrite the first's
        let mut f = Func::new("two_results".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, c]);
        f.set_sret(Some(p));
        let (s0, s1) = (f.slot(32, 8), f.slot(32, 8));
        let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(v[0], s0), Inst::SlotAddr(v[1], s1), Inst::Iconst(v[2], 1), Inst::Iconst(v[3], 2),
            Inst::Store(Mem::Int(8, false), v[0], 0, v[2]), Inst::Store(Mem::Int(8, false), v[1], 0, v[3]),
        ], 0);
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::SlotAddr(v[4], s0), Inst::Copy(p, v[4], 32)], 0);
        f.blocks[1].term = Term::Ret0;
        f.blocks.at_mut(2).set_insts(vec![Inst::SlotAddr(v[5], s1), Inst::Copy(p, v[5], 32)], 0);
        f.blocks[2].term = Term::Ret0;
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32));
        let left = f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::SlotAddr(..))).count();
        assert!(left >= 1, "both slots were moved into the result buffer");
    }

    /// `let s = format!(..); for w in s.split(' ') {..}`: the call's result buffer B is copied into
    /// the variable C, whose address escapes only after the copy (a call result derived from it is
    /// stored): B is built in C. With C's address stored before B's call, the call may see C
    /// through that pointer: B stays.
    fn dests_x_escape_fixture(escape_first: bool) -> Func {
        let mut f = Func::new("escape_after".into(), 0);
        let (q, g) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([q, g]);
        let (b, c) = (f.slot(12, 4), f.slot(12, 4));
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        f.block();
        let mut insts = vec![Inst::SlotAddr(v[0], b), Inst::SlotAddr(v[1], c)];
        if escape_first {
            insts.push(Inst::Store(Mem::Int(8, false), g, 0, v[1]));
        }
        let call = f.ops.call(Callee::Fn(8), [v[1]], [v[2]]);
        let call2 = f.ops.call(Callee::Fn(9), [v[1]], []);
        insts.extend([
            f.ops.call_with(Callee::Fn(7), CALL_SRET, &[v[0], q], &[]),
            Inst::Copy(v[1], v[0], 12),
            call,
            Inst::Store(Mem::Int(8, false), g, 8, v[2]),
            call2,
        ]);
        f.blocks.at_mut(0).set_insts(insts, 0);
        f.blocks[0].term = Term::Ret0;
        f.verify().unwrap();
        f
    }

    #[test]
    fn dests_x_builds_in_a_variable_whose_address_escapes_after_the_copy() {
        let mut f = dests_x_escape_fixture(false);
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Copy(..))), "{}", f.dump());
        let mut f = dests_x_escape_fixture(true);
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), "built in a variable a pointer already names:\n{}", f.dump());
    }

    #[test]
    fn dests_x_builds_at_a_result_offset_summed_against_the_block_order() {
        let m = Mem::Int(8, false);
        let mut f = Func::new("result_offset".into(), 0);
        let [p, k, a, d1, d2] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, k]);
        f.set_sret(Some(p));
        let s = f.slot(16, 8);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(2);
        f.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, U64, d2, d1, 8), Inst::Copy(d2, a, 16)], 0);
        f.blocks[1].term = Term::Ret0;
        f.blocks.at_mut(2).set_insts(vec![
            Inst::IBinI(IOp::Add, U64, d1, p, 8), Inst::SlotAddr(a, s), Inst::Store(m, a, 0, k), Inst::Store(m, a, 8, k),
        ], 0);
        f.blocks[2].term = Term::Jump(1);
        f.verify().unwrap();
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 16));
        f.verify().unwrap();
        assert_eq!(f.blocks.insts(1), [Inst::IBinI(IOp::Add, U64, d2, d1, 8)]);
        assert!(matches!(f.blocks.insts(2)[1], Inst::IBinI(IOp::Add, _, d, b, 16) if d == a && b == p), "{}", f.dump());
    }

    #[test]
    fn dests_x_preserves_whole_result_writes_only_at_full_size() {
        for size in [12, 24] {
            let mut f = dests_x_escape_fixture(false);
            f.slots[0].set_ret(true);
            f.slots[1].set_ret(true);
            f.slots[1].size = size;
            assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
            assert_eq!(f.slots[1].ret(), size == 12);
            f.verify().unwrap();
        }
    }

    #[test]
    fn dests_x_checks_intervening_destination_accesses() {
        for clash in [false, true] {
            let mut f = dests_x_escape_fixture(false);
            let mid = f.block();
            let end = f.block();
            let rest = f.blocks.insts(0)[3..].to_vec();
            f.blocks.at_mut(0).truncate(3);
            f.blocks[0].term = Term::Jump(mid);
            if clash {
                let Inst::Copy(dst, ..) = rest[0] else { unreachable!() };
                let value = f.vreg(Cls::I);
                f.blocks.at_mut(mid as usize).push(Inst::Load(Mem::Int(4, false), value, dst, 0), 0);
            }
            f.blocks[mid as usize].term = Term::Jump(end);
            f.blocks.at_mut(end as usize).set_insts(rest, 0);
            f.blocks[end as usize].term = Term::Ret0;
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
            f.set_params([cond, old, new]);
            f.push_ret(Cls::I);
            let (src, dst, result) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let (a, b) = (f.slot(8, 8), f.slot(8, 8));
            let m = Mem::Int(8, false);
            for _ in 0..5 { f.block(); }
            f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)], 0);
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)], 0);
            f.blocks[1].term = Term::Branch(cond, 2, 3);
            f.blocks.at_mut(2).set_insts(vec![Inst::Copy(dst, src, 8)], 0);
            f.blocks[2].term = Term::Jump(4);
            f.blocks[3].term = Term::Jump(if bypass { 4 } else { 2 });
            f.blocks.at_mut(4).set_insts(vec![Inst::Load(m, result, dst, 0)], 0);
            f.blocks[4].term = Term::Ret1(result);
            f.verify().unwrap();
            let original = f.dump();
            assert_eq!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), !bypass);
            if bypass {
                assert_eq!(f.dump(), original);
            } else {
                assert!(f.blocks.insts(2).is_empty());
                assert!(matches!(f.blocks.insts(1)[0], Inst::SlotAddr(_, slot) if slot == b));
            }
            f.verify().unwrap();
        }
    }

    #[test]
    fn dests_x_keeps_a_destination_visible_through_an_alias_on_a_bypass() {
        for retained in [false, true] {
            let mut f = Func::new("aliased_fallback".into(), 0);
            let (out, cond, old, new) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([out, cond, old, new]);
            f.push_ret(Cls::I);
            let (src, dst, alias, result) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            let (a, b) = (f.slot(8, 8), f.slot(8, 8));
            let m = Mem::Int(8, false);
            for _ in 0..4 { f.block(); }
            f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)], 0);
            if retained {
                let call = f.ops.call(Callee::Fn(7), [dst, out], []);
                f.blocks.at_mut(0).extend([
                    call,
                    Inst::Load(m, alias, out, 0),
                ], 0);
            } else {
                let (q, other) = (f.vreg(Cls::I), f.vreg(Cls::I));
                let c = f.slot(8, 8);
                f.blocks.at_mut(0).extend([
                    Inst::SlotAddr(other, c), Inst::Store(m, other, 0, new),
                    Inst::Store(m, out, 0, dst), Inst::Load(m, q, out, 0),
                    Inst::Sel(alias, cond, other, q),
                ], 0);
            }
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)], 0);
            f.blocks[1].term = Term::Branch(cond, 2, 3);
            f.blocks.at_mut(2).set_insts(vec![Inst::Copy(dst, src, 8)], 0);
            f.blocks[2].term = Term::Jump(3);
            f.blocks.at_mut(3).set_insts(vec![Inst::Load(m, result, alias, 0)], 0);
            f.blocks[3].term = Term::Ret1(result);
            f.verify().unwrap();
            assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8), "retained={retained}");
        }
    }

    #[test]
    fn dests_x_keeps_mixed_slot_definitions_visible_before_a_late_escape() {
        let mut f = Func::new("mixed_origins".into(), 0);
        let [cond, old, new, out, src, dst, alias, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([cond, old, new, out]);
        f.push_ret(Cls::I);
        let (a, b, c) = (f.slot(8, 8), f.slot(8, 8), f.slot(8, 8));
        let m = Mem::Int(8, false);
        for _ in 0..6 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(dst, b), Inst::Store(m, dst, 0, old)], 0);
        f.blocks[0].term = Term::Branch(cond, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::SlotAddr(alias, c), Inst::Store(m, alias, 0, new)], 0);
        f.blocks[1].term = Term::Jump(3);
        f.blocks.at_mut(2).set_insts(vec![Inst::SlotAddr(alias, b)], 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.at_mut(3).set_insts(vec![Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new)], 0);
        f.blocks[3].term = Term::Branch(cond, 4, 5);
        f.blocks.at_mut(4).set_insts(vec![Inst::Copy(dst, src, 8), Inst::Store(m, out, 0, dst)], 0);
        f.blocks[4].term = Term::Jump(5);
        f.blocks.at_mut(5).set_insts(vec![Inst::Load(m, result, alias, 0)], 0);
        f.blocks[5].term = Term::Ret1(result);
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn dests_x_checks_both_ends_of_result_fields() {
        use relax_backend::rir_eval::{eval_in, Arg, Env, EvalInput, EvalOutcome, DEFAULT_MAX_STEPS};
        let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(37)], bufs: vec![vec![0xab; 80]], ro: vec![] };
        let m = Mem::Int(8, false);
        let mut build = Func::new("build".into(), 0);
        let [dst, val] = std::array::from_fn(|_| build.vreg(Cls::I));
        build.set_params([dst, val]);
        build.set_sret(Some(dst));
        build.block();
        for i in 0..7 { build.blocks.at_mut(0).push(Inst::Store(m, dst, 8 * i, val), 0); }
        build.blocks[0].term = Term::Ret0;
        build.verify().unwrap();
        let env = Env { funcs: &[(7, &build)], max_steps: DEFAULT_MAX_STEPS };
        // The temporary fills [8, 64). The neighboring field is addressed
        // through a derived pointer with a signed displacement.
        for (off, disjoint) in [(0, true), (1, false), (8, false), (60, false), (64, true)] {
            for store in [false, true] {
                let mut f = Func::new("result_fields".into(), 0);
                let [p, value, src, dest, field, read] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([p, value]);
                f.set_sret(Some(p));
                let s = f.slot(56, 8);
                f.block();
                f.blocks.at_mut(0).set_insts(vec![
                    Inst::SlotAddr(src, s), Inst::IBinI(IOp::Add, U64, dest, p, 8),
                    Inst::IBinI(IOp::Add, U64, field, dest, 8),
                ], 0);
                for i in 0..7 { f.blocks.at_mut(0).push(Inst::Store(m, src, 8 * i, value), 0); }
                if store {
                    f.blocks.at_mut(0).push(Inst::Iconst(read, 128), 0);
                    f.blocks.at_mut(0).push(Inst::Store(m, field, off - 16, read), 0);
                } else {
                    f.blocks.at_mut(0).push(Inst::Load(m, read, field, off - 16), 0);
                    f.blocks.at_mut(0).push(Inst::Store(m, src, 0, read), 0);
                }
                f.blocks.at_mut(0).push(Inst::Copy(dest, src, 56), 0);
                f.blocks[0].term = Term::Ret0;
                let mut split = f.clone();
                let cb = split.blocks.split_block(0, split.blocks.insts(0).len() - 1);
                let unwind = split.block();
                split.blocks.at_mut(0).push(split.ops.call_with(Callee::Fn(7), CALL_SRET, &[src, value], &[]), 0);
                split.blocks[0].term = Term::Invoke(cb as u32, unwind);
                split.blocks[unwind as usize].term = Term::Resume;
                for body in [&mut f, &mut split] {
                    body.verify().unwrap();
                    let original = eval_in(&env, body, &input);
                    assert!(matches!(original, EvalOutcome::Return(..)), "{original:?}");
                    assert_eq!(forward_slot_dests_x(&Default::default(), body, 32), disjoint);
                    body.verify().unwrap();
                    assert_eq!(eval_in(&env, body, &input), original);
                }
            }
        }
    }

    #[test]
    fn dests_x_bounds_result_offsets_by_the_pointer_width() {
        let wasm = relax_session::Options { target: "wasm32-unknown-unknown".into(), ..Default::default() };
        let m = Mem::Int(8, false);
        // The last of four steps lands at, across, or just below 2^32. The
        // copy fills the first 56 result bytes, or starts at that address.
        for (last, far_copy, fits) in [(1 << 30, false, false), ((1 << 30) - 4, false, false), ((1 << 30) - 8, false, true), ((1 << 30) - 8, true, false)] {
            let mut f = Func::new("wrapped_result".into(), 0);
            let [p, value, src, a, b, c, far] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p, value]);
            f.set_sret(Some(p));
            let s = f.slot(56, 8);
            f.block();
            f.blocks.at_mut(0).set_insts(vec![
                Inst::SlotAddr(src, s),
                Inst::IBinI(IOp::Add, U64, a, p, 1 << 30), Inst::IBinI(IOp::Add, U64, b, a, 1 << 30),
                Inst::IBinI(IOp::Add, U64, c, b, 1 << 30), Inst::IBinI(IOp::Add, U64, far, c, last),
            ], 0);
            for i in 0..7 { f.blocks.at_mut(0).push(Inst::Store(m, src, 8 * i, value), 0); }
            if !far_copy { f.blocks.at_mut(0).push(Inst::Store(m, far, 0, value), 0); }
            f.blocks.at_mut(0).push(Inst::Copy(if far_copy { far } else { p }, src, 56), 0);
            f.blocks[0].term = Term::Ret0;
            f.verify().unwrap();
            assert!(forward_slot_dests_x(&Default::default(), &mut f.clone(), 32));
            assert_eq!(forward_slot_dests_x(&wasm, &mut f, 32), fits, "last {last}, far copy {far_copy}");
        }
    }

    #[test]
    fn dests_x_checks_computed_result_aliases_before_the_copy() {
        let mut f = Func::new("computed_result".into(), 0);
        let [p, off, old, new, alias, src] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, off, old, new]);
        f.set_sret(Some(p));
        let a = f.slot(16, 8);
        let m = Mem::Int(8, false);
        f.block();
        f.block();
        f.blocks.at_mut(0).set_insts(vec![Inst::IBin(IOp::Add, U64, alias, p, off)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::SlotAddr(src, a), Inst::Store(m, src, 0, new), Inst::Store(m, src, 8, new),
            Inst::Store(m, alias, 0, old), Inst::Copy(p, src, 16),
        ], 0);
        f.blocks[1].term = Term::Ret0;
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 16));
    }

    #[test]
    fn dests_x_keeps_the_alignment_of_atomic_accesses() {
        let mut f = Func::new("atomic_local".into(), 0);
        let [p, value, src] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, value]);
        f.set_sret(Some(p));
        let a = f.slot(8, 8);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(src, a),
            Inst::AtomicStore(Mem::Int(8, false), AtomOrd::Relaxed, src, value),
            Inst::Copy(p, src, 8),
        ], 0);
        f.blocks[0].term = Term::Ret0;
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 8));
    }

    #[test]
    fn dests_x_keeps_a_retained_source_out_of_the_result_buffer() {
        let mut f = Func::new("retained_source".into(), 0);
        let (p, out, value) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, out, value]);
        f.set_sret(Some(p));
        let (src, alias) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let a = f.slot(8, 8);
        let m = Mem::Int(8, false);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(src, a), Inst::Store(m, src, 0, value),
            f.ops.call(Callee::Fn(7), [src, out], []),
            Inst::Copy(p, src, 8),
            Inst::Load(m, alias, out, 0),
            Inst::Store(m, alias, 0, out),
        ], 0);
        f.blocks[0].term = Term::Ret0;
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
                let mut b = f.blocks.at_mut(len - i);
                b.push(if i == 0 { Inst::SlotAddr(values[0], slot) } else { Inst::Mov(values[i], values[i - 1]) }, 0);
                b.term = if i + 1 == len { Term::Ret0 } else { Term::Jump((len - i - 1) as u32) };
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
        f.set_params([p, src, c]);
        f.set_sret(Some(p));
        let s = f.slot(72, 8);
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(v[0], s), Inst::Copy(v[0], src, 72)], 0);
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::SlotAddr(v[1], s), Inst::Load(Mem::Int(8, false), v[2], v[1], 8),
            Inst::Iconst(v[3], 0), Inst::Store(Mem::Int(8, false), p, 0, v[3]),
            // the payload store lands where self's byte 8.. would be (out + 8 + 8)
            Inst::Store(Mem::Int(8, false), p, 16, v[2]),
            Inst::Load(Mem::Int(8, false), v[4], v[1], 8), Inst::Store(Mem::Int(8, false), p, 24, v[4]),
        ], 0);
        f.blocks[1].term = Term::Ret0;
        f.blocks.at_mut(2).set_insts(vec![
            Inst::IBinI(IOp::Add, U64, v[6], p, 8), Inst::SlotAddr(v[7], s), Inst::Copy(v[6], v[7], 72),
            Inst::Iconst(v[5], 1), Inst::Store(Mem::Int(8, false), p, 0, v[5]),
        ], 0);
        f.blocks[2].term = Term::Ret0;
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32), "self was moved into the result buffer");
    }

    #[test]
    fn dests_x_moves_a_slot_into_the_result_buffer_when_no_other_path_reads_it() {
        // the same shape without the Ok path's reads of self: building self in place is fine
        let mut f = Func::new("err_only".into(), 0);
        let (p, src, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, src, c]);
        f.set_sret(Some(p));
        let s = f.slot(72, 8);
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(v[0], s), Inst::Copy(v[0], src, 72)], 0);
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::Iconst(v[3], 0), Inst::Store(Mem::Int(8, false), p, 0, v[3])], 0);
        f.blocks[1].term = Term::Ret0;
        f.blocks.at_mut(2).set_insts(vec![
            Inst::IBinI(IOp::Add, U64, v[6], p, 8), Inst::SlotAddr(v[7], s), Inst::Copy(v[6], v[7], 72),
            Inst::Iconst(v[5], 1), Inst::Store(Mem::Int(8, false), p, 0, v[5]),
        ], 0);
        f.blocks[2].term = Term::Ret0;
        f.verify().unwrap();
        assert!(forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32));
    }

    #[test]
    fn dests_x_keeps_a_slot_written_after_a_result_write_on_an_exit_path_out_of_the_result_buffer() {
        // the buffer is written in full (Err), then B is written on a path that returns that
        // Err without copying B: B built in the buffer would overwrite the returned bytes
        let mut f = Func::new("err_then_build".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, c]);
        f.set_sret(Some(p));
        let s = f.slot(32, 8);
        let v: Vec<VReg> = (0..4).map(|_| f.vreg(Cls::I)).collect();
        for _ in 0..4 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v[0], 7), Inst::Store(Mem::Int(8, false), p, 8, v[0])], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::SlotAddr(v[1], s), Inst::Iconst(v[2], 9), Inst::Store(Mem::Int(8, false), v[1], 0, v[2])], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![Inst::SlotAddr(v[3], s), Inst::Copy(p, v[3], 32)], 0);
        f.blocks[2].term = Term::Ret0;
        f.blocks.at_mut(3).set_insts(vec![], 0);
        f.blocks[3].term = Term::Ret0;
        f.verify().unwrap();
        assert!(!forward_slot_dests_x(&relax_session::Options::default(), &mut f, 32), "B was built over the returned result");
    }

    #[test]
    fn split_wide_access_cut_by_narrow_stores_lets_sroa_promote() {
        // a pair of u32 stored one by one and moved as one u64
        let mut f = Func::new("pair".into(), 0);
        let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([a, b]);
        let s = f.slot(8, 8);
        let (p, w, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(p, s),
            Inst::Store(Mem::Int(4, false), p, 0, a),
            Inst::Store(Mem::Int(4, false), p, 4, b),
            Inst::Load(Mem::Int(8, false), w, p, 0),
            Inst::IBinI(IOp::Add, U64, d, w, 1),
        ], 0);
        f.blocks[0].term = Term::Ret1(d);
        f.set_rets([Cls::I]);
        assert!(split_wide_slot_accesses(&mut f));
        f.verify().unwrap();
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Load(Mem::Int(8, _), ..))));
        assert_eq!(f.blocks.insts(0).len(), f.blocks.pos(0).len());
        assert!(sroa(&mut f));
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))), "pair stayed in memory");
    }

    fn sroa_fixture(size: u32) -> (Func, VReg) {
        let mut f = Func::new("sroa".into(), 0);
        let base = f.vreg(Cls::I);
        let sl = f.slot(size, 8);
        f.block();
        f.blocks.at_mut(0).push(Inst::SlotAddr(base, sl), 0);
        f.blocks[0].term = Term::Ret0;
        (f, base)
    }

    fn sroa_prepare(f: &mut Func) {
        for bi in 0..f.blocks.len() {
            let mut b = f.blocks.at_mut(bi);
            b.set_all_pos(vec![123; b.insts().len()]);
            b.set_term_pos(123);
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
            assert_eq!(b.insts.len(), b.pos().len());
            assert!(b.pos().iter().all(|p| p == 123));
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
            f.blocks.at_mut(0).extend([Inst::Iconst(value, 9), Inst::Store(word, base, 0, value)], 0);
            f.blocks[0].term = Term::Jump(1);
            let call = f.ops.call(Callee::Fn(1), [base, base], []);
            f.blocks.at_mut(1).push(call, 0);
            f.blocks[1].term = Term::Jump(2);
            f.blocks[2].term = Term::Ret0;
            match later {
                "none" => {
                    sroa_prepare(&mut f);
                    assert!(sroa(&mut f));
                    f.verify().unwrap();
                    // Repeated arguments at one last use need only a single flush.
                    assert!(matches!(f.blocks.insts(1), [Inst::Store(..), any_call!()]));
                    continue;
                }
                "same block" => f.blocks.at_mut(1).push(Inst::Store(word, base, 0, value), 0),
                "successor" => f.blocks.at_mut(2).push(Inst::Store(word, base, 0, value), 0),
                "back edge" => f.blocks[2].term = Term::Jump(1),
                "second call" => f.blocks.at_mut(2).push(f.ops.call(Callee::Fn(2), [base], []), 0),
                _ => unreachable!(),
            }
            sroa_rejects(&mut f, SroaReject::Escape);
        }
    }

    fn sroa_copy_fixture(size: u32, fields: &[(i32, Mem)]) -> (Func, VReg, VReg) {
        let (mut f, base) = sroa_fixture(size);
        let src = f.vreg(Cls::I);
        let dst = f.vreg(Cls::I);
        f.set_params([src, dst]);
        f.blocks.at_mut(0).push(Inst::Copy(base, src, size), 0);
        let mut rets = Vec::new();
        for &(off, m) in fields {
            let cls = match m { Mem::F32 => Cls::F32, Mem::F64 => Cls::F64, _ => Cls::I };
            let r = f.vreg(cls);
            f.push_ret(cls);
            rets.push(r);
            f.blocks.at_mut(0).push(Inst::Load(m, r, base, off), 0);
        }
        f.blocks.at_mut(0).push(Inst::Copy(dst, base, size), 0);
        f.blocks[0].term = f.ops.ret(rets);
        (f, src, dst)
    }

    #[test]
    fn sroa_option_float_and_integer_payload_subfields_promote() {
        let (mut f, base) = sroa_fixture(16);
        let cond = f.vreg(Cls::I);
        let value = f.vreg(Cls::F64);
        let bits = f.vreg(Cls::I);
        f.set_params([cond, value, bits]);
        let tag = f.vreg(Cls::I);
        let payload = f.vreg(Cls::F64);
        let high = f.vreg(Cls::I);
        f.set_rets([Cls::I, Cls::F64, Cls::I]);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Branch(cond, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::Iconst(tag, 1), Inst::Store(Mem::Int(1, false), base, 0, tag), Inst::Store(Mem::F64, base, 8, value)], 0);
        f.blocks[1].term = Term::Jump(3);
        f.blocks.at_mut(2).set_insts(vec![
            Inst::Iconst(tag, 0), Inst::Store(Mem::Int(1, false), base, 0, tag),
            Inst::Store(Mem::Int(8, false), base, 8, bits),
            // Also exercise a partial variant write and a signed read at a nonzero offset.
            Inst::Iconst(high, -1), Inst::Store(Mem::Int(1, true), base, 15, high),
        ], 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.at_mut(3).set_insts(vec![Inst::Load(Mem::Int(1, false), tag, base, 0), Inst::Load(Mem::F64, payload, base, 8), Inst::Load(Mem::Int(1, true), high, base, 15)], 0);
        f.blocks[3].term = Term::Ret3([tag, payload, high]);
        // the payload word is one 8-byte cell: the f64 its bits, the byte at 15 a part of it
        sroa_promote(&mut f);
        assert!(!f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(f.blocks.insts(3).iter().any(|i| matches!(*i, Inst::Conv(Conv::BitsToF(true), d, _) if d == payload)));
        assert!(f.blocks.insts(3).iter().any(|i| matches!(*i, Inst::Conv(Conv::IntToInt(t), d, _) if d == high && t == IntTy { bits: 8, signed: true })));
    }

    #[test]
    fn sroa_u32_read_as_two_u16_halves_promotes() {
        let (mut f, base) = sroa_fixture(4);
        let value = f.vreg(Cls::I);
        let low = f.vreg(Cls::I);
        let high = f.vreg(Cls::I);
        f.params.push(value.into());
        f.set_rets([Cls::I, Cls::I]);
        f.blocks.at_mut(0).extend([
            Inst::Store(Mem::Int(4, false), base, 0, value),
            Inst::Load(Mem::Int(2, false), low, base, 0), Inst::Load(Mem::Int(2, false), high, base, 2),
        ], 0);
        f.blocks[0].term = Term::Ret2([low, high]);
        // one 4-byte cell; the high half is the cell shifted down 16 bits, narrowed
        sroa_promote(&mut f);
        assert_ne!(f.used_features & IrFeature::SroaSubCell.bit(), 0);
        let insts = f.blocks.insts(0);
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
            f.params.push(value.into());
            f.set_rets([Cls::I, Cls::I]);
            f.blocks.at_mut(0).extend([
                Inst::Store(Mem::Int(n, true), base, 0, value),
                Inst::Load(Mem::Int(n, true), signed, base, 0), Inst::Load(Mem::Int(n, false), unsigned, base, 0),
            ], 0);
            f.blocks[0].term = Term::Ret2([signed, unsigned]);
            sroa_promote(&mut f);
            let insts = f.blocks.insts(0);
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
        f.set_params([bits, value]);
        f.set_rets([Cls::F32, Cls::I]);
        f.blocks.at_mut(0).extend([
            Inst::Store(Mem::Int(8, false), base, 0, bits), Inst::Store(Mem::F32, base, 4, value),
            Inst::Load(Mem::F32, result, base, 4), Inst::Load(Mem::Int(8, false), whole, base, 0),
        ], 0);
        f.blocks[0].term = Term::Ret2([result, whole]);
        // the f32 at 4 is the high half of the 8-byte cell: written as a masked merge of its bits
        sroa_promote(&mut f);
        let insts = f.blocks.insts(0);
        assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(insts.iter().any(|i| matches!(i, Inst::Conv(Conv::FToBits(false), ..))));
        assert!(insts.iter().any(|i| matches!(*i, Inst::Conv(Conv::BitsToF(false), d, _) if d == result)));
    }

    #[test]
    fn sroa_union_over_eight_bytes_stays_in_memory() {
        let (mut f, base) = sroa_fixture(16);
        let value = f.vreg(Cls::I);
        f.params.push(value.into());
        // The middle access connects two otherwise disjoint payload words.
        for off in [0, 4, 8] {
            f.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), base, off, value), 0);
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
                f.params.push(value.into());
                f.set_rets([Cls::I, cls]);
                f.blocks.at_mut(0).extend([
                    Inst::Store(m, base, off, value),
                    Inst::Load(Mem::Int(n, false), bits, base, off), Inst::Load(m, float, base, off),
                ], 0);
                f.blocks[0].term = Term::Ret2([bits, float]);
                sroa_promote(&mut f);
                let insts = f.blocks.insts(0);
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
        let loads: Vec<_> = f.blocks.insts(0).iter().filter_map(|i| match *i { Inst::Load(m, r, b, o) => Some((m, r, b, o)), _ => None }).collect();
        let stores: Vec<_> = f.blocks.insts(0).iter().filter_map(|i| match *i { Inst::Store(m, b, o, r) => Some((m, r, b, o)), _ => None }).collect();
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
            for inst in f.blocks.insts(0) {
                if let Inst::Load(Mem::Int(n, false), r, b, off) = *inst {
                    assert_eq!(b, src);
                    assert_eq!(off, end);
                    assert_eq!(off % n as i32, 0);
                    let mut expected = 8;
                    while end % expected != 0 || end + expected > size as i32 { expected /= 2; }
                    assert_eq!(n as i32, expected);
                    assert!(f.blocks.insts(0).iter().any(|i| matches!(*i, Inst::Store(Mem::Int(w, false), p, o, v) if (w, p, o, v) == (n, dst, off, r))));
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
                assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Load(..))).count(), 16);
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
        f.set_params([src, dst]);
        f.blocks.at_mut(0).extend([
            Inst::IBinI(IOp::Add, U64, part, base, 3),
            Inst::Copy(base, src, 16), Inst::Copy(part, src, 5), Inst::Copy(dst, base, 16),
        ], 0);
        sroa_promote(&mut f);
        let stores: Vec<_> = f.blocks.insts(0).iter().filter_map(|i| match *i {
            Inst::Store(m, b, o, _) if b == dst => Some((o, m)), _ => None,
        }).collect();
        assert_eq!(stores, vec![(0, Mem::Int(2, false)), (2, Mem::Int(1, false)), (3, Mem::Int(1, false)), (4, Mem::Int(4, false)), (8, Mem::Int(8, false))]);
        assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Load(..))).count(), 7);
    }

    #[test]
    fn sroa_copy_chain_preserves_signed_offsets() {
        let (mut f, a) = sroa_fixture(8);
        let [b, c, d, b8, d16, value, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [sb, sc, sd] = [f.slot(16, 8), f.slot(8, 8), f.slot(24, 8)];
        let word = Mem::Int(8, false);
        f.params.push(value.into());
        f.push_ret(Cls::I);
        // The first three copies form a -> b -> c -> d with deltas +8, -8, +16.
        // The final copy requires a and d + 16 to agree after compression.
        f.blocks.at_mut(0).extend([
            Inst::SlotAddr(b, sb), Inst::SlotAddr(c, sc), Inst::SlotAddr(d, sd),
            Inst::IBinI(IOp::Add, U64, b8, b, 8), Inst::IBinI(IOp::Add, U64, d16, d, 16),
            Inst::Store(word, b, 8, value), Inst::Store(word, c, 0, value), Inst::Store(word, d, 16, value),
            Inst::Copy(a, b8, 8), Inst::Copy(b8, c, 8), Inst::Copy(c, d16, 8),
            Inst::Copy(a, d16, 8), Inst::Load(word, result, a, 0),
        ], 0);
        f.blocks[0].term = Term::Ret1(result);
        sroa_promote(&mut f);
        assert!(f.blocks.insts(0).iter().all(|i| matches!(i, Inst::Mov(..))));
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
            f.set_params([src, dst]);
            f.set_rets([Cls::I, Cls::F64]);
            f.blocks.at_mut(0).extend([
                Inst::SlotAddr(other, sl), Inst::IBinI(IOp::Add, U64, part, other, 8),
                Inst::Copy(base, src, 24), Inst::Load(Mem::Int(n, true), word, base, 8),
                Inst::Copy(part, base, 24), Inst::Load(Mem::F64, float, other, 16), Inst::Copy(dst, part, 24),
            ], 0);
            f.blocks[0].term = Term::Ret2([word, float]);
            // n == 4: the word at 8 is a part (its low half) of the cell the f64 reads whole
            sroa_promote(&mut f);
            let insts = f.blocks.insts(0);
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
            f.set_params([dst, value]);
            f.push_ret(Cls::I);
            f.blocks.at_mut(0).extend([
                Inst::Store(Mem::Int(8, false), base, 0, value), Inst::Load(m, result, base, off), Inst::Copy(dst, base, 4),
            ], 0);
            f.blocks[0].term = Term::Ret1(result);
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
            f.set_params([value, dst]);
            f.blocks.at_mut(0).push(Inst::SlotAddr(other, sl), 0);
            for off in (0..64).step_by(8) {
                f.blocks.at_mut(0).push(Inst::Store(Mem::Int(8, false), base, off, value), 0);
            }
            f.blocks.at_mut(0).push(Inst::Copy(other, base, 64), 0);
            let mut rets = Vec::new();
            for off in (0..64).step_by(8) {
                let r = f.vreg(Cls::I);
                f.push_ret(Cls::I);
                rets.push(r);
                f.blocks.at_mut(0).push(Inst::Load(m, r, other, off + field_off), 0);
            }
            f.blocks.at_mut(0).push(Inst::Copy(dst, other, 64), 0);
            f.blocks[0].term = f.ops.ret(rets);
            // field_off 2: each load is a part of its word's cell (a shift and a narrowing)
            sroa_promote(&mut f);
            assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Store(Mem::Int(8, false), ..))).count(), 8);
            assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Load(..))));
        }
    }

    #[test]
    fn sroa_size_mix_at_group_members_slot_boundary_stays_in_memory() {
        let (mut f, base) = sroa_fixture(12);
        let other = f.vreg(Cls::I);
        let sl = f.slot(16, 8);
        let value = f.vreg(Cls::I);
        let result = f.vreg(Cls::I);
        f.params.push(value.into());
        f.push_ret(Cls::I);
        f.blocks.at_mut(0).extend([
            Inst::SlotAddr(other, sl), Inst::Store(Mem::Int(8, false), other, 8, value),
            Inst::Copy(base, other, 4), Inst::Load(Mem::Int(4, false), result, base, 8),
        ], 0);
        f.blocks[0].term = Term::Ret1(result);
        sroa_rejects(&mut f, SroaReject::KindMix);
    }

    fn indexed_field_loop(word: Mem) -> (Func, VReg, VReg) {
        let (mut f, slot) = sroa_fixture(64);
        let [index, other, run, stop, masked, bytes, base] = std::array::from_fn(|_| f.vreg(Cls::I));
        let cls = match word { Mem::Int(..) => Cls::I, Mem::F32 => Cls::F32, Mem::F64 => Cls::F64 };
        let [x, y] = std::array::from_fn(|_| f.vreg(cls));
        f.set_params([index, other, run, stop]);
        for _ in 0..4 { f.block(); }
        f.blocks.at_mut(0).extend([
            Inst::IBinI(IOp::And, U64, masked, index, 3),
            Inst::IBinI(IOp::Shl, U64, bytes, masked, 4),
            Inst::IBin(IOp::Add, U64, base, slot, bytes),
        ], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).extend([Inst::Load(word, x, base, 0), Inst::Load(word, y, base, 8),
            Inst::Store(word, base, 8, x), Inst::Store(word, base, 0, y)], 0);
        f.blocks[1].term = Term::Branch(stop, 3, 2);
        f.blocks[2].term = Term::Branch(run, 1, 4);
        for b in [3,4] { f.blocks[b].term = Term::Ret0; }
        sroa_prepare(&mut f);
        (f, slot, base)
    }

    #[test]
    fn wasm_indexed_fields_require_a_bound_on_every_incoming_edge() {
        let (mut f, slot, base) = indexed_field_loop(Mem::F64);
        let [index, next, bytes, test] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.blocks.at_mut(0).truncate(1);
        f.blocks.at_mut(0).push(Inst::Iconst(index, 0), 0);
        let row = f.block();
        f.blocks[0].term = Term::Jump(row);
        f.blocks.at_mut(row as usize).extend([
            Inst::IBinI(IOp::Shl, U32, bytes, index, 4),
            Inst::IBin(IOp::Add, U32, base, slot, bytes),
        ], 0);
        f.blocks[row as usize].term = Term::Jump(1);
        f.blocks.at_mut(3).extend([
            Inst::IBinI(IOp::Add, U32, next, index, 1),
            Inst::Mov(index, next),
            Inst::ICmpI(Cond::Lt, false, test, next, 4),
        ], 0);
        f.blocks[3].term = Term::Branch(test, row, 4);
        for case in 0..4 {
            let mut g = f.clone();
            match case {
                0 => g.blocks.at_mut(0).set(1, Inst::Iconst(index, 4)),
                1 => g.blocks.at_mut(3).set(2, Inst::ICmpI(Cond::Le, false, test, next, 4)),
                2 => g.blocks.at_mut(3).insert(2, Inst::Mov(index, g.params[0].vreg), 0),
                _ => g.blocks[3].term = Term::Branch(test, row, row),
            }
            sroa_prepare(&mut g);
            assert!(!promote_indexed_fields(&mut g, "wasm32", |_| false), "case {case}");
        }
        sroa_prepare(&mut f);
        assert!(promote_indexed_fields(&mut f, "wasm32", |_| false));
        assert!(f.blocks.insts(1).iter().all(|i| matches!(i, Inst::Mov(..))));
        f.verify().unwrap();
    }

    #[test]
    fn indexed_field_aliases_and_exits() {
        let word = Mem::Int(8, false);
        let (mut f, slot, base) = indexed_field_loop(word);
        let other = f.params[1];
        let Inst::IBinI(_, _, masked, ..) = f.blocks.insts(0)[1] else { unreachable!() };
        let Inst::Load(_, x, ..) = f.blocks.insts(1)[0] else { unreachable!() };
        for reject in 0..4 {
            let mut g = f.clone();
            match reject {
                0 => g.blocks.at_mut(2).push(Inst::StoreX(word, slot, other.vreg, 3, 0, x), 0),
                1 => g.blocks.at_mut(3).push(g.ops.call(Callee::Host(Sym { id: 1, off: 0 }), [slot], []), 0),
                2 => g.blocks.at_mut(2).push(Inst::Store(word, base, 4, x), 0),
                _ => g.blocks.at_mut(0).set(1, Inst::Mov(masked, other.vreg)), // no upper bound
            }
            sroa_prepare(&mut g);
            assert!(!promote_indexed_fields(&mut g, "x86_64", |_| false), "unsafe case {reject}");
        }
        assert!(promote_indexed_fields(&mut f, "x86_64", |_| false));
        assert!(f.blocks.insts(1).iter().all(|i| matches!(i, Inst::Mov(..))));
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
                f.blocks.at_mut(2).push(i, 0);
            }
            sroa_prepare(&mut f);
            let mut x86 = f.clone();
            assert!(promote_indexed_fields(&mut x86, "x86_64", |_| false));
            assert!(x86.blocks.insts(1).iter().all(|i| matches!(i, Inst::Mov(..))));
            assert_eq!(promote_indexed_fields(&mut f, "aarch64", |_| false), room != 0);
            assert_eq!(f.blocks.insts(1).iter().filter(|i| matches!(i, Inst::Store(..))).count(), 2 - room);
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
                f.blocks[2].term = Term::Branch(f.params[0].vreg, last, exit);
                f.blocks[last as usize].term = Term::Branch(f.params[2].vreg, 1, 4);
                f.blocks[exit as usize].term = Term::Ret0;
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
    /// captured only after the loop (a block the header cannot be reached from), and stays in memory when the
    /// capture may run before an iteration
    #[test]
    fn a_capture_after_the_loop_leaves_its_carried_field_promoted() {
        // the loop loads [p], and with `store` stores it back + 1; a call is given p in `capture_in`
        let carried = |capture_in: Option<usize>, store: bool| {
            let mut f = Func::new("carried".into(), 0);
            let (p, c, x, y) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([p, c]);
            f.mark(p, NOALIAS);
            f.set_deref(p, 8);
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(vec![Inst::Load(Mem::Int(8, false), x, p, 0), Inst::IBinI(IOp::Add, U64, y, x, 1)], 0);
            if store {
                f.blocks.at_mut(1).push(Inst::Store(Mem::Int(8, false), p, 0, y), 0);
            }
            f.blocks[1].term = Term::Branch(c, 1, 2);
            f.blocks[2].term = Term::Ret0;
            if let Some(b) = capture_in {
                let call = f.ops.call(Callee::Fn(7), [p], []);
                f.blocks.at_mut(b).push(call, 0);
            }
            f.verify().unwrap();
            f
        };
        let mut f = carried(Some(2), true);
        assert!(promote_loop_memory(&mut f), "a capture after the loop stopped the promotion");
        f.verify().unwrap();
        assert!(!f.blocks.insts(1).iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))), "the field stayed in memory: {:?}", f.blocks.insts(1));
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

    /// A parameter the loop never loads through keeps its accesses, and does not stop the next one
    #[test]
    fn a_parameter_only_stored_through_leaves_the_next_one_promoted() {
        let m = Mem::Int(8, false);
        let mut f = Func::new("stored_only".into(), 0);
        let [q, p, c, x, y] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([q, p, c]);
        for v in [q, p] {
            f.mark(v, NOALIAS);
            f.set_deref(v, 8);
        }
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::Load(m, x, p, 0), Inst::IBinI(IOp::Add, U64, y, x, 1), Inst::Store(m, p, 0, y), Inst::Store(m, q, 0, y),
        ], 0);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret0;
        f.verify().unwrap();
        assert!(promote_loop_memory(&mut f));
        f.verify().unwrap();
        let left: Vec<VReg> = f.blocks.insts(1).iter().filter_map(|i| match *i {
            Inst::Load(_, _, b, _) | Inst::Store(_, b, ..) => Some(b),
            _ => None,
        }).collect();
        assert_eq!(left, [q], "{}", f.dump());
    }

    #[test]
    fn private_field_borrow_reloads_only_on_normal_return() {
        let mut f = Func::new("borrowed".into(), 0);
        let (p, cond, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let slot = f.slot(8, 8);
        let m = Mem::Int(8, false);
        let callee = Callee::Fn(7);
        f.params.push(cond.into());
        for _ in 0..6 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(p, slot), Inst::Store(m, p, 0, cond)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::Load(m, x, p, 0), Inst::IBinI(IOp::Add, U64, x, x, 1), Inst::Store(m, p, 0, x)], 0);
        f.blocks[1].term = Term::Branch(cond, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![f.ops.call(callee.clone(), [p], [])], 0);
        f.blocks[2].term = Term::Invoke(3, 5);
        f.blocks[3].term = Term::Branch(cond, 1, 4);
        f.blocks[4].term = Term::Ret0;
        f.blocks[5].term = Term::Resume;
        assert!(!promote_loop_memory(&mut f), "opaque borrow could keep an alias");
        f.aux_mut().nocapture.push((callee.clone(), 0, false, None));

        // Two slots that each fit individually must share one loop budget.
        let mut two = f.clone();
        let second = two.slot(8, 8);
        let q = two.vreg(Cls::I);
        two.blocks.at_mut(0).extend([Inst::SlotAddr(q, second), Inst::Store(m, q, 0, cond)], 0);
        two.blocks.at_mut(1).extend([Inst::Load(m, x, q, 0), Inst::Store(m, q, 0, cond)], 0);
        two.aux_mut().nocapture.push((callee.clone(), 1, false, None));
        let call = f.ops.call(callee.clone(), [p, q], []);
        two.blocks.at_mut(2).set_insts(vec![call; 12], 0);
        assert!(promote_loop_memory(&mut two));
        two.verify().unwrap();
        assert_eq!(two.blocks.insts(1).iter().filter(|i| matches!(i, Inst::Store(..))).count(), 1);

        let mut many = f.clone();
        many.blocks.at_mut(2).set_insts(vec![many.ops.call(callee, [p], []); 25], 0);
        assert!(!promote_loop_memory(&mut many));
        assert!(promote_loop_memory(&mut f));
        f.verify().unwrap();
        assert!(!f.blocks.insts(1).iter().any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))));
        assert!(matches!(&f.blocks.insts(2)[..], [Inst::Store(..), any_call!()]));
        let Term::Invoke(normal, 5) = f.blocks[2].term else { panic!("unwind must see memory as the callee left it") };
        assert!(matches!(&f.blocks.insts(normal as usize)[..], [Inst::Load(..)]));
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
        f.set_params((0..params).map(VReg).collect::<Vec<_>>());
        f.set_rets([Cls::I]);
        for _ in 0..blocks { f.block(); }
        f
    }

    fn positions(f: &mut Func) {
        for bi in 0..f.blocks.len() { let mut b = f.blocks.at_mut(bi); b.set_all_pos(vec![123; b.insts().len()]); }
    }

    fn check(f: &Func) {
        f.verify().unwrap();
        for b in &f.blocks {
            assert_eq!(b.insts.len(), b.pos().len());
            assert!(b.pos().iter().all(|p| p == 123));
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
        for (&p, &x) in f.params.iter().zip(args) { values[p.vreg.0 as usize] = x; }
        let mut bi = 0;
        for _ in 0..64 {
            for i in f.blocks.insts(bi) {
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
                _ if let Some(v) = f.ops.as_ret(&f.blocks[bi].term) => return values[v[0].0 as usize],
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
        f.mark(leaf, NONNULL);
        for (v, _) in [next, back].into_iter().zip(marked).filter(|x| x.1) { f.mark(v, NONNULL); }
        f.blocks.at_mut(0).set_insts(vec![Inst::Load(Mem::Int(8, false), leaf, base, 0), Inst::Mov(p, leaf)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::IBin(IOp::Add, U64, next, p, step),
            Inst::IBinI(IOp::Add, U64, back, next, -4),
            Inst::Sel(selected, cond, back, leaf),
            Inst::Mov(p, selected),
            Inst::ICmpI(Cond::Ne, false, result, p, 0),
        ], 0);
        f.blocks[1].term = Term::Branch(cond, 1, 2);
        f.blocks[2].term = Term::Ret1(result);
        positions(&mut f);
        (f, result)
    }

    #[test]
    fn indexed_slot_forwarding_keeps_clobbered_addresses_and_values() {
        for (changed_index, aliased) in [(false, false), (true, false), (false, true)] {
            let mut f = Func::new("indexed_field".into(), 0);
            let slot = f.slot(16, 8);
            let [arg, condition, index, base, p, again, q, result] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([arg, condition]);
            f.push_ret(Cls::I);
            for _ in 0..3 { f.block(); }
            let mem = Mem::Int(8, false);
            f.blocks.at_mut(0).set_insts(vec![
                Inst::IBinI(IOp::And, U64, index, arg, 8), Inst::SlotAddr(base, slot),
                Inst::IBin(IOp::Add, U64, p, base, index), Inst::Store(mem, p, 0, arg),
            ], 0);
            f.blocks[0].term = Term::Branch(condition, 1, 2);
            if changed_index { f.blocks.at_mut(1).push(Inst::Iconst(index, 0), 0); }
            if aliased {
                f.blocks.at_mut(1).push(Inst::Store(Mem::Int(1, false), p, 0, condition), 0);
            }
            f.blocks[1].term = Term::Jump(2);
            f.blocks.at_mut(2).set_insts(vec![Inst::SlotAddr(again, slot), Inst::IBin(IOp::Add, U64, q, again, index), Inst::Load(mem, result, q, 0)], 0);
            f.blocks[2].term = Term::Ret1(result);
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
        assert_eq!(f.blocks.insts(1).last(), Some(&Inst::Iconst(result, 1)));
        check(&f);
    }

    /// Only in-bounds offsets keep a pointer non-null: one unmarked step (`wrapping_add`, an
    /// integer add) may reach 0, and so may a marked result with a second definition.
    #[test]
    fn nonnull_unmarked_pointer_arithmetic_stays_unknown() {
        for marked in [[false, false], [true, false], [false, true]] {
            let (mut f, _) = stepped_pointer(marked);
            assert!(!fold_nonnull(&mut f), "marks {marked:?}");
            assert!(matches!(f.blocks.insts(1).last(), Some(Inst::ICmpI(..))), "marks {marked:?}");
            check(&f);
        }
        let (mut f, _) = stepped_pointer([true, true]);
        let (step, next) = (VReg(1), VReg(5));
        f.blocks.at_mut(0).push(Inst::Mov(next, step), 123);
        assert!(!fold_nonnull(&mut f), "a second definition of a marked result");
        check(&f);
    }

    #[test]
    fn integer_add_and_nullable_def_stay_unknown() {
        for marked in [false, true] {
            let mut f = fixture(1, 4, 1);
            let (base, p, sum, result) = (VReg(0), VReg(1), VReg(2), VReg(3));
            let first = if marked {
                f.mark(p, NONNULL);
                vec![Inst::Load(Mem::Int(8, false), p, base, 0), Inst::Iconst(p, 0)]
            } else {
                vec![Inst::Iconst(p, 7)]
            };
            f.blocks.at_mut(0).set_insts(first, 0);
            f.blocks.at_mut(0).extend([Inst::IBinI(IOp::Add, U64, sum, p, 4), Inst::ICmpI(Cond::Ne, false, result, sum, 0)], 0);
            f.blocks[0].term = Term::Ret1(result);
            positions(&mut f);
            assert!(!fold_nonnull(&mut f));
            assert!(matches!(f.blocks.insts(0).last(), Some(Inst::ICmpI(..))));
            check(&f);
        }
    }

    #[test]
    fn nonnull_reaches_fixpoint_past_sixteen_sweeps() {
        let mut f = fixture(0, 23, 23);
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(VReg(0), 0)], 0);
        f.blocks[0].term = Term::Jump(21);
        for v in 1..=21 {
            let bi = 22 - v;
            f.blocks.at_mut(bi).set_insts(vec![Inst::Mov(VReg(v as u32), VReg(v as u32 - 1))], 0);
            f.blocks[bi].term = Term::Jump(if bi == 1 { 22 } else { bi as u32 - 1 });
        }
        f.blocks.at_mut(22).set_insts(vec![Inst::ICmpI(Cond::Ne, false, VReg(22), VReg(21), 0)], 0);
        f.blocks[22].term = Term::Ret1(VReg(22));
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
                f.mark(VReg(1), NONNULL);
                f.blocks.at_mut(0).set_insts(vec![leaf.clone(), Inst::IBinI(IOp::Add, U64, VReg(1), VReg(0), -4), Inst::ICmpI(Cond::Eq, false, VReg(2), VReg(1), 0)], 0);
                f.blocks[0].term = Term::Ret1(VReg(2));
                positions(&mut f);
                simplify_ic(&mut f, ic);
                assert_eq!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(..))), !ic);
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
                        f.blocks.at_mut(0).set_insts(vec![
                            Inst::ICmpI(Cond::Lt, false, c, a, 5),
                            Inst::Iconst(x1, k1),
                            Inst::Iconst(x2, k2),
                            Inst::Sel(sel, c, x1, x2),
                            Inst::IBinI(IOp::And, U64, low, sel, m),
                            Inst::ICmpI(cc, signed, d, low, k),
                        ], 0);
                        f.blocks[0].term = Term::Ret1(d);
                        positions(&mut f);
                        simplify_ic(&mut f, true);
                        for (arg, kv) in [(0, k1), (9, k2)] {
                            assert_eq!(eval(&f, &[arg]), cmp_i(cc, signed, kv & m, k) as i64, "({k1:#x} or {k2:#x}) & {m:#x} {cc:?} signed {signed} {k}, the {kv:#x} arm: {:?}", f.blocks.insts(0));
                        }
                    }
                }
            }
        }
    }

    fn phi_fixture(narrow: bool, cc: Cond, signed: bool, k: i64) -> Func {
        let mut f = fixture(2, 5, 4);
        f.blocks[0].term = Term::Branch(VReg(0), 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::Iconst(VReg(2), 255)], 0);
        f.blocks.at_mut(2).set_insts(vec![Inst::Iconst(VReg(2), 1)], 0);
        f.blocks[1].term = Term::Jump(3);
        f.blocks[2].term = Term::Jump(3);
        if narrow { f.blocks.at_mut(3).push(Inst::Conv(Conv::IntToInt(I8), VReg(3), VReg(2)), 0); }
        f.blocks.at_mut(3).push(Inst::ICmpI(cc, signed, VReg(4), if narrow { VReg(3) } else { VReg(2) }, k), 0);
        f.blocks[3].term = Term::Ret1(VReg(4));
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
                        assert_eq!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(..))), !ic);
                    }
                }
            }
        }
    }

    fn ordering_loop_fixture(narrow: bool) -> Func {
        let mut f = fixture(2, 8, 8);
        let [choice, count, ordering, narrowed, result, again, less, equal] = std::array::from_fn::<_, 8, _>(|i| VReg(i as u32));
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmpI(Cond::Lt, true, less, choice, 0)], 0);
        f.blocks[1].term = Term::Branch(less, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![Inst::Iconst(ordering, if narrow { 255 } else { -1 })], 0);
        f.blocks[2].term = Term::Jump(6);
        f.blocks.at_mut(3).set_insts(vec![Inst::ICmpI(Cond::Eq, true, equal, choice, 0)], 0);
        f.blocks[3].term = Term::Branch(equal, 4, 5);
        f.blocks.at_mut(4).set_insts(vec![Inst::Iconst(ordering, 0)], 0);
        f.blocks[4].term = Term::Jump(6);
        f.blocks.at_mut(5).set_insts(vec![Inst::Iconst(ordering, 1)], 0);
        f.blocks[5].term = Term::Jump(6);
        if narrow { f.blocks.at_mut(6).push(Inst::Conv(Conv::IntToInt(I8), narrowed, ordering), 0); }
        f.blocks.at_mut(6).extend([
            Inst::ICmpI(Cond::Eq, true, result, if narrow { narrowed } else { ordering }, 1),
            Inst::IBinI(IOp::Xor, U64, choice, choice, 1),
            Inst::IBinI(IOp::Sub, U64, count, count, 1),
            Inst::ICmpI(Cond::Ne, false, again, count, 0),
        ], 0);
        f.blocks[6].term = Term::Branch(again, 1, 7);
        f.blocks[7].term = Term::Ret1(result);
        positions(&mut f);
        f
    }

    fn has_ordering_compare(f: &Func) -> bool {
        f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(Cond::Eq, true, _, _, 1)))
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
            f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(value, 255)], 0);
            f.blocks[0].term = Term::Jump(1);
            if narrow { f.blocks.at_mut(1).push(Inst::Conv(Conv::IntToInt(I8), narrowed, value), 0); }
            f.blocks.at_mut(1).extend([
                Inst::ICmpI(Cond::Eq, true, result, if narrow { narrowed } else { value }, 1),
                Inst::IBinI(IOp::Sub, U64, count, count, 1),
                Inst::ICmpI(Cond::Ne, false, again, count, 0),
            ], 0);
            f.blocks[1].term = Term::Branch(again, 2, 3);
            f.blocks.at_mut(2).set_insts(vec![Inst::Iconst(value, 1)], 0);
            f.blocks[2].term = Term::Jump(1);
            f.blocks[3].term = Term::Ret1(result);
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
                0 => f.blocks.at_mut(1).insert(0, Inst::Iconst(VReg(2), -1), 0),
                1 => f.blocks.at_mut(6).push(Inst::Iconst(VReg(2), 1), 0),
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
        f.blocks.at_mut(0).push(Inst::Iconst(carried, 255), 0);
        for b in [2, 4, 5] { f.blocks.at_mut(b).set(0, Inst::Mov(VReg(2), carried)); }
        f.blocks.at_mut(6).push(Inst::Iconst(carried, 1), 0);
        positions(&mut f);
        let expected: Vec<_> = (1..=3).map(|n| eval(&f, &[0, n])).collect();
        simplify_ic(&mut f, true);
        assert!(has_ordering_compare(&f));
        assert_eq!((1..=3).map(|n| eval(&f, &[0, n])).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn phi_with_nonconstant_definition_is_untouched() {
        let mut f = phi_fixture(false, Cond::Eq, false, 1);
        f.blocks.at_mut(2).set(0, Inst::IBinI(IOp::Or, U64, VReg(2), VReg(1), 2));
        simplify_ic(&mut f, true);
        assert!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(..))));
        assert_eq!(eval(&f, &[0, 1]), 0);
    }

    #[test]
    fn phi_copies_and_narrowing_capture_the_old_value() {
        for narrow in [false, true] {
            let mut f = phi_fixture(false, Cond::Eq, true, 1);
            f.blocks.at_mut(3).set_insts(vec![
                if narrow { Inst::Conv(Conv::IntToInt(I8), VReg(3), VReg(2)) } else { Inst::Mov(VReg(3), VReg(2)) },
                Inst::Iconst(VReg(2), 1),
                Inst::ICmpI(Cond::Eq, true, VReg(4), VReg(3), 1),
            ], 0);
            if !narrow {
                // Make the copied value a multi-def phi too, with its last definition
                // still reading the original phi before it is overwritten.
                f.blocks.at_mut(3).insert(0, Inst::Iconst(VReg(3), -1), 0);
            }
            positions(&mut f);
            simplify_ic(&mut f, true);
            assert_eq!(eval(&f, &[0, 0]), 1);
            assert_eq!(eval(&f, &[1, 0]), 0);
            assert!(!f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(..))));
        }
    }

    #[test]
    fn phi_copy_depth_is_bounded() {
        let mut f = fixture(0, 6, 1);
        f.blocks.at_mut(0).push(Inst::Iconst(VReg(0), 1), 0);
        for v in 1..6 { f.blocks.at_mut(0).push(Inst::Mov(VReg(v), VReg(v - 1)), 0); }
        f.blocks[0].term = Term::Ret1(VReg(5));
        positions(&mut f);
        let mut defs = DefSites::default();
        defs.fill(6, &[0, 1, 2, 3, 4, 5].map(|k| (VReg(k), 0, k)));
        assert!(const_phi(&f, &defs, &[1; 6], VReg(4), 0));
        assert!(!const_phi(&f, &defs, &[1; 6], VReg(5), 0));
        check(&f);
    }

    fn conv_fixture(types: &[IntTy]) -> Func {
        let mut f = fixture(1, types.len() as u32 + 1, 1);
        for (i, &t) in types.iter().enumerate() {
            f.blocks.at_mut(0).push(Inst::Conv(Conv::IntToInt(t), VReg(i as u32 + 1), VReg(i as u32)), 0);
        }
        f.blocks[0].term = Term::Ret1(VReg(types.len() as u32));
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
                assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Conv(..))).count(), if ic { 1 } else { types.len() });
                assert_eq!([-1, 0, 255, 256, i64::MAX].iter().map(|&x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn widening_conversion_and_reassigned_source_are_preserved() {
        let mut f = conv_fixture(&[I8, I32]);
        simplify_ic(&mut f, true);
        assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Conv(..))).count(), 2);
        assert_eq!(eval(&f, &[255]), -1);

        let mut f = conv_fixture(&[I32, I8]);
        f.blocks.at_mut(0).insert(1, Inst::Iconst(VReg(0), 0), 0);
        positions(&mut f);
        simplify_ic(&mut f, true);
        assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Conv(..))).count(), 2);
        assert_eq!(eval(&f, &[258]), 2);
    }

    fn niche_fixture(op: IOp, cc: Cond, mask: i64) -> Func {
        let mut f = fixture(1, 4, 1);
        f.blocks.at_mut(0).set_insts(vec![
            Inst::IBinI(op, U64, VReg(1), VReg(0), if op == IOp::Add { -3 } else { 3 }),
            Inst::IBinI(IOp::And, U64, VReg(2), VReg(1), mask),
            Inst::ICmpI(cc, false, VReg(3), VReg(2), 0),
        ], 0);
        f.blocks[0].term = Term::Ret1(VReg(3));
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
                    assert!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::ICmpI(c, _, _, _, k) if *c == cc && *k == if ic { 3 } else { 0 })));
                    assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::IBinI(IOp::Add | IOp::Sub, ..))), !ic);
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
            if multi { f.blocks.at_mut(0).insert(1, Inst::IBinI(IOp::Add, U64, VReg(1), VReg(0), -5), 0); }
            positions(&mut f);
            let expected: Vec<_> = (0..8).map(|x| eval(&f, &[x])).collect();
            simplify_ic(&mut f, true);
            assert!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, ..))));
            assert_eq!((0..8).map(|x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn niche_captures_source_before_reassignment() {
        let mut f = niche_fixture(IOp::Add, Cond::Eq, 7);
        f.blocks.at_mut(0).insert(1, Inst::Iconst(VReg(0), 0), 0);
        positions(&mut f);
        simplify_ic(&mut f, true);
        assert_eq!(eval(&f, &[3]), 1);
        assert_eq!(eval(&f, &[4]), 0);
    }

    #[test]
    fn niche_signed_mask_and_truncating_subtraction() {
        for mask in [255, 511] {
            let mut f = niche_fixture(IOp::Add, Cond::Eq, mask);
            f.blocks.at_mut(0).set(0, Inst::IBinI(IOp::Add, I8, VReg(1), VReg(0), -255));
            f.blocks.at_mut(0).set(1, Inst::IBinI(IOp::And, if mask == 255 { I8 } else { U64 }, VReg(2), VReg(1), mask));
            let expected: Vec<_> = [-1, 0, 1, 255, 256, 511].iter().map(|&x| eval(&f, &[x])).collect();
            simplify_ic(&mut f, true);
            assert_eq!([-1, 0, 1, 255, 256, 511].iter().map(|&x| eval(&f, &[x])).collect::<Vec<_>>(), expected);
            assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, ..))), mask == 511);
        }
    }

    fn sink_fixture(load: bool) -> Func {
        let mut f = fixture(3, 4, 3);
        f.blocks.at_mut(0).set_insts(vec![if load { Inst::Load(Mem::Int(8, false), VReg(3), VReg(1), 8) } else { Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 4) }], 0);
        f.blocks[0].term = Term::Branch(VReg(0), 1, 2);
        f.blocks[1].term = Term::Ret1(VReg(3));
        f.blocks[2].term = Term::Ret1(VReg(2));
        positions(&mut f);
        f
    }

    #[test]
    fn sinks_loads_and_alu_to_the_using_successor() {
        for load in [false, true] {
            let mut f = sink_fixture(load);
            let inst = f.blocks.insts(0)[0].clone();
            assert!(sink_to_successor(&mut f));
            assert!(f.blocks.insts(0).is_empty());
            assert_eq!(f.blocks.insts(1), vec![inst]);
            assert!(f.blocks.insts(2).is_empty());
            check(&f);
        }
    }

    #[test]
    fn sinking_leaves_copies_in_place() {
        // an iterator `next`'s element copy before its guard: once inlined into a loop the
        // guard block must keep it (or threading rotates the loop away from loops.rs's shape)
        let mut f = sink_fixture(false);
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(VReg(3), VReg(2))], 0);
        positions(&mut f);
        assert!(!sink_to_successor(&mut f));
        assert_eq!(f.blocks.insts(0), vec![Inst::Mov(VReg(3), VReg(2))]);
        check(&f);
    }

    #[test]
    fn sinking_leaves_loop_header_loads_and_alu_in_place() {
        for load in [false, true] {
            let mut f = fixture(3, 4, 4);
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(sink_fixture(load).blocks.insts(0).to_vec(), 0);
            f.blocks[1].term = Term::Branch(VReg(0), 2, 3);
            f.blocks.at_mut(2).set_insts(vec![Inst::Store(Mem::Int(8, false), VReg(1), 0, VReg(3))], 0);
            f.blocks[2].term = Term::Jump(1);
            f.blocks[3].term = Term::Ret1(VReg(2));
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
            f.blocks.at_mut(3).set_insts(vec![Inst::Load(Mem::Int(8, false), VReg(3), VReg(1), 0)], 0);
            f.blocks[3].term = Term::Branch(VReg(0), if nested { 2 } else { 1 }, 4);
            f.blocks.at_mut(4).set_insts(vec![Inst::Store(Mem::Int(8, false), VReg(1), 0, VReg(3))], 0);
            f.blocks[4].term = if nested { Term::Jump(1) } else { Term::Ret1(VReg(2)) };
            f.blocks[5].term = Term::Ret1(VReg(2));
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
        f.blocks.at_mut(1).set_insts(vec![Inst::Load(Mem::Int(1, false), x, a, 0), Inst::ICmpI(Cond::Ne, false, more, count, 0)], 0);
        f.blocks[1].term = Term::Branch(more, 2, 4);
        f.blocks.set_term_pos(1, 123);
        f.blocks.at_mut(2).set_insts(vec![Inst::Load(Mem::Int(1, false), y, b, 0)], 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.at_mut(3).set_insts(vec![
            Inst::IBin(IOp::Add, IntTy { bits: 8, signed: false }, sum, x, y),
            Inst::Store(Mem::Int(1, false), out, 0, sum),
            Inst::IBinI(IOp::Add, U64, a, a, 1),
            Inst::IBinI(IOp::Add, U64, b, b, 1),
            Inst::IBinI(IOp::Add, U64, out, out, 1),
            Inst::IBinI(IOp::Sub, U64, count, count, 1),
        ], 0);
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret1(count);
        positions(&mut f);
        let header = f.blocks.insts(1).to_vec();
        assert!(sink_to_successor(&mut f));
        assert_eq!(f.blocks.insts(1), header);
        assert!(f.blocks.insts(2).is_empty()); // Same-depth body-to-body sinking remains enabled.
        let mut options = relax_session::Options::default();
        options.opt.push("-vecunroll".into()); // AArch64 pairs them
        assert!(crate::loops::vectorize_reductions(&options, &mut f));
        let wide = &f.blocks.iter().find(|b| b.insts.iter().any(|i| matches!(i, Inst::VX(VX::Add(VW::B), ..)))).unwrap().insts;
        assert_eq!(wide.iter().filter(|i| matches!(i, Inst::VLoad(..))).count(), 2);
        assert_eq!(wide.iter().filter(|i| matches!(i, Inst::VStore(..))).count(), 1);
        check(&f);
    }

    #[test]
    fn store_call_copy_and_atomics_block_load_sinking() {
        for effect in [
            Inst::Store(Mem::Int(8, false), VReg(1), 8, VReg(2)),
            OpPool::default().call(Callee::Fn(0), [], []),
            Inst::Copy(VReg(1), VReg(2), 8),
            Inst::AtomicLoad(Mem::Int(8, false), AtomOrd::Acquire, VReg(4), VReg(1)),
            Inst::AtomicStore(Mem::Int(8, false), AtomOrd::SeqCst, VReg(1), VReg(2)),
            Inst::Fence(AtomOrd::SeqCst, false),
        ] {
            let mut f = sink_fixture(true);
            f.vreg(Cls::I);
            f.blocks.at_mut(0).push(effect, 0);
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
                0 => f.blocks[2].term = Term::Ret1(VReg(3)),
                1 => f.blocks[2].term = Term::Jump(1),
                2 => f.blocks.at_mut(0).push(Inst::Mov(VReg(1), VReg(2)), 0),
                _ => f.blocks.at_mut(1).push(Inst::Iconst(VReg(3), 1), 0),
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
        f.blocks.at_mut(0).set_insts(vec![Inst::IBinI(IOp::Add, U64, VReg(2), VReg(1), 4)], 0);
        f.blocks[0].term = Term::Branch(VReg(0), 1, 3);
        f.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 8)], 0);
        f.blocks[1].term = Term::Jump(2);
        f.blocks[2].term = Term::Ret1(VReg(3));
        f.blocks[3].term = Term::Ret1(VReg(1));
        positions(&mut f);
        assert!(sink_to_successor(&mut f));
        assert_eq!(f.blocks.insts(1), vec![Inst::IBinI(IOp::Add, U64, VReg(2), VReg(1), 4)]);
        assert_eq!(f.blocks.insts(2), vec![Inst::IBinI(IOp::Add, U64, VReg(3), VReg(2), 8)]);
        assert_eq!(eval(&f, &[1, 7]), 19);
        check(&f);
    }

    #[test]
    fn sinking_switch() {
        for ic in [false, true] {
            let mut f = sink_fixture(true);
            simplify_ic(&mut f, ic);
            assert_eq!(f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Load(..))), !ic);
            assert_eq!(f.blocks.insts(1).iter().any(|i| matches!(i, Inst::Load(..))), ic);
        }
    }
}

#[cfg(test)]
mod narrow_store_tests {
    use super::*;

    fn fixture(m: Mem, loads: bool) -> (Func, VReg, VReg, VReg) {
        let mut f = Func::new("narrow_stores".into(), 0);
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        let b = f.vreg(Cls::I);
        let d = f.vreg(match m { Mem::F32 => Cls::F32, Mem::F64 => Cls::F64, _ => Cls::I });
        f.push_ret(f.cls(d));
        let sl = f.slot(16, 8);
        f.block();
        f.blocks.at_mut(0).push(Inst::SlotAddr(b, sl), 0);
        let n = mem_size(m);
        let mut values = Vec::new();
        for i in 0..n {
            let v = f.vreg(Cls::I);
            values.push(v);
            f.blocks.at_mut(0).push(if loads { Inst::Load(Mem::Int(1, false), v, p, 12 + i) } else { Inst::Iconst(v, -1 - i as i64) }, 0);
        }
        for i in (0..n).rev() {
            f.blocks.at_mut(0).push(Inst::Store(Mem::Int(1, false), b, 2 + i, values[i as usize]), 0);
        }
        f.blocks.at_mut(0).push(Inst::Load(m, d, b, 2), 0);
        let n = f.blocks.insts(0).len();
        f.blocks.at_mut(0).set_all_pos(vec![123; n]);
        f.blocks[0].term = Term::Ret1(d);
        (f, p, b, d)
    }

    fn check(f: &Func) {
        f.verify().unwrap();
        for b in &f.blocks {
            assert_eq!(b.insts.len(), b.pos().len());
            assert!(b.pos().iter().all(|p| p == 123));
        }
    }

    #[test]
    fn forwards_byte_loads() {
        for m in [Mem::Int(2, true), Mem::Int(4, false), Mem::Int(8, false), Mem::F32, Mem::F64] {
            let (mut f, p, _, d) = fixture(m, true);
            assert!(forward_narrow_stores(&mut f));
            assert!(matches!(f.blocks.insts(0).last(), Some(Inst::Load(mm, dd, pp, 12)) if (*mm, *dd, *pp) == (m, d, p)));
            assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Store(..))).count(), mem_size(m) as usize);
            check(&f);
        }
    }

    #[test]
    fn call_blocks_forwarding() {
        let (mut f, _, _, _) = fixture(Mem::Int(4, false), true);
        let at = f.blocks.insts(0).len() - 1;
        let call = f.ops.call(Callee::Fn(0), [], []);
        f.blocks.at_mut(0).insert(at, call, 123);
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
            for inst in f.blocks.insts(0) {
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
            assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::IBin(IOp::Or, ..))).count(), mem_size(m) as usize - 1);
            check(&f);
        }
    }

    #[test]
    fn forwards_from_single_predecessor_chain() {
        let (mut f, p, _, d) = fixture(Mem::Int(4, false), true);
        let tail = f.blocks.insts(0)[5..].to_vec();
        f.blocks.at_mut(0).truncate(5);
        f.block();
        f.blocks.at_mut(1).set_insts(tail, 123);
        f.blocks[1].term = Term::Ret1(d);
        f.blocks[0].term = Term::Branch(p, 1, 1);
        assert!(forward_narrow_stores(&mut f));
        assert!(matches!(f.blocks.insts(1).last(), Some(Inst::Load(Mem::Int(4, false), _, pp, 12)) if *pp == p));
        check(&f);
    }

    #[test]
    fn same_slot_and_outside_store_use_assembly() {
        for same_slot in [false, true] {
            let (mut f, p, b, _) = fixture(Mem::Int(4, false), true);
            if same_slot {
                f.params.clear();
                f.blocks.at_mut(0).insert(1, Inst::IBinI(IOp::Add, U64, p, b, 10), 123);
            } else {
                let at = f.blocks.insts(0).len() - 1;
                f.blocks.at_mut(0).insert(at, Inst::Store(Mem::Int(4, false), b, 8, p), 123);
            }
            assert!(forward_narrow_stores(&mut f));
            assert!(matches!(f.blocks.insts(0).last(), Some(Inst::Conv(..))));
            check(&f);
        }
    }

    #[test]
    fn redefined_value_or_base_blocks_forwarding() {
        for redefine_base in [false, true] {
            let (mut f, _, b, _) = fixture(Mem::Int(4, false), false);
            let v = if redefine_base { b } else {
                let Inst::Store(_, _, _, v) = f.blocks.insts(0)[5] else { panic!() };
                v
            };
            let at = f.blocks.insts(0).len() - 1;
            f.blocks.at_mut(0).insert(at, Inst::Iconst(v, 0), 123);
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
        f.blocks.at_mut(0).set_insts(vec![Inst::IBinI(IOp::Add, I64, v, v, 1); size], 0);
        if size != 0 { f.blocks.at_mut(0).set(0, Inst::Iconst(v, 1)); }
        f.blocks[0].term = Term::Ret0;
        f
    }

    fn caller() -> Func {
        let mut f = Func::new("caller".into(), 0);
        let cond = f.vreg(Cls::I);
        f.params.push(cond.into());
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).set_insts(vec![f.ops.call(Callee::Fn(1), [], [])], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![f.ops.call(Callee::Fn(2), [], [])], 0);
        f.blocks[1].term = Term::Branch(cond, 1, 2);
        f.blocks[2].term = Term::Ret0;
        f
    }

    fn one_call(id: u32) -> Func {
        let mut f = callee(0);
        let call = f.ops.call(Callee::Fn(id), [], []);
        f.blocks.at_mut(0).push(call, 0);
        f
    }

    fn two_calls(a: u32, b: u32) -> Func {
        let mut f = one_call(a);
        let call1 = f.ops.call(Callee::Fn(b), [], []);
        f.blocks.at_mut(0).push(call1, 0);
        f
    }

    #[test]
    fn streaming_forced_wrappers_keep_their_unwind_path() {
        let limits = InlineLimits::baseline_tiny();
        for (size, attrs, take) in [(36, ATTR_ALWAYS, true), (37, ATTR_ALWAYS, false), (36, ATTR_HINT, false)] {
            let mut wrapper = callee(size - 1);
            let call = wrapper.ops.call(Callee::Fn(2), [], []);
            wrapper.blocks.at_mut(0).push(call, 0);
            wrapper.block();
            wrapper.block();
            wrapper.blocks[0].term = Term::Invoke(1, 2);
            wrapper.blocks[1].term = Term::Ret0;
            wrapper.blocks[2].term = Term::Resume;
            assert_eq!(InlineLimits::tiny_callee(&wrapper, attrs), take);
            let get = |id: u32| (id == 1).then_some((&wrapper as *const Func, attrs));
            let mut f = one_call(1);
            let copied = inline_calls(&Default::default(), &mut f, 0, &get, &|_| false, &limits);
            assert_eq!(copied.as_slice(), if take { &[(1, RULE_ALWAYS)][..] } else { &[] });
            assert_eq!(f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..))), take);
            assert_eq!(f.blocks.iter().any(|b| matches!(b.term, Term::Resume)), take);
            f.verify().unwrap();
            wrapper.blocks[1].term = Term::Jump(0);
            assert!(!InlineLimits::tiny_callee(&wrapper, ATTR_ALWAYS));
            wrapper.blocks[1].term = Term::Jump(2);
            assert!(!InlineLimits::tiny_callee(&wrapper, ATTR_ALWAYS));
            wrapper.blocks[1].term = Term::Ret0;
            wrapper.blocks[0].term = Term::Jump(2);
            assert!(!InlineLimits::tiny_callee(&wrapper, ATTR_ALWAYS));
        }
        // Lowering makes the block that resumes first, and the pads that lead there behind it.
        let mut wrapper = one_call(2);
        for _ in 0..3 { wrapper.block(); }
        wrapper.blocks[0].term = Term::Invoke(3, 2);
        wrapper.blocks[1].term = Term::Resume;
        wrapper.blocks[2].term = Term::Jump(1);
        wrapper.blocks[3].term = Term::Ret0;
        assert!(InlineLimits::tiny_callee(&wrapper, ATTR_ALWAYS) && !InlineLimits::tiny_callee(&wrapper, ATTR_HINT));
        let get = |id: u32| (id == 1).then_some((&wrapper as *const Func, ATTR_ALWAYS));
        let mut f = one_call(1);
        assert_eq!(inline_calls(&Default::default(), &mut f, 0, &get, &|_| false, &limits).as_slice(), &[(1, RULE_ALWAYS)]);
        f.verify().unwrap();
        wrapper.blocks[1].term = Term::Jump(2);
        assert!(!InlineLimits::tiny_callee(&wrapper, ATTR_ALWAYS));
    }

    #[test]
    fn inline_context_limit_keeps_the_call_and_its_source_position() {
        let mut leaf = callee(1);
        leaf.aux_mut().inl.push((27, 35));
        leaf.aux_mut().inl_slots.push(3);
        leaf.blocks.at_mut(0).set_pos(0, pos_with_ctx(35, 1));
        let get = |_: u32| Some((&leaf as *const Func, ATTR_ALWAYS));
        for lim in [InlineLimits::baseline(), InlineLimits::tier1()] {
            let mut f = two_calls(1, 2);
            f.blocks.at_mut(0).set_all_pos(vec![9, 17]);
            let n = POS_CTX_LOST as usize - 3;
            f.aux_mut().inl.resize(n, (1, 2));
            f.aux_mut().inl_slots.resize(n, 4);
            f.aux_mut().inl_digest.resize(n, None);
            let took = inline_calls(&Default::default(), &mut f, 0, &get, &|_| false, &lim);
            assert_eq!(took.len(), 1);
            assert_eq!(f.aux().inl.len(), n + 2);
            assert!(f.blocks.iter().any(|b| b.pos().iter().any(|p| p == pos_with_ctx(35, POS_CTX_LOST - 1))));
            assert!(f.blocks.iter().any(|b| b.insts.iter().zip(b.pos()).any(|(i, p)|
                matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(_), .. })) && [9, 17].contains(&p))));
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
        assert!(!f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i, any_call!()))));
        f.verify().unwrap();
    }

    /// What an inlined body knew of a callee holds of every call to it in the host: a plain call
    /// that came in through a thunk, and one devirtualised once the flagged call itself is gone.
    #[test]
    fn inlining_keeps_result_buffer_callees_known() {
        let call = |flags| {
            let mut f = Func::new(String::new(), 0);
            let p = f.vreg(Cls::I);
            f.set_params([p]);
            let b = f.block();
            let i = f.ops.call_with(Callee::Fn(7), flags, &[p], &[]);
            fill(&mut f, b, vec![i], Term::Ret0);
            f
        };
        // 1: a thunk (its first argument is not said to be a result buffer), 2: a flagged call
        let bodies = [call(0), call(CALL_SRET)];
        let get = |id: u32| bodies.get((id as usize).wrapping_sub(1)).map(|f| (f as *const Func, ATTR_ALWAYS));
        let flags = |f: &Func| -> Vec<bool> { f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| f.ops.as_call(i)).map(|c| c.sret()).collect() };
        for lim in [InlineLimits::baseline(), InlineLimits::tier1()] {
            let host = |ids: &[u32]| {
                let mut f = Func::new(String::new(), 0);
                let p = f.vreg(Cls::I);
                f.set_params([p]);
                let b = f.block();
                let calls = ids.iter().map(|&id| f.ops.call(Callee::Fn(id), [p], [])).collect();
                fill(&mut f, b, calls, Term::Ret0);
                let done = inline_calls(&Default::default(), &mut f, 0, &get, &|_| true, &lim);
                assert_eq!(done.len(), ids.len());
                f.verify().unwrap();
                f
            };
            let f = host(&[1, 1]);
            assert_eq!((flags(&f), f.aux().sret_callees.len()), (vec![false; 2], 0));
            for ids in [[1, 2, 1], [2, 1, 1], [1, 1, 2]] {
                let f = host(&ids);
                assert_eq!((flags(&f), &f.aux().sret_callees[..]), (vec![true; 3], &[7][..]), "{ids:?}");
            }
            let mut f = host(&[2]);
            for bi in 0..f.blocks.len() {
                let mut b = f.blocks.at_mut(bi);
                b.retain(|_, i| !matches!(i, any_call!()));
                }
            let (p, t) = (f.params[0].vreg, f.vreg(Cls::I));
            let late = f.ops.call(Callee::Indirect(t), [p], []);
            f.blocks.at_mut(0).extend([Inst::FnAddr(t, 7), late], 0);
            relax_backend::passes::simplify(&Default::default(), &mut f, None, true, true);
            f.verify().unwrap();
            assert!(f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(7), .. }))));
            assert_eq!(flags(&f), [true]);
        }
    }

    fn cheap_callee(size: usize) -> Func {
        let mut f = callee(size);
        f.blocks.insts_mut(0).fill(Inst::Iconst(VReg(0), 1));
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
            let call = f.ops.call(Callee::Fn(1), [], []);
            f.blocks.at_mut(0).extend([Inst::Iconst(v, 1), call], 0);
        }
        f.blocks[0].term = Term::Ret0;
        let took = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None);
        assert_eq!(took.len(), 2000, "every site is inlined");
        f.verify().unwrap();
        let len: usize = f.blocks.iter().map(|b| b.insts.len()).sum();
        let held = f.blocks.heap_bytes();
        assert!(held <= 8 * 32 * len as u64, "{held} bytes held for {len} instructions");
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
        chain.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v, 1)], 0);
        chain.blocks[0].term = Term::Jump(1);
        chain.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, I64, v, v, 1); 6], 0);
        chain.blocks[1].term = Term::Branch(v, 1, 2);
        chain.blocks[2].term = Term::Ret0;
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
        assert_eq!(run(Some(InlineBounds { depth: 3, insts, dense: false, room: usize::MAX, straight: usize::MAX })), [2]);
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
        f.blocks.at_mut(0).clear();
        let call = f.ops.call(Callee::Fn(2), [], []);
        f.blocks.at_mut(1).replace(&vec![f.ops.call(Callee::Fn(1), [], []), call], &vec![0, 0]);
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
            f.blocks.at_mut(0).set_insts(vec![f.ops.call(Callee::Fn(1), [], [])], 0);
            f.blocks[0].term = Term::Invoke(1, 2);
            f.blocks.at_mut(1).set_insts(vec![f.ops.call(Callee::Fn(2), [], [])], 0);
            f.blocks[1].term = Term::Ret0;
            f.blocks.at_mut(2).set_insts(vec![f.ops.call(Callee::Fn(2), [], [])], 0);
            f.blocks[2].term = Term::Jump(3);
            f.blocks.at_mut(3).set_insts(vec![f.ops.call(Callee::Fn(3), [], [])], 0);
            f.blocks[3].term = Term::Resume;
            f
        };
        // Tier 1 (inline_calls_ordered): ok inlines drop_helper, neither pad1 nor pad2 inlines.
        let mut f = build();
        let took = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None);
        f.verify().unwrap();
        assert_eq!(took.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![2]);
        assert!(!f.blocks.insts(1).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(2), .. }))));
        assert!(f.blocks.insts(2).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(2), .. }))));
        assert!(f.blocks.insts(3).iter().any(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(3), .. }))));

        // Tier 0 (inline_calls_inner): same cold-pad chain guard.
        let mut f0 = build();
        let took0 = inline_calls(options, &mut f0, 0, &get, &|_| false, &InlineLimits::tier0(options));
        f0.verify().unwrap();
        assert_eq!(took0.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![2]);
        assert!(f0.blocks.insts(2).iter().any(|i| matches!(f0.ops.as_call(i), Some(CallRef { callee: Callee::Fn(2), .. }))));
        assert!(f0.blocks.insts(3).iter().any(|i| matches!(f0.ops.as_call(i), Some(CallRef { callee: Callee::Fn(3), .. }))));
    }

    #[test]
    fn inline_nested_cold_site_respects_growth_limit() {
        let options = &relax_session::Options::default();
        let make_link = |next_id: Option<u32>| {
            let mut f = callee(if next_id.is_some() { 11 } else { 12 });
            if let Some(nid) = next_id {
                f.blocks.at_mut(0).push(f.ops.call(Callee::Fn(nid), [], []), 0);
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
        cold_caller.blocks.at_mut(0).set_insts(vec![cold_caller.ops.call(Callee::Fn(1), [], [])], 0);
        cold_caller.blocks[0].term = Term::Ret0;
        let took_cold = inline_calls_ordered(options, &mut cold_caller, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
        cold_caller.verify().unwrap();
        assert_eq!(took_cold.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![1, 2]);

        // Loop caller with identical growth_limit: all 3 expand because loop_sites[bi] is true.
        let mut loop_caller = Func::new("loop_caller".into(), 0);
        let cond = loop_caller.vreg(Cls::I);
        loop_caller.params.push(cond.into());
        for _ in 0..3 { loop_caller.block(); }
        loop_caller.blocks[0].term = Term::Jump(1);
        loop_caller.blocks.at_mut(1).set_insts(vec![loop_caller.ops.call(Callee::Fn(1), [], [])], 0);
        loop_caller.blocks[1].term = Term::Branch(cond, 1, 2);
        loop_caller.blocks[2].term = Term::Ret0;
        let took_loop = inline_calls_ordered(options, &mut loop_caller, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
        loop_caller.verify().unwrap();
        assert_eq!(took_loop.iter().map(|&(id, _)| id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    /// `fn(len) { let mut i = 0; while i + 16 <= len { <work>; i += 16 } if len - i >= 8 { <tail> } }`
    fn counted_loop(work: usize) -> Func {
        let mut f = Func::new("counted".into(), 0);
        let len = f.vreg(Cls::I);
        f.params.push(len.into());
        let (i, t, c, r, c8, x) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..6 { f.block(); }
        let it = IntTy { bits: 64, signed: false };
        let mut set = |b: usize, insts: Vec<Inst>, term: Term| { f.blocks.at_mut(b).set_insts(insts, 0); f.blocks[b].term = term; };
        set(0, vec![Inst::Iconst(i, 0)], Term::Jump(1));
        set(1, vec![Inst::IBinI(IOp::Add, it, t, i, 16), Inst::ICmp(Cond::Le, false, c, t, len)], Term::Branch(c, 2, 3));
        let mut body: Vec<Inst> = (0..work).map(|_| Inst::IBin(IOp::Mul, it, x, x, len)).collect();
        body.push(Inst::IBinI(IOp::Add, it, i, i, 16));
        set(2, body, Term::Jump(1));
        set(3, vec![Inst::IBin(IOp::Sub, it, r, len, i), Inst::ICmpI(Cond::Ge, false, c8, r, 8)], Term::Branch(c8, 4, 5));
        let tail: Vec<Inst> = (0..work).map(|_| Inst::IBin(IOp::Xor, it, x, x, r)).collect();
        set(4, tail, Term::Ret0);
        set(5, vec![], Term::Ret0);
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
            c.blocks.at_mut(0).set_insts(match arg { Some(k) => vec![Inst::Iconst(a, k)], None => vec![] }, 0);
            if arg.is_none() { c.params.push(a.into()); }
            let call = c.ops.call(Callee::Fn(1), [a], []);
            c.blocks.at_mut(0).push(call, 0);
            c.blocks[0].term = Term::Ret0;
            c
        };
        let mut c = site(Some(4));
        assert_eq!(inline_calls_ordered(options, &mut c, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).len(), 1);
        c.verify().unwrap();
        let mut c = site(None);
        assert!(inline_calls_ordered(options, &mut c, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), None, None).is_empty());
    }

    /// The digest gate's contexts (gate.rs): an inline context records the digest of the body it
    /// took in, parallel to `inl_slots`, a nested inline's contexts included.
    #[test]
    fn inline_contexts_carry_their_bodies_digests() {
        let options = &relax_session::Options::default();
        let digested = |mut f: Func| {
            f.digest = Some(std::sync::Arc::new(f.lowering_digest()));
            f
        };
        let leaf = digested(callee(2));
        // a call it keeps (9 is never inlined)
        let mut calls = callee(2);
        calls.blocks.at_mut(0).set(1, calls.ops.call(Callee::Fn(9), [], []));
        let mut calls = digested(calls);
        // a loop: block 1 branches back to itself
        let mut looping = callee(2);
        looping.block();
        looping.block();
        looping.blocks[0].term = Term::Jump(1);
        looping.blocks[1].term = Term::Branch(VReg(0), 1, 2);
        looping.blocks[2].term = Term::Ret0;
        let looping = digested(looping);
        let mut middle = callee(3);
        let call = calls.ops.call(Callee::Fn(8), [], []);
        let call2 = calls.ops.call(Callee::Fn(6), [], []);
        middle.blocks.at_mut(0).set_insts(vec![middle.ops.call(Callee::Fn(7), [], []), call, call2], 0);
        let mut middle = digested(middle);
        let get = |id: u32| match id {
            7 => Some((&leaf as *const Func, ATTR_ALWAYS)),
            8 => Some((&calls as *const Func, ATTR_ALWAYS)),
            6 => Some((&looping as *const Func, ATTR_ALWAYS)),
            _ => None,
        };
        inline_calls(options, &mut middle, 1, &get, &|_| false, &InlineLimits::tier1());
        let d = |f: &Func| f.digest.clone();
        assert_eq!(middle.aux().inl_slots, vec![7, 8, 6], "{}", middle.dump());
        assert_eq!(middle.aux().inl_digest, vec![d(&leaf), d(&calls), d(&looping)], "each context: the digest of the body it took in");
        let mut outer = callee(1);
        outer.blocks.at_mut(0).set(0, outer.ops.call(Callee::Fn(2), [], []));
        let get = |id: u32| (id == 2).then_some((&middle as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(outer.aux().inl_slots, vec![2, 7, 8, 6]);
        assert_eq!(outer.aux().inl_digest, vec![d(&middle), d(&leaf), d(&calls), d(&looping)], "a nested inline keeps its contexts' digests");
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
            let call = f.ops.call(Callee::Fn(slots[1]), [], []);
            f.blocks.at_mut(0).set_insts(vec![
                Inst::Iconst(v, lit),
                Inst::Addr(v, relax_backend::rir::Sym { id: sym, off }),
                f.ops.call(Callee::Fn(slots[0]), [v], []),
                call,
            ], pos);
            f.blocks[0].term = Term::Ret0;
            f.mark(v, NOALIAS);
            f
        };
        let a = body([5, 6], 3, 0, 1, 0).lowering_digest();
        assert_eq!((a.slots.clone(), a.syms.clone()), (vec![5, 6], vec![3]));
        let renumbered = body([9, 10], 11, 0, 1, 0).lowering_digest();
        assert_eq!(a.raw, renumbered.raw, "renumbered slots and symbols: the same body");
        assert_eq!((renumbered.slots, renumbered.syms), (vec![9, 10], vec![11]));
        assert_eq!(a, body([5, 6], 3, 0, 1, 77).lowering_digest(), "positions are out");
        let mut withheld = body([5, 6], 3, 0, 1, 0);
        withheld.swap_withheld();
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
        middle.blocks.at_mut(0).set(0, middle.ops.call(Callee::Fn(7), [], []));
        let get = |id: u32| (id == 7).then_some((&leaf as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut middle, 1, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(middle.aux().inl_slots, vec![7]);
        let mut outer = callee(1);
        outer.blocks.at_mut(0).set(0, outer.ops.call(Callee::Fn(2), [], []));
        let get = |id: u32| (id == 2).then_some((&middle as *const Func, ATTR_ALWAYS));
        inline_calls(options, &mut outer, 0, &get, &|_| false, &InlineLimits::tier1());
        assert_eq!(outer.aux().inl_slots, vec![2, 7]);
        assert_ne!(outer.used_features & IrFeature::Int128.bit(), 0);
        assert_eq!(outer.aux().inl_slots.len(), outer.aux().inl.len());
        // An older copied body keeps its provenance after its source changes.
        middle.aux_mut().inl_slots.clear();
        assert_eq!(outer.aux().inl_slots, vec![2, 7]);
        let before = outer.clone();
        outer.fn_slots_mut(&mut |slot| *slot += 10);
        assert_eq!(outer.aux().inl_slots, vec![12, 17]);
        assert!(before.same_body_mapped(&mut |slot| slot + 10, &outer, &mut |slot| slot));
    }

    #[test]
    fn hot_nonleaf_and_exposed_calls() {
        let options = &relax_session::Options::default();
        let mut c = callee(30);
        c.blocks.at_mut(0).set(29, c.ops.call(Callee::Fn(3), [], []));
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
        c.blocks.at_mut(0).set(0, c.ops.call(Callee::Fn(2), [], []));
        let mut f = caller();
        let get = |id: u32| (id == 2).then_some((&c as *const Func, ATTR_ALWAYS));
        assert!(inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1()).is_empty());
        c.blocks.at_mut(0).set(0, Inst::Iconst(VReg(0), 1));
        c.blocks[0].term = Term::Unreachable;
        let get = |_: u32| Some((&c as *const Func, ATTR_ALWAYS));
        assert!(inline_calls(options, &mut f, 0, &get, &|_| false, &InlineLimits::tier1()).is_empty());
        c.blocks[0].term = Term::Ret0;
        c.params.push(VReg(0).into());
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
        let call = f.ops.call(Callee::Fn(2), [], []);
        f.blocks.at_mut(0).push(call, 0);
        f.blocks.at_mut(1).clear();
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
        c.params.push(VReg(0).into());
        c.push_ret(Cls::I);
        c.blocks[0].term = Term::Ret1(VReg(0));
        let mut f = caller();
        f.blocks.at_mut(0).clear();
        let result = f.vreg(Cls::I);
        f.blocks.at_mut(1).set(0, f.ops.call(Callee::Fn(2), [VReg(0)], [result]));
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
        c.blocks.at_mut(0).set(29, c.ops.call(Callee::Fn(99), [], []));
        let get = |id: u32| (id != 99).then_some((&c as *const Func, 0));
        let mut f = caller();
        f.blocks[1].term = Term::Jump(2);
        f.blocks.at_mut(2).set_insts(vec![f.ops.call(Callee::Fn(3), [], [])], 0);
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
        c.blocks.at_mut(0).set(29, c.ops.call(Callee::Fn(99), [], []));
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
    fn a_spent_room_still_takes_tiny_bodies_of_hot_sites() {
        let options = &relax_session::Options::default();
        let tiny = callee(INLINE_FREE_INSTS);
        let bigger = callee(INLINE_FREE_INSTS + 1);
        let mut calls = callee(12);
        calls.blocks.at_mut(0).push(calls.ops.call(Callee::Fn(9), [], []), 0);
        let mut recursive = callee(12);
        recursive.blocks.at_mut(0).push(recursive.ops.call(Callee::Fn(2), [], []), 0);
        // the loop's site takes a tiny body, the entry's none, and neither anything else
        for (c, expected) in [(&tiny, 1), (&calls, 1), (&bigger, 0), (&recursive, 0)] {
            let mut f = caller();
            let mut lim = InlineLimits::tier1();
            lim.bounds = Some(InlineBounds { depth: usize::MAX, insts: inst_count(&f), dense: false, room: 0, straight: usize::MAX });
            let get = |id: u32| (id != 9).then_some((c as *const Func, 0));
            let run = |f: &mut Func, freqs| inline_calls_ordered(options, f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, freqs, None);
            assert_eq!(run(&mut f, Some(&[0.01, 0.01, 0.01][..])).len(), expected);
            f.verify().unwrap();
            // a cold loop block takes nothing
            let mut f = caller();
            f.blocks[1].term = Term::Unreachable;
            assert!(run(&mut f, Some(&[0.01, 1.0, 0.0][..])).is_empty());
            // nor does a caller with registers up to the ceiling
            let mut f = caller();
            while f.vregs.len() < INLINE_TINY_VREGS { f.vreg(Cls::I); }
            assert!(run(&mut f, None).is_empty());
        }
        // all of them together stay within the shared allowance, over any number of rounds
        let mut f = caller();
        f.blocks.at_mut(1).set_insts(vec![f.ops.call(Callee::Fn(2), [], []); 200], 0);
        let mut lim = InlineLimits::tier1();
        let insts = inst_count(&f);
        lim.bounds = Some(InlineBounds { depth: usize::MAX, insts, dense: false, room: 0, straight: usize::MAX });
        let get = |_: u32| Some((&tiny as *const Func, 0));
        for _ in 0..3 {
            inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
            assert!(inst_count(&f) > insts && inst_count(&f) <= insts + lim.always_insts);
        }
        f.verify().unwrap();
        // forced bodies draw on that same allowance: what they are charged stays within it
        let get = |_: u32| Some((&tiny as *const Func, ATTR_ALWAYS));
        let mut f = caller();
        f.blocks.at_mut(1).set_insts(vec![f.ops.call(Callee::Fn(2), [], []); 200], 0);
        let took: usize = (0..3).map(|_| inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None).len()).sum();
        assert!(took > 1 && took * (inst_count(&tiny) - 3) <= lim.always_insts, "{took}");
        f.verify().unwrap();
        // so do wrappers that double their calls at every level: each one instruction past its
        // credit, or only the first
        for paid in [12, 1] {
            let bodies: Vec<_> = (1..=12).map(|id| {
                let mut c = two_calls(id + 1, id + 1);
                let v = c.vreg(Cls::I);
                if id <= paid { c.blocks.at_mut(0).push(Inst::Iconst(v, 1), 0); }
                c
            }).collect();
            let get = |id: u32| bodies.get(id as usize - 1).map(|c| (c as *const Func, 0));
            let mut f = one_call(1);
            let insts = inst_count(&f);
            lim.bounds = Some(InlineBounds { depth: usize::MAX, insts, dense: false, room: 0, straight: usize::MAX });
            for _ in 0..3 {
                let blocks = f.blocks.len();
                inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&vec![1.0; blocks]), None);
                assert!(inst_count(&f) > insts && inst_count(&f) <= insts + lim.always_insts, "{paid}: {}", inst_count(&f));
                assert!(f.vregs.len() <= INLINE_TINY_VREGS);
            }
            f.verify().unwrap();
        }
        // a bottom-up body too large for the allowance leaves the site to the snapshot body
        let mut f = caller();
        let insts = inst_count(&f);
        lim.bounds = Some(InlineBounds { depth: usize::MAX, insts, dense: false, room: 0, straight: usize::MAX });
        let get = |id: u32| (id == 2).then_some((&tiny as *const Func, 0));
        let prepared = |_: u32| Some((&bigger as *const Func, &tiny as *const Func));
        assert_eq!(inline_calls_ordered(options, &mut f, 0, &get, &prepared, &|_, _| false, &|_| false, &lim, None, None).len(), 1);
        assert_eq!(f.blocks.iter().flat_map(|b| b.insts).filter(|i| matches!(i, Inst::IBinI(..))).count(), INLINE_FREE_INSTS - 1);
        f.verify().unwrap();
    }

    #[test]
    fn actual_growth_stops_paid_inlining_before_net_budget_runs_out() {
        let options = &relax_session::Options::default();
        let c = callee(25);
        let get = |_: u32| Some((&c as *const Func, 0));
        let mut f = callee(0);
        f.blocks.at_mut(0).set_insts(vec![f.ops.call(Callee::Fn(1), [], []); 200], 0);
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
        f.blocks.at_mut(0).extend(vec![Inst::Iconst(v, 1); 8001], 0);
        let call = f.ops.call(Callee::Fn(3), [], []);
        f.blocks.at_mut(0).push(call, 0);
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
            let call1 = f.ops.call(Callee::Fn(id), [], []);
            f.blocks.at_mut(0).push(call1, 0);
            f
        };
        let wrappers = [wrapper(2), wrapper(3), wrapper(4), callee(4)];
        for attr in [0, ATTR_ALWAYS] {
            let get = |id: u32| Some((&wrappers[id as usize - 1] as *const Func, attr));
            for (depth, insts, expected) in [(3, 100, 3), (3, 8, 2), (3, 7, 1), (3, 4, 0), (4, 13, 4), (4, 12, 3)] {
                let mut f = one_call(1);
                let mut lim = InlineLimits::tier1();
                lim.bounds = Some(InlineBounds { depth, insts, dense: false, room: usize::MAX, straight: usize::MAX });
                let copies = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None);
                assert_eq!(copies.len(), expected, "depth {depth} insts {insts} attr {attr}");
                assert!(inst_count(&f) <= insts + 3 * copies.len());
                f.verify().unwrap();
            }
        }
    }

    /// Repeats the entry block of a straight-line body.
    fn loop_entry(f: &mut Func) {
        let v = f.vreg(Cls::I);
        f.block();
        f.blocks.at_mut(0).push(Inst::Iconst(v, 1), 0);
        f.blocks[0].term = Term::Branch(v, 0, 1);
        f.blocks[1].term = Term::Ret0;
    }

    /// A precompiled loop's one step stops at its register ceiling, whether the room or the forced
    /// allowance pays for it. Bounded whole-program builds have neither the ceiling nor the allowance.
    #[test]
    fn a_loop_step_stops_at_its_register_ceiling() {
        let options = &relax_session::Options::default();
        let taken_as = |regs: usize, room: usize, lto: bool, attrs: u8, compacted: bool| {
            let mut f = one_call(1);
            loop_entry(&mut f);
            while f.vregs.len() < 100 { f.vreg(Cls::I); }
            let mut step = callee(400);
            let priced = step.clone();
            while f.vregs.len() + step.vregs.len() < regs { step.vreg(Cls::I); }
            assert!(priced.vregs.len() < step.vregs.len());
            let prepared = |id: u32| (compacted && id == 1).then_some((&step as *const Func, &priced as *const Func));
            let get = |id: u32| (id == 1).then_some((&step as *const Func, attrs));
            let mut lim = InlineLimits::tier1();
            lim.lto = lto;
            lim.bounds = Some(InlineBounds { depth: usize::MAX, insts: inst_count(&f) + room, dense: false, room, straight: usize::MAX });
            let copies = inline_calls_ordered(options, &mut f, 0, &get, &prepared, &|_, _| true, &|_| false, &lim, None, None);
            f.verify().unwrap();
            copies
        };
        let taken = |regs, room, lto, attrs| taken_as(regs, room, lto, attrs, false);
        let hinted = ATTR_HINT | ATTR_SRC_HINT;
        // the room takes the 400 instructions, or only the allowance does
        for room in [1000, 100] {
            assert_eq!(taken(STEP_VREGS, room, false, hinted), [(1, RULE_SINGLE)], "room {room}");
            assert_eq!(taken(STEP_VREGS + 1, room, false, hinted), [], "room {room}");
            // priced on a prepared body of fewer registers, the copy still brings all of its own
            assert_eq!(taken_as(STEP_VREGS, room, false, hinted, true), [(1, RULE_SINGLE)], "room {room}");
            assert_eq!(taken_as(STEP_VREGS + 1, room, false, hinted, true), [], "room {room}");
        }
        assert_eq!(taken(STEP_VREGS + 1, 1000, true, hinted), [(1, RULE_SINGLE)]);
        assert_eq!(taken(STEP_VREGS, 100, true, hinted), []);
        // `#[inline(always)]` keeps the allowance it has without being the only call
        assert_eq!(taken(STEP_VREGS + 1, 100, false, ATTR_ALWAYS).len(), 1);
    }

    #[test]
    fn bounded_pass_keeps_large_copies_in_loops() {
        let options = &relax_session::Options::default();
        let calls = |n: usize| {
            let mut f = callee(20);
            let call = f.ops.call(Callee::Fn(9), [], []);
            f.blocks.at_mut(0).extend(vec![call; n], 0);
            f
        };
        let taken = |c: &Func, attrs, bounded: bool, looped: bool| {
            let get = |id: u32| (id == 1).then_some((c as *const Func, attrs));
            let mut f = one_call(1);
            if looped { loop_entry(&mut f); }
            let mut lim = InlineLimits::tier1();
            lim.bounds = bounded.then_some(InlineBounds { depth: usize::MAX, insts: 1000, dense: false, room: usize::MAX, straight: usize::MAX });
            let n = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None).len();
            f.verify().unwrap();
            n
        };
        let (fits, large) = (callee(STRAIGHT_INSTS), callee(STRAIGHT_HINT_INSTS + 1));
        assert_eq!(taken(&fits, 0, true, false), 1);
        assert_eq!(taken(&large, 0, true, false), 0);
        assert_eq!(taken(&large, ATTR_HINT, true, false), 0);
        // A loop, an explicit always and a live build keep the speed rules.
        assert_eq!(taken(&large, 0, true, true), 1);
        assert_eq!(taken(&large, ATTR_ALWAYS, true, false), 1);
        assert_eq!(taken(&large, 0, false, false), 1);
        // Calls weigh more than the one instruction they are.
        let many = STRAIGHT_HINT_INSTS / CALL_INSTS;
        assert_eq!(taken(&calls(1), ATTR_HINT, true, false), 1);
        assert_eq!(taken(&calls(many), ATTR_HINT, true, false), 0);
        assert_eq!(taken(&calls(many), ATTR_HINT, false, false), 1);
    }

    #[test]
    fn bounded_pass_copies_a_larger_drop_once() {
        let options = &relax_session::Options::default();
        let copies = |insts: usize, result: u8, bounded: bool, looped: bool| {
            let mut c = callee(insts);
            let p = c.vreg(Cls::I);
            c.set_params([p]);
            match result {
                1 => {
                    c.set_rets([Cls::I]);
                    c.blocks[0].term = Term::Ret1(VReg(0));
                }
                2 => c.set_sret(Some(p)),
                _ => (),
            }
            let get = |id: u32| (id == 1).then_some((&c as *const Func, 0));
            let mut f = callee(1);
            let r = f.vreg(Cls::I);
            let call = f.ops.call(Callee::Fn(1), [VReg(0)], if result == 1 { vec![r] } else { vec![] });
            f.blocks.at_mut(0).extend(vec![call; 8], 0);
            if looped { loop_entry(&mut f); }
            let mut lim = InlineLimits::tier1();
            lim.bounds = bounded.then_some(InlineBounds { depth: usize::MAX, insts: 10_000, dense: false, room: usize::MAX, straight: usize::MAX });
            let n = inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, None, None).len();
            f.verify().unwrap();
            n
        };
        for looped in [false, true] {
            assert_eq!(copies(CALL_SIZED_INSTS, 0, true, looped), 8);
            assert_eq!(copies(CALL_SIZED_INSTS + 1, 0, true, looped), 1);
            assert_eq!(copies(DROP_INSTS + 1, 0, true, looped), 0);
            // A result, in a register or in memory, folds; a live build keeps the speed rules.
            assert_eq!(copies(DROP_INSTS + 1, 1, true, looped), 8);
            assert_eq!(copies(DROP_INSTS + 1, 2, true, looped), 8);
            assert_eq!(copies(DROP_INSTS + 1, 0, false, looped), 8);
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
        f.blocks.at_mut(0).extend([
            Inst::Mov(v, v), Inst::Fconst(fp, 0, true), Inst::SlotAddr(v, slot),
            Inst::Addr(v, Sym { id: 0, off: 0 }), Inst::FnAddr(v, 9),
        ], 0);
        f.block();
        f.blocks.at_mut(1).set_insts(vec![Inst::IBinI(IOp::Add, I64, v, v, 1); 100], 0);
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
        let mut f = callee(2);
        let call = f.ops.call(Callee::Fn(9), [], []);
        f.blocks.at_mut(0).push(call, 0);
        assert_eq!(rustc_inline_cost(&f, 1), 5);
        let call1 = f.ops.call(Callee::Indirect(VReg(0)), [], []);
        f.blocks.at_mut(0).push(call1, 0);
        assert_eq!(rustc_inline_cost(&f, 1), 55); // 5 + 25 + 25; no bonus
    }

    #[test]
    fn rustc_cost_copy_cleanup_branch_and_unreachable() {
        let mut f = callee(1);
        let v = VReg(0);
        f.blocks.at_mut(0).push(Inst::Copy(v, v, INLINE_COPY_MAX as u32), 0);
        assert_eq!(rustc_inline_cost(&f, 1), 5);
        f.blocks.at_mut(0).push(Inst::Copy(v, v, INLINE_COPY_MAX as u32 + 1), 0);
        assert_eq!(rustc_inline_cost(&f, 1), 5);
        let call2 = f.ops.call(Callee::Host(Sym { id: 0, off: 0 }), [], []);
        f.blocks.at_mut(0).push(call2, 0);
        f.block();
        f.block();
        f.blocks[0].term = Term::Invoke(1, 2);
        f.blocks[1].term = Term::Ret0;
        f.blocks[2].term = Term::Resume;
        assert_eq!(rustc_inline_cost(&f, 1), 150); // 5 + 25 + 25 + 50 + 45
        f.blocks[0].term = Term::Branch(v, 1, 2);
        f.blocks[2].term = Term::Unreachable;
        assert_eq!(rustc_inline_cost(&f, 1), 55); // 5 + 25 + 25 + 5 - 5
        f.blocks.at_mut(0).clear();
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
        let mut ops = OpPool::default();
        fill(&mut f, 0, vec![ops.call(Callee::Fn(1), [], []); 4], Term::Jump(1));
        fill(&mut f, 1, vec![ops.call(Callee::Fn(2), [], []), ops.call(Callee::Fn(3), [], [])], Term::Ret0);
        let lim = InlineLimits { budget: 0, growth_limit: Some(10000), ..InlineLimits::tier1() };
        let mut stats = InlineStats::remarks();
        let took = inline_calls_ordered(&options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &lim, Some(&[2.0, 1.0]), Some(&mut stats));
        assert_eq!(took, [1, 1, 1, 1, 2].map(|id| (id, RULE_COST)));
        assert!(stats.remarks.iter().any(|r| (r.callee, r.why, r.a) == (3, WHY_FREE_SPENT, 0)));
        f.verify().unwrap();
    }

    #[test]
    fn cost_model_free_allowance_and_growth_limit() {
        let options = &relax_session::Options::default();
        let c = cheap_callee(1000);
        let get = |id| (id == 1).then_some((&c as *const Func, 0));
        let mut f = one_call(1);
        let call = f.blocks.insts(0)[0];
        f.blocks.at_mut(0).set_insts(vec![call; 5], 0);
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
        visitor.params.push(tag.into());
        for _ in 0..3 { visitor.block(); }
        visitor.blocks[0].term = Term::Branch(tag, 1, 2);
        // At this pipeline stage a match has branch arms. Each arm invokes
        // the monomorphized callback on a different operand.
        let mut ops = OpPool::default();
        fill(&mut visitor, 1, vec![ops.call(Callee::Fn(7), [VReg(0)], [])], Term::Jump(3));
        fill(&mut visitor, 2, vec![ops.call(Callee::Fn(7), [tag], [])], Term::Jump(3));
        visitor.blocks[3].term = Term::Ret0;
        let get = |id| (id == 2).then_some((&visitor as *const Func, ATTR_HINT | ATTR_CHAIN));
        for (single, expected) in [(true, vec![(2, RULE_CHAIN)]), (false, vec![])] {
            let mut f = caller();
            f.blocks.at_mut(1).set(0, f.ops.call(Callee::Fn(2), [f.params[0].vreg], []));
            let took = inline_calls_ordered(&relax_session::Options::default(), &mut f, 0, &get,
                &|_| None, &|_, _| single, &|_| false, &InlineLimits::tier1(), None, None);
            assert_eq!(took, expected, "single caller = {single}");
            let callbacks = f.blocks.iter().flat_map(|b| b.insts)
                .filter(|i| matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Fn(7), .. }))).count();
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
        first.extend(vec![original.ops.call(Callee::Fn(1), [], []); 200]);
        fill(&mut original, 0, first, Term::Jump(1));
        let last = original.ops.call(Callee::Fn(3), [], []);
        fill(&mut original, 2, vec![last], Term::Ret0);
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
        let rule = |c: &Func, depth, multi_depth| site_rule(options, c, 1, 0, 0, 0, false, false, true, false, depth, multi_depth, false, 0, &lim, &CalleeMeta::new(c));
        assert_eq!(rule(&c, HISTORY_DEPTH_LIMIT - 1, 0), Some(RULE_COST));
        assert_eq!(rule(&c, HISTORY_DEPTH_LIMIT, 0), None);
        c.blocks.at_mut(0).extend(vec![Inst::IBinI(IOp::Add, I64, VReg(0), VReg(0), 1); 6], 0);
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), Some(RULE_COST));
        c.blocks.at_mut(0).push(Inst::IBinI(IOp::Add, I64, VReg(0), VReg(0), 1), 0);
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT), Some(RULE_COST));
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), None);
        c.blocks.at_mut(0).pop();
        c.block();
        c.blocks[1].term = Term::Ret0;
        assert_eq!(rule(&c, 6, TOP_DOWN_DEPTH_LIMIT + 1), None);
    }

    #[test]
    fn xcrate_body_referenced_once_decides_as_same_crate() {
        // rust_tokenize: State::next (another crate, no #[inline], not a leaf, 96 insts) called only
        // from the bench loop: a call per token while a same-crate body inlines by the O3 hint
        let options = &relax_session::Options::default();
        let mut c = callee(96);
        let call = c.ops.call(Callee::Fn(3), [], []);
        c.blocks.at_mut(0).push(call, 0);
        let lim = InlineLimits::tier1();
        let rule = |single| site_rule(options, &c, 1, 0, 0, ATTR_XCRATE, true, true, false, single, 0, 0, false, 0, &lim, &CalleeMeta::new(&c));
        assert_eq!(rule(false), None);
        assert!(rule(true).is_some());
        // the same body under the A/B switch stays a call
        let off = &{ let mut o = relax_session::Options::default(); o.opt.push("-xcrate-single".into()); o };
        assert_eq!(site_rule(off, &c, 1, 0, 0, ATTR_XCRATE, true, true, false, true, 0, 0, false, 0, &lim, &CalleeMeta::new(&c)), None);
    }

    /// A cross-crate callee that is no leaf: `size` instructions, the last a call.
    fn xcrate_callee(size: usize) -> Func {
        let mut c = callee(size);
        c.blocks.at_mut(0).set(size - 1, c.ops.call(Callee::Fn(99), [], []));
        c
    }

    #[test]
    fn max_admitted_insts_follow_the_attributes() {
        let lim = InlineLimits::tier1();
        assert_eq!(max_admitted_insts_for(&lim, ATTR_XCRATE), 150);
        assert_eq!(max_admitted_insts_for(&lim, ATTR_HINT), 250);
    }

    #[test]
    fn xcrate_wall_holds_at_a_structurally_hot_site() {
        // structural frequencies call the loop hot: a cross-crate body over the leaf size stays a call
        let options = &relax_session::Options::default();
        let c = xcrate_callee(180);
        let get = |id: u32| (id == 2).then_some((&c as *const Func, ATTR_XCRATE));
        let mut f = caller();
        f.blocks.at_mut(0).clear();
        assert!(inline_calls_ordered(options, &mut f, 0, &get, &|_| None, &|_, _| false, &|_| false, &InlineLimits::tier1(), Some(&[0.01, 1.0, 0.0]), None).is_empty());
    }

    #[test]
    fn cost_model_depths_follow_inline_ancestry() {
        let options = &relax_session::Options::default();
        for (multi, expected) in [(false, 20), (true, 6)] {
            let callees: Vec<Func> = (1..=22).map(|id| {
                let mut c = cheap_callee(30);
                c.blocks.at_mut(0).set(29, c.ops.call(Callee::Fn(id + 1), [], []));
                if multi { c.blocks.at_mut(0).set(28, c.ops.call(Callee::Fn(99), [], [])); }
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
        f.set_params([p, c]);
        f.set_baseline(baseline);
        let mut addrs = Vec::new();
        for &(size, arg, ret) in slots {
            let s = f.slot(size, 8);
            f.slots[s as usize].set_arg(arg);
            f.slots[s as usize].set_ret(ret);
            f.slots[s as usize].set_born(true);
            addrs.push(f.vreg(Cls::I));
        }
        for _ in 0..3 {
            f.block();
        }
        f.blocks[0].term = Term::Jump(1);
        let insts = body(&mut f, &addrs, p);
        f.blocks.at_mut(1).set_insts(insts, 0);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret0;
        let (at, end, _) = slot_layout(&f, 0, true, true);
        (at, end)
    }

    #[test]
    fn slot_layout_shares_argument_copies_consumed_in_a_loop() {
        // `out.push(a); out.push(b)` in a loop: each copy is built, then owned by its call
        let body = |f: &mut Func, a: &[VReg], p: VReg| {
            let k = f.vreg(Cls::I);
            let call = f.ops.call(Callee::Fn(5), [p, a[1]], []);
            vec![
                Inst::Iconst(k, 1),
                Inst::SlotAddr(a[0], 0), Inst::Store(Mem::Int(8, false), a[0], 0, k), f.ops.call(Callee::Fn(5), [p, a[0]], []),
                Inst::SlotAddr(a[1], 1), Inst::Store(Mem::Int(8, false), a[1], 8, k), call,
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
        callee.params.push(p.into());
        callee.block();
        let call = callee.ops.call(Callee::Fn(4), [r], []);
        let call2 = callee.ops.call(Callee::Fn(5), [q], []);
        callee.blocks.at_mut(0).set_insts(vec![
            callee.ops.call(Callee::Fn(3), [p], [q]),
            Inst::SlotAddr(r, rs), call,
            call2,
        ], 0);
        callee.blocks[0].term = Term::Ret0;
        let mut f = Func::new("caller".into(), 0);
        let s = f.slot(16, 8);
        f.slots[s as usize].set_arg(true);
        f.slots[s as usize].set_born(true);
        let (a, k) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(k, 1), Inst::SlotAddr(a, s), Inst::Store(Mem::Int(8, false), a, 0, k),
            f.ops.call(Callee::Fn(1), [a], []),
        ], 0);
        f.blocks[0].term = Term::Ret0;
        inline_site(&mut f, 0, 3, &callee, &[a], &[], &|_| false);
        f.verify().unwrap();
        assert!(!f.slots[s as usize].arg());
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
        f.blocks.at_mut(0).set_insts(vec![
            Inst::Iconst(k, 3), Inst::SlotAddr(a, s0), Inst::Store(Mem::Int(8, false), a, 16, k),
            Inst::SlotAddr(b, s1), Inst::Copy(b, a, 128), Inst::Load(Mem::Int(8, false), x, b, 16),
        ], 0);
        f.blocks[0].term = Term::Ret1(x);
        let (at, end, _) = slot_layout(&f, 0, true, true);
        assert_eq!((at[0], end), (at[1], 128));
        // a partial copy (offset 8 into the destination) leaves them apart
        let off = f.vreg(Cls::I);
        f.blocks.at_mut(0).set(4, Inst::Copy(off, a, 16));
        f.blocks.at_mut(0).insert(4, Inst::IBinI(IOp::Add, U64, off, b, 8), 0);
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
            let call = f.ops.call(Callee::Fn(7), [a[1]], []);
            vec![
                Inst::SlotAddr(a[0], 0), f.ops.call(Callee::Fn(7), [a[0]], []), Inst::Load(Mem::Int(8, false), x, a[0], 0),
                Inst::SlotAddr(a[1], 1), call, Inst::Load(Mem::Int(8, false), y, a[1], 8),
            ]
        };
        let with_sret = |f: &mut Func, a: &[VReg], p: VReg| {
            let mut insts = body(f, a, p);
            for i in insts.iter_mut().filter(|i| matches!(i, any_call!())) { f.ops.set_call_flags(i, CALL_SRET); }
            insts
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
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    // single-definition constants (value, width): the divisors
    let mut fconst: Vec<Option<(f64, bool)>> = vec![None; nv];
    for b in &f.blocks {
        for i in b.insts {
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
        facts[p.vreg.0 as usize] = Some(FLOAT_UNKNOWN);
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
                for i in b.insts {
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
                    for_defs(&f.ops, i, |d| {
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
        for i in b.insts {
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
        seen[p.vreg.0 as usize] = true; // params: unknown
    }
    for b in &f.blocks {
        for i in b.insts {
            let (ok, k_) = match i {
                Inst::Fconst(_, bits, f64_) => {
                    let n = if *f64_ { !f64::from_bits(*bits).is_nan() } else { !f32::from_bits(*bits as u32).is_nan() };
                    (n, n)
                }
                Inst::Conv(Conv::IntToF(..), ..) => (true, false),
                Inst::Mov(..) | Inst::FUnary(FUn::Neg | FUn::Abs, ..) | Inst::FBin(FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..) => (true, false),
                _ => (false, false),
            };
            for_defs(&f.ops, i, |d| {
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
            for i in b.insts {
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
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() {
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
        f.set_params([p, c]);
        let (acc, k, x, y, z) = (f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F64));
        for _ in 0..3 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Fconst(acc, f64::INFINITY.to_bits(), true), Inst::Fconst(k, 0f64.to_bits(), true)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![
            Inst::Load(Mem::F64, x, p, 0),
            Inst::FBin(FOp::Min, true, acc, acc, x),
            Inst::FBin(FOp::Min, true, y, x, k),
            Inst::FBin(FOp::Min, true, z, k, x),
        ], 0);
        f.blocks[1].term = Term::Branch(c, 1, 2);
        f.blocks[2].term = Term::Ret0;
        let mut options = relax_session::Options::default();
        options.target = target.into();
        min_max_non_nan(&options, &mut f);
        (f.blocks.insts(1)[1..].to_vec(), [acc, k, x, y, z])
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
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let sl = |v: VReg| vs[v.0 as usize].0;
    // runtime-offset addresses: vreg -> slot
    let mut dynv = vec![NONE; nv];
    for _ in 0..3 {
        for b in &f.blocks {
            for i in b.insts {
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
            for_uses(&f.ops, i, |v| {
                let dv = dynv[v.0 as usize];
                if dv != NONE && !(copy_src && matches!(*i, Inst::Copy(_, s2, _) if s2 == v)) {
                    bad[dv as usize] = true;
                }
            });
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for v in &tu {
            if dynv[v.0 as usize] != NONE {
                bad[dynv[v.0 as usize] as usize] = true;
            }
        }
    }
    // the slot's constant-address uses must be what slot_scan follows, plus the IBin adds
    let mut const_ok = vec![true; ns];
    for b in &f.blocks {
        for i in b.insts {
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
                _ => for_uses(&f.ops, i, |v| {
                    if sl(v) != NONE {
                        const_ok[sl(v) as usize] = false;
                    }
                }),
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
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
        for i in b.insts {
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
    let p0 = f.blocks.pos(0).first().unwrap_or(f.blocks.term_pos(0));
    f.blocks.at_mut(0).splice(0..0, init, p0);
    for bi in 0..f.blocks.len() {
        if !f.blocks.insts(bi).iter().any(|i| matches!(*i, Inst::Load(_, _, base, _) | Inst::Store(_, base, _, _) | Inst::Copy(base, _, _) if sl(base) != NONE && ok[sl(base) as usize])) {
            continue;
        }
        let (old, oldp) = f.blocks.at_mut(bi).take();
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
                                            // not when the register was set again since
                                            let mut kept = true;
                                            for i in &ins[j + 1..copy_at] { for_defs(&f.ops, i, |d| kept &= d != v); }
                                            found = kept.then_some(v);
                                            break;
                                        }
                                        // another field of the source: no overlap, keep looking
                                        Inst::Store(m2, b2, o2, _) if sl(b2) == sl(s3) && {
                                            let o = at(b2) + o2 as i64;
                                            o + mem_size(m2) as i64 <= want || want + mem_size(m) as i64 <= o
                                        } => {}
                                        // a store into another known slot cannot touch the source
                                        Inst::Store(_, b2, ..) if sl(b2) != NONE && sl(b2) != sl(s3) => {}
                                        i if relax_backend::passes::is_mem_effect(&i) => break,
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
        f.blocks.at_mut(bi).replace(&ins, &pos);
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
        ndef[p.vreg.0 as usize] += 1;
        kval[p.vreg.0 as usize] = Some(None);
    }
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let c = if let Inst::Iconst(_, c) = *i { Some(c) } else { None };
            i.for_uses_defs(&f.ops, |u| nuse[u.0 as usize] += 1, |d| {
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
        term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            nuse[u.0 as usize] += 1;
        }
    }
    let single = |v: VReg| ndef[v.0 as usize] == 1 && def_at[v.0 as usize].0 != u32::MAX;
    let def = |f: &Func, v: VReg| -> Inst { let (b, k) = def_at[v.0 as usize]; f.blocks.insts(b as usize)[k as usize].clone() };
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
                let same = if single(n) || f.is_param(n) && ndef[n.0 as usize] == 1 {
                    true
                } else if sb as usize == bi && (sk as usize) < k {
                    !b.insts[sk as usize + 1..k].iter().any(|j| {
                        let mut w = false;
                        for_defs(&f.ops, j, |v| w |= v == n);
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
        f.blocks.at_mut(bi).set(k, i);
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
    let ordered = fold_ordering_tests(f);
    let nv = f.vregs.len();
    let mut defs = SmallSetDefs { head: vec![usize::MAX; nv], sites: Vec::with_capacity(nv) };
    for b in f.blocks.iter().rev() {
        for i in b.insts.iter().rev() {
            for_defs(&f.ops, i, |d| {
                let next = std::mem::replace(&mut defs.head[d.0 as usize], defs.sites.len());
                defs.sites.push((i, next));
            });
        }
    }
    // A parameter (also when redefined) has values no definition shows.
    for p in &f.params { defs.head[p.vreg.0 as usize] = usize::MAX; }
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
        f.blocks.at_mut(bi).set(k, i);
    }
    changed || ordered
}

/// The two integers a compare reads.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Outcomes {
    x: VReg,
    y: Result<VReg, i64>,
    /// None: an equality, which reads no sign
    signed: Option<bool>,
}

const ORDERS: [std::cmp::Ordering; 3] = [std::cmp::Ordering::Less, std::cmp::Ordering::Equal, std::cmp::Ordering::Greater];

impl Outcomes {
    fn of(i: &Inst) -> Option<(Cond, VReg, Outcomes)> {
        let (c, sg, d, x, y) = match *i {
            Inst::ICmp(c, sg, d, x, y) if x != y => (c, sg, d, x, Ok(y)),
            Inst::ICmpI(c, sg, d, x, k) => (c, sg, d, x, Err(k)),
            _ => return None,
        };
        Some((c, d, Outcomes { x, y, signed: (!matches!(c, Cond::Eq | Cond::Ne)).then_some(sg) }))
    }

    /// `c` of the same two operands, either way round, as a condition on these.
    fn same(&self, c: Cond, o: &Outcomes) -> Option<Cond> {
        if o.signed.is_some() && self.signed != o.signed { return None; }
        if (o.x, o.y) == (self.x, self.y) {
            Some(c)
        } else {
            (Ok(o.x) == self.y && o.y == Ok(self.x)).then(|| swap_cond(c))
        }
    }
}

/// Tests of an `Ordering` built from a compare of two integers read the compare: a binary search
/// makes `x.cmp(&key)` -1, 0 or 1 through two branches, then selects its new base on `== 1`, which
/// is `x > key`. From each branch on an integer compare the blocks after it are walked once per
/// outcome, with the constants each way sets, to the block all three reach. Every compare there of
/// values the outcome alone decides becomes one compare of the integers, or a constant. When
/// nothing the ways computed is read any more, the branch goes straight there.
fn fold_ordering_tests(f: &mut Func) -> bool {
    let candidates: Vec<u32> = (0..f.blocks.len()).filter(|&b| {
        let blk = f.blocks.at(b);
        let Term::Branch(c, t, e) = blk.term else { return false };
        let Some((.., first)) = blk.insts.iter().rev().take(4).filter_map(Outcomes::of).find(|(_, d, _)| *d == c) else { return false };
        // one way compares the two again
        t != e && [t, e].iter().any(|&s| matches!(f.blocks[s as usize].term, Term::Branch(..))
            && f.blocks.insts(s as usize).iter().take(8).filter_map(Outcomes::of)
                .any(|(.., o)| (o.x, o.y) == (first.x, first.y) || Ok(o.x) == first.y && o.y == Ok(first.x)))
    }).map(|b| b as u32).collect();
    if candidates.is_empty() { return false; }
    let ndef = def_counts(f);
    let mut consts: DenseVRegMap<i64> = DenseVRegMap::default();
    for i in f.blocks.iter().flat_map(|b| b.insts) {
        if let Inst::Iconst(d, k) = *i {
            if ndef[d.0 as usize] == 1 { consts.insert(d, k); }
        }
    }
    let reach = reachable(f);
    let preds = PredGraph::new(f, &reach);
    let mut changed = false;
    let mut joins = Vec::new();
    for h in candidates {
        if !reach[h as usize] { continue; }
        let Some((join, ways, base, mut envs)) = ordering_ways(f, h, &consts) else { continue };
        // no way in but from `h` (the function starts in block 0), and none back around it
        if !ways.iter().chain([&join]).all(|&b| b != 0 && preds[b as usize].iter().all(|p| *p == h || ways.contains(p))) { continue; }
        let mut edits = Vec::new();
        for (k, i) in f.blocks.insts(join as usize).iter().enumerate().take(16) {
            if let Some((_, d, o)) = Outcomes::of(i) {
                let known = |v: VReg| envs.iter().all(|e| lookup(e, &consts, v).is_some());
                if known(o.x) && o.y.map_or(true, known) && base.same(Cond::Eq, &o).is_none() {
                    let r: Vec<bool> = (0..3).map(|w| step_order(&base, ORDERS[w], &envs[w], &consts, i) == Some(Some((d, 1)))).collect();
                    let varies = |v: VReg| (1..3).any(|w| lookup(&envs[w], &consts, v) != lookup(&envs[0], &consts, v));
                    let cond = match r[..] {
                        [true, false, false] => Some(Cond::Lt),
                        [true, true, false] => Some(Cond::Le),
                        [false, true, false] => Some(Cond::Eq),
                        [true, false, true] => Some(Cond::Ne),
                        [false, false, true] => Some(Cond::Gt),
                        [false, true, true] => Some(Cond::Ge),
                        _ => None,
                    };
                    if varies(o.x) || o.y.is_ok_and(varies) {
                        let sg = base.signed.unwrap_or(false);
                        edits.push((k, match (cond, base.y) {
                            (Some(c), Ok(y)) => Inst::ICmp(c, sg, d, base.x, y),
                            (Some(c), Err(n)) => Inst::ICmpI(c, sg, d, base.x, n),
                            (None, _) => Inst::Iconst(d, r[0] as i64),
                        }));
                    }
                }
            }
            if !(0..3).all(|w| walk_inst(f, &base, ORDERS[w], &mut envs[w], &consts, i)) { break; }
        }
        for (k, i) in edits {
            f.blocks.at_mut(join as usize).set(k, i);
            changed = true;
        }
        joins.push((h, join, ways));
    }
    // the test's extension, then the tag's several definitions, then what those read
    if changed {
        dce(f);
        if live_dce(f) { dce(f); }
    }
    if joins.is_empty() { return changed; }
    let uses = crate::vectorize::use_counts(f);
    for (h, join, ways) in joins {
        // the blocks between compute only what they branch on
        let idle = ways.iter().all(|&b| {
            let blk = f.blocks.at(b as usize);
            blk.insts.iter().all(|i| matches!(blk.term, Term::Branch(c, ..)
                if uses[c.0 as usize] == 1 && Outcomes::of(i).is_some_and(|(_, d, _)| d == c)))
        });
        if idle && matches!(f.blocks[h as usize].term, Term::Branch(..)) {
            f.blocks[h as usize].term = Term::Jump(join);
            changed = true;
        }
    }
    changed
}

type OrderEnv = Vec<(VReg, Option<i64>)>;

/// The value of `v` on one way: as the way last set it (None: unknown), else a constant.
fn lookup(env: &OrderEnv, consts: &DenseVRegMap<i64>, v: VReg) -> Option<i64> {
    match env.iter().rev().find(|e| e.0 == v) {
        Some(e) => e.1,
        None => consts.get(v).copied(),
    }
}

/// What a single-result integer instruction sets on the way `order` takes: `Some(None)` for an
/// instruction it does not decide.
fn step_order(base: &Outcomes, order: std::cmp::Ordering, env: &OrderEnv, consts: &DenseVRegMap<i64>, i: &Inst) -> Option<Option<(VReg, i64)>> {
    let get = |v: VReg| lookup(env, consts, v);
    if let Some((c, d, o)) = Outcomes::of(i) {
        if let Some(c) = base.same(c, &o) { return Some(Some((d, cmp_i(c, true, order as i64, 0) as i64))); }
    }
    Some(match *i {
        Inst::Iconst(d, k) => Some((d, k)),
        Inst::Mov(d, x) => get(x).map(|x| (d, x)),
        Inst::Conv(Conv::IntToInt(it), d, x) => get(x).map(|x| (d, extend_const(x, it))),
        Inst::IBinI(op, it, d, x, k) if !matches!(op, IOp::Div | IOp::Rem) => get(x).and_then(|x| fold_ibin(op, it, x, k)).map(|x| (d, x)),
        Inst::Sel(d, c, a, b) => get(c).and_then(|c| get(if c != 0 { a } else { b })).map(|x| (d, x)),
        Inst::ICmpI(c, sg, d, x, k) => get(x).map(|x| (d, cmp_i(c, sg, x, k) as i64)),
        Inst::ICmp(c, sg, d, x, y) => get(x).zip(get(y)).map(|(x, y)| (d, cmp_i(c, sg, x, y) as i64)),
        _ => return None,
    })
}

/// Takes `i` into the way's values; false when it sets one of the compared operands.
fn walk_inst(f: &Func, base: &Outcomes, order: std::cmp::Ordering, env: &mut OrderEnv, consts: &DenseVRegMap<i64>, i: &Inst) -> bool {
    let set = step_order(base, order, env, consts, i).flatten();
    let mut kept = true;
    for_defs(&f.ops, i, |d| {
        kept &= d != base.x && Ok(d) != base.y;
        env.push((d, set.filter(|s| s.0 == d).map(|s| s.1)));
    });
    kept
}

/// From block `h`, which ends in a branch on an integer compare: the first block all three
/// outcomes reach, the blocks on the ways there, the compare, and what each way set.
fn ordering_ways(f: &Func, h: u32, consts: &DenseVRegMap<i64>) -> Option<(u32, Vec<u32>, Outcomes, [OrderEnv; 3])> {
    let blk = f.blocks.at(h as usize);
    let Term::Branch(c, ..) = blk.term else { return None };
    let at = blk.insts.iter().rposition(|i| Outcomes::of(i).is_some_and(|(_, d, _)| d == c))?;
    let (_, _, mut base) = Outcomes::of(&blk.insts[at])?;
    // an equality first: the sign is the other compare's
    if base.signed.is_none() {
        base.signed = blk.term.succs(&f.ops).find_map(|s| f.blocks.insts(s as usize).iter().take(8)
            .find_map(|i| Outcomes::of(i).filter(|(c, _, o)| Outcomes { signed: o.signed, ..base }.same(*c, o).is_some()).and_then(|(.., o)| o.signed)));
    }
    let mut envs: [OrderEnv; 3] = Default::default();
    let mut paths: [Vec<u32>; 3] = Default::default();
    for w in 0..3 {
        let env = &mut envs[w];
        for i in &blk.insts[at..] {
            if !walk_inst(f, &base, ORDERS[w], env, consts, i) { return None; }
        }
        let mut b = h;
        'way: for _ in 0..8 {
            let next = match f.blocks[b as usize].term {
                Term::Jump(t) => t,
                Term::Branch(c, t, e) => match lookup(env, consts, c) {
                    Some(c) => if c != 0 { t } else { e },
                    None => break,
                },
                _ => break,
            };
            if next == h || paths[w].contains(&next) { break; }
            paths[w].push(next);
            let insts = f.blocks.insts(next as usize);
            if insts.len() > 8 || !insts.iter().all(|i| step_order(&base, ORDERS[w], env, consts, i).is_some()) { break; }
            for i in insts {
                if !walk_inst(f, &base, ORDERS[w], env, consts, i) { break 'way; }
            }
            b = next;
        }
    }
    let join = *paths[0].iter().find(|b| paths[1].contains(b) && paths[2].contains(b))?;
    let mut ways = Vec::new();
    for w in 0..3 {
        let n = paths[w].iter().position(|&b| b == join)?;
        // only what the blocks before the join set
        let mut env = OrderEnv::default();
        for i in blk.insts[at..].iter().chain(paths[w][..n].iter().flat_map(|&b| f.blocks.insts(b as usize))) {
            if !walk_inst(f, &base, ORDERS[w], &mut env, consts, i) { return None; }
        }
        envs[w] = env;
        for &b in &paths[w][..n] {
            if !ways.contains(&b) { ways.push(b); }
        }
    }
    Some((join, ways, base, envs))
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
    let isint = |f: &Func, v: VReg| f.cls(v) == Cls::I;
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
            term_uses(&f.ops, &b.term, &mut tu);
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
                    _ => for_uses(&f.ops, i, |u| if isint(f, u) { need(u, ALL, &mut dem, &visited) }),
                }
            }
        }
    }
    let mut any = false;
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        for i in &mut *b.insts_mut() {
            let n = match *i {
                Inst::IBinI(IOp::And, it, d, x, k) if dem[d.0 as usize] & !(k as u64 & mask(it.bits)) == 0 => Inst::Mov(d, x),
                Inst::Conv(Conv::IntToInt(it), d, x) if f.vregs[x.0 as usize].cls() == Cls::I && dem[d.0 as usize] & !mask(it.bits) == 0 => Inst::Mov(d, x),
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
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        if !b.insts().iter().any(|i| matches!(i, Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, _, _, 1..=3)))
            || !b.insts().iter().any(|i| matches!(i, Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, ..))) {
            continue;
        }
        let mut versions = FxHashMap::<VReg, usize>::default();
        // v = ((root at version t) << shift) + disp.
        let mut exprs = FxHashMap::<VReg, (VReg, usize, u8, i64)>::default();
        let mut shifts = FxHashMap::default();
        for (k, inst) in b.insts_mut().iter_mut().enumerate() {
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
            for_defs(&f.ops, inst, |d| {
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
        for p in &f.params { defs[p.vreg.0 as usize] += 1; }
        for (bi, b) in f.blocks.iter().enumerate() {
            for i in b.insts {
                for_defs(&f.ops, i, |d| defs[d.0 as usize] += 1);
                if let Inst::IBinI(IOp::Shl, IntTy { bits: 64, .. }, d, r, sh @ 1..=63) = *i {
                    if let Some(site) = wanted.get_mut(&(r, sh as u8)) { site.get_or_insert((bi, d)); }
                }
            }
        }
        let mut dom = None;
        for (bi, k, r, sh, off) in missing {
            let Some((sb, scaled)) = wanted[&(r, sh)] else { continue };
            if bi == sb || defs[r.0 as usize] != 1 || defs[scaled.0 as usize] != 1 { continue; }
            if dom.get_or_insert_with(|| DomTree::build(f)).reaches_and_dominates(sb as u32, bi as u32) {
                let mut inst = f.blocks.inst_mut(bi, k);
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
    let mut changed = !opt_off(options, "-offbase") && fold_constant_bases(f);
    changed |= crate::loops::field_accesses_share_base(options, f);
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
        ndef[p.vreg.0 as usize] += 2;
    }
    let mut off_of: Vec<Option<(VReg, i64, u32, u32)>> = vec![None; nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::IBinI(IOp::Add, it, d, q, c) = *i {
                if it.bits == 64 && d != q {
                    off_of[d.0 as usize] = Some((q, c, bi as u32, k as u32));
                }
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for k in 0..f.blocks.insts(bi).len() {
            let base = match f.blocks.insts(bi)[k] {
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
                    for_defs(&f.ops, &f.blocks.insts(bi)[j], |v| hit |= v == q);
                    !hit
                });
            if !same {
                continue;
            }
            let fits = |o: i32| -> Option<i32> { i32::try_from(o as i64 + c).ok() };
            let n = match f.blocks.insts(bi)[k] {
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
                f.blocks.at_mut(bi).set(k, n);
                changed = true;
            }
        }
    }
    changed
}

/// `passes::rename` plus the backend-only indexed memory forms `addr_modes` makes (the passes
/// at the end of O3 run after it).
fn rename_operands(ops: &mut OpPool, i: &Inst, a: &dyn Fn(VReg) -> VReg) -> Inst {
    match *i {
        Inst::LoadX(m, d, b, x, sh, o) => Inst::LoadX(m, d, a(b), a(x), sh, o),
        Inst::StoreX(m, b, x, sh, o, v) => Inst::StoreX(m, a(b), a(x), sh, o, a(v)),
        Inst::VLoadX(d, b, x, sh, o) => Inst::VLoadX(d, a(b), a(x), sh, o),
        Inst::VStoreX(b, x, sh, o, v) => Inst::VStoreX(a(b), a(x), sh, o, a(v)),
        _ => rename(ops, i, a),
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
        ndef[p.vreg.0 as usize] += 2;
    }
    // single-def vreg -> (block, index) of its definition
    let mut def_at = vec![(u32::MAX, 0u32); nv];
    for (bi, b) in f.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            for_defs(&f.ops, i, |d| {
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
            if matches!(f.blocks.insts(db as usize)[di as usize], Inst::Iconst(..) | Inst::Fconst(..) | Inst::VConst(..) | Inst::Addr(..) | Inst::SlotAddr(..)) {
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
    let step = |ops: &OpPool, s: &mut [u64], bi: usize, k: usize, i: &Inst| {
        for_defs(ops, i, |d| {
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
                    bit_and_assign(&mut cur, &out[p as usize * w..][..w]);
                }
            }
            inn[bi * w..bi * w + w].copy_from_slice(&cur);
            for (k, i) in f.blocks.insts(bi).iter().enumerate() {
                step(&f.ops, &mut cur, bi, k, i);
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
            for_uses(&f.ops, i, |u| check(&cur, u, k));
            step(&f.ops, &mut cur, bi, k, i);
        }
        term_uses(&f.ops, &b.term, &mut uses);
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
        for k in 0..f.blocks.insts(bi).len() {
            let look = |u: VReg| -> VReg {
                let c = by_t[u.0 as usize];
                if c != NONE && ok[c as usize] && bit(&cur, c as usize) {
                    cand[c as usize].2
                } else {
                    u
                }
            };
            let n = if indexed { rename_operands(&mut f.ops, &f.blocks.insts(bi)[k], &look) } else { rename(&mut f.ops, &f.blocks.insts(bi)[k], &look) };
            if n != f.blocks.insts(bi)[k] {
                f.blocks.at_mut(bi).set(k, n);
                any = true;
            }
            step(&f.ops, &mut cur, bi, k, &f.blocks.insts(bi)[k]);
        }
        let mut t = f.blocks[bi].term.clone();
        t.vregs_mut(&mut f.ops, |v| {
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

// Without an edge-specific condition, every mode follows the same
// successors. Copy the first row in full and union any remaining rows.
fn slot_live_out(f: &Func, term: &Term, live_in: &[u64], out: &mut [u64]) {
    let width = out.len();
    let row = |t: u32| &live_in[t as usize * width..(t as usize + 1) * width];
    let mut succ = term.succs(&f.ops);
    let Some(first) = succ.next() else { out.fill(0); return };
    out.copy_from_slice(row(first));
    for t in succ {
        bit_or_assign(out, row(t));
    }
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
    if !writes.iter().zip(esc).any(|(&n, &escaped)| n != 0 && !escaped) { return false; }
    const NONE: u32 = u32::MAX;
    // per tracked slot: first bit, bytes per bit, bit count
    let mut guard = SlotOpt::take(f);
    let SlotOptScratch { base, gran, nbits, live_in, cur, reach, runs, dead_blk, removed, .. } = guard.get();
    reset_kept(base, ns, NONE);
    reset_kept(gran, ns, 1);
    reset_kept(nbits, ns, 0);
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
    let bits = |f: &Func, s2: u32, lo: i64, hi: i64| -> Option<((usize, usize), (usize, usize))> {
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
    let xfer = |f: &Func, live: &mut [u64], a: Acc| -> bool {
        let mut dead = false;
        if let Some((s2, lo, hi)) = a.wr {
            match bits(f, s2, lo, hi) {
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
            match bits(f, s2, lo, hi) {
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
    let total = nb.checked_mul(w).expect("liveness matrix size");
    let mut own = Vec::new();
    let live_in = zeroed_matrix(live_in, &mut own, total);
    reset_kept(cur, w, 0);
    ready_kept(removed);
    // per block its part of `accesses`
    reset_kept(runs, nb, (0, 0));
    let mut at = 0;
    for run in accesses.chunk_by(|x, y| x.0 == y.0) {
        runs[run[0].0 as usize] = (at, at + run.len() as u32);
        at += run.len() as u32;
    }
    // A block backwards, from what is live into its successors to what is live into it, in `cur`:
    // the dead stores on the way go to `removed`, last one first.
    let sweep = |f: &Func, bi: usize, live_in: &[u64], cur: &mut [u64], removed: &mut Vec<u32>| {
        slot_live_out(f, &f.blocks[bi].term, live_in, cur);
        removed.clear();
        let (from, to) = runs[bi];
        for &(_, k) in accesses[from as usize..to as usize].iter().rev() {
            if xfer(f, cur, acc(f, &f.blocks.insts(bi)[k as usize])) { removed.push(k); }
        }
    };
    let drop_dead = |f: &mut Func, bi: usize, removed: &[u32]| {
        let mut kills = removed.iter().rev().map(|&k| k as usize).peekable();
        f.blocks.at_mut(bi).retain(|k, _| kills.next_if_eq(&k).is_none());
    };
    let mut changed = false;
    if forward_only(f) {
        // every block comes before its successors: one sweep, last block first, is final
        reach_into(f, true, reach);
        for bi in (0..nb).rev() {
            if !reach[bi] { continue; }
            sweep(f, bi, live_in, cur, removed);
            // (the row is still zero)
            if cur.iter().any(|&x| x != 0) { live_in[bi * w..bi * w + w].copy_from_slice(cur); }
            if !removed.is_empty() {
                changed = true;
                drop_dead(f, bi, removed);
            }
        }
        return changed;
    }
    let (mut work, mut queued) = relax_backend::frame::reachable_rpo(f);
    let preds = relax_backend::regalloc::preds_of(f, &queued);
    reset_kept(dead_blk, nb, false);
    // A growing loop input must also refresh its predecessors' dead-store decisions,
    // even when a store there kills the newly live bytes.
    while let Some(b) = work.pop() {
        let bi = b as usize;
        queued[bi] = false;
        sweep(f, bi, live_in, cur, removed);
        dead_blk[bi] = !removed.is_empty();
        let row = &mut live_in[bi * w..bi * w + w];
        if row != cur.as_slice() {
            row.copy_from_slice(cur);
            for &p in &preds[bi] {
                if !queued[p as usize] {
                    queued[p as usize] = true;
                    work.push(p);
                }
            }
        }
    }
    // A block was last visited after its successors' last change: the sweep finds the same again.
    for bi in 0..nb {
        if !dead_blk[bi] { continue; }
        changed = true;
        sweep(f, bi, live_in, cur, removed);
        drop_dead(f, bi, removed);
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
    From(u8),
}

/// What is known of a SlotCond's value at a point, as the set of values it can have there: no path
/// gets there, false, true, either. The edge and instruction rules below are monotone in the order
/// UNREACHED < FALSE, TRUE < UNKNOWN (a larger fact never gives a smaller one), so the forward sweep
/// only ever raises a fact, each at most twice, and ends on any graph.
mod cond_fact {
    use super::CondEff;

    pub(super) const UNKNOWN: u8 = 0;
    pub(super) const FALSE: u8 = 1;
    pub(super) const TRUE: u8 = 2;
    pub(super) const UNREACHED: u8 = 3;

    /// Along a branch edge that says the value is `v`: the edge is not taken when it is the other one.
    #[inline]
    pub(super) fn on_edge(known: u8, v: u8) -> u8 {
        if known == UNKNOWN || known == v { v } else { UNREACHED }
    }

    /// Where two paths meet.
    #[inline]
    pub(super) fn join(a: u8, b: u8) -> u8 {
        match (a, b) { (UNREACHED, x) | (x, UNREACHED) => x, (x, y) if x == y => x, _ => UNKNOWN }
    }

    /// After an instruction that does `e` to condition `j`, from the facts before it.
    #[inline]
    pub(super) fn after(before: &[u8], j: usize, e: CondEff) -> u8 {
        match e {
            CondEff::Same => before[j],
            CondEff::Kill => UNKNOWN,
            CondEff::Set(b) => if b { TRUE } else { FALSE },
            CondEff::From(i) => before[i as usize],
        }
    }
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

const SLOT_CONDS: usize = 12;

/// The branch conditions of `f` coalesce_slot_copies follows (at most 12; branches `near` reads of
/// the slots it may join) and per block the one its branch tests. Drop flags: vregs defined only by integer constants. Slot integers: the branch
/// tests `ICmpI(Eq|Ne, c, x, k)` of `x = Load(Int)` from a tracked slot (`slot_of`: slot and offset
/// of an address vreg) in the same block, with no write of its bytes (`hits_write`) after the load; the
/// conditions on the slots copied into such a place are added (a copy carries the value). Per
/// block: (condition, whether its branch's taken edge is the condition being false). `consts`: the
/// constant each vreg is, filled in when there are conditions.
fn slot_conds(f: &Func, copies: &[(usize, usize)], slot_of: &dyn Fn(VReg) -> Option<(u32, i64)>, near: &mut dyn FnMut(usize) -> bool, hits_write: &dyn Fn(usize, usize, u32, i64, i64) -> bool,
              conds: &mut Vec<SlotCond>, branch: &mut Vec<Option<(u32, bool)>>, consts: &mut Vec<Option<i64>>, kind: &mut Vec<u8>, ndef: &mut Vec<u32>) {
    ready_kept(conds);
    reset_kept(branch, f.blocks.len(), None);
    if !f.blocks.headers().iter().any(|b| matches!(b.term, Term::Branch(_, t, e) if t != e)) { return; }
    let nv = f.vregs.len();
    // 0 no def, 1 constants only, 2 another def; definition sites
    reset_kept(kind, nv, 0);
    reset_kept(ndef, nv, 0);
    reset_kept(consts, nv, None);
    for p in &f.params {
        kind[p.vreg.0 as usize] = 2;
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            let c = match *i { Inst::Iconst(_, k) => Some(k), _ => None };
            for_defs(&f.ops, i, |d| {
                let d = d.0 as usize;
                kind[d] = if c.is_some() && kind[d] != 2 { 1 } else { 2 };
                ndef[d] += 1;
                consts[d] = if ndef[d] == 1 { c } else { None };
            });
        }
    }
    let add = |conds: &mut Vec<SlotCond>, c: SlotCond| -> Option<u32> {
        if let Some(j) = conds.iter().position(|x| *x == c) { return Some(j as u32); }
        if conds.len() >= SLOT_CONDS { return None; }
        conds.push(c);
        Some(conds.len() as u32 - 1)
    };
    for (bi, b) in f.blocks.iter().enumerate() {
        let Term::Branch(c, t, e) = b.term else { continue };
        if t == e { continue; }
        if kind[c.0 as usize] == 1 && f.cls(c) == Cls::I {
            if near(bi) { branch[bi] = add(conds, SlotCond::Flag(c)).map(|j| (j, false)); }
            continue;
        }
        if ndef[c.0 as usize] != 1 || !b.may_have(op::CMP) || !b.may_have(op::LOAD) {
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
        if !near(bi) { continue; }
        let off = at + o as i64;
        if (li + 1..b.insts.len()).any(|ii| hits_write(bi, ii, slot, off, size as i64)) {
            continue;
        }
        branch[bi] = add(conds, SlotCond::Slot { slot, off, size, signed, k }).map(|j| (j, ne));
    }
    // the same condition on the source of every copy that fills such a place
    let mut grew = conds.iter().any(|c| matches!(c, SlotCond::Slot { .. }));
    while grew && conds.len() < SLOT_CONDS {
        grew = false;
        for &(bi, ii) in copies {
            let Inst::Copy(d, s2, n) = f.blocks.insts(bi)[ii] else { unreachable!() };
            let (Some((ds, dat)), Some((ss, sat))) = (slot_of(d), slot_of(s2)) else { continue };
            for j in 0..conds.len() {
                if let SlotCond::Slot { slot, off, size, signed, k } = conds[j] {
                    if slot == ds && dat <= off && off + size as i64 <= dat + n as i64 {
                        let c = SlotCond::Slot { slot: ss, off: sat + (off - dat), size, signed, k };
                        if !conds.contains(&c) && add(conds, c).is_some() {
                            grew = true;
                        }
                    }
                }
            }
        }
    }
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
    let subslot = prefix && !relax_backend::stats::opt_env_off("-slotsub");
    let mut guard = None;
    let mut any = false;
    for _round in 0..8 {
        let ns = f.slots.len();
        if ns < 2 || (initial_scan.is_none() && !has_copy(f)) {
            return any;
        }
        if slotcoal_trace() && slotcoal_dump().is_some_and(|n| f.name().contains(n)) {
            eprintln!("slotcoal {}: round {} RIR\n{}", f.name(), _round, f.dump());
        }
        let fresh;
        let sc = match initial_scan.take() {
            Some(sc) => sc,
            None => { fresh = slot_scan(f); &fresh }
        };
        if sc.copies.is_empty() { return any; }
        let SlotOptScratch {
            sret_call, nc_only, tracked, selfs, cands, nc_rd, nc_wr, of_slot, base, gran, nbits, reach, cand_read, near_todo, seen: near_seen,
            conds, branch: branch_cond, consts, kind, ndef, known_in: fin, known_out: exits, order, all_true, events, starts, effects, written,
            tmp, effs, live_in, cur, dirty, bad, facts, used, move_to: to, dels, ..
        } = guard.get_or_insert_with(|| SlotOpt::take(f)).get();
        let vs = &sc.vs;
        let sl = |v: VReg| vs[v.0 as usize].0;
        // a result buffer written by one sret call and accessed otherwise only by loads, stores and
        // copies: tracked, with the call as a whole write
        reset_kept(sret_call, ns, (NONE, NONE));
        for s2 in 0..ns {
            if let Some((bi, ii)) = sc.ret_call[s2] {
                if bi == usize::MAX {
                    continue;
                }
                if let Some(call @ CallRef { callee: Callee::Fn(_), args, .. }) = f.ops.as_call(&f.blocks.insts(bi)[ii]) {
                    let ok = call.sret() && args.first().map_or(false, |a| vs[a.0 as usize] == (s2 as u32, 0)) && !args[1..].iter().any(|a| sl(*a) == s2 as u32);
                    if ok {
                        sret_call[s2] = (bi as u32, ii as u32);
                    }
                }
            }
        }
        // a slot whose address goes only to calls that keep no copy of it and do not return it
        // (`f.nocapture`: LLVM's nocapture from FunctionAttrs; reconcile's entries reached
        // Arc::drop_slow on the cold path of their `Option<Arc>` field): tracked, each such call
        // reading the bytes of the slot its access reads from where the slot is passed and maybe
        // writing those it writes (all of them, both ways, when its access is not known)
        let nocap_ext = |c: Callee, k: u32| f.nocapture_of(c, k as usize).find(|x| !x.2).map(|x| x.3);
        let nocap = |c: Callee, k: u32| nocap_ext(c, k).is_some();
        // A call's own memory, at the slot's start: the result buffer of a call returning in
        // memory (written whole, never read: it is uninitialised to the callee) and a by-value
        // argument copy lowering made for one call and nothing reads (the callee owns it: it reads
        // and may write all of it). Neither is reached through a kept pointer after the return
        // (rustc: indirect arguments and the indirect return place are `noalias
        // captures(address)`), as frame::slot_sets reads them. (read, write) byte ranges.
        // `out.push(entry)` hands the entry to an outlined push as such a copy (GAPB).
        let owned = |c: CallRef, k: u32, s2: usize, at: i64| -> Option<((i64, i64), (i64, i64))> {
            let size = f.slots[s2].size as i64;
            if at != 0 || relax_backend::stats::opt_env_off("-ownedslots") {
                return None;
            }
            if k == 0 && c.sret() && matches!(c.callee, Callee::Fn(_)) {
                return Some(((0, 0), (0, size)));
            }
            (f.slots[s2].arg() && sc.call_args[s2].len() == 1 && sc.reads[s2] == 0).then_some(((0, size), (0, size)))
        };
        let arg_at = |bi: usize, ii: usize, k: u32| -> i64 {
            match &f.blocks.insts(bi)[ii] { _ if let Some(CallRef { args, .. }) = f.ops.as_call(&f.blocks.insts(bi)[ii]) => vs[args[k as usize].0 as usize].1, _ => -1 }
        };
        ready_kept(nc_only).extend((0..ns).map(|s2| sc.esc[s2] && !sc.esc_other[s2] && sret_call[s2].0 == NONE
            && sc.call_args[s2].iter().all(|&(bi, ii, k)| matches!(f.ops.as_call(&f.blocks.insts(bi)[ii]), Some(c) if nocap(c.callee, k) || owned(c, k, s2, arg_at(bi, ii, k)).is_some()))));
        ready_kept(tracked).extend((0..ns).map(|s2| f.slots[s2].size > 0 && (!sc.esc[s2] || sret_call[s2].0 != NONE || nc_only[s2])));
        // copies that joined slots made into a slot's bytes onto themselves: gone
        ready_kept(selfs);
        for &(bi, ii) in &sc.copies {
            let Inst::Copy(d, src, _) = f.blocks.insts(bi)[ii] else { unreachable!() };
            if vs[d.0 as usize] == vs[src.0 as usize] { selfs.push((bi as u32, ii as u32)); }
        }
        if !selfs.is_empty() {
            for &(bi, ii) in selfs.iter().rev() {
                f.blocks.at_mut(bi as usize).remove(ii as usize);
            }
            any = true;
            continue;
        }
        ready_kept(cands);
        for &(bi, ii) in &sc.copies {
            let Inst::Copy(d, s, n) = f.blocks.insts(bi)[ii] else { unreachable!() };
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
            if (off == 0 || subslot) && off % i64::from(f.slots[small as usize].align().max(1)) == 0 {
                cands.push(CoalCand { bi: bi as u32, ii: ii as u32, bs, cs, small, large, off });
            }
        }
        if slotcoal_trace() {
            for (bi, b) in f.blocks.iter().enumerate() {
                for (ii, i) in b.insts.iter().enumerate() {
                    if let Inst::Copy(d, s2, n) = *i {
                        let (cs, bs) = (sl(d), sl(s2));
                        if cs == NONE || bs == NONE || cands.iter().any(|c| (c.bi as usize, c.ii as usize) == (bi, ii)) {
                            continue;
                        }
                        eprintln!("slotcoal {}: copy {}->{} ({} bytes of {}/{}, at {}/{}) not a candidate: tracked {}/{} escapes {}/{}", f.name(), bs, cs, n, f.slots[bs as usize].size, f.slots[cs as usize].size,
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
                                    _ => for_uses(&f.ops, i, |v| if sl(v) == e { u = true }),
                                }
                                u
                            });
                            eprintln!("slotcoal {}:   slot {} escapes at {:?}", f.name(), e, hit.map(|(bi, i)| format!("b{} {:?}", bi, i)));
                        }
                    }
                }
            }
        }
        if cands.is_empty() {
            return any;
        }
        // the tracked slots' bytes each nocapture call may read (`nc_rd`) and write (`nc_wr`)
        ready_kept(nc_rd);
        ready_kept(nc_wr);
        for s2 in 0..ns {
            if nc_only[s2] && tracked[s2] {
                for &(bi, ii, k) in &sc.call_args[s2] {
                    let Some(call @ CallRef { callee: c, args, .. }) = f.ops.as_call(&f.blocks.insts(bi)[ii]) else { continue };
                    let at = vs[args[k as usize].0 as usize].1;
                    let own = if nocap(c, k) { None } else { owned(call, k, s2, at) };
                    let (rd, wr) = match (own, nocap_ext(c, k).flatten()) {
                        (Some(own), _) => own,
                        (None, Some(e)) => ((e.read.0 as i64, e.read.1 as i64), (e.write.0 as i64, e.write.1 as i64)),
                        (None, None) => ((0, 0), (0, 0)),
                    };
                    let known = own.is_some() || nocap_ext(c, k).flatten().is_some();
                    for ((lo, hi), list) in [(rd, &mut *nc_rd), (wr, &mut *nc_wr)] {
                        let (lo, hi) = if !known { (0, i64::MAX) } else if lo == hi { continue } else { (at.saturating_add(lo), at.saturating_add(hi)) };
                        list.push((bi as u32, ii as u32, s2 as u32, lo, hi));
                    }
                }
            }
        }
        for list in [&mut *nc_rd, &mut *nc_wr] {
            list.sort_unstable();
            list.dedup();
        }
        // per slot the candidates it is in
        of_slot.reset(ns);
        for (k, c) in cands.iter().enumerate() {
            of_slot.push(c.bs as usize, k as u32);
            of_slot.push(c.cs as usize, k as u32);
        }
        let is_cand = |s: u32| !of_slot.is_empty(s as usize);
        // byte liveness of the candidates' slots (bits of up to 256 per slot, as dead_slot_stores;
        // the other tracked slots get no bits: only the candidates' bytes decide interference)
        reset_kept(base, ns, NONE);
        reset_kept(gran, ns, 1);
        reset_kept(nbits, ns, 0);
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
                _ if let Some(CallRef { args, .. }) = f.ops.as_call(i) => {
                    // A tracked result buffer is always argument zero.
                    let wr = args.first().and_then(|&arg| {
                        let s = sl(arg);
                        if s == NONE || sret_call[s as usize] != (bi as u32, ii as u32) { return None; }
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
        // no edge goes back: blocks are in flow order, and one sweep settles a dataflow
        let forward = forward_only(f);
        reach_into(f, forward, reach);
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
        let tr_slot = |v: VReg| { let s2 = sl(v); (s2 != NONE && tracked[s2 as usize]).then_some((s2, vs[v.0 as usize].1)) };
        // blocks reading a candidate slot, and whether one is a few blocks after a branch: only
        // branches near such reads are followed (the conditions are capped)
        reset_kept(cand_read, nb, false);
        for &(bi, ii) in &sc.accesses {
            let (bi, ii) = (bi as usize, ii as usize);
            if cand_read[bi] { continue; }
            let i = &f.blocks.insts(bi)[ii];
            let (rd, _) = acc(i, bi, ii);
            cand_read[bi] = rd.is_some_and(|r| is_cand(r.0)) || nc_at(nc_rd, i, bi, ii).iter().any(|r| is_cand(r.2));
        }
        let mut near = |bi: usize| -> bool {
            near_seen.reset(nb);
            ready_kept(near_todo).extend(f.blocks[bi].term.succs(&f.ops).map(|t| (t, 0)));
            let mut n = 0;
            while let Some((b, d)) = near_todo.pop() {
                if !near_seen.insert(b as usize) { continue; }
                n += 1;
                if cand_read[b as usize] { return true; }
                if d < 8 && n < 64 {
                    near_todo.extend(f.blocks[b as usize].term.succs(&f.ops).map(|t| (t, d + 1)));
                }
            }
            false
        };
        // whether instruction (bi, ii) may write any of `size` bytes of a slot
        let hits_write = |bi: usize, ii: usize, slot: u32, off: i64, size: i64| -> bool {
            let hit = |s2: u32, lo: i64, hi: i64| s2 == slot && (hi == i64::MAX || lo < off + size && off < hi);
            let i = &f.blocks.insts(bi)[ii];
            let (_, wr) = acc(i, bi, ii);
            wr.is_some_and(|(s2, lo, hi)| hit(s2, lo, hi)) || nc_at(nc_wr, i, bi, ii).iter().any(|&(_, _, s2, lo, hi)| hit(s2, lo, hi))
        };
        slot_conds(f, &sc.copies, &tr_slot, &mut near, &hits_write, conds, branch_cond, consts, kind, ndef);
        let nf = conds.len();
        let nm = 1 + 2 * nf;
        if slotcoal_trace() {
            let at: Vec<String> = branch_cond.iter().enumerate().filter_map(|(bi, c)| c.map(|(j, inv)| format!("b{}:{}{}", bi, if inv { "!" } else { "" }, j))).collect();
            eprintln!("slotcoal {}:   conditions {:?} at {}", f.name(), conds, at.join(" "));
        }
        // what instruction (bi, ii) does to condition j after it
        let effect = |bi: usize, ii: usize, j: usize| -> CondEff {
            let i = &f.blocks.insts(bi)[ii];
            match conds[j] {
                SlotCond::Flag(v) => {
                    let mut e = CondEff::Same;
                    for_defs(&f.ops, i, |d| if d == v { e = match *i { Inst::Iconst(_, k) => CondEff::Set(k != 0), _ => CondEff::Kill }; });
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
                                    conds.iter().position(|c| *c == SlotCond::Slot { slot: src, off: so, size, signed, k }).map_or(CondEff::Kill, |j| CondEff::From(j as u8))
                                }
                                _ => CondEff::Kill,
                            }
                        }
                        _ => {
                            if hits_write(bi, ii, slot, off, size as i64) { CondEff::Kill } else { CondEff::Same }
                        }
                    }
                }
            }
        };
        // forward: per block entry and condition, its known value (`cond_fact`)
        if forward { ready_kept(order).extend(0..nb as u32); } else { ready_kept(order).extend(relax_backend::frame::block_rpo(f)); }
        reset_kept(fin, if nf == 0 { 0 } else { nb }, [cond_fact::UNREACHED; SLOT_CONDS]);
        // Forward and backward dataflow revisit the same effects. Keep
        // only transfers that affect a candidate or change a path fact.
        ready_kept(events);
        ready_kept(starts);
        ready_kept(effects);
        reset_kept(written, w, 0);
        let preds = (nf > 0 || !forward).then(|| PredGraph::new(f, reset_kept(all_true, nb, true)));
        // Only a flag can change outside the scan's ordered memory accesses.
        let flags = conds.iter().any(|c| matches!(c, SlotCond::Flag(_)));
        let mut accesses = sc.accesses.iter().copied().peekable();
        for (bi, b) in f.blocks.iter().enumerate() {
            starts.push(events.len() as u32);
            let mut record = |ii: usize| {
                let i = &b.insts[ii];
                let (rd, wr) = acc(i, bi, ii);
                let mut relevant = rd.is_some_and(|r| is_cand(r.0))
                    || nc_at(nc_rd, i, bi, ii).iter().any(|r| is_cand(r.2));
                // Padding no instruction writes holds no value, so a read
                // of that padding never keeps a slot live.
                for (s, lo, hi) in wr.into_iter().chain(nc_at(nc_wr, i, bi, ii).iter().map(|r| (r.2, r.3, r.4))) {
                    if !is_cand(s) { continue; }
                    relevant = true;
                    let (x, y) = bits(s, lo, hi).map_or_else(|| whole(s), |(over, _)| over);
                    slot_set(written, x, y);
                }
                let start = effects.len();
                for j in 0..nf {
                    let e = effect(bi, ii, j);
                    if !matches!(e, CondEff::Same) { effects.push((j as u8, e)); }
                }
                if relevant || effects.len() != start {
                    events.push((ii as u32, start, effects.len()));
                }
            };
            if flags {
                for ii in 0..b.insts.len() { record(ii); }
            } else {
                while let Some((_, ii)) = accesses.next_if(|&(bb, _)| bb as usize == bi) {
                    record(ii as usize);
                }
            }
        }
        starts.push(events.len() as u32);
        let block_events = |bi: usize| &events[starts[bi] as usize..starts[bi + 1] as usize];
        let changes = |&(_, from, to): &(u32, usize, usize)| &effects[from..to];
        let apply = |st: &mut [u8; SLOT_CONDS], changes: &[(u8, CondEff)]| {
            if changes.is_empty() { return; }
            let before = *st;
            for &(j, e) in changes {
                st[j as usize] = cond_fact::after(&before, j as usize, e);
            }
        };
        if let (Some(preds), true) = (&preds, nf > 0) {
            reset_kept(exits, nb, None);
            let mut changed = true;
            while changed {
                changed = false;
                for &b in order.iter() {
                    let bi = b as usize;
                    let mut st = [if bi == 0 { cond_fact::UNKNOWN } else { cond_fact::UNREACHED }; SLOT_CONDS];
                    for p in preds[bi].iter().map(|&p| p as usize) {
                        let Some(ex) = &exits[p] else { continue };
                        let mut e = *ex;
                        if let (Some((j, inv)), Term::Branch(_, t, el)) = (branch_cond[p], &f.blocks[p].term) {
                            if t != el {
                                let v = if (*t as usize == bi) != inv { cond_fact::TRUE } else { cond_fact::FALSE };
                                e[j as usize] = cond_fact::on_edge(e[j as usize], v);
                            }
                        }
                        for j in 0..nf {
                            st[j] = cond_fact::join(st[j], e[j]);
                        }
                    }
                    if bi != 0 && st.iter().all(|&x| x == cond_fact::UNREACHED) && preds[bi].iter().all(|&p| exits[p as usize].is_none()) {
                        continue;
                    }
                    if fin[bi] != st || exits[bi].is_none() {
                        fin[bi] = st;
                        for ev in block_events(bi) { apply(&mut st, changes(ev)); }
                        exits[bi] = Some(st);
                        changed = true;
                    }
                }
            }
        }
        // a block's live-out per mode from its successors' live-in (`li`: nb * nm * w)
        let live_out = |li: &[u64], bi: usize, out: &mut [u64]| {
            let term = &f.blocks[bi].term;
            let fl = match *term { Term::Branch(_, t, e) if t != e => branch_cond[bi].map(|(j, inv)| if inv { (j, e, t) } else { (j, t, e) }), _ => None };
            let Some((j, t, e)) = fl else { return slot_live_out(f, term, li, out) };
            // The true edge says the condition is true, the other that it is false.
            let (yes, no) = (2 + 2 * j as usize, 1 + 2 * j as usize);
            let row = |b: u32, m: usize| {
                let from = (b as usize * nm + m) * w;
                &li[from..from + w]
            };
            for m in 0..nm {
                let o = &mut out[m * w..m * w + w];
                if m == yes {
                    o.copy_from_slice(row(t, m));
                } else if m == no {
                    o.copy_from_slice(row(e, m));
                } else {
                    let a = row(t, if m == 0 { yes } else { m });
                    let b = row(e, if m == 0 { no } else { m });
                    bit_or2(o, a, b);
                }
            }
        };
        // one instruction backwards on one live set (a copy reads the source bytes whose
        // destination bytes are live after it, when both are tracked at known offsets, byte
        // granular)
        let effect_of = |i: &Inst, bi: usize, ii: usize| {
            let mut bytes = None;
            if let Inst::Copy(d, s2v, n) = *i {
                if let (Some((ds, dat)), Some((ss, sat))) = (tr_slot(d), tr_slot(s2v)) {
                    let n = n as i64;
                    if gran[ds as usize] == 1 && gran[ss as usize] == 1 && nbits[ds as usize] > 0 && nbits[ss as usize] > 0 && dat >= 0 && sat >= 0
                        && dat + n <= f.slots[ds as usize].size as i64 && sat + n <= f.slots[ss as usize].size as i64 {
                        let (db, sb) = (base[ds as usize] as usize + dat as usize, base[ss as usize] as usize + sat as usize);
                        bytes = Some((db, sb, n as usize));
                    }
                }
            }
            (bytes, acc(i, bi, ii), nc_at(nc_rd, i, bi, ii))
        };
        let xfer_inst = |live: &mut [u64], (bytes, (rd, wr), ncr): (Option<(usize, usize, usize)>, _, &[NcRange])| {
            match bytes {
                Some((d, s, n)) => slot_transfer_copy(live, d, s, n),
                None => xfer(live, rd, wr),
            }
            for &(_, _, s2, lo, hi) in ncr { xfer(live, Some((s2, lo, hi)), None); }
        };
        // one instruction backwards in every mode: before it in mode m (nothing known, or
        // condition c has value v) the live set after it is the plain one cut by every
        // condition whose value after it follows from m and the instruction
        reset_kept(tmp, if nf == 0 { 0 } else { nm * w }, 0);
        reset_kept(effs, nf, CondEff::Same);
        let mut step = |cur: &mut [u64], i: &Inst, bi: usize, ii: usize, changes: &[(u8, CondEff)]| {
            let what = effect_of(i, bi, ii);
            if nf == 0 {
                xfer_inst(cur, what);
                return;
            }
            // (the usual case: the instruction leaves every condition as it is; each mode then
            // goes on from its own after-state)
            if changes.is_empty() {
                for m in 0..nm {
                    xfer_inst(&mut cur[m * w..m * w + w], what);
                }
                return;
            }
            effs.fill(CondEff::Same);
            for &(j, e) in changes { effs[j as usize] = e; }
            for m in 0..nm {
                let (mc, mv) = if m == 0 { (usize::MAX, false) } else { ((m - 1) / 2, (m - 1) % 2 == 1) };
                let t = &mut tmp[m * w..m * w + w];
                t.copy_from_slice(&cur[0..w]);
                for j in 0..nf {
                    let val = match effs[j] {
                        CondEff::Set(b) => Some(b),
                        CondEff::From(c) if c as usize == mc => Some(mv),
                        CondEff::Same if j == mc => Some(mv),
                        _ => None,
                    };
                    if let Some(v) = val {
                        let mm = if v { 2 + 2 * j } else { 1 + 2 * j };
                        bit_and_assign(t, &cur[mm * w..][..w]);
                    }
                }
            }
            for m in 0..nm {
                let t = &mut tmp[m * w..m * w + w];
                xfer_inst(t, what);
            }
            cur.copy_from_slice(tmp);
        };
        let total = nb.checked_mul(nm).and_then(|n| n.checked_mul(w)).expect("liveness matrix size");
        let mut own = Vec::new();
        let live_in = zeroed_matrix(live_in, &mut own, total);
        reset_kept(cur, nm * w, 0);
        ready_kept(dirty).extend_from_slice(reach);
        let mut changed = true;
        while changed {
            changed = false;
            for &b in order.iter().rev() {
                let bi = b as usize;
                if !std::mem::take(&mut dirty[bi]) { continue; }
                live_out(live_in, bi, cur);
                for ev in block_events(bi).iter().rev() {
                    let ii = ev.0 as usize;
                    step(cur, &f.blocks.insts(bi)[ii], bi, ii, changes(ev));
                }
                let row = &mut live_in[bi * nm * w..(bi + 1) * nm * w];
                if forward {
                    // (visited once: the row is still zero, and no block that is done reads it)
                    if cur.iter().any(|&x| x != 0) { row.copy_from_slice(cur); }
                    continue;
                }
                if *row != cur[..] {
                    row.copy_from_slice(cur);
                    let Some(preds) = &preds else { continue };
                    for &p in &preds[bi] {
                        if reach[p as usize] && !dirty[p as usize] { dirty[p as usize] = true; changed = true; }
                    }
                }
            }
        }
        // per candidate: interference found
        reset_kept(bad, cands.len(), false);
        // (trace: where each candidate first interfered)
        let mut bad_at: Vec<String> = if slotcoal_trace() { vec![String::new(); cands.len()] } else { Vec::new() };
        ready_kept(facts);
        for bi in 0..nb {
            if !reach[bi] || block_events(bi).is_empty() {
                continue;
            }
            live_out(live_in, bi, cur);
            // the conditions' known values after each instruction
            facts.clear();
            if nf > 0 {
                let mut st = fin[bi];
                for ev in block_events(bi) {
                    apply(&mut st, changes(ev));
                    facts.push(st);
                }
            }
            for (pos, ev) in block_events(bi).iter().enumerate().rev() {
                let ii = ev.0 as usize;
                let i = &f.blocks.insts(bi)[ii];
                let (_, wr) = acc(i, bi, ii);
                let ncw = nc_at(nc_wr, i, bi, ii);
                if wr.is_none() && ncw.is_empty() {
                    step(cur, i, bi, ii, changes(ev));
                    continue;
                }
                // the live set after the instruction, a word of it: plain liveness cut by each
                // condition's known value there
                let eff = |x: usize| {
                    let mut live = cur[x] & written[x];
                    if nf > 0 {
                        for (j, &k) in facts[pos][..nf].iter().enumerate() {
                            let m = match k { cond_fact::FALSE => 1 + 2 * j, cond_fact::TRUE => 2 + 2 * j, _ => continue };
                            live &= cur[m * w + x];
                        }
                    }
                    live
                };
                // a nocapture call may write any byte of its extent in the slots it is passed
                // `cur` is live after this instruction: a write of one candidate slot needs the
                // partner's same bytes dead here
                for (s2, lo, hi) in wr.into_iter().chain(ncw.iter().map(|r| (r.2, r.3, r.4))) {
                    for k in of_slot.iter(s2 as usize) {
                        let k = k as usize;
                        let c = cands[k];
                        if (c.bi as usize, c.ii as usize) == (bi, ii) || bad[k] {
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
                        let hit = slot_masks(start, end).any(|(x, m)| eff(x) & m != 0);
                        if hit {
                            bad[k] = true;
                            if slotcoal_trace() {
                                let (x, y) = whole(other);
                                let live: Vec<usize> = (x..y).filter(|&q| eff(q / 64) >> (q % 64) & 1 != 0).map(|q| (q - x) * gran[other as usize] as usize).collect();
                                bad_at[k] = format!(" at b{}#{} (write of {} [{}..{}) by {:?}{}); {} live bytes of {} there: {:?}", bi, ii, s2, lo, if hi == i64::MAX { -1 } else { hi }, f.blocks.insts(bi)[ii], if !ncw.is_empty() { ", a nocapture call" } else { "" }, live.len(), other, &live[..live.len().min(24)]);
                            }
                        }
                    }
                }
                step(cur, i, bi, ii, changes(ev));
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
            for &(ii, ..) in block_events(bi) {
                let ii = ii as usize;
                let i = &b.insts[ii];
                let is_copy = matches!(i, Inst::Copy(..));
                // (a copy between overlapping bytes is no valid RIR, also where nothing runs it)
                if !is_copy && !(reach[bi] && matches!(i, any_call!())) { continue; }
                let (rd, wr) = acc(i, bi, ii);
                let rds = rd.into_iter().chain(nc_at(nc_rd, i, bi, ii).iter().map(|r| (r.2, r.3, r.4)));
                let wrs = wr.into_iter().chain(nc_at(nc_wr, i, bi, ii).iter().map(|r| (r.2, r.3, r.4)));
                for (rs, rlo, rhi) in rds {
                    for (ws, wlo, whi) in wrs.clone() {
                        if rs == ws {
                            continue;
                        }
                        for k in of_slot.iter(rs as usize) {
                            let k = k as usize;
                            let c = cands[k];
                            if (c.bi as usize, c.ii as usize) == (bi, ii) || bad[k] || !((rs, ws) == (c.bs, c.cs) || (rs, ws) == (c.cs, c.bs)) {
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
            eprintln!("slotcoal {}: candidates {}", f.name(), cands.iter().zip(bad.iter()).map(|(c, &b)| format!("{}{}", label(c), if b { " interferes" } else { "" })).collect::<Vec<_>>().join(", "));
            if bad.iter().any(|&b| b) {
                eprintln!("slotcoal {}:   nocapture facts (callee, arg, returned, access): {:?}", f.name(), f.aux().nocapture);
            }
            for (k, w) in bad_at.iter().enumerate() {
                if !w.is_empty() {
                    eprintln!("slotcoal {}:   {} interferes{}", f.name(), label(&cands[k]), w);
                }
            }
        }
        if bad.iter().all(|&b| b) { return any; }
        // whether a slot is handed to a call returning in memory as its result buffer
        let sret_use = |f: &Func, s2: u32| sc.call_args[s2 as usize].iter().any(|&(bi, ii, k)| {
            k == 0 && matches!(f.ops.as_call(&f.blocks.insts(bi)[ii]), Some(c) if c.sret() && c.slot().is_some())
        });
        // join the first good candidate per slot pair (slots may sit in several candidates)
        reset_kept(used, ns, false);
        ready_kept(to).extend((0..ns as u32).map(|s| (s, 0)));
        ready_kept(dels);
        for (k, c) in cands.iter().enumerate() {
            let (from, into) = (c.small, c.large);
            if bad[k] || used[from as usize] || used[into as usize] {
                continue;
            }
            used[from as usize] = true;
            used[into as usize] = true;
            to[from as usize] = (into, c.off);
            let align = f.slots[into as usize].align().max(f.slots[from as usize].align());
            f.slots[into as usize].set_align(align);
            // The joined slot is a call's whole result buffer (`Slot::ret`: every call handed it as
            // one writes all of it) when one side was and the other is no call's partial one: a
            // call result moved on whole (`?` hands `rd(..)`'s result to `Try::branch` through
            // a by-value argument copy, the slot that stays) keeps the flag that spares a guarded
            // copy's slow call the flush of its result (sroa); a smaller result buffer that
            // becomes the start of a larger slot is written only in part by its call.
            let (fr, ir) = (f.slots[from as usize].ret(), f.slots[into as usize].ret());
            let ret = if f.slots[from as usize].size == f.slots[into as usize].size {
                (fr && (ir || !sret_use(f, into))) || (ir && !sret_use(f, from))
            } else {
                ir && !sret_use(f, from)
            };
            f.slots[into as usize].set_ret(ret);
            dels.push((c.bi, c.ii));
        }
        if dels.is_empty() {
            return any;
        }
        remove_sites(f, dels);
        for d in f.aux_if().into_iter().flat_map(|a| &mut a.dbg) {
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
        redirect_slot_addrs(f, |s| {
            let (into, off) = to[s as usize];
            (into != s).then_some((SlotDest::Local(into), off))
        });
        any = true;
    }
    any
}

fn copy_use_counts(f: &Func) -> Vec<u32> {
    let nv = f.vregs.len();
    let mut nuse = vec![0u32; nv];
    for b in &f.blocks {
        for i in b.insts {
            for_uses(&f.ops, i, |v| nuse[v.0 as usize] += 1);
        }
        b.term.for_uses(&f.ops, |v| nuse[v.0 as usize] += 1);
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
        let insts = f.blocks.insts(bi);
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
        let (old, pos) = f.blocks.at_mut(bi).take();
        let mut old = old.into_iter();
        let mut next = Vec::with_capacity(old.len());
        let mut positions = Vec::with_capacity(pos.len());
        let mut cursor = 0;
        for (start, st, src, so, dst, doff, bytes) in edits {
            next.extend(old.by_ref().take(start - cursor));
            positions.extend_from_slice(&pos[cursor..start]);
            let mut stores = Vec::new();
            for off in (0..bytes).step_by(16) {
                let v = f.vreg(Cls::V128);
                next.push(Inst::VLoad(v, src, so + off));
                stores.push(Inst::VStore(dst, doff + off, v));
                positions.push(pos[start]);
            }
            positions.resize(positions.len() + stores.len(), pos[st]);
            next.extend(stores);
            cursor = st + (st - start);
            old.by_ref().nth(cursor - start - 1);
        }
        next.extend(old);
        positions.extend_from_slice(&pos[cursor..]);
        f.blocks.at_mut(bi).replace(&next, &positions);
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
    // Both kinds of run need two writes in one block. A scalar or vector
    // store can contribute only after a load in that block.
    let mut blocks = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !b.may_have(op::COPY) && !(b.may_have(op::LOAD) && b.may_have(op::STORE)) { continue; }
        let (mut loaded, mut stores, mut copies) = (false, 0usize, 0usize);
        for i in b.insts {
            match i {
                Inst::Load(..) | Inst::VLoad(..) => loaded = true,
                Inst::Store(..) | Inst::VStore(..) if loaded => stores += 1,
                Inst::Copy(..) => copies += 1,
                _ => {}
            }
        }
        if stores + copies >= 2 { blocks.push((bi, stores >= 2, copies != 0)); }
    }
    if blocks.is_empty() { return false; }
    // slot_scan adds displacements along single-def chains, then adds a read's
    // offset and size (at most u32::MAX together). For extreme immediates,
    // give it the equivalent subtraction, which it treats as an opaque use.
    // Other slots and their runs can still be analysed normally.
    let safe_step = (i64::MAX as u64 - u64::from(u32::MAX)) / f.vregs.len().max(1) as u64;
    let extreme_add = |i: &Inst| matches!(i, Inst::IBinI(IOp::Add, _, _, _, k) if k.unsigned_abs() > safe_step);
    let fresh;
    let sc = if !f.slots.is_empty() && f.blocks.iter().any(|b| b.insts.iter().any(extreme_add)) {
        let mut scan_input = f.clone();
        scan_input.blocks.for_each_inst_mut(|i| if extreme_add(i) {
            if let Inst::IBinI(op, _, _, _, k) = i {
                *op = IOp::Sub;
                *k = k.wrapping_neg();
            }
        });
        fresh = slot_scan(&scan_input);
        &fresh
    } else if let Some(sc) = initial_scan {
        sc
    } else {
        fresh = slot_scan(f);
        &fresh
    };
    // Count uses once, just before the first edit, while all original loads remain.
    let mut nuse = None;
    // Fields copied as a mix of scalars and block copies into a stack slot. A 32-bit add
    // of a slot address is no address of that slot (slot_scan follows adds of any width).
    let mixed = !f.slots.is_empty() && (!relax_backend::stats::opt_env_off("-mixedptr") || f.slots.len() >= 2)
        && !relax_backend::stats::opt_env_off("-mixedcopy")
        && blocks.iter().any(|&(_, _, copy)| copy)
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
    // the block's loads: (index, base, offset, length)
    let mut ld: DenseVRegMap<(usize, VReg, i64, i64)> = DenseVRegMap::default();
    let mut pairs = Vec::new();
    for (bi, scalar, copy) in blocks {
        if mixed && copy && merge_mixed_copy_runs(f, bi, sc, &mut nuse) {
            // (the block's other runs wait for the next call: its instructions moved)
            any = true;
            continue;
        }
        // (store index, load index, src base, src off, dst base, dst off, len)
        if !scalar { continue; }
        pairs.clear();
        {
            let b = f.blocks.at(bi);
            ld.clear();
            for (ii, i) in b.insts.iter().enumerate() {
                let st = match *i {
                    Inst::Store(m, base, o, v) => Some((base, o as i64, mem_size(m) as i64, v)),
                    Inst::VStore(base, o, v) => Some((base, o as i64, vw(f, v), v)),
                    _ => None,
                };
                if let Some((db, dof, n, v)) = st {
                    if let Some(&(li, sb, sof, ln)) = ld.get(v) {
                        if ln == n && sb != db {
                            pairs.push((ii, li, sb, sof, db, dof, n));
                        }
                    }
                }
                match *i {
                    Inst::Load(m, d, base, o) => { ld.insert(d, (ii, base, o as i64, mem_size(m) as i64)); }
                    Inst::VLoad(d, base, o) => { ld.insert(d, (ii, base, o as i64, vw(f, d))); }
                    _ => for_defs(&f.ops, i, |d| { ld.remove(d); }),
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
            let b = f.blocks.at(bi);
            for ii in lo..=at {
                if stores.contains(&ii) || loads.contains(&ii) {
                    continue;
                }
                let i = &b.insts[ii];
                let mut redef = false;
                for_defs(&f.ops, i, |d| redef |= d == sb || d == db);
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
            let nuse = nuse.get_or_insert_with(|| copy_use_counts(f));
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
        let (old_i, old_p) = f.blocks.at_mut(bi).take();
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
        f.blocks.at_mut(bi).replace(&ni, &if had_pos { np } else { Vec::new() });
        any = true;
    }
    any
}

/// Merge contiguous scalar and block copies into a private destination. A source may be a
/// slot or a pointer whose root stays invariant until the last piece. Slot-to-slot runs
/// must fill the destination. Only pointer sources can fill a subslot payload.
fn merge_mixed_copy_runs(f: &mut Func, bi: usize, sc: &SlotScan, nuse: &mut Option<Vec<u32>>) -> bool {
    const NONE: u32 = u32::MAX;
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum SrcKey { Slot(u32), Ptr(u32) }
    struct Seg { at: usize, load: Option<usize>, src: SrcKey, so: i64, sb: u32, dof: i64, delta: i64, end: i64 }
    let allow_ptr = !relax_backend::stats::opt_env_off("-mixedptr");
    let place = |v: VReg| -> (u32, i64) { sc.vs.get(v.0 as usize).copied().unwrap_or((NONE, 0)) };
    let vw = |v: VReg| vec_bytes(&f.vregs, v);
    let mut segs: Vec<Seg> = Vec::new();
    let b = f.blocks.at(bi);
    if !b.insts.iter().any(|i| matches!(*i, Inst::Copy(d, ..) if
        place(d).0 != NONE && !sc.esc[place(d).0 as usize])) { return false; }
    let mut blk_defs: FxHashMap<u32, u32> = FxHashMap::default();
    for i in b.insts {
        for_defs(&f.ops, i, |d| *blk_defs.entry(d.0).or_default() += 1);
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
        for_defs(&f.ops, i, |d| { ld.remove(&d.0); });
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
        for_defs(&f.ops, i, |d| { seen_def.insert(d.0); });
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
                for_defs(&f.ops, i, |d| hit |= d.0 == root);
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
        let nuse = nuse.get_or_insert_with(|| copy_use_counts(f));
        drop.extend(r.iter().filter_map(|s| s.load).filter(|&li| {
            matches!(b.insts[li], Inst::Load(_, v, ..) | Inst::VLoad(v, ..) if nuse[v.0 as usize] == 1)
        }));
        edits.insert(at, (src, so, sb, dof, len));
    }
    if edits.is_empty() {
        return false;
    }
    let (old_i, old_p) = f.blocks.at_mut(bi).take();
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
    f.blocks.at_mut(bi).replace(&ni, &if had_pos { np } else { Vec::new() });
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
        f.set_params([p, other]);
        let s = f.slot(size, 8);
        f.block();
        f.blocks.at_mut(0).push(Inst::SlotAddr(dst, s), 0);
        f.blocks[0].term = Term::Ret0;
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
        f.blocks.at_mut(0).extend(fields, 0);
        let n = f.blocks.insts(0).len() as u64;
        f.blocks.at_mut(0).set_all_pos(1..=n);
        (f, p, dst)
    }

    #[test]
    fn merge_mixed_copy_runs_merges_ptr_source_into_subslot_payload() {
        let (mut f, p, tag) = payload(|_, _, _| None);
        assert!(merge_copy_runs(&mut f));
        f.verify().unwrap();
        let sc = slot_scan(&f);
        let insts = f.blocks.insts(0);
        let copies: Vec<_> = insts.iter().filter_map(|i| match *i {
            Inst::Copy(d, s, n) => Some((sc.vs[d.0 as usize], s, n)), _ => None,
        }).collect();
        assert_eq!(copies, [((0, 8), p, 144)]);
        assert!(!insts.iter().any(|i| matches!(i, Inst::Load(..) | Inst::VLoad(..))));
        assert!(matches!(insts.last(), Some(Inst::Store(M8, d, 0, _)) if *d == tag));
        assert_eq!(insts.len(), f.blocks.pos(0).len());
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
        f.blocks.at_mut(0).extend([Inst::Load(M8, v, p0, 32), Inst::Mov(p0, p1),
            Inst::Store(M8, dst, 32, v), Inst::Copy(dst, p1, 32)], 0);
        assert!(!merge_copy_runs(&mut f), "the load used p0 before it was reassigned");
    }

    #[test]
    fn merge_mixed_copy_runs_rejects_self_redefining_load_of_ptr_root() {
        let (mut f, p, _, dst) = destination(40);
        f.blocks.at_mut(0).extend([Inst::Copy(dst, p, 32), Inst::Load(M8, p, p, 32), Inst::Store(M8, dst, 32, p)], 0);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret1(p);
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
        f.params.push(n.into());
        f.push_ret(Cls::I);
        let (k, i, c, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..4 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Iconst(k, 0), Inst::Iconst(s, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::Mov(i, k), Inst::ICmp(Cond::Lt, false, c, i, n)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![Inst::IBin(IOp::Add, U64T, s, s, i), Inst::IBinI(IOp::Add, U64T, k, i, 1)], 0);
        f.blocks[2].term = Term::Jump(1);
        f.blocks[3].term = Term::Ret1(s);
        (f, i, c)
    }
    const U64T: IntTy = IntTy { bits: 64, signed: false };

    #[test]
    fn rotation_keeps_a_header_value_the_body_reads() {
        let (mut f, i, c) = counted_loop();
        // the body reads the stepped counter and then i: they are two values, no copy of one
        let Inst::IBinI(_, _, k, ..) = f.blocks.insts(2)[1] else { unreachable!() };
        let Inst::IBin(_, _, s, ..) = f.blocks.insts(2)[0] else { unreachable!() };
        f.blocks.at_mut(2).extend([k, i].map(|v| Inst::IBin(IOp::Add, U64T, s, s, v)), 0);
        // a counted build's counts: one entry, 100 iterations
        for (b, n) in [1.0, 101.0, 100.0, 1.0].into_iter().enumerate() {
            f.blocks.set_count(b, n);
        }
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the header runs on entry only now, the latch's copy of its test each iteration
        assert_eq!((f.blocks.count(1), f.blocks.count(2)), (1.0, 100.0), "the rotated header keeps only its entries' count");
        // the latch runs the test itself: i keeps its vreg (the body reads it), c gets a fresh one
        let l = f.blocks.at(2);
        assert!(matches!(l.term, Term::Branch(c2, 2, 3) if c2 != c));
        assert!(matches!(l.insts[4], Inst::Mov(d, _) if d == i));
        assert!(matches!(l.insts[5], Inst::ICmp(Cond::Lt, false, _, a, _) if a == i));
        // the header is unchanged (the entry still runs it)
        assert!(matches!(f.blocks[1].term, Term::Branch(c1, 2, 3) if c1 == c));
    }

    /// `while n != 0 { n -= 1; if skip(n) { continue } work }`: the skip branch's false edge
    /// goes to the header; it gets its own copy of the header's test.
    #[test]
    fn rotation_gives_a_branch_latch_its_own_test() {
        let mut f = Func::new("rotb".into(), 0);
        let n0 = f.vreg(Cls::I);
        f.params.push(n0.into());
        f.push_ret(Cls::I);
        let (n, c, s, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(n, n0), Inst::Iconst(k, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmpI(Cond::Ne, false, c, n, 0)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 4);
        f.blocks.at_mut(2).set_insts(vec![Inst::IBinI(IOp::Sub, U64T, n, n, 1), Inst::ICmpI(Cond::Eq, false, s, n, 7)], 0);
        f.blocks[2].term = Term::Branch(s, 3, 1);
        f.blocks.at_mut(3).set_insts(vec![Inst::IBinI(IOp::Add, U64T, k, k, 1)], 0);
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret1(k);
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the skip block's false edge goes to a block of its own that tests n again
        let li = f.blocks.iter().position(|b| matches!(b.insts.last(), Some(Inst::ICmpI(Cond::Eq, _, _, _, 7)))).unwrap();
        let Term::Branch(_, _, t) = f.blocks[li].term else { panic!("latch branch") };
        assert!(matches!(f.blocks.insts(t as usize)[..], [Inst::ICmpI(Cond::Ne, false, _, x, 0)] if x == n));
        assert_eq!(f.blocks.iter().filter(|b| b.term.succs(&f.ops).any(|x| x == t)).count(), 1);
        assert!(matches!(f.blocks[t as usize].term, Term::Branch(..)));
    }

    /// inflate's block loop: the header picks a fast or a slow refill, both in the loop, and the
    /// exit is further down. A copy of that test in the latch would enter the loop at both refills
    /// (two entries: no natural loop); the header stays the loop's one entry.
    #[test]
    fn rotation_keeps_a_header_that_does_not_exit() {
        let mut f = Func::new("rotin".into(), 0);
        let n0 = f.vreg(Cls::I);
        f.params.push(n0.into());
        f.push_ret(Cls::I);
        let (n, c, e) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..6 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(n, n0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmpI(Cond::Ge, false, c, n, 8)], 0);
        f.blocks[1].term = Term::Branch(c, 2, 3);
        f.blocks.at_mut(2).set_insts(vec![Inst::IBinI(IOp::Sub, U64T, n, n, 8)], 0);
        f.blocks[2].term = Term::Jump(4);
        f.blocks.at_mut(3).set_insts(vec![Inst::IBinI(IOp::Sub, U64T, n, n, 1)], 0);
        f.blocks[3].term = Term::Jump(4);
        f.blocks.at_mut(4).set_insts(vec![Inst::ICmpI(Cond::Eq, false, e, n, 0)], 0);
        f.blocks[4].term = Term::Branch(e, 5, 1);
        f.blocks[5].term = Term::Ret1(n);
        rotate_loops(&mut f);
        f.verify().unwrap();
        // nothing but the header branches to the refills
        for t in [2u32, 3] {
            let into: Vec<usize> = (0..f.blocks.len()).filter(|&b| f.blocks[b].term.succs(&f.ops).any(|x| x == t)).collect();
            assert_eq!(into.len(), 1, "b{} entered from {:?}", t, into);
            assert!(matches!(f.blocks.insts(into[0])[..], [Inst::ICmpI(Cond::Ge, false, _, x, 8)] if x == n));
        }
    }

    /// `for x in xs { if x == k { for i in 0..m { .. } } }`: the inner header's exit goes back to
    /// the outer header, so the outer rotation first gives it a block of its own (a copy of the
    /// outer test). That block is outside the inner loop: the inner latch still gets its test.
    #[test]
    fn rotation_reaches_an_inner_loop_whose_header_is_an_outer_latch() {
        let mut f = Func::new("rotn".into(), 0);
        let (p0, end, k, m) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p0, end, k, m]);
        f.push_ret(Cls::I);
        let (p, c1, x, c2, i, c3, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..7 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(p, p0), Inst::Iconst(s, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Eq, false, c1, p, end)], 0);
        f.blocks[1].term = Term::Branch(c1, 6, 2);
        f.blocks.at_mut(2).set_insts(vec![Inst::IBinI(IOp::Add, U64T, p, p, 8), Inst::Load(Mem::Int(8, false), x, p, -8), Inst::ICmp(Cond::Eq, false, c2, x, k)], 0);
        f.blocks[2].term = Term::Branch(c2, 3, 1);
        f.blocks.at_mut(3).set_insts(vec![Inst::Iconst(i, 0)], 0);
        f.blocks[3].term = Term::Jump(4);
        f.blocks.at_mut(4).set_insts(vec![Inst::ICmp(Cond::Lt, false, c3, i, m)], 0);
        f.blocks[4].term = Term::Branch(c3, 5, 1);
        f.blocks.at_mut(5).set_insts(vec![Inst::IBin(IOp::Add, U64T, s, s, i), Inst::IBinI(IOp::Add, U64T, i, i, 1)], 0);
        f.blocks[5].term = Term::Jump(4);
        f.blocks[6].term = Term::Ret1(s);
        rotate_loops(&mut f);
        f.verify().unwrap();
        // the inner body ends in its own `i < m` test: back into itself, or out to the outer test
        let body = f.blocks.iter().position(|b| matches!(b.insts.first(), Some(Inst::IBin(IOp::Add, _, d, _, _)) if *d == s)).unwrap();
        let Term::Branch(c, t, e) = f.blocks[body].term else { panic!("inner latch not rotated: {:?}", f.blocks[body].term) };
        assert_eq!(t as usize, body);
        assert!(matches!(f.blocks.insts(body).last(), Some(Inst::ICmp(Cond::Lt, false, d, a, b)) if *d == c && *a == i && *b == m));
        assert!(matches!(f.blocks.insts(e as usize)[..], [Inst::ICmp(Cond::Eq, false, _, a, b)] if a == p && b == end));
    }

    /// `for x in xs { if x == k { continue } s += x }` with the continue on the test's TRUE edge: it
    /// gets its own copy of the header test, so it stays inside the rotated loop
    #[test]
    fn rotation_gives_a_true_edge_continue_its_own_header_test() {
        let mut f = Func::new("rotc".into(), 0);
        let (p0, end, k) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p0, end, k]);
        f.push_ret(Cls::I);
        let (p, c1, x, c2, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(p, p0), Inst::Iconst(s, 0)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Eq, false, c1, p, end)], 0);
        f.blocks[1].term = Term::Branch(c1, 4, 2);
        f.blocks.at_mut(2).set_insts(vec![Inst::IBinI(IOp::Add, U64T, p, p, 8), Inst::Load(Mem::Int(8, false), x, p, -8), Inst::ICmp(Cond::Eq, false, c2, x, k)], 0);
        f.blocks[2].term = Term::Branch(c2, 1, 3);
        f.blocks.at_mut(3).set_insts(vec![Inst::IBin(IOp::Add, U64T, s, s, x)], 0);
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret1(s);
        rotate_loops(&mut f);
        f.verify().unwrap();
        // no edge goes back to the original header any more: the continue reaches a block of its
        // own that runs the `p == end` test and branches to the exit or straight into the body
        let header = f.blocks.iter().position(|b| matches!(b.insts[..], [Inst::ICmp(Cond::Eq, false, d, _, _)] if d == c1)).unwrap();
        let body = f.blocks.iter().position(|b| matches!(b.insts.last(), Some(Inst::ICmp(Cond::Eq, false, d, _, _)) if *d == c2)).unwrap();
        let Term::Branch(_, t, e) = f.blocks[body].term else { panic!() };
        assert_ne!(t as usize, header, "the continue still jumps to the original header");
        assert!(matches!(f.blocks.insts(t as usize)[..], [Inst::ICmp(Cond::Eq, false, _, a, b)] if a == p && b == end));
        let Term::Branch(_, et, ee) = f.blocks[t as usize].term else { panic!() };
        assert_eq!(ee as usize, body);
        assert!(matches!(f.blocks[et as usize].term, any_ret!()));
        assert_ne!(e as usize, header);
    }

    /// `if (lo <= hi) & (hi <= len) { a } else { b }`: a branch on x, then one on y; `|` likewise
    #[test]
    fn branch_on_and_or_of_compares_splits() {
        for or in [false, true] {
            let mut f = Func::new("splitbr".into(), 0);
            let (lo, hi, len) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.set_params([lo, hi, len]);
            f.push_ret(Cls::I);
            let (x, y, c, r1, r2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            for _ in 0..3 {
                f.block();
            }
            f.blocks.at_mut(0).set_insts(vec![Inst::ICmp(Cond::Le, false, x, lo, hi), Inst::ICmp(Cond::Le, false, y, hi, len), Inst::IBin(if or { IOp::Or } else { IOp::And }, U64T, c, x, y)], 0);
            f.blocks[0].term = Term::Branch(c, 1, 2);
            f.blocks.at_mut(1).set_insts(vec![Inst::Iconst(r1, 1)], 0);
            f.blocks[1].term = Term::Ret1(r1);
            f.blocks.at_mut(2).set_insts(vec![Inst::Iconst(r2, 2)], 0);
            f.blocks[2].term = Term::Ret1(r2);
            let opts = relax_session::Options::default();
            assert!(relax_backend::passes::split_branch_conditions(&opts, &mut f));
            f.verify().unwrap();
            // the entry tests x alone; its other edge goes to a block testing y alone
            let b0 = f.blocks.at(0);
            assert!(!b0.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::And | IOp::Or, ..))));
            let Term::Branch(cx, t0, e0) = b0.term else { panic!() };
            assert_eq!(cx, x);
            let yb = e0;
            assert!(matches!(f.blocks.insts(yb as usize)[..], [Inst::ICmp(Cond::Le, false, d, a, b)] if d == y && a == hi && b == len));
            let ret_of = |b: u32| match &f.blocks[b as usize].term { _ if let Some(v) = f.ops.as_ret(&f.blocks[b as usize].term) => v[0], _ => panic!() };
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
            f.set_params([a, b]);
            f.push_ret(Cls::I);
            let (x, y, c, r1, r2) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            for _ in 0..4 {
                f.block();
            }
            f.blocks.at_mut(0).set_insts(if plain { vec![Inst::IBinI(IOp::Add, U64T, x, b, 1)] } else { vec![Inst::ICmpI(Cond::Eq, true, x, b, -1)] }, 0);
            f.blocks[0].term = Term::Jump(1);
            f.blocks.at_mut(1).set_insts(vec![Inst::ICmpI(Cond::Eq, true, y, a, i64::MIN), Inst::IBin(IOp::And, U64T, c, x, y)], 0);
            f.blocks[1].term = Term::Branch(c, 2, 3);
            f.blocks.at_mut(2).set_insts(vec![Inst::Iconst(r1, 1)], 0);
            f.blocks[2].term = Term::Ret1(r1);
            f.blocks.at_mut(3).set_insts(vec![Inst::Iconst(r2, 2)], 0);
            f.blocks[3].term = Term::Ret1(r2);
            let opts = relax_session::Options::default();
            let changed = relax_backend::passes::split_branch_conditions(&opts, &mut f);
            f.verify().unwrap();
            let b1 = f.blocks.iter().position(|bl| bl.insts.iter().any(|i| matches!(i, Inst::IBin(IOp::And, ..))) || matches!(bl.term, Term::Branch(cv, _, _) if cv == x)).unwrap();
            if plain {
                assert!(!changed && matches!(f.blocks[b1].term, Term::Branch(cv, _, _) if cv == c), "a bitwise & of a plain value is not a branch condition pair");
                continue;
            }
            assert!(changed);
            let ret_of = |b: u32| match &f.blocks[b as usize].term { _ if let Some(v) = f.ops.as_ret(&f.blocks[b as usize].term) => v[0], _ => panic!() };
            // the flag first: false -> r2; true -> the block that compares a with MIN
            assert!(f.blocks.insts(b1).is_empty(), "the compare left the flag's block: {:?}", f.blocks.insts(b1));
            let Term::Branch(cx, tx, ex) = f.blocks[b1].term else { panic!() };
            assert_eq!((cx, ret_of(ex)), (x, r2));
            assert!(matches!(f.blocks.insts(tx as usize)[..], [Inst::ICmpI(Cond::Eq, true, d, s, k)] if d == y && s == a && k == i64::MIN));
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
        f.params.push(out.into());
        f.push_ret(Cls::I);
        f.block();
        f.blocks.at_mut(0).set_insts(vec![
            Inst::SlotAddr(base, a), Inst::SlotAddr(tmp, b),
            Inst::IBinI(IOp::Add, U64, payload, base, 8), Inst::Copy(tmp, payload, 144),
            Inst::IBinI(IOp::Add, U64, field, tmp, 32), Inst::Load(Mem::Int(8, false), value, field, 0),
            Inst::Copy(out, tmp, 144),
        ], 0);
        f.blocks[0].term = Term::Ret1(value);
        let mut dirty = f.clone();
        dirty.blocks.at_mut(0).insert(4, Inst::Store(Mem::Int(8, false), base, 40, out), 0);
        assert!(!forward_slot_copies(&mut dirty), "the field read needs the pre-store bytes");
        assert!(forward_slot_copies(&mut f));
        let scan = slot_scan(&f);
        assert_eq!(scan.vs[tmp.0 as usize], (a, 8));
        assert_eq!(scan.vs[field.0 as usize], (a, 40));
        assert_eq!(f.blocks.insts(0).iter().filter(|i| matches!(i, Inst::Copy(..))).count(), 1);
        assert!(!f.blocks.insts(0).iter().any(|i| matches!(i, Inst::SlotAddr(_, slot) if *slot == b)));
        assert_eq!(compact_slots(&mut f), 144);
    }

    /// `x = if c { None } else { Some(*p) }` then `x` moved into `y` and read: lowering /
    /// inlining define y's address on both paths into the merge. One entry definition makes
    /// the move forwardable: the read goes to x and the copy goes.
    #[test]
    fn duplicated_slot_address_is_one_value() {
        let mut f = Func::new("unify".into(), 0);
        let (p, c) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, c]);
        f.push_ret(Cls::I);
        let (x, y) = (f.slot(16, 8), f.slot(16, 8));
        let (ax, ay, k, t) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..4 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::SlotAddr(ax, x)], 0);
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks.at_mut(1).set_insts(vec![Inst::Iconst(k, 2), Inst::Store(Mem::Int(4, false), ax, 8, k), Inst::SlotAddr(ay, y)], 0);
        f.blocks[1].term = Term::Jump(3);
        f.blocks.at_mut(2).set_insts(vec![Inst::Copy(ax, p, 16), Inst::SlotAddr(ay, y)], 0);
        f.blocks[2].term = Term::Jump(3);
        f.blocks.at_mut(3).set_insts(vec![Inst::Copy(ay, ax, 16), Inst::Load(Mem::Int(4, false), t, ay, 8)], 0);
        f.blocks[3].term = Term::Ret1(t);
        assert!(merge_slot_addr_defs(&mut f));
        f.verify().unwrap();
        let defs: Vec<usize> = f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().filter(move |i| matches!(i, Inst::SlotAddr(d, _) if *d == ay)).map(move |_| bi)).collect();
        assert_eq!(defs, vec![0]);
        assert!(forward_slot_copies(&mut f));
        assert!(!f.blocks.insts(3).iter().any(|i| matches!(i, Inst::Copy(..))));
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
            f.params.push(x.into());
            f.push_ret(Cls::F32);
            let (c, d) = (f.vreg(Cls::F32), f.vreg(Cls::F32));
            f.block();
            f.blocks.at_mut(0).set_insts(vec![Inst::Fconst(c, k.to_bits() as u64, false), Inst::FBin(op, false, d, x, c)], 0);
            f.blocks[0].term = Term::Ret1(d);
            simplify(&opts, &mut f, None, true, true);
            f.verify().unwrap();
            let has_op = f.blocks.insts(0).iter().any(|i| matches!(i, Inst::FBin(..)));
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
        f.set_params([start, end]);
        let (x, c, p, t, v, z, one) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        for _ in 0..5 {
            f.block();
        }
        f.blocks.at_mut(0).set_insts(vec![Inst::Mov(x, start), Inst::Iconst(one, 1)], 0);
        f.blocks[0].term = Term::Jump(1);
        f.blocks.at_mut(1).set_insts(vec![Inst::ICmp(Cond::Eq, false, c, x, end)], 0);
        f.blocks[1].term = Term::Branch(c, 4, 2);
        f.blocks.at_mut(2).set_insts(vec![Inst::Mov(p, x), Inst::Load(Mem::Int(8, false), v, p, 0), Inst::IBinI(IOp::Add, U64T, t, p, 424), Inst::Mov(x, t), Inst::Load(Mem::Int(1, false), z, p, 96)], 0);
        f.blocks[2].term = Term::Branch(z, 3, 1);
        f.blocks.at_mut(3).set_insts(vec![Inst::Store(Mem::Int(8, false), p, 8, one)], 0);
        if extra_def {
            f.blocks.at_mut(3).push(Inst::Mov(x, start), 0);
            f.blocks.at_mut(3).push(Inst::Store(Mem::Int(8, false), p, 16, one), 0);
        }
        f.blocks[3].term = Term::Jump(1);
        f.blocks[4].term = Term::Ret0;
        f
    }

    #[test]
    fn element_pointer_reads_the_cursor() {
        let mut f = walk(false);
        assert!(fold_post_increments(&mut f));
        f.verify().unwrap();
        let x = f.blocks.insts(0).iter().find_map(|i| if let Inst::Mov(d, _) = i { Some(*d) } else { None }).unwrap();
        // the element pointer's copy and the temporary went; the cursor steps in place
        assert!(matches!(f.blocks.insts(2)[0], Inst::Load(_, _, b, 0) if b == x));
        assert!(matches!(f.blocks.insts(2)[1], Inst::IBinI(IOp::Add, _, d, a, 424) if a == x && d == x));
        assert!(matches!(f.blocks.insts(2)[2], Inst::Load(_, _, b, -328) if b == x));
        assert!(matches!(f.blocks.insts(3)[0], Inst::Store(_, b, -416, _) if b == x));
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
        f.set_params([a, d]);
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
        ], Term::Ret0);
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
