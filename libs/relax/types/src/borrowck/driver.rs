//! The borrow-check driver (S11): one typeck root through the rustc pipeline on MIR.
//!
//!   owners (body.rs) -> mir::build (S3/S4) -> transform::mir_promoted (S5: const check, promotion)
//!   -> MoveData + signature regions + N01 inference context -> type_check_body (S7)
//!   -> root_cx::do_mir_borrowck (nested bodies first, opaque schedule) -> diagnostics (S9)
//!   + field views (S15) -> `Verdict` (errors, unchecked bodies with reasons, body count).
//!
//! `check_root` is the one function every caller reaches (`check_body`, the lazy worker, `check_all`,
//! `check_before_run`, the hot-patch gate, `makepad check`). A body the builder or a query cannot
//! handle is *unchecked with a reason* (counted, never clean, never an error). A root whose nested body
//! is unchecked is unchecked as a whole: the nested body's requirements cannot be applied.

use super::body::{self, BodyKind as OwnerKind, CheckedBody};
use super::borrow_set::BorrowSet;
use super::diagnostics::region_name::{ExternalName, InputInfo, OutputInfo, UniversalNames};
use super::diagnostics::{self, DiagCx};
use super::fast_path::{self, BailReason, BodyClass, CpuTimer, FastPathOutcome, Mode, NllPhaseNs};
use super::field_views::{self, FieldViews, FvBodies, FvBody, SummaryCx};
use super::infer_ctxt::{BorrowckInferCtxt, GroupBorrowckEnv};
use super::mir_nll::{type_check_body_with_phases, MirNllInput, MirTypeck};
use super::root_cx::{BorrowCheckRootCtxt, RootBody, RootBodyOps};
use super::type_check::ClauseOwner;
use super::universal_regions::{Identity, SignatureRegions};
use super::{event, Verdict};
use crate::mir::build::{build_mir, BuildCx, BuildRoot};
use crate::mir::move_paths::MoveData;
use crate::mir::build::driver::{closure_children, BuildProvider};
use crate::mir::transform::{mir_promoted, qualifs::Blocked};
use crate::mir::{Body, BodyKind, ClosureId, Span};
// has_loans: rustc passes `borrow_set.len() != 0` under Polonius and nothing under NLL (no Polonius context).
// Loan liveness has one reader, Polonius: the driver asks for it where Polonius can run on the body (the
// crate's relaxed `polonius` feature, or the verification sample) and the body borrows at all.
use crate::program::{DefId, Program};
use crate::tcx::{EvalCx, Tcx, TypingEnv};
use crate::typeck;
use crate::types::TyId;
use std::rc::Rc;

/// What a body of the root is, before it is checked.
struct Prepared<'a> {
    owner: CheckedBody,
    key: ClauseOwner,
    nested: bool,
    mir: Box<Body>,
    moves: MoveData,
    sig: SignatureRegions,
    infcx: BorrowckInferCtxt<'a>,
    typeck: Option<MirTypeck>,
}

/// The closure-like children of a typeck root (closures, async blocks), inner before outer.
fn closures_inner_first(prog: &Program, tcx: &Tcx, body: &typeck::Body) -> Vec<u32> {
    let ast = &prog.files[body.file as usize].ast;
    let mut closures: Vec<u32> = closure_children(prog, tcx, body).into_iter().filter_map(|c| match c.kind { OwnerKind::Closure(e) => Some(e.0), _ => None }).collect();
    closures.sort_unstable_by_key(|&c| { let (lo, hi) = closure_extent(ast, c); (hi - lo, c) });
    closures
}

/// The source extent of a closure-like child: a closure or async block's expression, or the body
/// block of an async fn (`ASYNC_FN_BODY | block`).
fn closure_extent(ast: &crate::ast::Ast, c: u32) -> (u32, u32) {
    if c & crate::tcx::ASYNC_FN_BODY != 0 {
        let b = ast.block(crate::ast::BlockId(c & !crate::tcx::ASYNC_FN_BODY));
        (b.lo, b.hi)
    } else {
        let (lo, hi) = ast.expr_span(crate::ast::ExprId(c));
        // (a macro-expanded body can carry a span that ends before it starts: it ends where it ends)
        (lo.min(hi), hi)
    }
}

/// The inline constants a body (and its promoted bodies) uses: constant operands of their definitions.
fn created_inline_consts(prog: &Program, mir: &Body, out: &mut Vec<u32>) {
    use crate::mir::{Const, Location, MirArena, Operand};
    struct V<'a> { prog: &'a Program, out: &'a mut Vec<u32> }
    impl crate::mir::visit::Visitor for V<'_> {
        fn visit_operand(&mut self, arena: &MirArena, op: &Operand, _: Location) {
            if let Operand::Constant(c) = op {
                if let Const::Unevaluated { def, promoted: None, .. } = &arena[*c].const_ {
                    if let Some((_, relax_front::def_collector::NodeId::InlineConst(e))) = self.prog.def_node(*def) { self.out.push(e.0); }
                }
            }
        }
    }
    use crate::mir::visit::Visitor;
    V { prog, out }.visit_body(mir);
    for p in &mir.promoted { created_inline_consts(prog, p, out); }
}

/// The closures a body (and its promoted bodies) creates.
fn created_closures(mir: &Body, out: &mut Vec<u32>) {
    use crate::mir::{AggregateKind, Rvalue};
    for block in &mir.basic_blocks {
        for s in &block.statements {
            if let Some((_, Rvalue::Aggregate(k, _))) = s.kind.as_assign(&mir.arena) {
                if let AggregateKind::Closure(id, _) | AggregateKind::Coroutine(id, _) | AggregateKind::CoroutineClosure(id, _) = &mir.arena[*k] { out.push(id.expr); }
            }
        }
    }
    for p in &mir.promoted { created_closures(p, out); }
}

/// The root's path for the `unchecked` messages, made the first time one is written (most roots
/// write none).
struct RootName<'a> { prog: &'a Program, def: crate::program::DefId, text: std::cell::OnceCell<String> }
impl std::fmt::Display for RootName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text.get_or_init(|| self.prog.def_path(self.def)))
    }
}

/// Check one typeck root. See the module doc.
pub fn check_root(cx: &EvalCx<'_>, prog: &Program, tcx: &Tcx, typeck: &typeck::Body, fv_cache: Option<&Rc<SummaryCx>>) -> Verdict {
    let mut fast = FastCheck::new(Mode::from_env());
    check_root_with(cx, prog, tcx, typeck, fv_cache, &mut fast)
}

/// Per-root thread CPU. The opt-in timers cover early returns without including
/// classification in either phase. Groups of nested owners accrue to the same root.
struct RootTimings {
    start: u64,
    mir_ns: std::cell::Cell<u64>,
    nll_ns: std::cell::Cell<u64>,
    collect_phases: bool,
    pub phases: NllPhaseNs,
    class: std::cell::Cell<BodyClass>,
}

impl RootTimings {
    fn new() -> Self {
        Self { start: relax_session::clock::cpu_ns(), mir_ns: 0.into(), nll_ns: 0.into(),
            collect_phases: fast_path::phase_stats_enabled(), phases: NllPhaseNs::default(), class: BodyClass::Other.into() }
    }

    fn phases(&self) -> Option<&NllPhaseNs> { self.collect_phases.then_some(&self.phases) }
}

