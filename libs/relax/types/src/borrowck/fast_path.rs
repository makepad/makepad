//! Positive certificates for ordinary function bodies. An inconclusive proof leaves all
//! diagnostics, including move errors and lint levels, to the normal borrow-check driver.
use crate::ast::{self, Ast, BinOp, ExprId, ExprKind, ItemKind, Pat, PatId, Stmt, UnOp};
use crate::mir::{self, Body, CallTerm, Place, Operand, Rvalue, StatementKind, TerminatorKind};
use crate::mir::dataflow::{iterate_to_fixpoint, BitSet, EverInitializedPlaces, MaybeUninitializedPlaces};
use crate::mir::move_paths::MoveData;
use crate::program::{DefId, Program, Sym};
use crate::tcx::{Tcx, TypingEnv};
use crate::typeck;
use crate::types::{TyId, TyKind};
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;

#[derive(Debug)]
pub(super) enum FastPathOutcome {
    Certified { unused_mut_spans: Vec<(u32, u32, Sym)> },
    Bail(BailReason),
}

/// Counts typeck roots, including roots which could not be built, exactly once.
pub static FAST_PATH_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub static FAST_PATH_VERIFY_FAILS: AtomicU64 = AtomicU64::new(0);
/// The elided type-check sites whose full path `RELAX_BORROWCK_ELIDE_GROUND=verify` compared.
pub(super) static ELIDE_SITES_VERIFIED: AtomicU64 = AtomicU64::new(0);
static MODE: AtomicU8 = AtomicU8::new(0);
static STATS_ON: AtomicU8 = AtomicU8::new(0);
static PHASE_STATS_ON: OnceLock<bool> = OnceLock::new();
static FV_EXPORT_OFF: AtomicU8 = AtomicU8::new(0);

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BailReason {
    NotPlainFn, NestedChildren, FnQualifiers, GenericsOrWhere, BoundRegions, RelaxedOrEnv,
    Tier0AdjustmentOrUserTy, Tier0UnprovenAst, Tier1aUnprovenMir, Tier1aMoveOrMut,
}