/// Verification observes the full driver's own lint candidates, including when its
/// output sink is disabled. Only the authoritative run publishes diagnostics.
pub(super) struct FastCheck {
    mode: Mode,
    pub(super) tier: usize,
    bail: Option<BailReason>,
    expected: Vec<(u32, u32, crate::program::Sym)>,
    observed: Vec<(u32, u32, crate::program::Sym)>,
}

impl FastCheck {
    pub(super) fn new(mode: Mode) -> Self {
        Self { mode, tier: 2, bail: None, expected: Vec::new(), observed: Vec::new() }
    }

    fn certified(&mut self, tier: usize, outcome: FastPathOutcome) -> bool {
        match outcome {
            FastPathOutcome::Certified { unused_mut_spans } => {
                self.tier = tier;
                self.bail = None;
                self.expected = unused_mut_spans;
                self.mode == Mode::Fast
            }
            FastPathOutcome::Bail(reason) => {
                self.bail = Some(reason);
                false
            }
        }
    }

    fn verifying(&self) -> bool { self.mode == Mode::Verify && self.tier < 2 }
}

pub(super) fn check_root_with(cx: &EvalCx<'_>, prog: &Program, tcx: &Tcx, typeck: &typeck::Body, fv_cache: Option<&Rc<SummaryCx>>, fast: &mut FastCheck) -> Verdict {
    let before = (fast.mode == Mode::Verify).then(crate::infer::diagnostics::DiagCtxt::thread_emitted);
    let stats = fast_path::stats_enabled().then(RootTimings::new);
    let count = fast.mode != Mode::Off || stats.is_some();
    let v = run_root(cx, prog, tcx, typeck, fv_cache, fast, stats.as_ref());
    if let Some(t) = stats {
        fast_path::record_stats(t.class.get(), relax_session::clock::cpu_ns().saturating_sub(t.start),
            t.mir_ns.get(), t.nll_ns.get(), fast.bail, t.phases());
    }
    if count { fast_path::FAST_PATH_STATS[fast.tier].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
    if fast.verifying() {
        fast.expected.sort_unstable();
        fast.observed.sort_unstable();
        if !(v.bodies == 1 && v.errors.is_empty() && v.unchecked.is_empty() && v.unsupported.is_empty()
            && v.fv_only.is_empty() && v.fv_records.is_empty() && v.relaxed_records.is_empty()
            && before == Some(crate::infer::diagnostics::DiagCtxt::thread_emitted()) && fast.expected == fast.observed) {
            fast_path::verify_fail(format!("{} {}: {} checked, errors {:?}, unchecked {:?}, unsupported {:?}, unused_mut {:?} vs MIR {:?}",
                ["tier0", "tier1a"][fast.tier], prog.def_path(typeck.def), v.bodies, v.errors, v.unchecked, v.unsupported, fast.expected, fast.observed));
        }
    } else if fast.tier < 2 {
        fast_path::emit(prog, typeck.def, &fast.expected);
    }
    v
}

fn run_root(cx: &EvalCx<'_>, prog: &Program, tcx: &Tcx, typeck: &typeck::Body, fv_cache: Option<&Rc<SummaryCx>>, fast: &mut FastCheck, stats: Option<&RootTimings>) -> Verdict {
    let mut v = Verdict { errors: Vec::new(), unchecked: Vec::new(), unsupported: Vec::new(), fv_only: Vec::new(), fv_records: Vec::new(), relaxed_records: Vec::new(), bodies: 0 };
    let name = RootName { prog, def: typeck.def, text: Default::default() };
    let env = TypingEnv {
        limit: crate::tcx::RecursionLimit::for_item(prog, typeck.def),
        param_env: typeck.param_env.unwrap_or_default(),
        mode: crate::tcx::TypingMode::borrowck(tcx, prog, typeck.def),
    };
    let eval = EvalCx::new(prog, tcx, env, cx.state);
    let children = std::cell::OnceCell::new();
    let anon_children = || children.get_or_init(|| body::const_children(prog, tcx, typeck));
    if fast.mode != Mode::Off || stats.is_some() {
        let eligible = fast_path::eligible_gate(prog, tcx, typeck).and_then(|()| {
            if anon_children().is_empty() && closure_children(prog, tcx, typeck).is_empty() { Ok(()) }
            else { Err(BailReason::NestedChildren) }
        });
        if let Err(reason) = eligible {
            fast.bail = Some(reason);
            fast.mode = Mode::Off;
        } else if fast.mode != Mode::Off && fast.certified(0, fast_path::try_tier0_ast(prog, tcx, env, typeck)) {
            // The certificate proves the simple signature and absence of Ref without building MIR.
            if let Some(t) = stats { t.class.set(BodyClass::ASimple); }
            v.bodies = 1;
            tcx.potentially_region_dependent_goals.remove(&typeck.def);
            return v;
        }
    }
    let built = {
        let _timer = stats.map(|t| CpuTimer::new(&t.mir_ns));
        BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, typeck)
    };
    let root = match built {
        Ok(r) => r,
        Err(why) => { v.unchecked.push(format!("{name}: {why}")); return v; }
    };

    // The item body with its closures (inner first), then each array-length constant as an
    // independent root of its own (rustc: an anon const is its own typeck root and `mir_borrowck`).
    let mut owners: Vec<CheckedBody> = Vec::new();
    let closure_order = closures_inner_first(prog, tcx, typeck);
    for &c in &closure_order {
        owners.push(CheckedBody { owner: typeck.def, kind: OwnerKind::Closure(crate::ast::ExprId(c)) });
    }
    for c in body::inline_const_children(prog, tcx, typeck) {
        owners.push(CheckedBody { owner: typeck.def, kind: OwnerKind::InlineConst(crate::ast::ExprId(c)) });
    }
    let Some(item) = CheckedBody::item(prog, typeck.def) else {
        let d = prog.def(typeck.def);
        v.unchecked.push(format!("{name}: not a body owner ({:?}, item kind {})", d.kind, match &prog.files[d.file as usize].ast.item(d.item).kind { crate::ast::ItemKind::Static(_, _, init) => format!("static init={}", init.is_some()), _ => "other".into() }));
        return v;
    };
    owners.push(item);
    if let Some(t) = stats {
        if item.kind == OwnerKind::Function && (owners.len() > 1 || !anon_children().is_empty()) { t.class.set(BodyClass::MultiFn); }
    }
    let g = Group { cx, prog, tcx, typeck, env, root: &root, name: &name, fv_cache, stats };
    check_group(&g, &owners, false, &mut v, fast);
    for &child in anon_children() {
        check_group(&g, &[child], true, &mut v, fast);
    }
    tcx.potentially_region_dependent_goals.remove(&typeck.def);
    v
}

/// `mir_coroutine_witnesses` for each coroutine among `built` (the MIR of the coroutines of one typeck root,
/// analysis MIR after promotion): the regions-erased types of the locals live across a suspension point
/// (`coroutine_hidden_types`, StaticRef and fake-borrow locals ignored for traits), and whether any needs drop.
fn publish_coroutine_witnesses(prog: &Program, tcx: &Tcx, env: TypingEnv, typeck: &typeck::Body, built: &[(CheckedBody, Box<Body>)]) {
    for (owner, mir) in built {
        let (OwnerKind::Closure(e), true) = (owner.kind, mir.coroutine.is_some()) else { continue };
        let witness = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let movable = mir.coroutine.as_ref().is_some_and(|c| c.kind.movability() == crate::mir::Movability::Movable);
            let saved = crate::mir::transform::coroutine::locals_live_across_suspend_points(mir, movable);
            let mut tys: Vec<TyId> = Vec::new();
            for local in saved.iter() {
                if matches!(mir.local_decls.local_info_at(local), crate::mir::LocalInfo::StaticRef { is_thread_local: false, .. } | crate::mir::LocalInfo::FakeBorrow) { continue; }
                let ty = tcx.tys.erase_regions(mir.local_decls.ty_at(local));
                if !tys.contains(&ty) { tys.push(ty); }
            }
            let needs_drop = saved.iter().any(|local| tcx.needs_drop(prog, env, mir.local_decls.ty_at(local)));
            (tys, needs_drop)
        }));
        match witness {
            Ok((tys, needs_drop)) => {
                tcx.coroutine_witness_needs_drop.insert((typeck.file, e.0), needs_drop);
                let _k = crate::zone_alloc::kept();
                tcx.coroutine_hidden_types.insert((typeck.file, e.0), std::sync::Arc::new(tys));
            }
            Err(p) => { if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); } }
        }
    }
}

/// rustc `check_coroutine_obligations`: the goals the root's typeck stalled on its coroutines are proven now
/// that the witnesses are known (mode `borrowck`, regions ignored); what does not hold is a normal error.
fn check_coroutine_obligations(prog: &Program, tcx: &Tcx, env: TypingEnv, typeck: &typeck::Body, v: &mut Verdict) {
    use crate::next_solver::fulfill::{ObligationCause, ObligationCtxt};
    let goals = tcx.coroutine_stalled_predicates.remove(&typeck.def);
    let Some(goals) = goals else { return };
    let infcx = crate::infer::InferCtxt::for_item(tcx, prog, env.mode, typeck.def);
    let mut ocx = ObligationCtxt::new(&infcx, prog);
    for (goal, span) in goals {
        ocx.cause = ObligationCause { span, body_id: typeck.def };
        ocx.register_obligation(goal);
    }
    let errors = ocx.engine.evaluate_obligations_error_on_ambiguity(&infcx, prog);
    report_fulfillment_errors(prog, tcx, &infcx, typeck, errors, v);
}

/// rustc_hir_analysis check.rs check_potentially_region_dependent_goals (asked by a failing type op of the
/// root's borrow check, custom.rs scrape_region_constraints): the goals HIR typeck proved that may depend on
/// the identity of their regions, each region a fresh variable, proven again in the borrowck typing mode
/// with region constraints ignored; what fails or stays ambiguous is reported.
fn check_potentially_region_dependent_goals(prog: &Program, tcx: &Tcx, env: TypingEnv, typeck: &typeck::Body, goals: Vec<(crate::next_solver::Goal, u32)>, v: &mut Verdict) {
    use crate::next_solver::fulfill::{ObligationCause, ObligationCtxt};
    struct FreshRegions<'i, 'a>(&'i crate::infer::InferCtxt<'a>);
    impl crate::types::fold::TypeFolder for FreshRegions<'_, '_> {
        fn fold_region(&mut self, tys: &crate::types::Types, r: crate::types::RegionId, depth: u32) -> crate::types::RegionId {
            if matches!(tys.region_kind(r), crate::types::RegionKind::ReBound(db, _) if db < depth) { r } else { self.0.next_region_var() }
        }
    }
    let infcx = crate::infer::InferCtxt::for_item(tcx, prog, env.mode, typeck.def);
    let mut ocx = ObligationCtxt::new(&infcx, prog);
    for (goal, span) in goals {
        let predicate = crate::next_solver::fold::fold_predicate(&tcx.tys, &goal.predicate, &mut FreshRegions(&infcx));
        ocx.cause = ObligationCause { span, body_id: typeck.def };
        ocx.register_obligation(crate::next_solver::Goal { param_env: goal.param_env, predicate });
    }
    let errors = ocx.engine.evaluate_obligations_error_on_ambiguity(&infcx, prog);
    report_fulfillment_errors(prog, tcx, &infcx, typeck, errors, v);
}

/// report_fulfillment_errors of goals proven for the borrow check of `typeck`'s root.
fn report_fulfillment_errors(prog: &Program, tcx: &Tcx, infcx: &crate::infer::InferCtxt<'_>, typeck: &typeck::Body, errors: Vec<crate::next_solver::fulfill::NextSolverError>, v: &mut Verdict) {
    use crate::next_solver::fulfill::NextSolverError;
    for error in errors {
        let (mut code, o) = match error {
            NextSolverError::TrueError(o) => ("E0277", o),
            NextSolverError::Ambiguity(o) => ("E0283", o),
            NextSolverError::Overflow(o) => ("E0275", o),
        };
        if crate::wfcheck::obligations::predicate_mentions_error(infcx, &o.goal.predicate) { continue; }
        let mut message = match &o.goal.predicate.kind {
            crate::next_solver::PredicateKind::Clause(crate::next_solver::ClauseKind::Trait(p)) => {
                let message = typeck::trait_error_message(prog, tcx, code, p, &mut |t| typeck::ty_to_diag_string(prog, tcx, t));
                // rustc_on_unimplemented on `Send`/`Sync` for a future: "future cannot be sent between threads safely"
                if message.ends_with("cannot be sent between threads safely") && matches!(tcx.tys.list(p.trait_ref.args).first(), Some(crate::consts::GenericArg::Type(t)) if tcx.is_coroutine(*t)) {
                    "future cannot be sent between threads safely".to_string()
                } else { message }
            }
            _ => match crate::wfcheck::obligations::fulfillment_message(infcx, prog, code, &o.goal) {
                Some(message) => message,
                None => {
                    // rustc's wording, as the type check words it: "CODE: message", or "error: message"
                    let full = typeck::obligation_message(prog, tcx, code, &o.goal.predicate, &mut |t| typeck::ty_to_string(false, prog, tcx, t));
                    let (c, message) = full.split_once(": ").unwrap_or(("error", full.as_str()));
                    code = ["E0271", "E0275", "E0277", "E0283", "E0284", "E0308"].into_iter().find(|k| *k == c).unwrap_or("");
                    message.to_string()
                }
            },
        };
        if code == "E0277" { message.push_str(&crate::next_solver::diagnostics::auto_trait_failure_notes(infcx, prog, &o.goal, Some(typeck))); }
        let span = Span { file: typeck.file, lo: o.cause.span, hi: o.cause.span };
        let mut d = diagnostics::Diag::new(code, span, message);
        d.labels.push((span, String::new(), true));
        v.errors.push(diagnostics::capture(prog, typeck.def, &d));
    }
}

thread_local! { static WITNESS_IN_FLIGHT: std::cell::RefCell<Vec<DefId>> = const { std::cell::RefCell::new(Vec::new()) }; }