impl BailReason {
    const COUNT: usize = 10;
    const ALL: [Self; Self::COUNT] = [Self::NotPlainFn, Self::NestedChildren, Self::FnQualifiers, Self::GenericsOrWhere,
        Self::BoundRegions, Self::RelaxedOrEnv, Self::Tier0AdjustmentOrUserTy, Self::Tier0UnprovenAst,
        Self::Tier1aUnprovenMir, Self::Tier1aMoveOrMut];
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyClass {
    ASimple, AComplex, BSimple, BComplex, CSimple, CComplex, DSimple, DComplex, MultiFn, Other,
}

impl BodyClass {
    const COUNT: usize = 10;
    const ALL: [Self; Self::COUNT] = [Self::ASimple, Self::AComplex, Self::BSimple, Self::BComplex, Self::CSimple,
        Self::CComplex, Self::DSimple, Self::DComplex, Self::MultiFn, Self::Other];
}

/// Exclusive thread CPU time across all MIR bodies belonging to one typeck root.
#[derive(Default)]
pub struct NllPhaseNs {
    pub moves_ns: Cell<u64>,
    pub setup_renumber_ns: Cell<u64>,
    pub typeck_walk_ns: Cell<u64>,
    pub liveness_ns: Cell<u64>,
    pub region_solve_ns: Cell<u64>,
    pub dataflow_ns: Cell<u64>,
    pub check_ns: Cell<u64>,
}

impl NllPhaseNs {
    fn values(&self) -> [u64; 7] {
        [self.moves_ns.get(), self.setup_renumber_ns.get(), self.typeck_walk_ns.get(),
            self.liveness_ns.get(), self.region_solve_ns.get(), self.dataflow_ns.get(), self.check_ns.get()]
    }
}

pub(super) struct CpuTimer<'a> { start: u64, total: &'a Cell<u64> }
impl<'a> CpuTimer<'a> {
    pub(super) fn new(total: &'a Cell<u64>) -> Self { Self { start: relax_session::clock::cpu_ns(), total } }

    /// Specialize the ordinary borrow check so even the optional timer branches disappear.
    #[inline]
    pub(super) fn phase<const ENABLED: bool>(phases: Option<&'a NllPhaseNs>,
        field: impl FnOnce(&'a NllPhaseNs) -> &'a Cell<u64>) -> Option<Self> {
        if ENABLED { phases.map(|p| Self::new(field(p))) } else { None }
    }
}
impl Drop for CpuTimer<'_> {
    fn drop(&mut self) {
        self.total.set(self.total.get() + relax_session::clock::cpu_ns().saturating_sub(self.start));
    }
}

static CLASS_ROOTS: [AtomicU64; BodyClass::COUNT] = [const { AtomicU64::new(0) }; BodyClass::COUNT];
static CLASS_TOTAL_NS: [AtomicU64; BodyClass::COUNT] = [const { AtomicU64::new(0) }; BodyClass::COUNT];
static CLASS_MIR_NS: [AtomicU64; BodyClass::COUNT] = [const { AtomicU64::new(0) }; BodyClass::COUNT];
static CLASS_NLL_NS: [AtomicU64; BodyClass::COUNT] = [const { AtomicU64::new(0) }; BodyClass::COUNT];
static CLASS_PHASE_NS: [[AtomicU64; 7]; BodyClass::COUNT] = [const { [const { AtomicU64::new(0) }; 7] }; BodyClass::COUNT];
static BAIL_ROOTS: [AtomicU64; BailReason::COUNT] = [const { AtomicU64::new(0) }; BailReason::COUNT];
static BAIL_NLL_NS: [AtomicU64; BailReason::COUNT] = [const { AtomicU64::new(0) }; BailReason::COUNT];

pub(super) fn reset_statics() {
    MODE.store(0, Relaxed);
    STATS_ON.store(0, Relaxed);
    FV_EXPORT_OFF.store(0, Relaxed);
    FAST_PATH_VERIFY_FAILS.store(0, Relaxed);
    ELIDE_SITES_VERIFIED.store(0, Relaxed);
    for stat in &FAST_PATH_STATS { stat.store(0, Relaxed); }
    let tables: [&[AtomicU64]; 6] = [&CLASS_ROOTS, &CLASS_TOTAL_NS, &CLASS_MIR_NS, &CLASS_NLL_NS, &BAIL_ROOTS, &BAIL_NLL_NS];
    for table in tables {
        for stat in table { stat.store(0, Relaxed); }
    }
    for row in &CLASS_PHASE_NS {
        for stat in row { stat.store(0, Relaxed); }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode { Off = 1, Fast = 2, Verify = 3 }

impl Mode {
    pub(super) fn from_env() -> Self {
        match MODE.load(Relaxed) {
            0 => {
                let mode = if std::env::var("RELAX_BORROWCK_FAST_VERIFY").as_deref() == Ok("1") { Self::Verify }
                    else if std::env::var("RELAX_BORROWCK_FAST").as_deref() == Ok("1") { Self::Fast }
                    else { Self::Off };
                MODE.store(mode as u8, Relaxed);
                mode
            }
            3 => Self::Verify,
            2 => Self::Fast,
            _ => Self::Off,
        }
    }
}

fn cached_flag(cache: &AtomicU8, read: impl FnOnce() -> bool) -> bool {
    match cache.load(Relaxed) {
        0 => {
            let on = read();
            cache.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
        value => value == 2,
    }
}

pub fn mode_enabled() -> bool { Mode::from_env() != Mode::Off }
pub fn verify_enabled() -> bool { Mode::from_env() == Mode::Verify }
pub fn stats_enabled() -> bool {
    cached_flag(&STATS_ON, || std::env::var("RELAX_BORROWCK_FAST_STATS").as_deref() == Ok("1") || phase_stats_enabled())
}
pub(super) fn phase_stats_enabled() -> bool {
    *PHASE_STATS_ON.get_or_init(|| std::env::var("RELAX_BORROWCK_PHASE_STATS").as_deref() == Ok("1"))
}

#[cold]
pub(super) fn verify_fail(msg: String) -> ! {
    FAST_PATH_VERIFY_FAILS.fetch_add(1, Relaxed);
    eprintln!("RELAX_BORROWCK_FAST_VERIFY MISMATCH: {msg}");
    panic!("RELAX_BORROWCK_FAST_VERIFY MISMATCH: {msg}");
}

pub fn verify_summary() -> String {
    let [tier0, tier1a, full] = FAST_PATH_STATS.each_ref().map(|n| n.load(Relaxed));
    let mismatches = FAST_PATH_VERIFY_FAILS.load(Relaxed);
    let sites = ELIDE_SITES_VERIFIED.load(Relaxed);
    format!("FAST_PATH_VERIFY tier0={tier0} tier1a={tier1a} full={full} elided_sites={sites} mismatches={mismatches}")
}

pub(super) fn record_stats(class: BodyClass, total_ns: u64, mir_ns: u64, nll_ns: u64, bail: Option<BailReason>, phases: Option<&NllPhaseNs>) {
    let i = class as usize;
    CLASS_ROOTS[i].fetch_add(1, Relaxed);
    CLASS_TOTAL_NS[i].fetch_add(total_ns, Relaxed);
    CLASS_MIR_NS[i].fetch_add(mir_ns, Relaxed);
    CLASS_NLL_NS[i].fetch_add(nll_ns, Relaxed);
    if let Some(phases) = phases {
        for (total, ns) in CLASS_PHASE_NS[i].iter().zip(phases.values()) { total.fetch_add(ns, Relaxed); }
    }
    if let Some(reason) = bail {
        BAIL_ROOTS[reason as usize].fetch_add(1, Relaxed);
        BAIL_NLL_NS[reason as usize].fetch_add(nll_ns, Relaxed);
    }
}

pub fn format_stats() -> String {
    use std::fmt::Write;
    let [tier0, tier1a, full] = FAST_PATH_STATS.each_ref().map(|n| n.load(Relaxed));
    let mut out = format!("FAST_PATH_STATS tier0_hit={tier0} tier1a_hit={tier1a} full_mir={full} verify_fails={}", FAST_PATH_VERIFY_FAILS.load(Relaxed));
    let nll = CLASS_NLL_NS.each_ref().map(|n| n.load(Relaxed));
    let sum = nll.iter().sum::<u64>();
    let pct = |n: u64| if sum == 0 { 0.0 } else { 100.0 * n as f64 / sum as f64 };
    let ms = |n: u64| n as f64 / 1e6;
    let show_phases = phase_stats_enabled();
    for class in BodyClass::ALL {
        let i = class as usize;
        write!(out, "\nFAST_PATH_CLASS class={class:?} roots={} total_ms={:.3} mir_ms={:.3} nll_ms={:.3} %nll={:.2}",
            CLASS_ROOTS[i].load(Relaxed), ms(CLASS_TOTAL_NS[i].load(Relaxed)), ms(CLASS_MIR_NS[i].load(Relaxed)), ms(nll[i]), pct(nll[i])).unwrap();
        if show_phases {
            let [moves, setup, typeck, live, solve, df, check] = CLASS_PHASE_NS[i].each_ref().map(|n| ms(n.load(Relaxed)));
            write!(out, "\nNLL_PHASE class={class:?} moves_ms={moves:.3} setup_ms={setup:.3} typeck_ms={typeck:.3} live_ms={live:.3} solve_ms={solve:.3} df_ms={df:.3} check_ms={check:.3}").unwrap();
        }
    }
    for reason in BailReason::ALL {
        let i = reason as usize;
        let roots = BAIL_ROOTS[i].load(Relaxed);
        if roots != 0 {
            let ns = BAIL_NLL_NS[i].load(Relaxed);
            write!(out, "\nFAST_PATH_BAIL reason={reason:?} roots={roots} nll_ms={:.3} %nll={:.2}", ms(ns), pct(ns)).unwrap();
        }
    }
    out
}

pub(super) fn eligible_gate(prog: &Program, tcx: &Tcx, body: &typeck::Body) -> Result<(), BailReason> {
    use super::body::{BodyKind, CheckedBody};
    use BailReason::*;
    if !body.errors.is_empty() || body.body.is_none()
        || !matches!(CheckedBody::item(prog, body.def), Some(o) if o.kind == BodyKind::Function) { return Err(NotPlainFn); }
    if !body.inline_const_types.is_empty() || !body.closure_sigs.is_empty() { return Err(NestedChildren); }
    if !body.args.is_empty() { return Err(GenericsOrWhere); }
    if !body.hidden_types.is_empty() || !body.deferred_misses.is_empty() || !body.awaits.is_empty() { return Err(NotPlainFn); }
    let d = prog.def(body.def);
    let ast = &prog.files[body.file as usize].ast;
    let item = ast.item(d.item);
    let ItemKind::Fn(s, _, _) = item.kind else { return Err(NotPlainFn) };
    let written = ast.fn_sig(s);
    let sig = tcx.fn_sig(prog, body.def).ok_or(NotPlainFn)?;
    let attrs = ast.list(item.attrs);
    if written.konst || written.asyncness || written.unsafe_ || written.variadic
        || sig.header != crate::types::FnHeader::RUST || sig.rustc_intrinsic()
        || crate::lint::has_attr(prog, d.file, attrs, "rustc_legacy_const_generics")
        || crate::lint::has_attr(prog, d.file, attrs, "custom_mir") { return Err(FnQualifiers); }
    if !written.generics.params.is_empty() || !written.generics.where_.is_empty()
        || !sig.generic_indices().types_consts.is_empty() || body.param_env.unwrap_or_default() != crate::tcx::ParamEnvId::EMPTY {
        return Err(GenericsOrWhere);
    }
    if sig.bound_regions != 0 || !sig.generic_indices().lifetimes.is_empty() || !sig.region_contract().regions.is_empty() { return Err(BoundRegions); }
    if !prog.crates[d.krate as usize].relaxed(prog).is_empty() || super::check::verify_polonius_enabled()
        || !cached_flag(&FV_EXPORT_OFF, || std::env::var_os("RELAX_FV_EXPORT").is_none())
        || tcx.coroutine_stalled_predicates.contains_key(&body.def)
        || tcx.potentially_region_dependent_goals.contains_key(&body.def) {
        return Err(RelaxedOrEnv);
    }
    Ok(())
}

fn scalar(tcx: &Tcx, ty: TyId) -> bool {
    matches!(tcx.tys.kind(ty), TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_))
}

/// A telemetry query, independent of both certificates. Recursive owned fields are
/// region-free when every path through the cycle is region-free.
fn ty_region_free(prog: &Program, tcx: &Tcx, ty: TyId, depth: usize, seen: &mut crate::fxhash::HashMap<TyId, bool>) -> bool {
    let Some(rest) = depth.checked_sub(1) else { return false };
    if scalar(tcx, ty) { return true; }
    if let Some(&known) = seen.get(&ty) { return known; }
    seen.insert(ty, true);
    let mut free = |t| ty_region_free(prog, tcx, t, rest, seen);
    let ok = match *tcx.tys.kind(ty) {
        TyKind::Never | TyKind::Str => true,
        TyKind::Tuple(ts) => tcx.tys.list(ts).iter().copied().all(free),
        TyKind::Array(t, _) | TyKind::Ptr(_, t) | TyKind::Slice(t) => free(t),
        TyKind::FnPtr(ts, ret, _, 0) => free(ret) && tcx.tys.list(ts).iter().copied().all(free),
        TyKind::Adt(d, ts, rs) if tcx.tys.region_args(rs).is_empty() => {
            let args = tcx.tys.list(ts);
            let indices = tcx.generic_indices_of(prog, d);
            tcx.adts.get(&d).is_some_and(|adt| {
                if adt.is_union || !indices.lifetimes.is_empty() || indices.types_consts.len() != args.len()
                    || !args.iter().copied().all(&mut free) { return false; }
                let full = tcx.complete_args(prog, d, args, rs);
                adt.variants.iter().all(|v| v.fields.iter().all(|f| free(tcx.instantiate_ty(prog, d, &full, f.ty))))
            })
        }
        // A concrete const argument contains no region.
        TyKind::Const(c) => c.try_to_target_usize(&tcx.tys).is_some(),
        _ => false,
    };
    seen.insert(ty, ok);
    ok
}

fn is_simple_sig(prog: &Program, tcx: &Tcx, body: &typeck::Body) -> bool {
    use crate::types::RegionKind;
    let item = prog.files[body.file as usize].ast.item(prog.def(body.def).item);
    let ItemKind::Fn(s, _, _) = item.kind else { return false };
    let written = prog.files[body.file as usize].ast.fn_sig(s);
    let Some(sig) = tcx.fn_sig(prog, body.def) else { return false };
    if written.konst || written.asyncness || written.unsafe_ || written.variadic
        || sig.header != crate::types::FnHeader::RUST || sig.rustc_intrinsic()
        || !written.generics.params.is_empty() || !written.generics.where_.is_empty()
        || !sig.generic_indices().types_consts.is_empty() || !sig.generic_indices().lifetimes.is_empty()
        || !sig.region_contract().regions.is_empty() || !body.args.is_empty()
        || body.param_env.unwrap_or_default() != crate::tcx::ParamEnvId::EMPTY { return false; }
    let depth = crate::tcx::RecursionLimit::for_item(prog, body.def).0;
    let mut seen = Default::default();
    let mut regions = crate::fxhash::HashSet::default();
    ty_region_free(prog, tcx, sig.ret, depth, &mut seen) && sig.params(&tcx.tys).iter().all(|&t| {
        let t = match *tcx.tys.kind(t) {
            TyKind::Ref(_, inner, r) if matches!(tcx.tys.region_kind(r), RegionKind::ReBound(0, _)) && regions.insert(r) => inner,
            _ => t,
        };
        ty_region_free(prog, tcx, t, depth, &mut seen)
    })
}

/// Visit just executable MIR, preserving reads of projection indices. Storage and
/// debug metadata do not participate in a loan temporary's use count.
struct ForLocals<F>(F);
impl<F: FnMut(usize)> mir::visit::Visitor for ForLocals<F> {
    fn visit_local(&mut self, local: &mir::Local, ctx: mir::visit::PlaceContext, _: mir::Location) {
        use mir::visit::{NonUseContext as N, PlaceContext};
        if !matches!(ctx, PlaceContext::NonUse(N::StorageLive | N::StorageDead | N::VarDebugInfo)) {
            (self.0)(local.0 as usize);
        }
    }
}

fn plain_operand(op: &Operand) -> Option<usize> {
    match op {
        Operand::Move(p) | Operand::Copy(p) if p.proj.is_empty() => Some(p.local.0 as usize),
        _ => None,
    }
}

pub(super) fn classify_fn_body(prog: &Program, tcx: &Tcx, typeck: &typeck::Body, mir: &Body) -> BodyClass {
    use mir::visit::Visitor;
    use BodyClass::*;
    let simple = is_simple_sig(prog, tcx, typeck);
    let class_d = if simple { DSimple } else { DComplex };
    let mut loans = mir.basic_blocks.iter().flat_map(|bb| &bb.statements).filter_map(|s| match s.kind.as_assign(&mir.arena) {
        Some((p, Rvalue::Ref(..))) => Some(p),
        _ => None,
    }).peekable();
    if loans.peek().is_none() { return if simple { ASimple } else { AComplex }; }

    #[derive(Clone, Default)]
    struct Uses { mentions: u8, loan: bool, call_arg: bool, loan_terminal: bool, forward: Option<usize> }
    let mut uses = vec![Uses::default(); mir.local_decls.len()];
    for p in loans {
        let i = p.local.0 as usize;
        if !p.proj.is_empty() || mir.local_decls.flags_at(i).kind() != mir::LocalKind::Temp || uses[i].loan { return class_d; }
        uses[i].loan = true;
    }
    let depth = crate::tcx::RecursionLimit::for_item(prog, typeck.def).0;
    let mut seen = crate::fxhash::HashMap::default();
    let mut free = |ty| {
        let ok = ty_region_free(prog, tcx, ty, depth, &mut seen);
        // A positive sub-result from a failed walk may depend on its provisional cycle root.
        if !ok { seen.clear(); }
        ok
    };
    for (i, bb) in mir.basic_blocks.iter().enumerate() {
        ForLocals(|i: usize| uses[i].mentions = uses[i].mentions.saturating_add(1))
            .visit_basic_block_data(&mir.arena, mir::BasicBlock(i as u32), bb);
        for stmt in &bb.statements {
            let Some((dest, rhs)) = stmt.kind.as_assign(&mir.arena) else { continue };
            let dest_local = dest.local.0 as usize;
            if !dest.proj.is_empty() || mir.local_decls.flags_at(dest_local).kind() != mir::LocalKind::Temp { continue; }
            let src = match rhs {
                Rvalue::Ref(_, _, p) if mir.arena.projs.elems(p.proj) == [mir::PlaceElem::Deref] => Some(p.local.0 as usize),
                Rvalue::Use(op) | Rvalue::Cast(mir::CastKind::PointerCoercion(mir::PointerCoercion::Unsize, _), op, _) => plain_operand(op),
                _ => None,
            };
            if let Some(src) = src { uses[src].forward = Some(dest_local); }
        }
        if let Some(call) = bb.terminator.as_ref().and_then(|t| t.kind.as_call(&mir.arena)) {
            for i in mir.arena[call.args].iter().filter_map(plain_operand) { uses[i].call_arg = true; }
        }
    }

    // A validated suffix ends at a call argument. Reborrows can start on that
    // same suffix, so visit each local at most once across all loan chains.
    let mut state = vec![0u8; uses.len()]; // 0 = unvisited, 1 = visiting, 2 = validated
    let mut path = Vec::new();
    for start in 0..uses.len() {
        if !uses[start].loan { continue; }
        let mut cur = start;
        while state[cur] != 2 {
            if state[cur] == 1 || uses[cur].mentions != 2 || mir.local_decls.flags_at(cur).kind() != mir::LocalKind::Temp { return class_d; }
            state[cur] = 1;
            path.push(cur);
            if uses[cur].call_arg {
                uses[cur].loan_terminal = true;
                break;
            }
            let Some(next) = uses[cur].forward else { return class_d };
            cur = next;
        }
        for i in path.drain(..) { state[i] = 2; }
    }

    let mut seeds = Vec::new();
    for bb in &mir.basic_blocks {
        if let Some(CallTerm { args, destination, .. }) = bb.terminator.as_ref().and_then(|t| t.kind.as_call(&mir.arena)) {
            if mir.arena[*args].iter().filter_map(plain_operand).any(|i| uses[i].loan_terminal) {
                let Some(ty) = destination.ty(mir, tcx) else { return class_d };
                if !free(ty.ty) {
                    let i = destination.local.0 as usize;
                    if !destination.proj.is_empty() || mir.local_decls.flags_at(i).kind() != mir::LocalKind::Temp { return class_d; }
                    seeds.push(i);
                }
            }
        }
    }
    if seeds.is_empty() { return if simple { BSimple } else { BComplex }; }

    // Only C candidates need a taint graph. Each edge and tainted local is visited
    // once, including cycles and uses that precede their definitions in block order.
    let carries: Vec<bool> = mir.local_decls.tys().iter().map(|&ty| !free(ty)).collect();
    let mut heads = vec![None; carries.len()];
    let mut edges = Vec::new();
    for (i, bb) in mir.basic_blocks.iter().enumerate() {
        let block = mir::BasicBlock(i as u32);
        let mut edge = |src: usize, dest: usize| {
            edges.push((dest, heads[src]));
            heads[src] = Some(edges.len() - 1);
        };
        for (index, stmt) in bb.statements.iter().enumerate() {
            if let Some((p, rhs)) = stmt.kind.as_assign(&mir.arena) {
                let dest = p.local.0 as usize;
                if carries[dest] {
                    ForLocals(|src| edge(src, dest)).visit_rvalue(&mir.arena, rhs, mir::Location { block, statement_index: index });
                }
            }
        }
        if let Some(CallTerm { func, args, destination, .. }) = bb.terminator.as_ref().and_then(|t| t.kind.as_call(&mir.arena)) {
            let dest = destination.local.0 as usize;
            if carries[dest] {
                let at = mir::Location { block, statement_index: bb.statements.len() };
                let mut inputs = ForLocals(|src| edge(src, dest));
                inputs.visit_operand(&mir.arena, func, at);
                for arg in &mir.arena[*args] { inputs.visit_operand(&mir.arena, arg, at); }
            }
        }
    }
    let mut reached = vec![false; carries.len()];
    while let Some(src) = seeds.pop() {
        if std::mem::replace(&mut reached[src], true) { continue; }
        if mir.local_decls.flags_at(src).kind() != mir::LocalKind::Temp { return class_d; }
        let mut next = heads[src];
        while let Some(e) = next {
            let (dest, sibling) = edges[e];
            seeds.push(dest);
            next = sibling;
        }
    }
    if simple { CSimple } else { CComplex }
}

/// `ty: Copy` with no condition left on regions. A type without lifetimes can still have a `Copy`
/// impl that holds only under one (a higher-ranked where-clause): the full check decides that one.
fn copy_proven(prog: &Program, tcx: &Tcx, env: TypingEnv, ty: TyId) -> bool {
    use crate::next_solver::{evaluate_obligation::EvaluationResult, TraitRef};
    let Some(copy) = tcx.lang_items.get(crate::lang_items::LangItem::Copy) else { return false };
    let goal = TraitRef::new(&tcx.tys, copy, &[crate::consts::GenericArg::Type(ty)]);
    tcx.type_implements_trait(prog, env, goal) == EvaluationResult::EvaluatedToOk
}

/// A closed, sized Copy type with no indirection even inside a nominal field. The
/// recursion limit is the owner's; invalid recursive or unresolved declarations bail.
fn copy_shape(tcx: &Tcx, ty: TyId, depth: usize, seen: &mut crate::fxhash::HashMap<TyId, bool>) -> bool {
    if scalar(tcx, ty) { return true; }
    if let Some(&known) = seen.get(&ty) { return known; }
    let Some(rest) = depth.checked_sub(1) else { return false };
    seen.insert(ty, false);
    let ok = match *tcx.tys.kind(ty) {
        TyKind::Tuple(ts) => tcx.tys.list(ts).iter().all(|&t| copy_shape(tcx, t, rest, seen)),
        TyKind::Array(t, n) => n.try_to_target_usize(&tcx.tys).is_some() && copy_shape(tcx, t, rest, seen),
        TyKind::Adt(d, args, regions) if tcx.tys.list(args).is_empty() && tcx.tys.region_args(regions).is_empty() =>
            tcx.adts.get(&d).is_some_and(|a| !a.is_union && !a.variants.is_empty() && tcx.adt_destructor(d).is_none()
                && a.variants.iter().all(|v| v.fields.iter().all(|f| copy_shape(tcx, f.ty, rest, seen)))),
        _ => false,
    };
    seen.insert(ty, ok);
    ok
}

// Both the lint location and its attribute lookup range must be recoverable from the
// certificate. Other spellings, expanded tokens and destructuring are handled by MIR.
pub(super) fn simple_mut_span(prog: &Program, file: u32, pos: u32, name: Sym) -> Option<mir::Span> {
    let pf = &prog.files[file as usize];
    let ident = prog.syms.str(name).as_bytes();
    let hi = pos.checked_add(4)?.checked_add(u32::try_from(ident.len()).ok()?)?;
    (hi <= pf.src_len && pf.bytes(pos, pos + 4) == b"mut " && pf.bytes(pos + 4, hi) == ident)
        .then_some(mir::Span { file, lo: pos, hi })
}

pub(super) fn emit(prog: &Program, owner: DefId, spans: &[(u32, u32, Sym)]) {
    if !crate::lint::enabled() { return; }
    for &(file, pos, name) in spans {
        let span = simple_mut_span(prog, file, pos, name).expect("certified binding span");
        super::driver::emit_unused_mut(prog, owner, span, span, prog.syms.str(name));
    }
}

struct LocalState {
    is_mut: bool,
    initialized: bool,
    assigned_or_mut_used: bool,
    ty: TyId,
    lint: Option<(u32, u32, Sym)>,
}

struct AstProof<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    env: TypingEnv,
    ast: &'a Ast,
    body: &'a typeck::Body,
    locals: Vec<Option<LocalState>>,
    shapes: crate::fxhash::HashMap<TyId, bool>,
    copy: crate::fxhash::HashSet<TyId>,
}

impl AstProof<'_> {
    fn copy(&mut self, ty: TyId) -> bool {
        if self.copy.contains(&ty) { return true; }
        if !copy_shape(self.tcx, ty, self.env.limit.0, &mut self.shapes) || !copy_proven(self.prog, self.tcx, self.env, ty) { return false; }
        self.copy.insert(ty);
        true
    }

    fn bind(&mut self, pat: PatId, initialized: bool) -> Option<()> {
        let ty = *self.body.pat_ty.get(self.body.pat_ix(pat))?;
        if !self.copy(ty) { return None; }
        let Pat::Ident { by_ref: false, mutbl, name, sub } = *self.ast.pat(pat) else { return None };
        if sub.is_some() || self.body.pat_bind_ref.contains_key(&pat.0)
            || self.body.pat_derefs.contains_key(&pat.0) || self.body.pat_res.contains_key(&pat.0) { return None; }
        let i = *self.body.pat_local.get(&pat.0)? as usize;
        let local = self.body.locals.get(i)?;
        if local.ty != ty || local.pat != pat.0 || local.mutable != mutbl || self.locals.get(i)?.is_some() { return None; }
        let lint = if mutbl && !self.prog.syms.str(local.name).starts_with('_') && !crate::lint::generated(self.prog, self.body.def) {
            let span = simple_mut_span(self.prog, self.body.file, name.lo.checked_sub(4)?, local.name)?;
            if span.hi != name.hi || crate::lint::external(self.prog, span.file, span.lo) { return None; }
            Some((span.file, span.lo, local.name))
        } else { None };
        self.locals[i] = Some(LocalState { is_mut: mutbl, initialized, assigned_or_mut_used: false, ty, lint });
        Some(())
    }

    fn local(&self, expr: ExprId) -> Option<usize> {
        if !matches!(self.ast.expr(expr).kind(), ExprKind::Path(_)) { return None; }
        let typeck::Res::Local(i) = *self.body.res.get(&expr.0)? else { return None };
        let local = self.locals.get(i as usize)?.as_ref()?;
        (self.body.ty(expr) == local.ty).then_some(i as usize)
    }

    fn field_base(&self, expr: ExprId, base: ExprId) -> Option<ExprId> {
        let (_, i) = *self.body.field_idx.get(&expr.0)?;
        let ty = mir::PlaceTy::from_ty(self.body.ty(base)).field_ty(self.prog, self.tcx, self.env, mir::FieldIdx(i))?;
        (ty == self.body.ty(expr)).then_some(base)
    }

    fn literal(&self, expr: ExprId, kind: ast::LitKind, ty: TyId) -> bool {
        use ast::LitKind;
        use crate::program::Prim;
        let (lo, hi) = self.ast.expr_span(expr);
        let pf = &self.prog.files[self.body.file as usize];
        if hi < lo || hi > pf.src_len { return false; }
        let Ok(text) = std::str::from_utf8(pf.bytes(lo, hi)) else { return false };
        match (kind, self.tcx.tys.kind(ty)) {
            (LitKind::Bool(_), TyKind::Bool) => true,
            (LitKind::Int, TyKind::Int(_)) => crate::const_fold::parse_int_lit(text).is_some(),
            (LitKind::Float | LitKind::Int, TyKind::Float(Prim::F32 | Prim::F64)) => {
                let number = text.replace('_', "");
                let digits = number.strip_suffix("f32").or_else(|| number.strip_suffix("f64")).unwrap_or(&number);
                digits.parse::<f64>().is_ok()
            }
            (LitKind::Char, TyKind::Char) => !crate::lit::unescape_str(text).is_empty(),
            (LitKind::Byte, TyKind::Int(Prim::U8)) => !crate::lit::unescape_bytes(text).is_empty(),
            _ => false,
        }
    }

    fn walk_tier0_expr(&mut self, expr: ExprId) -> Option<()> {
        let ty = *self.body.expr_ty.get(self.body.expr_ix(expr))?;
        if !self.copy(ty) { return None; }
        match self.ast.expr(expr).kind() {
            ExprKind::Lit(kind) if self.literal(expr, kind, ty) => {}
            ExprKind::Path(_) => { self.locals[self.local(expr)?].as_ref()?.initialized.then_some(())?; }
            ExprKind::Paren(e) => self.walk_tier0_expr(e)?,
            ExprKind::Unary(UnOp::Not | UnOp::Neg, e) if scalar(self.tcx, ty) => self.walk_tier0_expr(e)?,
            ExprKind::Binary(_, a, b) if scalar(self.tcx, self.body.ty(a)) && scalar(self.tcx, self.body.ty(b)) => {
                self.walk_tier0_expr(a)?;
                self.walk_tier0_expr(b)?;
            }
            ExprKind::Field(base, _) | ExprKind::TupleField(base, _) => self.walk_tier0_expr(self.field_base(expr, base)?)?,
            ExprKind::Tuple(es) | ExprKind::Array(es) => for &e in self.ast.list(es) { self.walk_tier0_expr(e)?; },
            ExprKind::Block(b, label) if label.is_none() => self.pure_block(b, ty)?,
            ExprKind::If(cond, then, other) if self.locals.iter().flatten().all(|l| l.initialized) => {
                self.walk_tier0_expr(cond)?;
                self.pure_block(then, ty)?;
                match other.get() {
                    Some(e) if self.body.ty(e) == ty => self.walk_tier0_expr(e)?,
                    None if ty == self.tcx.tys.unit => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }

    // Branches contain only reads. Their evaluation cannot change initialization or
    // justify a missing mut lint even when MIR simplifies away a constant branch.
    fn pure_block(&mut self, b: ast::BlockId, ty: TyId) -> Option<()> {
        match self.ast.list(self.ast.block(b).stmts()) {
            [] if ty == self.tcx.tys.unit => Some(()),
            [Stmt::Expr(false, e)] if self.body.ty(*e) == ty => self.walk_tier0_expr(*e),
            _ => None,
        }
    }

    fn statement_expr(&mut self, expr: ExprId) -> Option<()> {
        match self.ast.expr(expr).kind() {
            ExprKind::Assign(lhs, rhs) | ExprKind::AssignOp(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::BitXor
                | BinOp::BitAnd | BinOp::BitOr | BinOp::Shl | BinOp::Shr, lhs, rhs) => {
                let compound = matches!(self.ast.expr(expr).kind(), ExprKind::AssignOp(..));
                if self.body.ty(expr) != self.tcx.tys.unit || !self.copy(self.body.ty(expr))
                    || (compound && !scalar(self.tcx, self.body.ty(lhs))) { return None; }
                self.walk_tier0_expr(rhs)?;
                let mut root = lhs;
                while let ExprKind::Field(base, _) | ExprKind::TupleField(base, _) = self.ast.expr(root).kind() {
                    if !self.copy(self.body.ty(root)) { return None; }
                    root = self.field_base(root, base)?;
                }
                let i = self.local(root)?;
                let local = self.locals[i].as_mut()?;
                if !local.is_mut || (!local.initialized && (compound || lhs != root)) { return None; }
                local.assigned_or_mut_used |= local.initialized;
                local.initialized = true;
            }
            _ => return self.walk_tier0_expr(expr),
        }
        Some(())
    }

    fn prove(&mut self) -> Option<()> {
        let sig = self.tcx.fn_sig(self.prog, self.body.def)?;
        if sig.params(&self.tcx.tys).len() != self.body.param_pats.len() || !self.copy(sig.ret) || sig.ret != self.body.ret { return None; }
        for (&ty, &p) in sig.params(&self.tcx.tys).iter().zip(self.body.param_pats.iter()) {
            if self.body.pty(p) != ty { return None; }
            self.bind(p, true)?;
        }
        let stmts = self.ast.list(self.ast.block(self.body.body?).stmts());
        let result_ty = match stmts.last() {
            Some(Stmt::Expr(false, e)) => self.body.ty(*e),
            _ => self.tcx.tys.unit,
        };
        if sig.ret != result_ty { return None; }
        for stmt in stmts {
            match *stmt {
                Stmt::Let(r) => {
                    let s = self.ast.row(r);
                    if s.else_.is_some() || s.is_super() { return None; }
                    if let Some(init) = s.init.get() {
                        if self.body.ty(init) != self.body.pty(s.pat) { return None; }
                        self.walk_tier0_expr(init)?;
                    }
                    self.bind(s.pat, s.init.is_some())?;
                }
                Stmt::Expr(_, e) => self.statement_expr(e)?,
                Stmt::Empty => {}
                _ => return None,
            }
        }
        Some(())
    }
}

pub(super) fn try_tier0_ast(prog: &Program, tcx: &Tcx, env: TypingEnv, body: &typeck::Body) -> FastPathOutcome {
    if !body.adjustments.is_empty() || !body.user_provided_types.is_empty() || !body.binops.is_empty() {
        return FastPathOutcome::Bail(BailReason::Tier0AdjustmentOrUserTy);
    }
    let mut walk = AstProof { prog, tcx, env, body, ast: &prog.files[body.file as usize].ast,
        locals: (0..body.locals.len()).map(|_| None).collect(), shapes: Default::default(), copy: Default::default() };
    if walk.prove().is_none() { return FastPathOutcome::Bail(BailReason::Tier0UnprovenAst); }
    let spans = walk.locals.into_iter().flatten().filter(|l| l.initialized && !l.assigned_or_mut_used).filter_map(|l| l.lint).collect();
    FastPathOutcome::Certified { unused_mut_spans: spans }
}

// A nominal type can hide a reference even when it takes no lifetime arguments.
// Inspect its instantiated fields. Raw pointers in an owned representation (Vec)
// are fine: the MIR scan excludes pointer operands, borrows and dereferences.
fn reference_free(prog: &Program, tcx: &Tcx, ty: TyId, depth: usize, seen: &mut crate::fxhash::HashMap<TyId, bool>) -> bool {
    if scalar(tcx, ty) { return true; }
    if let Some(&known) = seen.get(&ty) { return known; }
    let Some(rest) = depth.checked_sub(1) else { return false };
    seen.insert(ty, false);
    let ok = match *tcx.tys.kind(ty) {
        TyKind::Tuple(ts) => tcx.tys.list(ts).iter().all(|&t| reference_free(prog, tcx, t, rest, seen)),
        TyKind::Array(t, _) | TyKind::Ptr(_, t) | TyKind::Slice(t) => reference_free(prog, tcx, t, rest, seen),
        TyKind::Adt(d, ts, rs) if tcx.tys.region_args(rs).is_empty() => {
            let Some(adt) = tcx.adts.get(&d) else { return false };
            let args = tcx.tys.list(ts);
            let indices = tcx.generic_indices_of(prog, d);
            if adt.is_union || !indices.lifetimes.is_empty() || indices.types_consts.len() != args.len()
                || !args.iter().all(|&t| reference_free(prog, tcx, t, rest, seen)) { return false; }
            let full = tcx.complete_args(prog, d, args, rs);
            adt.variants.iter().all(|v| v.fields.iter().all(|f|
                reference_free(prog, tcx, tcx.instantiate_ty(prog, d, &full, f.ty), rest, seen)))
        }
        _ => false,
    };
    seen.insert(ty, ok);
    ok
}

/// Only closed value types. Dropck on even a region-free nominal type can overflow
/// (E0320). Ask the same drop query, and require a result without region constraints.
fn owned_shape(prog: &Program, tcx: &Tcx, env: TypingEnv, ty: TyId) -> bool {
    use crate::next_solver::dropck_outlives::{trivial_dropck_outlives, DropckOutlives};
    use crate::next_solver::type_op::{ParamEnvAnd, TypeOp};
    fn closed(tcx: &Tcx, ty: TyId) -> bool {
        match *tcx.tys.kind(ty) {
            TyKind::Tuple(ts) => tcx.tys.list(ts).iter().all(|&t| closed(tcx, t)),
            TyKind::Array(t, n) => n.try_to_target_usize(&tcx.tys).is_some() && closed(tcx, t),
            TyKind::Adt(d, args, regions) => tcx.adts.get(&d).is_some_and(|a| !a.is_union)
                && tcx.tys.region_args(regions).is_empty() && tcx.tys.list(args).iter().all(|&t| closed(tcx, t)),
            _ => scalar(tcx, ty),
        }
    }
    if !closed(tcx, ty) { return false; }
    if scalar(tcx, ty) || ty == tcx.tys.unit { return true; }
    let Some(sized) = tcx.lang_items.get(crate::lang_items::LangItem::Sized) else { return false };
    let goal = crate::next_solver::TraitRef { def_id: sized, args: tcx.tys.mk_list(&[crate::consts::GenericArg::Type(ty)]) };
    if !tcx.type_implements_trait(prog, env, goal).must_apply_modulo_regions() { return false; }
    if trivial_dropck_outlives(tcx, ty) { return true; }
    let infcx = crate::infer::InferCtxt::new(tcx, env.mode, env.limit);
    let op = ParamEnvAnd { param_env: env.param_env, value: DropckOutlives { dropped_ty: ty } };
    let Ok(result) = op.fully_perform(&infcx, prog) else { return false };
    result.constraints.is_none_or(|c| c.is_empty()) && result.output.overflows.is_empty()
        && result.output.kinds.iter().all(|a| matches!(a, crate::consts::GenericArg::Type(t) if closed(tcx, *t)))
}

/// Every admitted operand and assignment must agree by type identity, so there is no
/// normalization, subtyping, or call-site obligation for MIR type checking to discharge.
struct MirProof<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    env: TypingEnv,
    body: &'a Body,
}

impl MirProof<'_> {
    fn place_ty(&self, p: &Place) -> Option<TyId> {
        let mut ty = self.body.local_decls.get_ty(p.local.0 as usize)?;
        for elem in self.body.arena.projs.elems(p.proj) {
            let mir::PlaceElem::Field(field, next) = *elem else { return None };
            if let TyKind::Adt(d, ..) = self.tcx.tys.kind(ty) {
                if self.tcx.adt_destructor(*d).is_some() || self.tcx.adts.get(d)?.is_union { return None; }
            }
            if mir::PlaceTy::from_ty(ty).field_ty(self.prog, self.tcx, self.env, field)? != next
                || !owned_shape(self.prog, self.tcx, self.env, next) { return None; }
            ty = next;
        }
        Some(ty)
    }

    fn operand_ty(&self, op: &Operand) -> Option<TyId> {
        match op {
            Operand::Move(p) => self.place_ty(p),
            Operand::Copy(p) => {
                let t = self.place_ty(p)?;
                copy_proven(self.prog, self.tcx, self.env, t).then_some(t)
            }
            Operand::Constant(c) if self.body.arena[*c].user_ty.is_none() => match self.body.arena[*c].const_ {
                mir::Const::Val(mir::ConstValue::Scalar(mir::Scalar::Int(_)), t) if scalar(self.tcx, t) => Some(t),
                mir::Const::Val(mir::ConstValue::ZeroSized, t) if t == self.tcx.tys.unit => Some(t),
                _ => None,
            },
            _ => None,
        }
    }

    fn assign(&self, lhs: &Place, rhs: &Rvalue) -> Option<()> {
        let ty = self.place_ty(lhs)?;
        match rhs {
            Rvalue::Use(op) => (self.operand_ty(op)? == ty).then_some(()),
            Rvalue::Aggregate(kind, ops) => match (&self.body.arena[*kind], *self.tcx.tys.kind(ty)) {
                (mir::AggregateKind::Tuple, TyKind::Tuple(ts)) => {
                    let fields = self.tcx.tys.list(ts);
                    (ops.len() == fields.len() && self.body.arena[*ops].iter().zip(fields).all(|(op, t)| self.operand_ty(op) == Some(*t))).then_some(())
                }
                (mir::AggregateKind::Adt(d, v, args, None, None), TyKind::Adt(def, ts, rs))
                    if *d == def && args.is_empty() && self.tcx.tys.list(ts).is_empty() && self.tcx.tys.region_args(rs).is_empty()
                        && self.tcx.clauses_of(self.prog, def).is_empty() => {
                    let fields = &self.tcx.adts.get(d)?.variants.get(v.0 as usize)?.fields;
                    (ops.len() == fields.len() && self.body.arena[*ops].iter().zip(fields).all(|(op, f)| self.operand_ty(op) == Some(f.ty))).then_some(())
                }
                _ => None,
            },
            // Ref, RawPtr, indirect calls, casts and other adjustments need the general checker.
            _ => None,
        }
    }

    fn scan(&self) -> Option<()> {
        let b = self.body;
        if !matches!(b.source.kind, mir::BodyKind::Fn) || b.coroutine.is_some() || !b.promoted.is_empty()
            || !b.user_type_annotations.is_empty() || !b.upvars.is_empty() || b.spread_arg.is_some() { return None; }
        let sig = self.tcx.fn_sig(self.prog, b.source.owner)?;
        if sig.ret != b.local_decls.get_ty(0)? || sig.params(&self.tcx.tys).len() != b.arg_count as usize
            || !b.local_decls.tys().get(1..1 + sig.params(&self.tcx.tys).len())?.iter().copied().eq(sig.params(&self.tcx.tys).iter().copied()) { return None; }
        let mut known = crate::fxhash::HashSet::default();
        let mut fields = crate::fxhash::HashMap::default();
        if !b.local_decls.user_tys_empty() { return None; }
        for &ty in b.local_decls.tys() {
            if known.insert(ty) && (!owned_shape(self.prog, self.tcx, self.env, ty)
                || !reference_free(self.prog, self.tcx, ty, self.env.limit.0, &mut fields)) { return None; }
        }
        for block in &b.basic_blocks {
            for s in &block.statements {
                match &s.kind {
                    StatementKind::Assign(lhs, rhs) => self.assign(lhs, &b.arena[*rhs])?,
                    StatementKind::FakeRead(id) => { self.place_ty(&b.arena[*id].place)?; }
                    StatementKind::PlaceMention(p) => { self.place_ty(p)?; }
                    StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::ConstEvalCounter => {}
                    _ => return None,
                }
            }
            match &block.terminator.as_ref()?.kind {
                TerminatorKind::Goto { .. } | TerminatorKind::Return | TerminatorKind::Unreachable
                | TerminatorKind::UnwindResume | TerminatorKind::UnwindTerminate(_) | TerminatorKind::FalseEdge { .. }
                | TerminatorKind::FalseUnwind { .. } => {}
                TerminatorKind::SwitchInt { discr, .. } if matches!(self.tcx.tys.kind(self.operand_ty(discr)?),
                    TyKind::Bool | TyKind::Int(_) | TyKind::Char) => {}
                TerminatorKind::Drop(id) if b.arena[*id].place.proj.is_empty() => {}
                _ => return None,
            }
        }
        Some(())
    }
}

fn initialized(projs: &mir::ProjTable, moves: &MoveData, uninits: &BitSet, p: &Place) -> bool {
    use crate::mir::move_paths::LookupResult;
    match moves.rev_lookup.find(projs, p) {
        LookupResult::Exact(path) => super::check::find_in_move_path_or_its_descendants(moves, path, |i| uninits.contains(i)).is_none(),
        LookupResult::Parent(Some(parent)) => !uninits.contains(parent),
        LookupResult::Parent(None) => false,
    }
}

fn check_moves(prog: &Program, tcx: &Tcx, b: &Body, moves: &MoveData) -> Option<BitSet> {
    let uninit = MaybeUninitializedPlaces::new(prog, tcx, b, moves);
    let ever = EverInitializedPlaces::new(b, moves);
    let uninit = iterate_to_fixpoint(b, &uninit);
    let ever = iterate_to_fixpoint(b, &ever);
    let (mut reads, mut writes) = (uninit.cursor(), ever.cursor());
    let mut used = BitSet::new_empty(b.local_decls.len());
    for (i, data) in b.basic_blocks.iter().enumerate() {
        let block = mir::BasicBlock(i as u32);
        if !uninit.is_reachable(block) { continue; }
        for (index, s) in data.statements.iter().enumerate() {
            let at = mir::Location { block, statement_index: index };
            reads.seek_before_primary_effect(at);
            let ready = |p: &Place| initialized(&b.arena.projs, moves, reads.get(), p);
            let operand = |op: &Operand| match op { Operand::Move(p) | Operand::Copy(p) => ready(p), _ => true };
            match &s.kind {
                StatementKind::Assign(lhs, rhs) => {
                    match &b.arena[*rhs] {
                        Rvalue::Use(op) if operand(op) => {}
                        Rvalue::Aggregate(_, ops) if b.arena[*ops].iter().all(operand) => {}
                        _ => return None,
                    }
                    // A composite rvalue consumes its operands in order. If a location
                    // moves the same base twice, let full MIR distinguish the projections.
                    if moves.loc_map[at].len() > 1 { return None; }
                    writes.seek_before_primary_effect(at);
                    let local = lhs.local.0 as usize;
                    if !lhs.proj.is_empty() && !ready(&Place::local(lhs.local)) { return None; }
                    if writes.get().contains(local) || !lhs.proj.is_empty() {
                        if b.local_decls.flags_at(local).mutability() != mir::Mutability::Mut { return None; }
                        used.insert(local);
                    }
                }
                StatementKind::FakeRead(id) if !ready(&b.arena[*id].place) => return None,
                _ => {}
            }
        }
        reads.seek_before_primary_effect(mir::Location { block, statement_index: data.statements.len() });
        match &data.terminator.as_ref()?.kind {
            TerminatorKind::SwitchInt { discr: Operand::Move(p) | Operand::Copy(p), .. } if !initialized(&b.arena.projs, moves, reads.get(), p) => return None,
            TerminatorKind::Return if !initialized(&b.arena.projs, moves, reads.get(), &Place::local(mir::Local(0))) => return None,
            _ => {}
        }
    }
    super::used_muts::gather_used_muts(b, moves, &mut used);
    Some(used)
}

/// Move gathering interns its paths' places into `body.arena.projs`, so `&mut`.
pub(super) fn try_tier1a_zero_loan(prog: &Program, tcx: &Tcx, env: TypingEnv, body: &mut Body) -> FastPathOutcome {
    let _scratch = tcx.tys.enter_scratch_if_none();
    if (MirProof { prog, tcx, env, body: &*body }).scan().is_none() { return FastPathOutcome::Bail(BailReason::Tier1aUnprovenMir); }
    let moves = MoveData::gather_moves(body, prog, tcx, env, &|_| true);
    let body: &Body = body;
    let Some(used) = check_moves(prog, tcx, body, &moves) else { return FastPathOutcome::Bail(BailReason::Tier1aMoveOrMut) };
    let mut spans = Vec::new();
    let mut exact = true;
    super::driver::unused_mut_bindings(prog, body.source.owner, body, &used, |span, pat, name| {
        let name = prog.syms.get(name);
        if let Some(name) = name.filter(|&n| span == pat && simple_mut_span(prog, span.file, span.lo, n) == Some(pat)) {
            spans.push((span.file, span.lo, name));
        } else { exact = false; }
    });
    if exact { FastPathOutcome::Certified { unused_mut_spans: spans } } else { FastPathOutcome::Bail(BailReason::Tier1aMoveOrMut) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::{def, load};
    use crate::borrowck::driver::{check_root_with, FastCheck};
    use crate::tcx::{EvalCx, EvalState};

    fn check(prog: &Program, tcx: &Tcx, name: &str, mode: Mode) -> (FastCheck, super::super::Verdict) {
        let body = tcx.typeck(prog, def(prog, name));
        assert!(body.errors.is_empty(), "{name}: {:?}", body.errors);
        let state = EvalState::new();
        let cx = EvalCx::new(prog, tcx, TypingEnv::fully_monomorphized(prog), &state);
        let mut fast = FastCheck::new(mode);
        let v = check_root_with(&cx, prog, tcx, &body, None, &mut fast);
        assert!(v.unchecked.is_empty() && v.unsupported.is_empty(), "{name}: {:?} {:?}", v.unchecked, v.unsupported);
        (fast, v)
    }

    #[test]
    fn borrowck_fast_classify_classes_a_b_c_d() {
        use super::super::driver::MirBodies;
        use super::super::field_views::FvBodies;
        use BodyClass::*;
        let (prog, tcx, _) = load(r#"
            struct Value(u32);
            impl Value {
                fn scalar(&self) -> u32 { self.0 }
                fn view(&self) -> &u32 { &self.0 }
            }
            fn a(x: u32) -> u32 { x }
            fn b(x: Value) -> u32 { x.scalar() }
            fn c(x: Value) -> u32 { *x.view() }
            fn d(x: Value) -> u32 { let user = (x.view(),); *user.0 }
            fn read(x: &u32) -> u32 { *x }
            fn reborrow(x: u32) -> u32 { read(&x) }
            fn take_slice(_: &[u32]) {}
            fn unsize(arr: [u32; 2]) { take_slice(&arr) }
            fn take_str(_: &str) {}
            fn deref_coerce(s: String) { take_str(&s) }
            fn user_ref(x: u32) -> u32 { let r = &x; read(r) }
            fn generic<T>(x: T) -> T { x }
            fn distinct(left: &u32, right: &u32) -> u32 { *left + *right }
            fn shared<'a>(left: &'a u32, right: &'a u32) -> u32 { *left + *right }
            enum Recursive { End, More(Box<Recursive>) }
            fn recursive(x: Recursive) -> Recursive { x }
        "#, None);
        let state = EvalState::new();
        let cx = EvalCx::new(&prog, &tcx, TypingEnv::fully_monomorphized(&prog), &state);
        let bodies = MirBodies::new(&prog, &tcx);
        for (name, expected) in [("a", ASimple), ("b", BSimple), ("c", CSimple), ("d", DSimple),
            ("reborrow", BSimple), ("unsize", BSimple), ("deref_coerce", CSimple), ("user_ref", DSimple),
            ("generic", AComplex), ("distinct", ASimple), ("shared", AComplex), ("recursive", ASimple)] {
            let d = def(&prog, name);
            let body = tcx.typeck(&prog, d);
            let args = tcx.generic_indices_of(&prog, d).identity_types_consts(&tcx.tys);
            let mir = bodies.body_of(&cx, &tcx, d, &args).unwrap_or_else(|| panic!("no promoted MIR for {name}")).body;
            assert_eq!(classify_fn_body(&prog, &tcx, &body, &mir), expected, "{name}\n{}", mir::pretty::print_body(&prog, &tcx, name, &mir));
        }
    }

    #[test]
    fn nll_phase_stats_smoke() {
        // The flag is process-wide. The child also isolates the class totals from parallel tests.
        const CHILD: &str = "RELAX_TEST_NLL_PHASE_STATS";
        if std::env::var_os(CHILD).is_none() {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "borrowck::fast_path::tests::nll_phase_stats_smoke", "--test-threads=1"])
                .env(CHILD, "1").env("RELAX_BORROWCK_PHASE_STATS", "1").env_remove("RELAX_BORROWCK_FAST_STATS"));
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let (prog, tcx, _) = load("pub fn measured(x: &mut u32, bump: bool) -> u32 {
            let read = |r: &u32| *r;
            if bump { *x += 1; }
            read(x)
        }", None);
        reset_statics();
        let (_, verdict) = check(&prog, &tcx, "measured", Mode::Off);
        assert!(verdict.errors.is_empty(), "{:?}", verdict.errors);
        assert_eq!(verdict.bodies, 2, "the function and its closure must both be checked");
        let i = BodyClass::MultiFn as usize;
        assert_eq!(CLASS_ROOTS[i].load(Relaxed), 1, "both bodies belong to one MultiFn root");
        let ns = CLASS_PHASE_NS[i].each_ref().map(|n| n.load(Relaxed));
        let nll = CLASS_NLL_NS[i].load(Relaxed);
        for (name, value) in ["moves", "setup", "typeck", "live", "solve", "df", "check"].into_iter().zip(ns) {
            assert!(value > 0, "MultiFn {name} has no CPU time: {ns:?}");
        }
        assert!(ns.iter().sum::<u64>() <= nll + nll / 20, "overlapping phases: {ns:?}, NLL {nll} ns");
        let table = format_stats();
        assert_eq!(table.lines().filter(|l| l.starts_with("NLL_PHASE ")).count(), BodyClass::COUNT);
        assert!(table.contains("\nNLL_PHASE class=MultiFn moves_ms="));
        reset_statics();
        assert_eq!(CLASS_PHASE_NS[i].each_ref().map(|n| n.load(Relaxed)), [0; 7]);
    }

    #[test]
    fn borrowck_fast_verify_fail_increments_and_resets() {
        const CHILD: &str = "RELAX_TEST_BORROWCK_VERIFY_FAILURE";
        if std::env::var_os(CHILD).is_none() {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "borrowck::fast_path::tests::borrowck_fast_verify_fail_increments_and_resets", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1").env("RELAX_BORROWCK_FAST_VERIFY", "1").env("RELAX_BORROWCK_FAST_STATS", "1")
                .env_remove("RELAX_BORROWCK_PHASE_STATS"));
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed")
                && String::from_utf8_lossy(&out.stderr).contains("RELAX_BORROWCK_FAST_VERIFY MISMATCH: test owner"),
                "{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        reset_statics();
        assert!(verify_enabled() && stats_enabled());
        assert_eq!((MODE.load(Relaxed), STATS_ON.load(Relaxed)), (3, 2));
        let panic = std::panic::catch_unwind(|| verify_fail("test owner".into())).unwrap_err();
        assert_eq!(panic.downcast_ref::<String>().map(String::as_str), Some("RELAX_BORROWCK_FAST_VERIFY MISMATCH: test owner"));
        assert_eq!(FAST_PATH_VERIFY_FAILS.load(Relaxed), 1);
        record_stats(BodyClass::BSimple, 3_000_000, 1_000_000, 2_000_000, Some(BailReason::BoundRegions), None);
        let table = format_stats();
        assert!(!table.contains("NLL_PHASE"));
        assert!(table.contains("class=BSimple roots=1 total_ms=3.000 mir_ms=1.000 nll_ms=2.000 %nll=100.00"));
        assert!(table.contains("reason=BoundRegions roots=1 nll_ms=2.000 %nll=100.00"));
        reset_statics();
        assert_eq!((FAST_PATH_VERIFY_FAILS.load(Relaxed), MODE.load(Relaxed), STATS_ON.load(Relaxed)), (0, 0, 0));
        assert!(!format_stats().contains("FAST_PATH_BAIL"));
    }

    #[test]
    fn borrowck_tier0_certifies_copy_pure_and_bails_on_autoref() {
        let source = r#"
            trait Abs { fn abs(&self) -> u32; }
            impl Abs for u32 { fn abs(&self) -> u32 { *self } }
            pub fn math(x: u32) -> u32 { let mut y = x; y += 2; y * 3 }
            pub fn select(x: u32, y: u32) -> u32 { if x > y { x } else { y } }
            pub fn unused(mut input: u32) -> u32 { let mut value = input; value }
            pub fn method(x: u32) -> u32 { x.abs() }
            pub fn immutable() -> u32 { let x = 1u32; x = 2; x }
            pub fn borrow(x: u32) -> u32 { let a = &x; *a }
        "#;
        let (prog, tcx, _) = load(source, None);
        for (name, tier, error) in [("math", 0, None), ("select", 0, None), ("unused", 0, None), ("method", 2, None),
            ("immutable", 2, Some("E0384")), ("borrow", 2, None)] {
            let (fast, v) = check(&prog, &tcx, name, Mode::Verify);
            assert_eq!(fast.tier, tier, "{name}");
            assert_eq!(v.errors.iter().map(|e| e.code).collect::<Vec<_>>(), error.into_iter().collect::<Vec<_>>(), "{name}");
            if name == "unused" {
                let body = tcx.typeck(&prog, def(&prog, name));
                let env = TypingEnv::fully_monomorphized(&prog);
                let FastPathOutcome::Certified { unused_mut_spans } = try_tier0_ast(&prog, &tcx, env, &body) else { panic!("unused") };
                let expected = ["input", "value"].map(|s| (body.file, source.find(&format!("mut {s}")).unwrap() as u32, prog.syms.get(s).unwrap()));
                assert_eq!(unused_mut_spans, expected);
            }
        }
    }

    /// `W: Copy` rests on `&'x u8: Stat` for every `'x`, which only `'static` has: the type check
    /// leaves that to the borrow check, so neither certificate may take the copy for proven.
    #[test]
    fn borrowck_fast_leaves_a_region_conditional_copy_to_the_full_check() {
        let (prog, tcx, _) = load(r#"
            trait Stat {}
            impl<'a> Stat for &'a u8 where 'a: 'static {}
            #[derive(Clone)]
            pub struct W(u8);
            impl Copy for W where for<'x> &'x u8: Stat {}
            pub fn duplicate(x: W) -> (W, W) { (x, x) }
        "#, None);
        let (_, full) = check(&prog, &tcx, "duplicate", Mode::Off);
        assert!(!full.errors.is_empty(), "the full check refuses the copy");
        for mode in [Mode::Fast, Mode::Verify] {
            let (fast, v) = check(&prog, &tcx, "duplicate", mode);
            assert_eq!(fast.tier, 2);
            assert_eq!(v.errors.iter().map(|e| e.code).collect::<Vec<_>>(), full.errors.iter().map(|e| e.code).collect::<Vec<_>>());
        }
    }

    #[test]
    fn borrowck_tier1a_certifies_owned_moves_and_bails_on_use_after_move() {
        let (prog, tcx, _) = load(r#"
            pub struct Packet(String);
            pub struct Hidden(&'static u32);
            pub fn hidden(x: Hidden) -> Hidden { x }
            pub fn owned(x: String) -> String { x }
            pub fn wrap(x: String) -> Packet { Packet(x) }
            pub fn parts(pair: (String, String)) -> String { let _first = pair.0; pair.1 }
            pub fn partial(pair: (String, String)) -> (String, String) { let _first = pair.0; pair }
            pub fn moved(x: String) -> String { let _first = x; x }
            pub fn loan(x: String) { let _r = &x; }
        "#, None);
        for (name, tier, error) in [("owned", 1, None), ("wrap", 1, None), ("parts", 1, None),
            ("partial", 2, Some("E0382")), ("moved", 2, Some("E0382")), ("loan", 2, None), ("hidden", 2, None)] {
            let (fast, v) = check(&prog, &tcx, name, Mode::Verify);
            assert_eq!(fast.tier, tier, "{name}");
            assert_eq!(v.errors.iter().map(|e| e.code).collect::<Vec<_>>(), error.into_iter().collect::<Vec<_>>(), "{name}");
        }
    }

    #[test]
    fn borrowck_fast_verify_oracle_zero_diffs() {
        const CHILD: &str = "RELAX_TEST_BORROWCK_FAST_ORACLE";
        if std::env::var_os(CHILD).is_none() {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "borrowck::fast_path::tests::borrowck_fast_verify_oracle_zero_diffs", "--test-threads=1"])
                .env(CHILD, "1").env("RELAX_BORROWCK_FAST_VERIFY", "1"));
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            return;
        }
        let (mut prog, tcx, user) = load(r#"
            pub fn scopes(#[allow(unused_mut)] mut input: u32) -> u32 {
                #[deny(unused_mut)] let mut value = input;
                value
            }
            pub fn pass_owned(mut text: String) -> String { text }
        "#, None);
        prog.crates[user as usize].validate = true;
        crate::lint::enable();
        for (name, tier) in [("scopes", 0), ("pass_owned", 1)] {
            let reports = |mode| {
                let ((fast, v), reported) = crate::lint::capture(|| check(&prog, &tcx, name, mode));
                assert!(v.errors.is_empty());
                (fast.tier, reported.into_iter().map(|r| (r.level, r.lint, r.line)).collect::<Vec<_>>())
            };
            let (full, expected) = reports(Mode::Off);
            assert_eq!(full, 2);
            assert_eq!(expected.len(), 1, "{name}: {expected:?}");
            assert_eq!(expected[0].1, "unused_mut");
            let (verified, oracle) = reports(Mode::from_env());
            assert_eq!((verified, &oracle), (tier, &expected));
            let (certified, actual) = reports(Mode::Fast);
            assert_eq!((certified, &actual), (tier, &expected));
        }
    }
}