/// The witnesses of the coroutines of `owner`'s body, made on demand (rustc's `mir_coroutine_witnesses`
/// query): the owner's coroutine bodies are built and promoted without being borrow-checked. A body that is
/// already being built further out (a cycle through its own coroutine) publishes nothing.
pub fn ensure_coroutine_witnesses(prog: &Program, tcx: &Tcx, owner: DefId) {
    if WITNESS_IN_FLIGHT.with(|f| f.borrow().contains(&owner)) { return; }
    WITNESS_IN_FLIGHT.with(|f| f.borrow_mut().push(owner));
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let typeck = tcx.typeck(prog, owner);
        if !typeck.errors.is_empty() { return; }
        let env = TypingEnv {
            limit: crate::tcx::RecursionLimit::for_item(prog, typeck.def),
            param_env: typeck.param_env.unwrap_or_default(),
            mode: crate::tcx::TypingMode::borrowck(tcx, prog, typeck.def),
        };
        let state = crate::tcx::EvalState::new();
        let eval = EvalCx::new(prog, tcx, env, &state);
        let Ok(root) = BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, &typeck) else { return };
        let provider = BuildProvider { prog, tcx, memo: Default::default() };
        let mut built: Vec<(CheckedBody, Box<Body>)> = Vec::new();
        for c in closures_inner_first(prog, tcx, &typeck) {
            if !tcx.coroutines.contains(&(typeck.file, c)) { continue; }
            let owner = CheckedBody { owner: typeck.def, kind: OwnerKind::Closure(crate::ast::ExprId(c)) };
            let Ok(Ok(mir)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::memstat::tagged(crate::memstat::Tag::Mir, || build_mir(&root, owner)))) else { return };
            built.push((owner, Box::new(mir)));
        }
        for (_, mir) in &mut built {
            if crate::memstat::tagged(crate::memstat::Tag::Mir, || mir_promoted(prog, tcx, env, &provider, &mut **mir)).is_err() { return; }
        }
        publish_coroutine_witnesses(prog, tcx, env, &typeck, &built);
    }));
    WITNESS_IN_FLIGHT.with(|f| { f.borrow_mut().pop(); });
    if let Err(p) = done { if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); } }
}

/// rustc_trait_selection/src/error_reporting/traits/suggestions.rs::maybe_note_obligation_cause_for_async_await:
/// match the failing type against saved locals at a yield, then against captures. Rebuild only for a diagnostic.
pub(crate) fn coroutine_obligation_source(prog: &Program, tcx: &Tcx, current: &typeck::Body, coroutine: TyId, targets: &[TyId]) -> Option<(Span, Option<Span>, String, TyId)> {
    let crate::types::TyKind::Closure(file, expr, args) = *tcx.tys.kind(coroutine) else { return None };
    let crate::types::TyKind::FnDef(def, params, regions) = *tcx.tys.kind(args.parent_args) else { return None };
    let queried;
    let typeck = if def == current.def { current } else { queried = tcx.typeck(prog, def); &queried };
    let full = tcx.complete_args(prog, def, tcx.tys.list(params), regions);
    let matches = |ty| targets.iter().any(|&t| tcx.tys.erase_regions(t) == tcx.tys.erase_regions(ty));
    let env = TypingEnv { limit: crate::tcx::RecursionLimit::for_item(prog, def), param_env: typeck.param_env.unwrap_or_default(), mode: crate::tcx::TypingMode::borrowck(tcx, prog, def) };
    let state = crate::tcx::EvalState::new();
    let eval = EvalCx::new(prog, tcx, env, &state);
    let mut source = None;
    if let Ok(root) = BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, typeck) {
        let owner = CheckedBody { owner: def, kind: OwnerKind::Closure(crate::ast::ExprId(expr)) };
        if let Ok(mut mir) = crate::memstat::tagged(crate::memstat::Tag::Mir, || build_mir(&root, owner)) {
            let provider = BuildProvider { prog, tcx, memo: Default::default() };
            if crate::memstat::tagged(crate::memstat::Tag::Mir, || mir_promoted(prog, tcx, env, &provider, &mut mir)).is_ok() {
                let movable = mir.coroutine.as_ref().is_some_and(|c| c.kind.movability() == crate::mir::Movability::Movable);
                crate::mir::transform::coroutine::visit_suspend_points(&mir, movable, |saved, await_span| {
                    for local in saved.iter() {
                        if source.is_some() || matches!(mir.local_decls.local_info_at(local), crate::mir::LocalInfo::StaticRef { is_thread_local: false, .. } | crate::mir::LocalInfo::FakeBorrow) { continue; }
                        let ty = tcx.instantiate_ty(prog, def, &full, mir.local_decls.ty_at(local));
                        if matches(ty) {
                            let name = mir.var_debug_info.iter().find(|v| v.place.local.0 as usize == local && v.place.proj.is_empty()).map_or_else(|| "temporary".to_string(), |v| format!("`{}`", v.name));
                            source = Some((mir.local_decls.source_info_at(local).span, Some(await_span), name, ty));
                        }
                    }
                });
            }
        }
    }
    if source.is_some() { return source; }
    let crate::types::TyKind::Tuple(upvars) = *tcx.tys.kind(args.tupled_upvars_ty) else { return None };
    let captures = typeck.min_captures.get(&expr)?;
    for (capture, &ty) in captures.captures.iter().zip(tcx.tys.list(upvars)) {
        if matches(ty) {
            let span = capture.info.kind_span;
            let name = prog.syms.str(typeck.locals[capture.place.root as usize].name);
            return Some((Span { file, lo: span.lo, hi: span.hi }, None, format!("`{name}`"), ty));
        }
    }
    None
}

/// What the bodies of one typeck root share.
struct Group<'a, 'b> {
    cx: &'a EvalCx<'a>,
    prog: &'a Program,
    tcx: &'a Tcx,
    typeck: &'a typeck::Body,
    env: TypingEnv,
    root: &'b BuildRoot<'b>,
    stats: Option<&'b RootTimings>,
    name: &'b RootName<'b>,
    fv_cache: Option<&'a Rc<SummaryCx>>,
}

/// Borrow-check a group of bodies together (one inference context each, nested bodies first):
/// the item with its closures, or one anonymous constant.
fn check_group(g: &Group<'_, '_>, owners: &[CheckedBody], anon_const: bool, v: &mut Verdict, fast: &mut FastCheck) {
    let Group { prog, tcx, typeck, env, root, name, stats, .. } = *g;
    let errors_before = v.errors.len();
    let provider = BuildProvider { prog, tcx, memo: Default::default() };

    // S3/S4 build, S5 promote. Any stop unchecks the root (see the module doc).
    let mut built: Vec<(CheckedBody, Box<Body>)> = Vec::new();
    // A failed build (including any child group) classifies the entire root as Other.
    let prior = stats.map(|t| t.class.replace(BodyClass::Other));
    let build_timer = stats.map(|t| CpuTimer::new(&t.mir_ns));
    for &owner in owners.iter() {
        crate::preempt::point();
        let mir = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::memstat::tagged(crate::memstat::Tag::Mir, || build_mir(&root, owner)))) {
            Ok(Ok(mir)) => mir,
            Ok(Err(e)) => {
                let why = format!("{name}: {}", describe_build_error(&e.reason));
                if is_unsupported_construct(&e.reason) { v.unsupported.push(why) } else { v.unchecked.push(why) }
                return;
            }
            Err(p) => {
                if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); }
                v.unchecked.push(format!("{name}: internal error in the MIR builder: {}", super::lazy::panic_message(&p)));
                return;
            }
        };
        built.push((owner, Box::new(mir)));
    }
    drop(build_timer);
    for (owner, mir) in &mut built {
        let promoted = {
            let _timer = stats.map(|t| CpuTimer::new(&t.mir_ns));
            crate::memstat::tagged(crate::memstat::Tag::Mir, || mir_promoted(prog, tcx, env, &provider, &mut **mir))
        };
        match promoted {
            Ok(pre) => {
                if fast.verifying() && fast.tier == 0 && mir.basic_blocks.iter().flat_map(|bb| &bb.statements)
                    .any(|s| matches!(s.kind, crate::mir::StatementKind::BackwardIncompatibleDropHint { .. })) {
                    fast_path::verify_fail(format!("tier0 {name}: promoted MIR contains BackwardIncompatibleDropHint"));
                }
                if crate::lint::enabled() {
                    // (a lint of the promoted MIR, rustc runs it at the end of mir_promoted)
                    let closure = matches!(owner.kind, OwnerKind::Closure(_));
                    if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::lint_tail_drop::run_lint(prog, tcx, env, typeck.def, closure, mir))) {
                        if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); }
                    }
                }
                for e in pre.const_errors {
                    let mut d = diagnostics::Diag::new(e.code, e.span, e.message);
                    d.labels.push((e.span, String::new(), true));
                    v.errors.push(diagnostics::capture(prog, typeck.def, &d));
                }
            }
            Err(Blocked(why)) => { v.unchecked.push(format!("{name}: {why}")); let _ = owner; return; }
        }
    }

    if let (Some(t), Some(class)) = (stats, prior) {
        let class = match built.as_slice() {
            [(CheckedBody { kind: OwnerKind::Function, .. }, mir)] if class != BodyClass::MultiFn =>
                fast_path::classify_fn_body(prog, tcx, typeck, mir),
            _ => class,
        };
        t.class.set(class);
    }
    if fast.mode != Mode::Off && fast.tier == 2 && v.errors.is_empty() {
        if let [(CheckedBody { kind: OwnerKind::Function, .. }, mir)] = built.as_mut_slice() {
            if fast.certified(1, fast_path::try_tier1a_zero_loan(prog, tcx, env, mir)) {
                v.bodies += 1;
                return;
            }
        }
    }

    if let Some(phases) = stats.and_then(RootTimings::phases) {
        check_group_nll::<true>(g, built, anon_const, v, fast, errors_before, Some(phases));
    } else {
        check_group_nll::<false>(g, built, anon_const, v, fast, errors_before, None);
    }
}

fn check_group_nll<const PHASES: bool>(g: &Group<'_, '_>, mut built: Vec<(CheckedBody, Box<Body>)>,
    anon_const: bool, v: &mut Verdict, fast: &mut FastCheck, errors_before: usize, phases: Option<&NllPhaseNs>) {
    let Group { cx, prog, tcx, typeck, env, name, fv_cache, stats, .. } = *g;
    let _nll_timer = stats.map(|t| CpuTimer::new(&t.nll_ns));
    // Nesting from the MIR itself (which body aggregates which closure), not from source extents: macro
    // expansions give nested closures equal spans. Inner bodies come first, as do_mir_borrowck requires.
    let mut creator: crate::fxhash::HashMap<u32, Option<u32>> = Default::default();
    // (a single built body is the group's only one: it creates no closure or inline constant to order)
    let walked: &[(CheckedBody, Box<Body>)] = if built.len() > 1 { &built } else { &[] };
    for (owner, mir) in walked {
        let by = match owner.kind { OwnerKind::Closure(e) | OwnerKind::InlineConst(e) => Some(e.0), _ => None };
        let mut created = vec![];
        created_closures(mir, &mut created);
        created_inline_consts(prog, mir, &mut created);
        for c in created { creator.insert(c, by); }
    }
    let depth = |c: u32| { let (mut d, mut at) = (1usize, c); while let Some(Some(p)) = creator.get(&at) { d += 1; at = *p; if d > creator.len() + 1 { break; } } d };
    built.sort_by_key(|(o, _)| std::cmp::Reverse(match o.kind { OwnerKind::Closure(e) | OwnerKind::InlineConst(e) => depth(e.0), _ => 0 }));
    let closure_order: Vec<u32> = built.iter().filter_map(|(o, _)| match o.kind { OwnerKind::Closure(e) | OwnerKind::InlineConst(e) => Some(e.0), _ => None }).collect();
    // `mir_coroutine_witnesses` of the coroutines of this root: dropck of their creators, auto traits.
    publish_coroutine_witnesses(prog, tcx, env, typeck, &built);
    let _scratch = tcx.tys.enter_scratch();
    check_coroutine_obligations(prog, tcx, env, typeck, v);

    // MoveData, signature regions, inference contexts, MIR type check.
    let mut prepared: Vec<Prepared<'_>> = Vec::new();
    let signature_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.setup_renumber_ns);
    let item_sig = if anon_const { Some(SignatureRegions::anon_const(tcx, prog, typeck.def)) } else { SignatureRegions::function(tcx, prog, typeck.def) };
    // an instance (RELAX_BORROWCK_INSTANCES): its signature is substituted as its body and
    // environment are, or the generic signature meets a concrete environment
    let instance = !typeck.args.is_empty() && typeck.args[..] != tcx.generic_indices_of(prog, typeck.def).identity_types_consts(&tcx.tys)[..];
    let item_sig = item_sig.map(|s| if instance && !anon_const { s.instantiated(tcx, prog, typeck.def, &typeck.args) } else { s });
    let Some(item_sig) = item_sig else {
        v.unchecked.push(format!("{name}: no universal regions for the signature"));
        return;
    };
    // Signatures outer-first: a closure's regions are built on its enclosing closure's (nested bodies
    // run inner-first, so this is a pass of its own over the built bodies).
    let mut closure_sigs: crate::fxhash::HashMap<u32, SignatureRegions> = Default::default();
    for &c in closure_order.iter().rev() {
        let parent = match creator.get(&c).copied().flatten().and_then(|p| closure_sigs.get(&p)) {
            Some(p) => p,
            None => &item_sig,
        };
        if let Some(&ty) = typeck.inline_const_types.get(&c).filter(|_| built.iter().any(|(o, _)| matches!(o.kind, OwnerKind::InlineConst(e) if e.0 == c))) {
            closure_sigs.insert(c, SignatureRegions::inline_const_in(tcx, prog, typeck.def, c, ty, parent));
            continue;
        }
        let Some((_, mir)) = built.iter().find(|(o, _)| matches!(o.kind, OwnerKind::Closure(e) if e.0 == c)) else { continue };
        // A coroutine (async block, async fn body) has no written signature: rustc's
        // `DefiningTy::Coroutine` has the resume argument as its one input and the return type as
        // output (compute_inputs_and_output), both known to its MIR.
        let synthesized;
        let sigs = match (typeck.closure_sigs.get(&c), mir.coroutine.as_ref()) {
            (Some(sigs), _) => sigs,
            (None, Some(co)) => {
                let bound = tcx.tys.intern(crate::types::TyKind::FnPtr(tcx.tys.mk_list(&[co.resume_ty]), mir.local_decls.ty_at(0), crate::types::FnHeader::RUST, 0));
                synthesized = typeck::ClosureSignatures { bound, liberated: bound, annotation_eq: None };
                &synthesized
            }
            (None, None) => { v.unchecked.push(format!("{name}: closure without a signature")); return; }
        };
        let env_ty = mir.local_decls.get_ty(1).unwrap_or(tcx.tys.unit);
        let plan = super::universal_regions::coroutine_closure_upvars(prog, typeck, c);
        let Some(sig) = SignatureRegions::closure_in(tcx, prog, typeck.def, c, sigs, plan.as_ref().map(|p| (p, env_ty)), parent) else {
            v.unchecked.push(format!("{name}: closure signature is not a function pointer")); return;
        };
        closure_sigs.insert(c, sig.with_closure_env(tcx, typeck.def, c, env_ty));
    }
    let mut item_sig = Some(item_sig);
    drop(signature_timer);
    let group_env = {
        let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.setup_renumber_ns);
        GroupBorrowckEnv::new(tcx, prog, typeck.def, &typeck.args)
    };
    for (owner, mut mir) in built {
        let (sig, key, nested) = match owner.kind {
            OwnerKind::Closure(e) => {
                let Some(sig) = closure_sigs.remove(&e.0) else { v.unchecked.push(format!("{name}: closure without a signature")); return; };
                let id = ClosureId { file: typeck.file, expr: e.0 };
                let key = if mir.coroutine.is_some() { ClauseOwner::Coroutine(id) } else { ClauseOwner::Closure(id) };
                (sig, key, true)
            }
            OwnerKind::InlineConst(e) => {
                let Some(sig) = closure_sigs.remove(&e.0) else { v.unchecked.push(format!("{name}: inline const without universal regions")); return; };
                let Some(def) = prog.node_def_in_owner(Some(typeck.def), typeck.file, relax_front::def_collector::NodeId::InlineConst(e)) else { v.unchecked.push(format!("{name}: inline const definition")); return; };
                (sig, ClauseOwner::Def(def), true)
            }
            _ => (item_sig.take().unwrap(), ClauseOwner::Def(typeck.def), false),
        };
        let moves = {
            let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.moves_ns);
            MoveData::gather_moves(&mut mir, prog, tcx, env, &|_| true)
        };
        let mut infcx = {
            let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.setup_renumber_ns);
            BorrowckInferCtxt::with_group_env(tcx, prog, typeck.def, &group_env)
        };
        infcx.root_typeck = Some(typeck);
        let has_loans = (super::check::relaxed_feature(prog, &mir, "polonius") || super::check::verify_polonius_enabled()) && body_has_borrows(&mir);
        let input = MirNllInput { sig: &sig, nested, def_span: mir.span, moves: &moves, has_loans };
        let tc = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            type_check_body_with_phases::<PHASES>(tcx, prog, &mut infcx, &mut *mir, &input, phases))) {
            Ok(tc) => tc,
            Err(p) => {
                if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); }
                v.unchecked.push(format!("{name}: internal error in the MIR type check: {}", super::lazy::panic_message(&p)));
                return;
            }
        };
        #[cfg(test)]
        if matches!(owner.kind, OwnerKind::Closure(_)) {
            super::check::chk1_tests::record_closure_copy_hits(typeck.def, infcx.fast_hits.get().0);
        }
        prepared.push(Prepared { owner, key, nested, mir, moves, sig, infcx, typeck: Some(tc) });
    }
    // A failing type op asks for the root's potentially region-dependent goals (a query: once per root).
    if prepared.iter().any(|p| p.infcx.type_op_failed.get()) {
        let goals = tcx.potentially_region_dependent_goals.remove(&typeck.def);
        if let Some(goals) = goals { check_potentially_region_dependent_goals(prog, tcx, env, typeck, goals, v); }
    }

    // The type check's own findings (E0161 and friends) and its internal-error reports.
    for p in &mut prepared {
        let tc = p.typeck.as_mut().unwrap();
        let errors = std::mem::take(&mut tc.summary.errors);
        for bug in std::mem::take(&mut tc.summary.mir_bugs) {
            v.unchecked.push(format!("{name}: MIR bug: {}", render_ids(prog, tcx, &bug.message)));
        }
        for e in errors {
            let d = diagnostics::Diag::new(e.code(), e.span, e.kind.note());
            v.errors.push(diagnostics::capture(prog, typeck.def, &d));
        }
        // E0320: the drop-check rules of a local's type overflowed the recursion limit
        // (DropckOutlivesResult::report_overflows)
        for o in std::mem::take(&mut tc.summary.dropck_overflows) {
            let show = |t| crate::typeck::ty_to_string(false, prog, tcx, t);
            let mut d = diagnostics::Diag::new("E0320", o.span, format!("overflow while adding drop-check rules for `{}`", show(o.ty)));
            d.note(format!("overflowed on `{}`", show(o.overflow_ty)));
            v.errors.push(diagnostics::capture(prog, typeck.def, &d));
        }
    }

    // Field views of the root (S15): the MIR source of callees.
    let own_cache;
    let fv_cache: &SummaryCx = match fv_cache { Some(c) => c, None => { own_cache = SummaryCx::new(); &own_cache } };
    let bodies_of = MirBodies { prog, tcx };
    let relaxed = field_views::relaxed(prog, typeck.def);

    // do_mir_borrowck: nested bodies first.
    let results = {
        let root_bodies: Vec<RootBody<'_>> = prepared.iter_mut().map(|p| RootBody {
            key: p.key, body: &p.mir, moves: &p.moves, infcx: &mut p.infcx as &mut dyn RootBodyOps,
            typeck: p.typeck.take().unwrap(), nested: p.nested,
        }).collect();
        // the closures' capture summaries are made at the first conflict that asks (FieldViews::closure_summaries)
        let closure_bodies: Vec<(u32, &Body)> = root_bodies.iter().filter_map(|r| match r.key {
            ClauseOwner::Closure(id) | ClauseOwner::Coroutine(id) => Some((id.expr, r.body)),
            ClauseOwner::Def(_) => None,
        }).collect();
        let views = FieldViews::new(prog, env, cx.state, fv_cache, &bodies_of, relaxed, closure_bodies);
        let ctxt = BorrowCheckRootCtxt { tcx, prog };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            ctxt.do_mir_borrowck_with_phases::<PHASES>(root_bodies, Some(&views), phases))) {
            Ok(r) => r,
            Err(p) => {
                if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); }
                v.unchecked.push(format!("{name}: internal error in the borrow checker: {}", super::lazy::panic_message(&p)));
                return;
            }
        }
    };

    // diagnostics
    for (p, checked) in prepared.iter().zip(results.bodies.iter()) {
        v.bodies += 1;
        if let Some(why) = checked.result.unsupported.first() {
            v.unchecked.push(format!("{name}: {why}"));
            continue;
        }
        if fast.verifying() && !(checked.result.accepted() && checked.regions.regioncx.advisory_failures.is_empty()
            && checked.deferred_opaque_type_errors.is_empty()) {
            fast_path::verify_fail(format!("{} {name}: {:?}\n{}", ["tier0", "tier1a"][fast.tier], checked.result,
                crate::mir::pretty::print_body(prog, tcx, &name.to_string(), &p.mir)));
        }
        if (crate::lint::enabled() || fast.verifying()) && checked.result.accepted() && matches!(p.owner.kind, OwnerKind::Function | OwnerKind::Closure(_)) {
            unused_mut_bindings(prog, typeck.def, &p.mir, &checked.result.used_mut, |span, pat, binding| {
                if fast.verifying() {
                    let sym = prog.syms.intern_late(binding);
                    if fast_path::simple_mut_span(prog, span.file, span.lo, sym) != Some(pat) {
                        fast_path::verify_fail(format!("{} {name}: unused_mut attribute scope for {binding}, span {span:?}, pattern {pat:?}",
                            ["tier0", "tier1a"][fast.tier]));
                    }
                    fast.observed.push((span.file, span.lo, sym));
                }
                if crate::lint::enabled() { emit_unused_mut(prog, typeck.def, span, pat, binding); }
            });
        }
        // `report_opaque_type_errors`: only when the region inference found no error (those would explain them).
        let opaque_errors = checked.regions.regioncx.errors.is_empty() && !checked.deferred_opaque_type_errors.is_empty();
        // The borrow set, region names and diagnostics context also render advisory warnings. A body with
        // nothing to report builds none of them.
        let r = &checked.result;
        let advisory_warnings = crate::lint::enabled() && !checked.regions.regioncx.advisory_failures.is_empty();
        if !r.errors.is_empty() || !r.region_errors.is_empty() || !r.fv_only.is_empty() || opaque_errors || advisory_warnings {
            let borrows = {
                let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.dataflow_ns);
                BorrowSet::build(tcx, &p.mir, matches!(p.mir.source.kind, BodyKind::Fn | BodyKind::Closure(_)), &p.moves)
            };
            let names = universal_names(tcx, prog, p);
            let mut dcx = DiagCx::new(tcx, prog, p.owner.owner, &p.mir, &p.moves, &checked.regions, &borrows, &names);
            dcx.coroutine_kinds = checked.coroutine_kinds.clone();
            v.errors.extend(diagnostics::render_errors(&dcx, r));
            if opaque_errors {
                v.errors.extend(diagnostics::opaque_types::report_opaque_type_errors(&dcx, &checked.deferred_opaque_type_errors).iter().map(|d| diagnostics::capture(prog, p.owner.owner, d)));
            }
            v.fv_only.extend(diagnostics::render_fv_only(&dcx, r));
        }
        v.fv_records.extend(checked.result.fv_records.iter().cloned());
        v.relaxed_records.extend(checked.result.relaxed_records.iter().cloned());
    }
    // A type op failed and no error of the group explains it (decided after the region errors, so any real
    // error counts): rustc's delayed bug, so the body is not taken as checked.
    if v.errors.len() == errors_before {
        if let Some(p) = prepared.iter().find(|p| p.infcx.type_op_failed.get()) {
            let what = p.infcx.type_op_failure.borrow().clone().unwrap_or_default();
            v.unchecked.push(format!("{name}: a type operation failed and no error explains it: {}", render_ids(prog, tcx, &what)));
        }
    }
}

/// A MIR-bug text with its interned type ids (`TyId(12)`) written out as types, so the unchecked
/// histogram says which types the failing operation was about.
fn render_ids(prog: &Program, tcx: &Tcx, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("TyId(") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 5..];
        match tail.find(')').and_then(|j| tail[..j].parse::<u32>().ok().map(|n| (j, n))) {
            Some((j, n)) => { out.push_str(&crate::typeck::ty_to_string(false, prog, tcx, TyId(n))); rest = &tail[j + 1..]; }
            None => { out.push_str("TyId("); rest = tail; }
        }
    }
    out.push_str(rest);
    out
}

/// A construct the MIR builder does not express (a known gap, named by the check), as opposed to a
/// failure inside the builder (an internal error).
fn is_unsupported_construct(reason: &crate::mir::build::UnsupportedReason) -> bool {
    use crate::mir::build::UnsupportedReason::*;
    matches!(reason, CustomMir | CVariadic | InlineAsm | Reborrow | UnsafeBinder | AsyncDrop | NotYetBuilt(_))
}

fn describe_build_error(reason: &crate::mir::build::UnsupportedReason) -> String {
    use crate::mir::build::UnsupportedReason::*;
    match reason {
        CustomMir => "custom_mir body".into(),
        CVariadic => "C-variadic body".into(),
        InlineAsm => "inline asm".into(),
        Reborrow => "reborrow".into(),
        UnsafeBinder => "unsafe binder".into(),
        AsyncDrop => "async drop".into(),
        TypeckTainted => "typeck reported errors".into(),
        Internal(w) => format!("internal MIR builder error: {w}"),
        UnresolvedFact(f) => format!("unresolved typeck fact: {f}"),
        NotYetBuilt(w) => format!("MIR builder: {w} not built"),
    }
}

/// Where lifetime parameter `name` of the item of `scope` (or of its impl / trait) is declared
/// (rustc's "lifetime `'a` defined here" points at it).
fn lifetime_param_span(prog: &Program, scope: crate::types::RegionScope, name: &str) -> Option<Span> {
    use crate::ast::{GenericParamKind, ItemKind};
    let crate::types::RegionScope::Item(mut d) = scope else { return None };
    for _ in 0..2 {
        if d == crate::program::NO_DEF { return None; }
        let def = prog.def(d);
        let pf = &prog.files[def.file as usize];
        let ast = &pf.ast;
        let generics = match ast.item(def.item).kind {
            ItemKind::Fn(sig, _, _) => Some(ast.fn_sig(sig).generics),
            ItemKind::Impl(r) => Some(ast.row(r).generics),
            ItemKind::Trait(r) => Some(ast.row(r).generics),
            _ => None,
        };
        if let Some(g) = generics {
            for p in ast.list(g.params) {
                if matches!(p.kind, GenericParamKind::Lifetime(_)) && pf.text(p.name) == name { return Some(Span { file: def.file, lo: p.name.lo, hi: p.name.hi }); }
            }
        }
        d = def.parent;
    }
    None
}

/// The universal-region names of a body (DESIGN-C-NLL5 contract 3), from its signature.
fn universal_names(tcx: &Tcx, prog: &Program, p: &Prepared<'_>) -> UniversalNames {
    let mut names = UniversalNames::default();
    let uni_vid = |r| p.typeck_vid(r);
    for (i, u) in p.sig.regions.iter().enumerate() {
        let vid = match u.identity { Identity::Region(_, r) => uni_vid(r), _ => Some(i as super::constraints::RegionVid) };
        let Some(vid) = vid else { continue };
        let ext = match u.identity {
            Identity::Static => ExternalName::Static,
            Identity::Region(scope, r) => match tcx.tys.region_kind(r) {
                crate::types::RegionKind::ReLateParam(_, crate::types::LateParamKind::ClosureEnv) =>
                    ExternalName::ClosureEnv { span: Span::default(), closure_trait: "Fn" },
                // (a late-bound lifetime is liberated by its bound variable, `Anon(var)`, written
                // name or not: the signature's name tells them apart)
                crate::types::RegionKind::ReEarlyParam(_) | crate::types::RegionKind::ReLateParam(_, crate::types::LateParamKind::Named(_) | crate::types::LateParamKind::Anon(_)) if u.name != "'_" =>
                    ExternalName::Named { name: u.name.clone(), span: lifetime_param_span(prog, scope, &u.name).unwrap_or_default(), early: matches!(tcx.tys.region_kind(r), crate::types::RegionKind::ReEarlyParam(_)) },
                _ => ExternalName::Anon,
            },
            Identity::FnBody(_) => continue,
        };
        names.regions.push((vid, ext));
    }
    // The signature's types name its universal regions by their variables, as the region names are looked up.
    let by_vid = |ty| tcx.tys.map_regions(ty, &|r, _| match uni_vid(r) { Some(v) => tcx.tys.intern_region(crate::types::RegionKind::ReVar(v)), None => r }, 0);
    for (i, &ty) in p.sig.inputs.iter().enumerate() {
        let ty = by_vid(ty);
        let span = if i + 1 < p.mir.local_decls.len() { p.mir.local_decls.source_info_at(i + 1).span } else { Span::default() };
        names.inputs.push(InputInfo { ty, ty_span: span, ref_span: matches!(tcx.tys.kind(ty), crate::types::TyKind::Ref(..)).then_some(span) });
    }
    names.output = Some(OutputInfo { ty: by_vid(p.sig.output), span: p.mir.span, ref_span: None, description: "" });
    names.def_descr = match p.owner.kind { OwnerKind::Closure(_) => "closure", OwnerKind::Function => "function", _ => "constant" };
    names.is_fn_def = matches!(p.owner.kind, OwnerKind::Function);
    names.is_const = matches!(p.owner.kind, OwnerKind::Const | OwnerKind::Static | OwnerKind::AssocConst | OwnerKind::InlineConst(_) | OwnerKind::AnonConst(_));
    let _ = prog;
    names
}

impl Prepared<'_> {
    /// The region variable of the universal region named `r` (signature order = variable order).
    fn typeck_vid(&self, r: crate::types::RegionId) -> Option<super::constraints::RegionVid> {
        self.sig.regions.iter().position(|u| matches!(u.identity, Identity::Region(_, x) if x == r)).map(|i| i as super::constraints::RegionVid)
    }
}

/// The analysis MIR of callee instances for field-view summaries: typeck instantiate, build,
/// promote. A callee whose MIR cannot be produced has an unknown summary (the whole borrow).
pub struct MirBodies<'a> { prog: &'a Program, tcx: &'a Tcx }
impl<'a> MirBodies<'a> { pub fn new(prog: &'a Program, tcx: &'a Tcx) -> Self { Self { prog, tcx } } }
impl FvBodies for MirBodies<'_> {
    fn body_of(&self, cx: &EvalCx<'_>, tcx: &Tcx, d: DefId, args: &[TyId]) -> Option<FvBody> {
        let (prog, _) = (self.prog, self.tcx);
        let body = typeck::try_instantiate_body(cx, prog, tcx, d, args).ok()?;
        if !body.errors.is_empty() || body.body.is_none() { return None; }
        let env = TypingEnv {
            limit: crate::tcx::RecursionLimit::for_item(prog, body.def),
            param_env: body.param_env.unwrap_or_default(),
            mode: crate::tcx::TypingMode::borrowck(tcx, prog, body.def),
        };
        let eval = EvalCx::new(prog, tcx, env, cx.state);
        let root = BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, &body).ok()?;
        let owner = CheckedBody::item(prog, d)?;
        let mut mir = crate::memstat::tagged(crate::memstat::Tag::Mir, || build_mir(&root, owner)).ok()?;
        crate::memstat::tagged(crate::memstat::Tag::Mir, || mir_promoted(prog, tcx, env, &BuildProvider { prog, tcx, memo: Default::default() }, &mut mir)).ok()?;
        Some(FvBody { body: mir, env })
    }
}

#[allow(dead_code)]
fn _events(_: &event::BorrowError) {}

/// An anonymous constant that is a body owner of its own is const-checked alone (S5).
pub fn check_anon_const(cx: &EvalCx<'_>, prog: &Program, tcx: &Tcx, body: &typeck::Body, expr: crate::ast::ExprId) -> Vec<event::BorrowError> {
    let env = TypingEnv {
        limit: crate::tcx::RecursionLimit::for_item(prog, body.def),
        param_env: body.param_env.unwrap_or_default(),
        mode: crate::tcx::TypingMode::borrowck(tcx, prog, body.def),
    };
    let eval = EvalCx::new(prog, tcx, env, cx.state);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let root = BuildRoot::new(BuildCx { prog, tcx, env, eval: &eval }, body).ok()?;
        let mut mir = crate::memstat::tagged(crate::memstat::Tag::Mir, || build_mir(&root, CheckedBody { owner: body.def, kind: OwnerKind::AnonConst(expr) })).ok()?;
        let pre = crate::memstat::tagged(crate::memstat::Tag::Mir, || mir_promoted(prog, tcx, env, &BuildProvider { prog, tcx, memo: Default::default() }, &mut mir)).ok()?;
        Some(pre.const_errors.into_iter().map(|e| {
            let mut d = diagnostics::Diag::new(e.code, e.span, e.message);
            d.labels.push((e.span, String::new(), true));
            diagnostics::capture(prog, body.def, &d)
        }).collect::<Vec<_>>())
    }));
    match result {
        Ok(Some(errors)) => errors,
        Ok(None) => Vec::new(),
        Err(p) => { if crate::preempt::is_cancelled(&*p) { std::panic::resume_unwind(p); } Vec::new() }
    }
}

/// rustc_borrowck lib.rs lint_unused_mut: a user binding or argument declared `mut` that no write or
/// mutable borrow needed -- `unused_mut`. The lint points at the binding's own span (`local_decl.source_info.span`,
/// lib.rs:2752): `mut v` in `Some(mut v)`, not the whole pattern; the whole pattern's span finds the attributes.
pub(super) fn unused_mut_bindings(prog: &Program, owner: DefId, mir: &Body, used: &crate::mir::dataflow::BitSet, mut found: impl FnMut(Span, Span, &str)) {
    use crate::mir::{BindingForm, ByRef, LocalInfo, LocalKind, Mutability, VarBindingForm};
    if crate::lint::generated(prog, owner) { return; }
    for i in 0..mir.local_decls.len() {
        // (the resume argument of a coroutine is `_task_context`: a name with a leading underscore is never linted)
        if mir.coroutine.is_some() && i == 2 { continue; }
        let flags = mir.local_decls.flags_at(i);
        if flags.mutability() != Mutability::Mut || used.contains(i) || !matches!(flags.kind(), LocalKind::UserVar | LocalKind::Arg) { continue; }
        let LocalInfo::User(BindingForm::Var(var)) = mir.local_decls.local_info_at(i) else { continue };
        let VarBindingForm { binding_mode: crate::mir::BindingMode(ByRef::No, Mutability::Mut), pat_span, .. } = &**var else { continue };
        let Some(name) = mir.var_debug_info.iter().find(|v| v.place.local.0 as usize == i && v.place.proj.is_empty()).map(|v| v.name.as_str()) else { continue };
        let span = mir.local_decls.source_info_at(i).span;
        if name.starts_with('_') || crate::lint::external(prog, span.file, span.lo) { continue; }
        // (under the attributes of the binding's statement, arm or parameter: its name is in the span)
        found(span, *pat_span, name);
    }
}

pub(super) fn emit_unused_mut(prog: &Program, owner: DefId, span: Span, pat_span: Span, name: &str) {
    let around = crate::lint::attrs_at(prog, owner, pat_span.file, pat_span.lo, pat_span.hi);
    crate::lint::emit_in(prog, owner, &around, &crate::lint::UNUSED_MUT, span.file, span.lo,
        &format!("variable does not need to be mutable -- help: remove this `mut` (`{}`)", name));
}

/// Whether the body takes a reference anywhere: every loan of its borrow set is one of these statements.
fn body_has_borrows(body: &Body) -> bool {
    body.basic_blocks.iter().flat_map(|b| &b.statements)
        .any(|s| matches!(s.kind.as_assign(&body.arena), Some((_, crate::mir::Rvalue::Ref(..)))))
}
