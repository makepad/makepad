// ported from N:rustc_borrowck/src/lib.rs @8d1a764 (MirBorrowckCtxt)
use super::borrow_set::{BorrowData, BorrowSet, LocalsStateAtExit};
use super::field_views::FieldViews;
use super::borrowck_errors::{AccessKind, BorrowInfo, BorrowckError, Detail, ErrorKind, FvNote, InitAction, MoveSite};
use super::dataflow::{Borrowck, BorrowckDomain};
use super::fast_path::{CpuTimer, NllPhaseNs};
use super::mir_nll::MirRegionResult;
use super::path_utils::{each_borrow_involving_path, is_active};
use super::places_conflict::{borrow_conflicts_with_elems, AccessDepth, ArtificialField, PlaceConflictBias};
use super::prefixes::{prefixes, PrefixSet};
use crate::mir::dataflow::{BitSet, EverInitializedPlaces};
use crate::mir::move_paths::{InitKind, LookupResult, MoveData};
use crate::mir::visit::Visitor;
use crate::mir::*;
use crate::program::Program;
use crate::tcx::Tcx;
use crate::types::TyKind;
use std::ops::ControlFlow;
use AccessDepth::{Deep, Shallow};
use ErrorKind::*;

#[derive(Debug)]
pub struct MirBorrowckResult {
    pub errors: Vec<BorrowckError>,
    pub used_mut: BitSet,
    /// Missing MIR contracts are a stopped check, never an acceptance verdict.
    pub unsupported: Vec<&'static str>,
    /// Fields of the closure environment this (closure) body mutated through, to be marked `mut` by its creator.
    pub used_mut_upvars: Vec<FieldIdx>,
    pub region_errors: Vec<super::region_infer::RegionErrorKind>,
    pub tainted_by_errors: bool,
    /// Relaxed crates: conflicts accepted only with field views / extended two-phase borrows
    /// (rustc would reject them), and the records the export to rustc rewrites.
    pub fv_only: Vec<BorrowckError>,
    pub fv_records: Vec<super::field_views::FvRecordRaw>,
    /// Relaxed crates: conflicts accepted by an analysis stronger than NLL (Polonius, disjoint
    /// indices), with the facts their export to rustc needs.
    pub relaxed_records: Vec<super::field_views::RelaxedRecord>,
}
impl MirBorrowckResult {
    pub fn accepted(&self) -> bool { self.errors.is_empty() && self.unsupported.is_empty() && self.region_errors.is_empty() && !self.tainted_by_errors }
}

/// Check one typed, renumbered analysis MIR body against its solved regions.
/// MoveData is the same body-owned, Copy-filtered arena used by MIR type checking.
/// C-NLL5 supplies it and the region input; this entry never invokes BIR borrowck.
pub fn mir_borrowck(tcx: &Tcx, prog: &Program, body: &Body, regions: &mut MirRegionResult, moves: &MoveData) -> MirBorrowckResult {
    mir_borrowck_fv(tcx, prog, body, regions, moves, None)
}

/// `mir_borrowck` with relaxed-Rust field views (field_views/check_hook.rs).
pub fn mir_borrowck_fv(tcx: &Tcx, prog: &Program, body: &Body, regions: &mut MirRegionResult, moves: &MoveData, fv: Option<&FieldViews<'_>>) -> MirBorrowckResult {
    mir_borrowck_nested(tcx, prog, body, regions, moves, fv, &NestedUsedMut::default())
}

/// What the nested bodies of a body reported: the closure fields each mutated through (`used_mut_upvars`),
/// which the creator turns into uses of the captured variables.
#[derive(Default)]
pub struct NestedUsedMut(pub Vec<(ClosureId, Vec<FieldIdx>)>);
impl NestedUsedMut {
    fn get(&self, id: ClosureId) -> Option<&[FieldIdx]> { self.0.iter().find(|(c, _)| *c == id).map(|(_, f)| &f[..]) }
}

/// `mir_borrowck_fv` for a body that creates closures: `nested` has their results.
///
/// The verdict is NLL's, as stable rustc's (1.97.1 runs no Polonius). Polonius (rustc's location-sensitive
/// "polonius alpha", `-Zpolonius=next`, ported in polonius/) decides only (a) for a body NLL rejects in a
/// crate with relaxed Rust's `polonius` feature: the NLL errors Polonius does not have are accepted and
/// reported as such (`fv_only`, with a `relaxed_records` entry for the export to rustc), and (b) in the
/// opt-in verification sample, where Polonius must accept what NLL accepts.
pub fn mir_borrowck_nested(tcx: &Tcx, prog: &Program, body: &Body, regions: &mut MirRegionResult, moves: &MoveData, fv: Option<&FieldViews<'_>>, nested: &NestedUsedMut) -> MirBorrowckResult {
    mir_borrowck_nested_with_phases::<false>(tcx, prog, body, regions, moves, fv, nested, None)
}

pub(super) fn mir_borrowck_nested_with_phases<const PHASES: bool>(tcx: &Tcx, prog: &Program, body: &Body, regions: &mut MirRegionResult,
    moves: &MoveData, fv: Option<&FieldViews<'_>>, nested: &NestedUsedMut, phases: Option<&NllPhaseNs>) -> MirBorrowckResult {
    let nll = check_with_scopes_fv::<PHASES>(prog, tcx, body, regions, moves, fv, nested, phases);
    if !nll.unsupported.is_empty() { return nll; }
    let verify = nll.accepted() && verify_polonius_sample();
    let relaxed = !nll.errors.is_empty() && relaxed_feature(prog, body, "polonius");
    if !verify && !relaxed { return nll; }
    let polonius_regions = compute_polonius_regions::<PHASES>(tcx, prog, body, regions, moves, phases);
    let mut polonius = check_with_scopes_fv::<PHASES>(prog, tcx, body, &polonius_regions, moves, fv, nested, phases);
    if verify {
        assert!(polonius.accepted(), "Polonius must accept NLL-accepted MIR: {polonius:?}");
        return nll;
    }
    let accepted: Vec<BorrowckError> = nll.errors.iter().filter(|e| !polonius.errors.contains(e)).cloned().collect();
    if accepted.is_empty() { return nll; }
    let feeds = super::field_views::find_feeds(body);
    for mut error in accepted {
        polonius.relaxed_records.push(super::field_views::RelaxedRecord::Polonius(polonius_record(tcx, prog, body, &feeds, &error)));
        error.fv = Some(Box::new(FvNote::Polonius));
        if !polonius.fv_only.contains(&error) { polonius.fv_only.push(error); }
    }
    *regions = polonius_regions;
    polonius
}

/// Whether relaxed Rust `feature` is on for the crate of `body`.
pub(super) fn relaxed_feature(prog: &Program, body: &Body, feature: &str) -> bool {
    relaxed_feature_of(prog, body.source.owner, feature)
}

/// Whether relaxed Rust `feature` is on for the crate of MIR owner `owner`.
fn relaxed_feature_of(prog: &Program, owner: crate::program::DefId, feature: &str) -> bool {
    // MIR whose owner is not a def of `prog` (unit fixtures) belongs to no crate: strict (a
    // body-local owner, a constant of a lazily parsed body, is its skeleton owner's crate's)
    let Some(def) = prog.defs.get(owner.skeleton().0 as usize) else { return false };
    prog.crates.get(def.krate as usize).is_some_and(|c| c.relaxed(prog).iter().any(|f| f == feature))
}

/// The export facts of an NLL error Polonius accepts: the loan NLL kept alive and, when it is the
/// receiver of a std map lookup whose key compares by std's own `Hash`/`Eq`/`Ord`, that lookup (a second
/// lookup with the same key then finds the same entry, which makes the re-lookup rewrite exact).
fn polonius_record(tcx: &Tcx, prog: &Program, body: &Body, feeds: &crate::fxhash::HashMap<Local, super::field_views::Feed>, error: &BorrowckError) -> super::field_views::PoloniusRecord {
    use super::field_views::{Feed, Lookup, PoloniusRecord};
    let span_at = |at: Location| {
        let block = &body.basic_blocks[at.block.0 as usize];
        block.statements.get(at.statement_index).map_or_else(|| block.terminator.as_ref().unwrap().source_info.span, |s| s.source_info.span)
    };
    let Detail::Conflict { borrow, .. } = &error.detail else {
        return PoloniusRecord { code: error.code(), span: error.span, loan: error.span, lookup: None };
    };
    let loan = span_at(borrow.reserve_location);
    let lookup = (|| {
        if !borrow.assigned_place.proj.is_empty() { return None; }
        let Some(Feed::Call(bi, 0)) = feeds.get(&borrow.assigned_place.local).copied() else { return None };
        let term = body.basic_blocks[bi].terminator.as_ref()?;
        let CallTerm { func: Operand::Constant(c), args, .. } = term.kind.as_call(&body.arena)? else { return None };
        let Const::Val(_, fty) = &body.arena[*c].const_ else { return None };
        let TyKind::FnDef(d, _, _) = tcx.tys.kind(*fty) else { return None };
        let mutable = match prog.name(*d) { "get_mut" => true, "get" => false, _ => return None };
        // an inherent method of std's HashMap / BTreeMap (the map is what the loan borrows; Relax's
        // std is one crate, compiler/std/core)
        let map_ty = place_ty(tcx, body, &borrow.borrowed_place);
        let TyKind::Adt(map, ..) = tcx.tys.kind(map_ty) else { return None };
        // reached from a variable through built-in derefs only (no overloaded deref to run twice)
        if !matches!(body.local_decls.kind(borrow.borrowed_place.local), LocalKind::UserVar | LocalKind::Arg) { return None; }
        for (i, elem) in body.arena.projs.elems(borrow.borrowed_place.proj).iter().enumerate() {
            match elem {
                PlaceElem::Field(..) => {}
                PlaceElem::Deref => {
                    let base = borrow.borrowed_place.prefix(&body.arena.projs, i);
                    if !matches!(tcx.tys.kind(place_ty(tcx, body, &base)), TyKind::Ref(..)) { return None; }
                }
                _ => return None,
            }
        }
        if !matches!(prog.def_path(*map).as_str(), "core::collections::hash_map::HashMap" | "core::collections::btree_map::BTreeMap") { return None; }
        if prog.syms.str(prog.crates[prog.def(*d).krate as usize].name) != "core" { return None; }
        // an inherent impl (no trait): std's own method
        let imp = prog.def(prog.def(*d).parent);
        if prog.def(*d).kind != crate::program::DefKind::AssocFn || imp.kind != crate::program::DefKind::Impl { return None; }
        let ast = &prog.files[imp.file as usize].ast;
        if ast.as_impl(&ast.item(imp.item).kind)?.trait_.is_some() { return None; }
        // the key `&Q`: Q's Hash / Eq / Ord must be std's own
        let key = body.arena[*args].get(1)?;
        let key_ty = match key { Operand::Copy(p) | Operand::Move(p) => place_ty(tcx, body, p), Operand::Constant(c) => match &body.arena[*c].const_ { Const::Val(_, t) => *t, _ => return None }, _ => return None };
        let TyKind::Ref(_, q, _) = tcx.tys.kind(key_ty) else { return None };
        if !std_compared(tcx, *q, 0) { return None; }
        Some(Lookup { mutable, call: term.source_info.span })
    })();
    PoloniusRecord { code: error.code(), span: error.span, loan, lookup }
}

fn place_ty(tcx: &Tcx, body: &Body, place: &Place) -> crate::types::TyId {
    body.arena.projs.elems(place.proj).iter().fold(PlaceTy::from_ty(body.local_decls.ty(place.local)),
        |ty, elem| ty.projection_ty(tcx, elem).expect("invalid MIR place")).ty
}

/// Types whose `Hash`, `Eq` and `Ord` are std's own impls (pure functions of the value): integers,
/// `bool`, `char`, `str`, `String`, and references / tuples / arrays / slices of them.
fn std_compared(tcx: &Tcx, ty: crate::types::TyId, depth: u32) -> bool {
    if depth > 8 { return false; }
    match tcx.tys.kind(ty) {
        TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Str => true,
        TyKind::Ref(_, t, _) | TyKind::Slice(t) | TyKind::Array(t, _) => std_compared(tcx, *t, depth + 1),
        TyKind::Tuple(ts) => tcx.tys.list(*ts).iter().all(|t| std_compared(tcx, *t, depth + 1)),
        TyKind::Adt(d, ..) => tcx.lang_items.get(crate::lang_items::LangItem::String) == Some(*d),
        _ => false,
    }
}

// Off by default. A rate of N checks every Nth NLL-accepted body (1 = all).
// Atomic process-local counting needs neither TLS nor a crate-mode input.
fn verify_polonius_rate() -> usize {
    static RATE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| std::env::var("RELAX_POLONIUS_VERIFY").ok().and_then(|s| s.parse().ok()).unwrap_or(0))
}
/// Whether the verification sample is on at all (it then needs the type check's Polonius facts).
/// Asking does not count a body: only `verify_polonius_sample` moves the sample.
pub(super) fn verify_polonius_enabled() -> bool { verify_polonius_rate() != 0 }
static VERIFY_POLONIUS_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn verify_polonius_sample() -> bool { verify_polonius_sample_at(verify_polonius_rate(), &VERIFY_POLONIUS_COUNTER) }
/// Every `rate`th body the sample is asked about (the first one included), counted by `counter`.
fn verify_polonius_sample_at(rate: usize, counter: &std::sync::atomic::AtomicUsize) -> bool {
    rate != 0 && counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % rate == 0
}
#[cfg(test)]
pub(super) fn check_polonius(tcx: &Tcx, prog: &Program, body: &Body, regions: &MirRegionResult, moves: &MoveData) -> MirBorrowckResult {
    check_with_scopes(prog, tcx, body, &compute_polonius_regions::<false>(tcx, prog, body, regions, moves, None), moves)
}
fn compute_polonius_regions<const PHASES: bool>(tcx: &Tcx, prog: &Program, body: &Body, regions: &MirRegionResult,
    moves: &MoveData, phases: Option<&NllPhaseNs>) -> MirRegionResult {
    let invalidated = matches!(body.source.kind, BodyKind::Fn | BodyKind::Closure(_) | BodyKind::Shim(_));
    let borrows = {
        let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.dataflow_ns);
        BorrowSet::build(tcx, body, invalidated, moves)
    };
    let liveness = regions.polonius.compute_loan_liveness(tcx, prog, body, moves, &regions.locations, &borrows, &regions.regioncx);
    let regioncx = {
        let _timer = CpuTimer::phase::<PHASES>(phases, |p| &p.region_solve_ns);
        regions.regioncx.with_liveness(tcx, prog, liveness, regions.locations.num_points(), &regions.type_tests, &regions.advisories, regions.nested)
    };
    MirRegionResult { regioncx, locations: regions.locations.clone(), type_tests: regions.type_tests.clone(), advisories: regions.advisories.clone(), universe_causes: regions.universe_causes.clone(),
        polonius: regions.polonius.clone(), nested: regions.nested, tainted_by_errors: regions.tainted_by_errors }
}

#[cfg(test)]
pub(super) fn check_with_scopes(prog: &Program, tcx: &Tcx, body: &Body, regions: &MirRegionResult, moves: &MoveData) -> MirBorrowckResult {
    check_with_scopes_fv::<false>(prog, tcx, body, regions, moves, None, &NestedUsedMut::default(), None)
}
fn check_with_scopes_fv<const PHASES: bool>(prog: &Program, tcx: &Tcx, body: &Body, regions: &MirRegionResult,
    moves: &MoveData, fv: Option<&FieldViews<'_>>, nested: &NestedUsedMut, phases: Option<&NllPhaseNs>) -> MirBorrowckResult {
    debug_assert!(regions.locations.matches(body), "region locations belong to another MIR layout");
    let supported_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.check_ns);
    let mut result = MirBorrowckResult { errors: vec![], used_mut: BitSet::new_empty(body.local_decls.len()),
        unsupported: vec![], used_mut_upvars: vec![], region_errors: regions.regioncx.errors.clone(), tainted_by_errors: regions.tainted_by_errors,
        fv_only: vec![], fv_records: vec![], relaxed_records: vec![] };
    check_supported(tcx, body, Some(nested), &mut result.unsupported);
    if !result.unsupported.is_empty() { return result; }
    drop(supported_timer);
    let dataflow_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.dataflow_ns);
    let invalidated = matches!(body.source.kind, BodyKind::Fn | BodyKind::Closure(_) | BodyKind::Shim(_));
    let borrows = BorrowSet::build(tcx, body, invalidated, moves);
    let analysis = Borrowck::new(prog, tcx, body, regions, &borrows, moves);
    let results = analysis.iterate_to_fixpoint();
    let mut cursor = results.cursor();
    drop(dataflow_timer);
    let _check_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.check_ns);
    let no_loans = borrows.is_empty() && !super::dataflow::force_general();
    #[cfg(test)]
    let single_block = results.is_single_block();
    let mut cx = MirBorrowckCtxt { prog, tcx, body, moves, borrows: &borrows, no_loans, cfg: CheckCfg::new(body), result,
        access_errors: vec![], reservation_errors: vec![], uninitialized_errors: BitSet::new_empty(body.local_decls.len()),
        move_errors: vec![], buffered_move_errors: vec![], buffered_mut_errors: vec![],
        // field views only answer a conflict with a loan: a body without loans asks them nothing
        fv: if no_loans { None } else { fv.map(|v| fv_hook::FvRun::new(v, body, &borrows)) }, fv_own: None,
        d3: relaxed_feature(prog, body, "disjoint-index"), d3_feeds: None, d3_taken: None, nested };
    #[cfg(test)]
    if super::dataflow::force_general() {
        assert!(results.reverse_postorder().eq(cx.cfg.dominators().reverse_postorder.iter().copied()));
    }
    for b in results.reverse_postorder() {
        let block = &body.basic_blocks[b];
        let block_id = BasicBlock(b as u32);
        if !results.is_reachable(block_id) { continue; }
        for (statement_index, stmt) in block.statements.iter().enumerate() {
            let at = Location { block: block_id, statement_index };
            cursor.seek_before_primary_effect(at); // after the early NLL kills
            cx.visit_statement(stmt, at, cursor.get());
        }
        let at = Location { block: block_id, statement_index: block.statements.len() };
        let term = block.terminator.as_ref().expect("unfinished MIR block");
        cursor.seek_before_primary_effect(at);
        cx.visit_terminator(term, at, cursor.get());
        cursor.seek_after_primary_effect(at);
        cx.visit_after_primary_terminator_effect(term, at, cursor.get());
    }
    debug_assert!(cx.cfg.dominators.get().is_none_or(|d| results.reverse_postorder().eq(d.reverse_postorder.iter().copied())));
    // lib.rs:567 report_move_errors, then diagnostics/mod.rs:112 emit_errors: the
    // de-duplicated use-after-move errors are buffered until the walk is done.
    let move_errors = std::mem::take(&mut cx.move_errors);
    report_move_errors(body, Some(moves), move_errors, &mut cx.result.errors);
    for (_, _, error) in std::mem::take(&mut cx.buffered_move_errors) {
        if !cx.result.errors.contains(&error) { cx.result.errors.push(error); }
    }
    super::used_muts::gather_used_muts(body, moves, &mut cx.result.used_mut);
    check_promoted_moves(tcx, body, &mut cx.result);
    #[cfg(test)]
    chk1_tests::record(body, &cx.result, single_block, no_loans, cx.cfg.dominators.get().is_some(), cx.fv.as_ref().map(|run| (run.feeds.get().is_some(), run.views.default_trait.get().is_some())));
    cx.result
}


fn check_supported(tcx: &Tcx, body: &Body, nested: Option<&NestedUsedMut>, unsupported: &mut Vec<&'static str>) {
    struct Check<'a> { tcx: &'a Tcx, body: &'a Body, nested: Option<&'a NestedUsedMut>, stops: &'a mut Vec<&'static str> }
    impl Check<'_> { fn stop(&mut self, s: &'static str) { if !self.stops.contains(&s) { self.stops.push(s); } } }
    impl Visitor for Check<'_> {
        fn visit_place(&mut self, projs: &ProjTable, place: &Place, context: crate::mir::visit::PlaceContext, at: Location) {
            if place.proj.is_empty() { return self.super_place(projs, place, context, at); }
            let mut ty = PlaceTy::from_ty(self.body.local_decls.ty(place.local));
            for elem in projs.elems(place.proj) {
                if matches!(elem, PlaceElem::Subtype(_)) { self.stop("Subtype must be removed before borrowck"); return; }
                let Some(next) = ty.projection_ty(self.tcx, elem) else { self.stop("MIR projected type is unavailable"); return; };
                ty = next;
            }
            self.super_place(projs, place, context, at);
        }
        fn visit_rvalue(&mut self, arena: &MirArena, rv: &Rvalue, at: Location) {
            match rv {
                Rvalue::Aggregate(kind, _) if matches!(&arena[*kind], AggregateKind::Closure(id, _) | AggregateKind::Coroutine(id, _) if self.nested.is_some_and(|n| n.get(*id).is_none())) =>
                    self.stop("closure aggregate without its nested body's used-mut upvars"),
                Rvalue::CopyForDeref(_) => self.stop("runtime rvalue in borrowck MIR"),
                _ => {}
            }
            self.super_rvalue(arena, rv, at);
        }
        fn visit_statement(&mut self, arena: &MirArena, stmt: &Statement, at: Location) {
            if matches!(stmt.kind, StatementKind::Nop | StatementKind::SetDiscriminant { .. }
                | StatementKind::Intrinsic(NonDivergingIntrinsic::CopyNonOverlapping(_))) {
                self.stop("statement is not allowed in nightly borrowck MIR phase");
            }
            self.super_statement(arena, stmt, at);
        }
        fn visit_terminator(&mut self, arena: &MirArena, term: &Terminator, at: Location) {
            if matches!(term.kind, TerminatorKind::InlineAsm(_)) { self.stop("MIR has no inline-asm operands"); }
            if matches!(term.kind, TerminatorKind::Yield(_)) && self.body.coroutine.is_none() { self.stop("Yield outside a coroutine body"); }
            self.super_terminator(arena, term, at);
        }
    }
    let mut check = Check { tcx, body, nested, stops: unsupported };
    for (b, block) in body.basic_blocks.iter().enumerate() { check.visit_basic_block_data(&body.arena, BasicBlock(b as u32), block); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKind { Copy, Borrow(BorrowKind) }
#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteKind { MutableBorrow(BorrowKind), Mutate, Move, StorageDeadOrDrop, Replace }
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadOrWrite { Read(ReadKind), Write(WriteKind), Reservation(WriteKind), Activation(WriteKind, usize) }
use ReadOrWrite::*;
impl WriteKind {
    fn access_kind(self) -> AccessKind {
        match self {
            WriteKind::MutableBorrow(k) => AccessKind::MutableBorrow(k), WriteKind::Mutate => AccessKind::Mutate,
            WriteKind::Move => AccessKind::Move, WriteKind::StorageDeadOrDrop => AccessKind::StorageDeadOrDrop, WriteKind::Replace => AccessKind::Replace,
        }
    }
}
impl ReadOrWrite {
    fn access_kind(self) -> AccessKind {
        match self {
            Read(ReadKind::Copy) => AccessKind::Copy, Read(ReadKind::Borrow(k)) => AccessKind::Borrow(k),
            Write(k) | Reservation(k) | Activation(k, _) => k.access_kind(),
        }
    }
}

struct MirBorrowckCtxt<'a> {
    prog: &'a Program, tcx: &'a Tcx, body: &'a Body, moves: &'a MoveData, borrows: &'a BorrowSet,
    /// The body has no loan: no access conflicts, nothing activates, nothing is invalidated at an exit.
    no_loans: bool,
    cfg: CheckCfg<'a>, result: MirBorrowckResult,
    access_errors: Vec<(Place, Span)>, reservation_errors: Vec<Place>, uninitialized_errors: BitSet,
    /// lib.rs:779 move_errors: illegal moves, grouped and reported after the walk.
    move_errors: Vec<MoveError>,
    /// diagnostics/mod.rs:143 buffered_move_errors: one E0382 per set of move-outs, in
    /// first-insertion order; a later error for the same set replaces the earlier one.
    buffered_move_errors: Vec<(Vec<usize>, Place, BorrowckError)>,
    /// diagnostics/mod.rs:164 buffered_mut_errors: (binding span, index into errors, count).
    buffered_mut_errors: Vec<(Span, usize, usize)>,
    /// Relaxed-Rust field views (field_views/check_hook.rs) and the loan the access being
    /// checked creates (its parts are narrowed by the callee's summary).
    fv: Option<fv_hook::FvRun<'a>>, fv_own: Option<usize>,
    /// Relaxed Rust D3 (disjoint indices, field_views/disjoint.rs): on for the body's crate; the
    /// single-use borrow temps that feed calls, and the locals whose address is taken (lazily).
    d3: bool, d3_feeds: Option<crate::fxhash::HashMap<Local, super::field_views::Feed>>, d3_taken: Option<BitSet>,
    /// The nested bodies' `used_mut_upvars`.
    nested: &'a NestedUsedMut,
}
impl MirBorrowckCtxt<'_> {
    fn error_with(&mut self, kind: ErrorKind, span: Span, detail: Detail) {
        let error = BorrowckError::with(kind, span, detail);
        if !self.result.errors.contains(&error) { self.result.errors.push(error); }
    }
    fn span_at(&self, at: Location) -> Span {
        let block = &self.body.basic_blocks[at.block.0 as usize];
        block.statements.get(at.statement_index).map_or_else(|| block.terminator.as_ref().unwrap().source_info.span, |s| s.source_info.span)
    }
    fn ty(&self, place: &Place) -> crate::types::TyId {
        self.ty_slice(place.local, self.body.arena.projs.elems(place.proj))
    }
    fn ty_slice(&self, local: Local, projection: &[PlaceElem]) -> crate::types::TyId {
        projection.iter().fold(PlaceTy::from_ty(self.body.local_decls.ty(local)),
            |ty, elem| ty.projection_ty(self.tcx, elem).expect("invalid MIR place")).ty
    }
    fn visit_statement(&mut self, stmt: &Statement, at: Location, state: BorrowckDomain<'_>) {
        let span = stmt.source_info.span;
        let arena = &self.body.arena;
        self.check_activations(at, span, state);
        match &stmt.kind {
            StatementKind::Assign(place, value) => {
                self.consume_rvalue(&arena[*value], at, span, state);
                self.mutate_place(place, Shallow(None), at, span, state);
            }
            StatementKind::FakeRead(id) => self.check_if_path_or_subpath_is_moved(&arena[*id].place, InitAction::Use, at, span, state),
            StatementKind::StorageDead(local) => self.access_place(&Place::local(*local), Shallow(None),
                Write(WriteKind::StorageDeadOrDrop), true, at, span, state),
            StatementKind::Intrinsic(NonDivergingIntrinsic::Assume(op)) => self.consume_operand(op, at, span, state),
            StatementKind::PlaceMention(place) => self.check_place_mention(place, at, span, state),
            StatementKind::AscribeUserType(..) | StatementKind::ConstEvalCounter | StatementKind::StorageLive(..) => {}
            // does not affect borrowck itself: the lint `tail_expr_drop_order` for borrows still live there
            StatementKind::BackwardIncompatibleDropHint { place, reason: BackwardIncompatibleDropReason::Edition2024 } => self.check_backward_incompatible_drop(place, state),
            _ => unreachable!("preflight rejected invalid phase"),
        }
    }
    /// lib.rs `check_backward_incompatible_drop`: `BackwardIncompatibleDropHint`s are the places whose
    /// drop moves in edition 2024; a borrow still live there makes the lint `tail_expr_drop_order`
    /// (borrowck would fail at the new drop location). Reported against the crate.
    fn check_backward_incompatible_drop(&mut self, place: &Place, state: BorrowckDomain<'_>) {
        if self.no_loans || !crate::lint::enabled() { return; }
        let Some(pty) = place.ty(self.body, self.tcx) else { return };
        // a type that does not need drop is treated like a `StorageDead`
        let env = crate::tcx::TypingEnv::fully_monomorphized(self.prog);
        let depth = if self.tcx.needs_drop(self.prog, env, pty.ty) { AccessDepth::Drop } else { Shallow(None) };
        let mut found: Option<Span> = None;
        each_borrow_involving_path(self.tcx, self.body, (depth, place), self.borrows, |i| state.borrows.contains(i), |_, borrow| {
            if matches!(borrow.kind, BorrowKind::Fake(_)) { return ControlFlow::Continue(()); }
            found = Some(self.span_at(borrow.reserve_location));
            ControlFlow::Break(())
        });
        if let Some(span) = found {
            let owner = self.body.source.owner;
            if !crate::lint::external(self.prog, span.file, span.lo) {
                crate::lint::emit(self.prog, owner, &crate::lint_tail_drop::TAIL_EXPR_DROP_ORDER, span.file, span.lo, "relative drop order changing in Rust 2024");
            }
        }
    }
    fn visit_terminator(&mut self, term: &Terminator, at: Location, state: BorrowckDomain<'_>) {
        let span = term.source_info.span;
        let arena = &self.body.arena;
        self.check_activations(at, span, state);
        match &term.kind {
            TerminatorKind::SwitchInt { discr, .. } => self.consume_operand(discr, at, span, state),
            TerminatorKind::Drop(id) => self.access_place(&arena[*id].place, AccessDepth::Drop,
                Write(if arena[*id].replace { WriteKind::Replace } else { WriteKind::StorageDeadOrDrop }), true, at, span, state),
            TerminatorKind::Call(id) => {
                let CallTerm { func, args, destination, arg_spans, .. } = &arena[*id];
                self.consume_operand(func, at, span, state);
                for (i, arg) in arena[*args].iter().enumerate() { self.consume_operand(arg, at, arena[*arg_spans].get(i).copied().unwrap_or(span), state); }
                self.mutate_place(destination, Deep, at, span, state);
            }
            TerminatorKind::TailCall(id) => {
                let TailCallTerm { func, args, arg_spans, .. } = &arena[*id];
                self.consume_operand(func, at, span, state);
                for (i, arg) in arena[*args].iter().enumerate() { self.consume_operand(arg, at, arena[*arg_spans].get(i).copied().unwrap_or(span), state); }
            }
            TerminatorKind::Assert(id) => {
                let AssertTerm { cond, msg, .. } = &arena[*id];
                self.consume_operand(cond, at, span, state);
                if let AssertKind::BoundsCheck { len, index } = msg {
                    self.consume_operand(len, at, span, state);
                    self.consume_operand(index, at, span, state);
                }
            }
            TerminatorKind::Yield(id) => {
                let YieldTerm { value, resume_arg, .. } = &arena[*id];
                self.consume_operand(value, at, span, state);
                self.mutate_place(resume_arg, Deep, at, span, state);
            }
            TerminatorKind::InlineAsm(_) => unreachable!("preflight rejected asm"),
            _ => {}
        }
    }
    fn visit_after_primary_terminator_effect(&mut self, term: &Terminator, at: Location, state: BorrowckDomain<'_>) {
        if self.no_loans { return; }
        if matches!(term.kind, TerminatorKind::Return | TerminatorKind::UnwindResume | TerminatorKind::TailCall(_) | TerminatorKind::CoroutineDrop)
            && matches!(self.borrows.locals_state_at_exit(), LocalsStateAtExit::AllAreInvalidated) {
            for i in state.borrows.iter() { self.check_for_invalidation_at_exit(&self.borrows[i], at, term.source_info.span); }
        }
        // lib.rs visit_terminator_after_primary_effect: a movable coroutine may be moved at a yield,
        // so no borrow of its local data may be live across it.
        if matches!(term.kind, TerminatorKind::Yield(_)) && self.movable_coroutine() {
            for i in state.borrows.iter() { self.check_for_local_borrow(&self.borrows[i], at, term.source_info.span); }
        }
    }
    fn consume_rvalue(&mut self, value: &Rvalue, at: Location, span: Span, state: BorrowckDomain<'_>) {
        match value {
            Rvalue::Ref(_, kind, place) => {
                let (depth, access) = match kind {
                    BorrowKind::Fake(FakeBorrowKind::Shallow) => (Shallow(Some(ArtificialField::FakeBorrow)), Read(ReadKind::Borrow(*kind))),
                    BorrowKind::Shared | BorrowKind::Fake(FakeBorrowKind::Deep) => (Deep, Read(ReadKind::Borrow(*kind))),
                    BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow } => (Deep, Reservation(WriteKind::MutableBorrow(*kind))),
                    BorrowKind::Mut { .. } => (Deep, Write(WriteKind::MutableBorrow(*kind))),
                };
                self.fv_own = self.fv_own_loan(at, place);
                self.access_place(place, depth, access, false, at, span, state);
                self.fv_own = None;
                let action = if *kind == BorrowKind::Fake(FakeBorrowKind::Shallow) { InitAction::MatchOn } else { InitAction::Borrow };
                self.check_if_path_or_subpath_is_moved(place, action, at, span, state);
            }
            Rvalue::RawPtr(kind, place) => {
                let (depth, access) = match kind {
                    RawPtrKind::Mut => (Deep, Write(WriteKind::MutableBorrow(BorrowKind::Mut { kind: MutBorrowKind::Default }))),
                    RawPtrKind::Const => (Deep, Read(ReadKind::Borrow(BorrowKind::Shared))),
                    RawPtrKind::FakeForPtrMetadata => (Shallow(Some(ArtificialField::ArrayLength)), Read(ReadKind::Copy)),
                };
                self.access_place(place, depth, access, false, at, span, state);
                self.check_if_path_or_subpath_is_moved(place, InitAction::Borrow, at, span, state);
            }
            Rvalue::Use(op) | Rvalue::Repeat(op, _) | Rvalue::UnaryOp(_, op) | Rvalue::Cast(_, op, _) => self.consume_operand(op, at, span, state),
            Rvalue::BinaryOp(_, ops) => {
                self.consume_operand(&ops.0, at, span, state); self.consume_operand(&ops.1, at, span, state);
            }
            Rvalue::Discriminant(place) => {
                self.access_place(place, Shallow(None), Read(ReadKind::Copy), false, at, span, state);
                self.check_if_path_or_subpath_is_moved(place, InitAction::Use, at, span, state);
            }
            Rvalue::Aggregate(kind, ops) => {
                let arena = &self.body.arena;
                let ops = &arena[*ops];
                // Report back which mutable upvars were moved into the closure and mutated by it.
                if let AggregateKind::Closure(id, _) | AggregateKind::Coroutine(id, _) = &arena[*kind] {
                    for &field in self.nested.get(*id).unwrap_or(&[]) { self.propagate_closure_used_mut_upvar(&ops[field.0 as usize]); }
                }
                for op in ops { self.consume_operand(op, at, span, state); }
            }
            Rvalue::ThreadLocalRef(_) => {}
            Rvalue::CopyForDeref(_) => unreachable!("preflight rejected runtime rvalue"),
        }
    }
    fn consume_operand(&mut self, op: &Operand, at: Location, span: Span, state: BorrowckDomain<'_>) {
        let (place, access, allow) = match op {
            Operand::Constant(_) | Operand::RuntimeChecks(_) => return,
            Operand::Copy(place) => (place, Read(ReadKind::Copy), false),
            Operand::Move(place) => { self.check_movable_place(place, at); (place, Write(WriteKind::Move), true) }
        };
        self.access_place(place, Deep, access, allow, at, span, state);
        self.check_if_path_or_subpath_is_moved(place, InitAction::Use, at, span, state);
    }
    fn mutate_place(&mut self, place: &Place, depth: AccessDepth, at: Location, span: Span, state: BorrowckDomain<'_>) {
        self.check_if_assigned_path_is_moved(place, at, span, state);
        self.access_place(place, depth, Write(WriteKind::Mutate), false, at, span, state);
    }
    fn access_place(&mut self, place: &Place, depth: AccessDepth, access: ReadOrWrite, allow: bool, at: Location, span: Span, state: BorrowckDomain<'_>) {
        if matches!(access, Activation(..)) && self.reservation_errors.contains(place) { return; }
        if self.access_errors.iter().any(|(p, s)| p == place && *s == span) {
            if access == Write(WriteKind::Mutate) {
                if let Ok((root, allow)) = self.is_mutable(place, allow) { self.add_used_mut(&root, allow, state); }
            }
            return;
        }
        let permission = self.check_access_permissions(place, access, allow, at, span, state);
        let conflict = self.check_access_for_conflict(place, depth, access, at, span, state);
        if permission || conflict { self.access_errors.push((place.clone(), span)); }
    }
    /// Whether `access` of `place` conflicts with the borrow `i` of `bplace`/`bkind`: the place
    /// overlap and the access/borrow kind rules (rustc check_access_for_conflict's filter).
    fn pair_conflicts(&self, place: &OwnedPlace, depth: AccessDepth, access: ReadOrWrite, bplace: &OwnedPlace, bkind: BorrowKind, i: usize, at: Location) -> bool {
        if !borrow_conflicts_with_elems(self.tcx, self.body, (bplace.local, &bplace.projection), bkind, (place.local, &place.projection), depth, PlaceConflictBias::Overlap) { return false; }
        match (access, bkind) {
            (Activation(_, activating), _) if i == activating => false,
            (Read(_), BorrowKind::Shared | BorrowKind::Fake(_))
            | (Read(ReadKind::Borrow(BorrowKind::Fake(FakeBorrowKind::Shallow))), BorrowKind::Mut { .. })
            | (Reservation(_), BorrowKind::Shared | BorrowKind::Fake(_))
            | (Write(WriteKind::Move), BorrowKind::Fake(FakeBorrowKind::Shallow)) => false,
            (Read(_), BorrowKind::Mut { .. }) => is_active(|a, b| self.cfg.dominates(a, b), &self.borrows[i], at),
            _ => true,
        }
    }
    fn check_access_for_conflict(&mut self, place: &Place, depth: AccessDepth, access: ReadOrWrite, at: Location, span: Span, state: BorrowckDomain<'_>) -> bool {
        if self.no_loans { return false; }
        let mut candidates = vec![];
        each_borrow_involving_path(self.tcx, self.body, (depth, place), self.borrows,
            |i| state.borrows.contains(i), |i, borrow| {
                match (access, borrow.kind) {
                    (Activation(_, activating), _) if i == activating => return ControlFlow::Continue(()),
                    (Read(_), BorrowKind::Shared | BorrowKind::Fake(_))
                    | (Read(ReadKind::Borrow(BorrowKind::Fake(FakeBorrowKind::Shallow))), BorrowKind::Mut { .. })
                    | (Reservation(_), BorrowKind::Shared | BorrowKind::Fake(_))
                    | (Write(WriteKind::Move), BorrowKind::Fake(FakeBorrowKind::Shallow)) => return ControlFlow::Continue(()),
                    (Read(_), BorrowKind::Mut { .. }) if !is_active(|a, b| self.cfg.dominates(a, b), borrow, at) => return ControlFlow::Continue(()),
                    _ => {}
                }
                candidates.push(i);
                // Without field views the first conflicting borrow is the error.
                if self.fv.is_none() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            });
        for i in candidates {
            let borrow = &self.borrows[i];
            // diagnostics/conflict_errors.rs:1701,1766: E0505 and E0503 take their primary span
            // from move_spans at the location (the statement, or the whole terminator), not
            // from the operand; the access-error key above keeps the operand span.
            let mut span = span;
            let kind = match access {
                Read(ReadKind::Copy) => { span = self.span_at(at); UseWhileMutablyBorrowed }
                Read(ReadKind::Borrow(kind)) => self.conflicting_borrow_kind(kind, borrow),
                Write(kind) | Reservation(kind) | Activation(kind, _) => match kind {
                    WriteKind::MutableBorrow(kind) => self.conflicting_borrow_kind(kind, borrow),
                    WriteKind::Move => { span = self.span_at(at); MoveWhileBorrowed }
                    WriteKind::Mutate | WriteKind::Replace => if matches!(borrow.kind, BorrowKind::Fake(_)) && self.immutable_section(&borrow.assigned_place) { MutateInGuard } else { AssignWhileBorrowed },
                    WriteKind::StorageDeadOrDrop => { self.lifetime_error(borrow, place, at, span); return true; }
                },
            };
            let detail = Detail::Conflict { place: place.clone(), access: access.access_kind(), location: at, borrow: BorrowInfo::from(borrow) };
            let mut error = BorrowckError::with(kind, span, detail);
            // Relaxed Rust D3: two borrows of distinct elements of one array / slice / Vec.
            if let Some(outcome) = self.disjoint_outcome(i, place, access, at) {
                error.fv = Some(Box::new(FvNote::Disjoint { proven: outcome.record.proven }));
                let r = super::field_views::RelaxedRecord::Disjoint(outcome.record);
                if !self.result.relaxed_records.iter().any(|x| x.same_site(&r)) { self.result.relaxed_records.push(r); }
                if !self.result.fv_only.contains(&error) { self.result.fv_only.push(error); }
                if matches!(access, Reservation(_)) && !self.reservation_errors.contains(place) { self.reservation_errors.push(place.clone()); }
                continue;
            }
            // Relaxed Rust: the conflict may disappear under the callees' field views.
            if let Some(outcome) = self.fv_outcome(i, place, depth, access, at, span) {
                error.fv = outcome.note.map(Box::new);
                if let Some(record) = outcome.record { self.result.fv_records.push(record); }
                if outcome.accepted {
                    if self.fv.as_ref().is_some_and(|f| f.views.relaxed) {
                        if !self.result.fv_only.contains(&error) { self.result.fv_only.push(error); }
                        // As for a reported reservation conflict: its activation is the same finding.
                        if matches!(access, Reservation(_)) && !self.reservation_errors.contains(place) { self.reservation_errors.push(place.clone()); }
                        continue;
                    }
                }
            }
            if matches!(access, Reservation(_)) { self.reservation_errors.push(place.clone()); }
            if !self.result.errors.contains(&error) { self.result.errors.push(error); }
            return true;
        }
        false
    }
    fn immutable_section(&self, place: &Place) -> bool {
        let cause = self.body.basic_blocks.iter().flat_map(|b| &b.statements).filter_map(|s| match &s.kind {
            StatementKind::FakeRead(id) if self.body.arena[*id].place == *place => Some(self.body.arena[*id].cause), _ => None,
        }).last();
        matches!(cause, Some(FakeReadCause::ForMatchGuard | FakeReadCause::ForIndex))
    }
    fn conflicting_borrow_kind(&self, new: BorrowKind, old: &BorrowData) -> ErrorKind {
        use BorrowKind::Mut;
        use MutBorrowKind::ClosureCapture;
        match (new, old.kind) {
            (Mut { kind: ClosureCapture }, Mut { kind: ClosureCapture }) => TwoClosures,
            (Mut { .. }, BorrowKind::Fake(FakeBorrowKind::Shallow)) => {
                if self.immutable_section(&old.assigned_place) { MutateInGuard } else { ConflictingBorrow }
            },
            (Mut { kind: ClosureCapture }, _) => ClosureRequiresUnique,
            (_, Mut { kind: ClosureCapture }) => AlreadyUniquelyBorrowed,
            (Mut { .. }, Mut { .. }) => MultipleMutableBorrows,
            _ => ConflictingBorrow,
        }
    }
    fn has_destructor_prefix(&self, place: &Place) -> bool {
        for (i, elem) in self.body.arena.projs.elems(place.proj).iter().enumerate() {
            if matches!(elem, PlaceElem::Field(..) | PlaceElem::OpaqueCast(_) | PlaceElem::Downcast(..)) {
                let base = place.prefix(&self.body.arena.projs, i);
                if matches!(self.tcx.tys.kind(self.ty(&base)), TyKind::Adt(def, ..) if self.tcx.adt_destructor(*def).is_some()) { return true; }
            }
        }
        false
    }
    fn check_activations(&mut self, at: Location, span: Span, state: BorrowckDomain<'_>) {
        if self.no_loans { return; }
        for &index in self.borrows.activations_at_location(&at) {
            let borrow = &self.borrows[index];
            assert!(matches!(borrow.kind, BorrowKind::Mut { .. }));
            self.access_place(&borrow.borrowed_place, Deep, Activation(WriteKind::MutableBorrow(borrow.kind), index), false, at, span, state);
        }
    }
    fn lifetime_error(&mut self, borrow: &BorrowData, dropped: &Place, at: Location, _drop_span: Span) {
        let borrow_span = self.span_at(borrow.reserve_location);
        let key = (Place::local(borrow.borrowed_place.local),borrow_span);
        if self.access_errors.contains(&key) { return; }
        self.access_errors.push(key);
        let local = borrow.borrowed_place.local;
        let decls = &self.body.local_decls;
        let kind = if decls.is_ref_to_thread_local(local) { ThreadLocalEscapes }
            else if !self.body.arena.projs.starts_with(dropped.proj, borrow.borrowed_place.proj) && self.has_destructor_prefix(&borrow.borrowed_place) { BorrowAcrossDestructor }
            else if decls.kind(local) == LocalKind::Temp { TemporaryDropped } else { DoesNotLiveLongEnough };
        let span = if kind == TemporaryDropped { self.body.local_decls.source_info(local).span } else { self.span_at(borrow.reserve_location) };
        self.error_with(kind, span, Detail::Lifetime { borrow: BorrowInfo::from(borrow), dropped_place: dropped.clone(), location: at });
    }
    /// lib.rs `movable_coroutine`: the body is a coroutine whose movability is `Movable`.
    fn movable_coroutine(&self) -> bool {
        self.body.coroutine.as_ref().is_some_and(|c| c.kind.movability() == Movability::Movable)
    }
    /// lib.rs `check_for_local_borrow` (E0626): `borrow` of local data live at a yield.
    fn check_for_local_borrow(&mut self, borrow: &BorrowData, yield_location: Location, _yield_span: Span) {
        if !super::path_utils::borrow_of_local_data(&self.body.arena.projs, &borrow.borrowed_place) { return; }
        let span = self.span_at(borrow.reserve_location);
        let key = (Place::local(borrow.borrowed_place.local), span);
        if self.access_errors.contains(&key) { return; }
        self.access_errors.push(key);
        self.error_with(BorrowAcrossYield, span, Detail::BorrowAcrossYield { borrow: BorrowInfo::from(borrow), yield_location });
    }
    fn check_for_invalidation_at_exit(&mut self, borrow: &BorrowData, at: Location, span: Span) {
        let root = Place::local(borrow.borrowed_place.local);
        let thread_local = self.body.local_decls.is_ref_to_thread_local(root.local);
        // A thread-local is checked as `*root`, which the body need not have interned; its error
        // (E0712) names the local only.
        let (elems, depth): (&[PlaceElem], _) = if thread_local { (&[PlaceElem::Deref], Deep) } else { (&[], Shallow(None)) };
        let borrowed = (borrow.borrowed_place.local, self.body.arena.projs.elems(borrow.borrowed_place.proj));
        if borrow_conflicts_with_elems(self.tcx, self.body, borrowed, borrow.kind, (root.local, elems), depth, PlaceConflictBias::Overlap) { self.lifetime_error(borrow, &root, at, span); }
    }
    /// rustc lib.rs:2528: the first init of `local` (in gather order) that may have executed on some
    /// path reaching `at` without an intervening `StorageDead(local)`.
    fn first_reaching_init(&self, local: Local, at: Location) -> Option<usize> {
        let path = self.moves.rev_lookup.find_local(local)?;
        self.moves.init_path_map[path].iter().copied().find(|&i| EverInitializedPlaces::init_reaches_location(self.body, local, &self.moves.inits[i], at))
    }
    fn add_used_mut(&mut self, root: &Place, allow: bool, state: BorrowckDomain<'_>) {
        if root.proj.is_empty() {
            // If the local may have been initialized and is now being mutated, the mutation may be a
            // reassignment, which justifies the `mut`.
            if !allow && state.ever_inits.contains(root.local.0 as usize) { self.result.used_mut.insert(root.local.0 as usize); }
        } else if !allow {
            if let Some(field) = self.upvar_field(root) { self.note_used_mut_upvar(field); }
        }
    }
    fn upvar_field(&self, place: &Place) -> Option<FieldIdx> { super::path_utils::is_upvar_field_projection(self.tcx, self.body, place) }
    fn note_used_mut_upvar(&mut self, field: FieldIdx) {
        if !self.result.used_mut_upvars.contains(&field) { self.result.used_mut_upvars.push(field); }
    }
    /// lib.rs `propagate_closure_used_mut_upvar`: a mutable upvar moved into a closure that mutates it
    /// marks the variable it came from as used mutably.
    fn propagate_closure_used_mut_upvar(&mut self, operand: &Operand) {
        let (Operand::Move(place) | Operand::Copy(place)) = operand else { return };
        if place.proj.is_empty() && !self.body.local_decls.is_user_variable(place.local) {
            if matches!(self.tcx.tys.kind(self.body.local_decls.ty(place.local)), TyKind::Ref(true, ..) | TyKind::Ptr(true, _)) {
                // The variable will be marked as mutable by the borrow.
                return;
            }
            // A `move` closure inside a non-move closure whose body mutates: the capture may be copied from
            // a shared reference, so search the local the capture comes from.
            // `let mut i = 0; || { move || { i += 1; }; };`
            let path = self.moves.rev_lookup.find_local(place.local).expect("temporary should be tracked");
            let [init_index] = self.moves.init_path_map[path][..] else { panic!("temporary should be initialized exactly once") };
            let crate::mir::move_paths::InitLocation::Statement(loc) = self.moves.inits[init_index].location else { panic!("temporary initialized in arguments") };
            let stmt = &self.body.basic_blocks[loc.block.0 as usize].statements[loc.statement_index];
            match stmt.kind.as_assign(&self.body.arena) {
                Some((_, Rvalue::Ref(_, _, source) | Rvalue::Use(Operand::Copy(source) | Operand::Move(source)))) => {
                    let source = source.clone();
                    self.propagate_used_mut_place(&source);
                }
                _ => panic!("closures should only capture user variables or references to user variables"),
            }
        } else {
            self.propagate_used_mut_place(place);
        }
    }
    fn propagate_used_mut_place(&mut self, place: &Place) {
        // (a) modifying something through a mut-ref, (b) something local to our parent, (c) a nested
        // closure modifying a path starting from a place captured by its parent.
        if let Some(field) = self.upvar_field(place) { self.note_used_mut_upvar(field); return; }
        let mut base = *place;
        while let Some((parent, elem)) = self.body.arena.projs.split_last(base.proj) {
            base = Place { local: place.local, proj: parent };
            if elem == PlaceElem::Deref && matches!(self.tcx.tys.kind(self.ty(&base)), TyKind::Ref(true, ..)) { return; }
            if let Some(field) = self.upvar_field(&base) { self.note_used_mut_upvar(field); return; }
        }
        self.result.used_mut.insert(place.local.0 as usize);
    }
    fn check_access_permissions(&mut self, place: &Place, access: ReadOrWrite, allow: bool, at: Location, span: Span, state: BorrowckDomain<'_>) -> bool {
        let (borrow, allow) = match access {
            Write(WriteKind::MutableBorrow(BorrowKind::Mut { kind })) | Reservation(WriteKind::MutableBorrow(BorrowKind::Mut { kind })) =>
                (true, allow || kind == MutBorrowKind::ClosureCapture),
            Write(WriteKind::Mutate) | Reservation(WriteKind::Mutate) => (false, allow),
            _ => return false, // Activation permissions were checked at reservation.
        };
        let the_place_err = match self.is_mutable(place, allow) {
            Ok((root, allow)) => { self.add_used_mut(&root, allow, state); return false; }
            Err(the_place_err) => the_place_err,
        };
        // rustc lib.rs:2506: only a local that may have been initialized reports an error.
        if !state.ever_inits.contains(place.local.0 as usize) { return false; }
        let init = self.first_reaching_init(place.local, at).expect("an ever-initialized local has a reaching init");
        let detail = Detail::Mutability { place: place.clone(), the_place_err: the_place_err.clone(), access: access.access_kind(), location: at, init: Some(init) };
        let code = if borrow { "E0596" } else if place.proj.is_empty() { "E0384" } else { "E0594" };
        if self.relaxed_mut(&the_place_err, span, code) { return false; }
        if !borrow {
            self.error_with(if place.proj.is_empty() { Reassigned } else { AssignImmutable }, span, detail);
        } else {
            self.report_mutable_borrow_error(&the_place_err, span, detail);
        }
        true
    }
    /// Relaxed Rust `mut`: a plain by-value user binding that is only missing its `mut` is accepted, and the
    /// edit that adds it (at the binding, from the MIR's own binding span) is recorded for `makepad fix --to-strict`.
    /// A `ref` binding, `self`, a closure environment or upvar, and a place behind a reference keep the error.
    fn relaxed_mut(&self, err: &Place, span: Span, code: &'static str) -> bool {
        use crate::mir::{BindingForm, ByRef, LocalInfo, LocalKind};
        if !err.proj.is_empty() || err.local.0 == 1 && matches!(self.body.source.kind, BodyKind::Closure(_)) { return false; }
        let prog = self.prog;
        let file = span.file as usize;
        let Some(&k) = prog.file_crate.get(file) else { return false };
        if !prog.crates[k as usize].relaxed(prog).iter().any(|f| f == "mut") { return false; }
        if !matches!(self.body.local_decls.kind(err.local), LocalKind::UserVar | LocalKind::Arg) { return false; }
        let meta = self.body.local_decls.meta(err.local);
        let LocalInfo::User(BindingForm::Var(var)) = &meta.local_info else { return false };
        if var.binding_mode != crate::mir::BindingMode(ByRef::No, Mutability::Not) { return false; }
        let Some(name) = self.body.var_debug_info.iter().find(|v| v.place.local == err.local && v.place.proj.is_empty()).map(|v| v.name.as_str()) else { return false };
        if name == "self" { return false; }
        let pos = meta.source_info.span.lo;
        if meta.source_info.span.file != span.file { return false; }
        let at = |p: u32| { let (l, c) = prog.files[file].line_col(p); format!("{}:{}:{}", prog.file_paths[file], l, c) };
        crate::relaxed::note(crate::relaxed::Note {
            at: at(span.lo), feature: "mut", code,
            msg: format!("accepted only with relaxed `mut`: `{name}` is not declared as mutable; will write: `mut {name}` at {}", at(pos)),
            fix: Some((prog.file_paths[file].clone(), vec![crate::relaxed::Edit { lo: pos, hi: pos, text: "mut ".to_string() }])),
        });
        true
    }
    // diagnostics/mutability_errors.rs:226-250,659: a second mutable borrow of the same
    // immutable binding joins the first error, whose primary span becomes the binding.
    fn report_mutable_borrow_error(&mut self, the_place_err: &Place, span: Span, detail: Detail) {
        let can_be_made_mutable = self.body.local_decls.can_be_made_mutable(the_place_err.local);
        if !the_place_err.proj.is_empty() || !can_be_made_mutable {
            self.result.errors.push(BorrowckError::with(BorrowImmutable, span, detail));
            return;
        }
        let binding_span = self.body.local_decls.source_info(the_place_err.local).span;
        if let Some(entry) = self.buffered_mut_errors.iter_mut().find(|(s, ..)| *s == binding_span) {
            entry.2 += 1;
            if entry.2 == 2 { self.result.errors[entry.1].span = binding_span; }
            return;
        }
        self.buffered_mut_errors.push((binding_span, self.result.errors.len(), 1));
        self.result.errors.push(BorrowckError::with(BorrowImmutable, span, detail));
    }
    /// lib.rs:2567: Ok(root place, its mutation mode) or Err(the place that is not mutable).
    fn is_mutable(&self, place: &Place, allow: bool) -> Result<(Place, bool), Place> {
        let owned = |prefix: &[PlaceElem]| place.prefix(&self.body.arena.projs, prefix.len());
        self.is_mutable_slice(place.local, self.body.arena.projs.elems(place.proj), allow)
            .map(|(prefix, mode)| (owned(prefix), mode)).map_err(owned)
    }
    fn is_mutable_slice<'p>(&self, local: Local, projection: &'p [PlaceElem], allow: bool)
        -> Result<(&'p [PlaceElem], bool), &'p [PlaceElem]> {
        let Some((elem, base)) = projection.split_last() else {
            return if allow || self.body.local_decls.mutability(local) == Mutability::Mut {
                Ok((projection, allow))
            } else { Err(projection) };
        };
        if *elem == PlaceElem::Deref {
            match self.tcx.tys.kind(self.ty_slice(local, base)) {
                TyKind::Ref(false, ..) | TyKind::Ptr(false, _) => Err(projection),
                TyKind::Ref(true, ..) => {
                    // Mutably borrowed data is mutable, but only with a unique path to the `&mut`: a by-reference
                    // upvar keeps the mode of the access.
                    let mode = match super::path_utils::is_upvar_field_projection_slice(self.tcx, self.body, local, projection) { Some(field) if self.body.upvars[field.0 as usize].is_by_ref() => allow, _ => true };
                    self.is_mutable_slice(local, base, mode)
                }
                TyKind::Ptr(true, _) => Ok((projection, allow)),
                TyKind::Adt(def, ..) if self.tcx.adts[def].is_box() => self.is_mutable_slice(local, base, allow),
                _ => panic!("invalid MIR dereference"),
            }
        } else if let Some(field) = super::path_utils::is_upvar_field_projection_slice(self.tcx, self.body, local, projection) {
            // An upvar field of a closure environment: it is mutable if it was declared so (or its variable's
            // mutation is allowed), and if the environment itself is (not an `Fn` closure). The mutability is
            // blamed on `place` so that the outer variable is registered as mutable.
            match (self.body.upvars[field.0 as usize].mutability, allow) {
                (Mutability::Not, false) => Err(projection),
                (Mutability::Not, true) | (Mutability::Mut, _) => { self.is_mutable_slice(local, base, allow)?; Ok((projection, allow)) }
            }
        } else { self.is_mutable_slice(local, base, allow) }
    }
    fn check_movable_place(&mut self, place: &Place, at: Location) {
        if let Some(kind) = illegal_move(self.tcx, self.body, place) { self.move_errors.push(MoveError { place: place.clone(), location: at, kind }); }
    }
    fn exact_path(&self, place: &Place) -> Option<usize> {
        match self.moves.rev_lookup.find(&self.body.arena.projs, place) { LookupResult::Exact(i) => Some(i), LookupResult::Parent(_) => None }
    }
    fn check_if_full_path_is_moved(&mut self, place: &Place, action: InitAction, at: Location, span: Span, state: BorrowckDomain<'_>) {
        let path = match self.moves.rev_lookup.find(&self.body.arena.projs, place) {
            LookupResult::Exact(i) | LookupResult::Parent(Some(i)) => i,
            LookupResult::Parent(None) => panic!("missing move path for MIR local"),
        };
        if state.uninits.contains(path) {
            let prefix = self.moves.move_paths[path].place.clone();
            self.report_use_of_moved_or_uninitialized(&prefix, place, path, action, at, span);
        }
    }
    fn uninit_descendant(&self, path: usize, state: BorrowckDomain<'_>) -> Option<usize> {
        find_in_move_path_or_its_descendants(self.moves, path, |i| state.uninits.contains(i))
    }
    fn check_if_path_or_subpath_is_moved(&mut self, place: &Place, action: InitAction, at: Location, span: Span, state: BorrowckDomain<'_>) {
        self.check_if_full_path_is_moved(place, action, at, span, state);
        if let Some((PlaceElem::Subslice { from, to, from_end: false }, base)) = last_projection(&self.body.arena.projs, place) {
            let from = from.get(to);
            if matches!(self.tcx.tys.kind(self.ty(&base)), TyKind::Array(..)) {
                if let Some(path) = self.exact_path(&base) {
                    let mut child = self.moves.move_paths[path].first_child();
                    while let Some(i) = child {
                        if let Some(PlaceElem::ConstantIndex { offset, min_length, from_end: false }) = self.body.arena.projs.last(self.moves.move_paths[i].place.proj) {
                            if (from..to).contains(&offset.get(min_length)) {
                                if let Some(i) = self.uninit_descendant(i, state) { self.report_use_of_moved_or_uninitialized(&base, &base, i, action, at, span); return; }
                            }
                        }
                        child = self.moves.move_paths[i].next_sibling();
                    }
                }
                return;
            }
        }
        if let Some(path) = self.exact_path(place) {
            if let Some(i) = self.uninit_descendant(path, state) { self.report_use_of_moved_or_uninitialized(place, place, i, action, at, span); }
        }
    }
    /// A place mention (`let _ = *r;`, a `match` on a place) evaluates its place, and going through a `Deref`
    /// reads the pointer it goes through: that pointer must be initialized, as an assignment through it
    /// requires (`check_if_assigned_path_is_moved`). rustc checks nothing at a mention (lib.rs:855), so a
    /// mention through an uninitialized reference compiles and dereferences whatever its bytes hold (rustc
    /// issue 164705). A mention without a `Deref` reads nothing and stays unchecked.
    fn check_place_mention(&mut self, place: &Place, at: Location, span: Span, state: BorrowckDomain<'_>) {
        if let Some(i) = self.body.arena.projs.elems(place.proj).iter().rposition(|e| matches!(e, PlaceElem::Deref)) {
            let pointer = place.prefix(&self.body.arena.projs, i);
            self.check_if_full_path_is_moved(&pointer, InitAction::Use, at, span, state);
        }
    }
    fn check_if_assigned_path_is_moved(&mut self, place: &Place, at: Location, span: Span, state: BorrowckDomain<'_>) {
        let body = self.body;
        let elems = body.arena.projs.elems(place.proj);
        for i in (0..elems.len()).rev() {
            let base = place.prefix(&body.arena.projs, i);
            match elems[i] {
                PlaceElem::Deref => { self.check_if_full_path_is_moved(&base, InitAction::Use, at, span, state); break; }
                PlaceElem::Subslice { .. } => panic!("assignment to MIR subslice"),
                PlaceElem::Field(..) => {
                    let ty = self.tcx.tys.kind(self.ty(&base));
                    if matches!(ty, TyKind::Adt(def, ..) if self.tcx.adt_destructor(*def).is_some()) {
                        self.check_if_path_or_subpath_is_moved(&base, InitAction::Assignment, at, span, state); break;
                    }
                    if matches!(ty, TyKind::Adt(..) | TyKind::Tuple(_)) {
                        let mut shortest = None;
                        for prefix in prefixes(&body.arena.projs, base, PrefixSet::Shallow) {
                            if let Some(path) = self.exact_path(&prefix) { if state.uninits.contains(path) { shortest = Some(path); } }
                        }
                        if let Some(path) = shortest {
                            if matches!(ty, TyKind::Adt(def, ..) if self.tcx.adts[def].is_union())
                                && self.moves.path_map[path].iter().any(|&i| self.cfg.is_predecessor(self.body, self.moves.moves[i].source, at)) { continue; }
                            let prefix = self.moves.move_paths[path].place.clone();
                            self.report_use_of_moved_or_uninitialized(&prefix, &base, path, InitAction::PartialAssignment, at, span);
                            self.result.used_mut.insert(base.local.0 as usize);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // ported from N:rustc_borrowck/src/diagnostics/conflict_errors.rs @8d1a764
    // report_use_of_moved_or_uninitialized:74-350, reduced to code + primary span. E0381
    // is reported once per root local; E0382 once per set of move-outs, where a use of a
    // prefix of the place already reported for that set is suppressed and any other use
    // replaces the buffered error (buffer_move_error's IndexMap insert).
    fn report_use_of_moved_or_uninitialized(&mut self, moved_place: &Place, used_place: &Place, mpi: usize, action: InitAction, at: Location, span: Span) {
        let sites = self.get_moved_indexes(at, mpi);
        let move_out_indices: Vec<usize> = sites.iter().map(|s| s.moi).collect();
        let detail = Detail::Moved { action, moved_place: moved_place.clone(), used_place: used_place.clone(), location: at, mpi, moves: sites };
        if move_out_indices.is_empty() {
            if self.uninitialized_errors.insert(used_place.local.0 as usize) {
                self.error_with(Uninitialized, span, detail);
            }
            return;
        }
        let error = BorrowckError::with(Moved, span, detail);
        if let Some(entry) = self.buffered_move_errors.iter_mut().find(|(key, ..)| *key == move_out_indices) {
            if is_prefix_of(&self.body.arena.projs, used_place, &entry.1) { return; }
            entry.1 = used_place.clone();
            entry.2 = error;
            return;
        }
        self.buffered_move_errors.push((move_out_indices, used_place.clone(), error));
    }
    // ported from N:rustc_borrowck/src/diagnostics/conflict_errors.rs @8d1a764
    // get_moved_indexes:3836-4021: the move-outs that reach `at`, found by a backward DFS
    // that stops at moves and (re)initializations; backedges (moves in a later loop
    // iteration) are only searched when the path is definitely initialized on entry.
    // The reinitialization list feeds labels only.
    fn get_moved_indexes(&self, at: Location, mpi: usize) -> Vec<MoveSite> {
        let mut mpis = vec![mpi];
        while let Some(parent) = self.moves.move_paths[*mpis.last().unwrap()].parent() { mpis.push(parent); }
        let mut stack = vec![];
        let mut back_edge_stack = vec![];
        for predecessor in self.cfg.predecessor_locations(self.body, at) {
            if self.cfg.location_dominates(at, predecessor) { back_edge_stack.push(predecessor); } else { stack.push(predecessor); }
        }
        let mut reached_start = false;
        // Is the mpi initialized as an argument?
        let is_argument = (1..=self.body.arg_count).any(|arg| {
            self.moves.rev_lookup.find_local(Local(arg)).is_some_and(|path| mpis.contains(&path))
        });
        let mut visited = vec![];
        let mut result = vec![];
        let mut dfs_iter = |result: &mut Vec<MoveSite>, location: Location, traversed_back_edge: bool| -> bool {
            if visited.contains(&location) { return true; }
            visited.push(location);
            let data = &self.body.basic_blocks[location.block.0 as usize];
            // Only moves written by the user count: not the move-outs of StorageDead.
            if !matches!(data.statements.get(location.statement_index).map(|s| &s.kind), Some(StatementKind::StorageDead(_))) {
                for &moi in &self.moves.loc_map[location] {
                    if mpis.contains(&self.moves.moves[moi].path) { result.push(MoveSite { moi, traversed_back_edge }); return true; }
                }
            }
            self.moves.init_loc_map[location].iter().any(|&ii| {
                let init = self.moves.inits[ii];
                match init.kind {
                    InitKind::Deep | InitKind::NonPanicPathOnly => mpis.contains(&init.path),
                    InitKind::Shallow => mpi == init.path,
                }
            })
        };
        while let Some(location) = stack.pop() {
            if dfs_iter(&mut result, location, false) { continue; }
            let predecessors = self.cfg.predecessor_locations(self.body, location);
            if predecessors.is_empty() { reached_start = true; }
            for predecessor in predecessors {
                if self.cfg.location_dominates(location, predecessor) { back_edge_stack.push(predecessor); } else { stack.push(predecessor); }
            }
        }
        if (is_argument || !reached_start) && result.is_empty() {
            while let Some(location) = back_edge_stack.pop() {
                if dfs_iter(&mut result, location, true) { continue; }
                back_edge_stack.extend(self.cfg.predecessor_locations(self.body, location));
            }
        }
        result
    }
}
// rustc_mir_dataflow move_paths/mod.rs:106,419: the path itself, then a DFS whose stack
// receives each visited path's first child and then its next sibling.
pub(super) fn find_in_move_path_or_its_descendants(moves: &MoveData, root: usize, pred: impl Fn(usize) -> bool) -> Option<usize> {
    if pred(root) { return Some(root); }
    let mut todo = vec![moves.move_paths[root].first_child()?];
    while let Some(mpi) = todo.pop() {
        if pred(mpi) { return Some(mpi); }
        let path = &moves.move_paths[mpi];
        if let Some(child) = path.first_child() { todo.push(child); }
        if let Some(sibling) = path.next_sibling() { todo.push(sibling); }
    }
    None
}
fn is_prefix_of(projs: &ProjTable, prefix: &Place, place: &Place) -> bool {
    prefix.local == place.local && projs.starts_with(place.proj, prefix.proj)
}

/// diagnostics/move_errors.rs:42 MoveError, with the error code of its IllegalMoveOriginKind.
struct MoveError { place: Place, location: Location, kind: ErrorKind }
enum GroupedMoveError {
    MovesFromPlace { span: Span, kind: ErrorKind, original: (Place, Location) },
    MovesFromValue { span: Span, move_from: usize, kind: ErrorKind, original: (Place, Location) },
    OtherIllegalMove { span: Span, kind: ErrorKind, original: (Place, Location) },
}
// ported from N:rustc_borrowck/src/diagnostics/move_errors.rs @8d1a764
// report_move_errors/group_move_errors/append_to_grouped_errors/append_binding_error:103-232.
// The moves of one pattern-match are grouped into one error at the matched expression
// (or the `let` statement); the binding lists only label the error and are not kept.
// `moves` is None for promoted bodies, whose locals are never user bindings.
fn report_move_errors(body: &Body, moves: Option<&MoveData>, errors: Vec<MoveError>, out: &mut Vec<BorrowckError>) {
    let mut grouped: Vec<GroupedMoveError> = vec![];
    for MoveError { place: original_path, location, kind } in errors {
        let original = (original_path.clone(), location);
        let block = &body.basic_blocks[location.block.0 as usize];
        let stmt = block.statements.get(location.statement_index);
        if let Some((source_info, (place, Rvalue::Use(Operand::Move(move_from))))) = stmt.and_then(|s| Some((s.source_info, s.kind.as_assign(&body.arena)?))) {
            if place.proj.is_empty() {
                let match_place = match body.local_decls.local_info(place.local) {
                    LocalInfo::User(BindingForm::Var(var)) => var.opt_match_place.as_ref(),
                    _ => None,
                };
                if let Some((opt_match_place, match_span)) = match_place {
                    let moves = moves.expect("promoted MIR has no user bindings");
                    append_binding_error(&mut grouped, &body.arena.projs, moves, kind, move_from, opt_match_place.as_ref(), *match_span, source_info.span, original);
                    continue;
                }
            }
        }
        // move_spans: the statement or terminator span (closure captures are stopped).
        let span = stmt.map_or_else(|| block.terminator.as_ref().unwrap().source_info.span, |s| s.source_info.span);
        grouped.push(GroupedMoveError::OtherIllegalMove { span, kind, original });
    }
    for error in grouped {
        let (GroupedMoveError::MovesFromPlace { span, kind, original } | GroupedMoveError::MovesFromValue { span, kind, original, .. }
            | GroupedMoveError::OtherIllegalMove { span, kind, original }) = error;
        let error = BorrowckError::with(kind, span, Detail::IllegalMove { place: original.0, location: original.1 });
        if !out.contains(&error) { out.push(error); }
    }
}
fn append_binding_error(grouped: &mut Vec<GroupedMoveError>, projs: &ProjTable, moves: &MoveData, kind: ErrorKind, move_from: &Place,
    match_place: Option<&Place>, match_span: Span, statement_span: Span, original: (Place, Location)) {
    let from_simple_let = match_place.is_none();
    let match_place = match_place.unwrap_or(move_from);
    match moves.rev_lookup.find(projs, match_place) {
        // Error with the match place.
        LookupResult::Parent(_) => {
            if grouped.iter().any(|ge| matches!(ge, GroupedMoveError::MovesFromPlace { span, .. } if *span == match_span)) { return; }
            // Don't need to point to x in let x = ... .
            let span = if from_simple_let { statement_span } else { match_span };
            grouped.push(GroupedMoveError::MovesFromPlace { span, kind, original });
        }
        // Error with the pattern.
        LookupResult::Exact(_) => {
            let LookupResult::Parent(Some(mpi)) = moves.rev_lookup.find(projs, move_from) else {
                unreachable!("move_from should be a projection from match_place");
            };
            if grouped.iter().any(|ge| matches!(ge, GroupedMoveError::MovesFromValue { span, move_from, .. } if *span == match_span && *move_from == mpi)) {
                return;
            }
            grouped.push(GroupedMoveError::MovesFromValue { span: match_span, move_from: mpi, kind, original });
        }
    }
}
fn illegal_move(tcx: &Tcx, body: &Body, place: &Place) -> Option<ErrorKind> {
    if place.proj.is_empty() { return None; }
    let mut cur_ty = PlaceTy::from_ty(body.local_decls.ty(place.local));
    for elem in body.arena.projs.elems(place.proj) {
        let ty = tcx.tys.kind(cur_ty.ty);
        let kind = match (elem, ty) {
            (PlaceElem::Deref, TyKind::Ref(..) | TyKind::Ptr(..)) => Some(MoveBorrowedContent),
            (PlaceElem::Field(..), TyKind::Adt(def, ..)) if tcx.adt_destructor(*def).is_some() => Some(MoveDropType),
            (PlaceElem::Index(_), TyKind::Array(..) | TyKind::Slice(_))
            | (PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. }, TyKind::Slice(_)) => Some(MoveIndexed),
            _ => None,
        };
        if kind.is_some() { return kind; }
        cur_ty = cur_ty.projection_ty(tcx, elem).expect("invalid MIR place");
    }
    None
}

fn last_projection(projs: &ProjTable, place: &Place) -> Option<(PlaceElem, Place)> {
    let (parent, elem) = projs.split_last(place.proj)?;
    Some((elem, Place { local: place.local, proj: parent }))
}

pub(super) struct CheckCfg<'a> {
    body: &'a Body,
    dominators: std::cell::OnceCell<crate::mir::dominators::Dominators>,
}
impl<'a> CheckCfg<'a> {
    fn new(body: &'a Body) -> Self {
        Self { body, dominators: std::cell::OnceCell::new() }
    }
    pub(super) fn dominators(&self) -> &crate::mir::dominators::Dominators {
        self.dominators.get_or_init(|| crate::mir::dominators::Dominators::new(self.body))
    }
    fn dominates(&self, a: BasicBlock, b: BasicBlock) -> bool {
        self.dominators().dominates(a, b)
    }
    fn location_dominates(&self, a: Location, b: Location) -> bool {
        if a.block == b.block { a.statement_index <= b.statement_index } else { self.dominates(a.block, b.block) }
    }
    fn predecessor_locations(&self, body: &Body, at: Location) -> Vec<Location> {
        if at.statement_index > 0 { return vec![Location { statement_index: at.statement_index - 1, ..at }]; }
        self.dominators().predecessors[at.block.0 as usize].iter().map(|&block| Location {
            block, statement_index: body.basic_blocks[block.0 as usize].statements.len(),
        }).collect()
    }
    fn is_predecessor(&self, body: &Body, from: Location, to: Location) -> bool {
        let mut stack = self.predecessor_locations(body, to);
        let mut seen = vec![];
        while let Some(at) = stack.pop() {
            if at == from { return true; }
            if seen.contains(&at) { continue; } seen.push(at);
            stack.extend(self.predecessor_locations(body, at));
        }
        false
    }
}

// lib.rs:464-492 promoted MoveVisitor: only illegal-move checks, with promoted locals,
// reported per promoted body through report_move_errors.
fn check_promoted_moves(tcx: &Tcx, body: &Body, result: &mut MirBorrowckResult) {
    struct Moves<'a> { tcx: &'a Tcx, body: &'a Body, errors: Vec<MoveError> }
    impl Visitor for Moves<'_> {
        fn visit_operand(&mut self, _arena: &MirArena, op: &Operand, at: Location) {
            if let Operand::Move(place) = op {
                if let Some(kind) = illegal_move(self.tcx, self.body, place) {
                    self.errors.push(MoveError { place: place.clone(), location: at, kind });
                }
            }
        }
    }
    for promoted in &body.promoted {
        // A promoted body is only searched for illegal moves: what the closures it creates mutate is not asked.
        check_supported(tcx, promoted, None, &mut result.unsupported);
        if !result.unsupported.is_empty() { continue; }
        let mut visitor = Moves { tcx, body: promoted, errors: vec![] };
        for (b, block) in promoted.basic_blocks.iter().enumerate() { visitor.visit_basic_block_data(&promoted.arena, BasicBlock(b as u32), block); }
        let first = result.errors.len();
        report_move_errors(promoted, None, visitor.errors, &mut result.errors);
        // The places of these errors are in the promoted body's local numbering; the diagnostics of the
        // parent cannot describe them, so they keep their code and span only.
        for error in &mut result.errors[first..] { error.detail = Detail::None; }
        check_promoted_moves(tcx, promoted, result);
    }
}

// Relaxed-Rust field views and extended two-phase borrows (a child module: it extends the
// private checker state).
#[path = "field_views/check_hook.rs"]
mod fv_hook;
#[path = "field_views/disjoint.rs"]
mod disjoint;

#[cfg(test)]
pub(crate) mod chk1_tests {
    use super::*;
    use crate::program::DefId;
    use crate::tcx::{EvalCx, EvalState, TypingEnv};
    use crate::types::{RegionKind, TyId};
    use std::cell::RefCell;

    /// One body's check, as the tests compare it: its errors, the `mut` variables it found used, and
    /// which shortcuts it took (`fv`: field views were on, with (feeds walked, `Default` looked up)).
    #[derive(Clone, Debug, PartialEq)]
    pub(crate) struct Checked {
        pub name: String, pub errors: Vec<(&'static str, Span)>, pub used_mut: Vec<String>,
        pub single_block: bool, pub no_loans: bool, pub used_dominators: bool, pub fv: Option<(bool, bool)>,
    }
    thread_local! { static TRACE: RefCell<Option<(Vec<Checked>, Vec<(DefId, String)>, Vec<(DefId, u32)>)>> = const { RefCell::new(None) }; }
    pub(crate) fn record_closure_copy_hits(owner: DefId, hits: u32) {
        TRACE.with(|t| if let Some((_, _, closures)) = t.borrow_mut().as_mut() { closures.push((owner, hits)); });
    }
    pub(super) fn record(body: &Body, result: &MirBorrowckResult, single_block: bool, no_loans: bool, used_dominators: bool, fv: Option<(bool, bool)>) {
        TRACE.with(|t| if let Some((trace, names, _)) = t.borrow_mut().as_mut() {
            let name = names.iter().find(|(d, _)| *d == body.source.owner).map_or(String::new(), |(_, n)| n.clone());
            let used_mut = body.var_debug_info.iter().filter(|v| v.place.proj.is_empty() && result.used_mut.contains(v.place.local.0 as usize))
                .map(|v| v.name.to_string()).collect();
            trace.push(Checked { name, errors: result.errors.iter().map(|e| (e.code(), e.span)).collect(), used_mut, single_block, no_loans, used_dominators, fv });
        });
    }

    /// `source` as a crate over Relax's core, alloc and std; `relaxed` is the session's relaxed Rust features.
    pub(crate) fn load(source: &str, relaxed: Option<&str>) -> (Program, Tcx, u32) {
        crate::borrowck::event::FORCE_USER_TYPES.with(|f| f.set(Some(true)));
        let mut session = crate::Session::default();
        session.options.relaxed = relaxed.map(str::to_string);
        let sess = &std::sync::Arc::new(session);
        let mut prog = Program::new(sess);
        let std_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../compiler/std");
        let cfg = || crate::cfg::CfgSet::host(sess, &[]);
        prog.load_crate("core", &format!("{std_dir}/core/lib.rs"), 2021, cfg(), Vec::new()).unwrap();
        let core = prog.syms.intern("core");
        let alloc = prog.load_crate("alloc", &format!("{std_dir}/alloc/lib.rs"), 2021, cfg(), vec![(core, 0)]).unwrap();
        let alloc_name = prog.syms.intern("alloc");
        let std = prog.load_crate("std", &format!("{std_dir}/std/lib.rs"), 2021, cfg(), vec![(core, 0), (alloc_name, alloc)]).unwrap();
        let std_name = prog.syms.intern("std");
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("relax-chk1-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, source).unwrap();
        let user = prog.load_crate("chk1", path.to_str().unwrap(), 2021, cfg(), vec![(core, 0), (alloc_name, alloc), (std_name, std)]).unwrap();
        std::fs::remove_file(&path).unwrap(); std::fs::remove_dir(&dir).unwrap();
        prog.prelude_crate = Some(0);
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (prog, tcx, user)
    }
    pub(crate) fn def(prog: &Program, name: &str) -> DefId {
        (0..prog.defs.len() as u32).map(DefId).rfind(|&d| prog.name(d) == name).unwrap_or_else(|| panic!("no definition `{name}`"))
    }

    /// The whole borrow check of every fn of crate `user`: each body's `Checked`, and the verdicts' errors and
    /// relaxed acceptances as (fn, code, notes). `general` turns the dataflow shortcuts off.
    pub(crate) struct Run { pub bodies: Vec<Checked>, pub closure_copy_hits: Vec<(DefId, u32)>, pub errors: Vec<(String, &'static str, Vec<String>)>, pub fv_only: Vec<(String, &'static str, Vec<String>)>,
        pub fv_records: Vec<crate::borrowck::field_views::FvRecordRaw> }
    impl Run {
        pub(crate) fn body(&self, name: &str) -> &Checked { self.bodies.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no body `{name}`")) }
        pub(crate) fn codes(&self, name: &str) -> Vec<&'static str> { self.errors.iter().filter(|e| e.0 == name).map(|e| e.1).collect() }
    }
    pub(crate) fn run(prog: &Program, tcx: &Tcx, user: u32, general: bool) -> Run {
        let owners: Vec<DefId> = crate::borrowck::body::owners(prog).map(|o| o.owner).filter(|&o| prog.def(o).krate == user).collect();
        TRACE.with(|t| *t.borrow_mut() = Some((vec![], owners.iter().map(|&o| (o, prog.name(o).to_string())).collect(), vec![])));
        crate::borrowck::dataflow::FORCE_GENERAL.with(|f| f.set(general));
        let mut run = Run { bodies: vec![], closure_copy_hits: vec![], errors: vec![], fv_only: vec![], fv_records: vec![] };
        for owner in owners {
            let state = EvalState::new();
            let cx = EvalCx::new(prog, tcx, TypingEnv::fully_monomorphized(prog), &state);
            let body = tcx.typeck(prog, owner);
            assert!(body.errors.is_empty(), "typeck of `{}`: {:?}", prog.name(owner), body.errors);
            let v = crate::borrowck::driver::check_root(&cx, prog, tcx, &body, None);
            assert!(v.unchecked.is_empty() && v.unsupported.is_empty(), "`{}`: {:?} {:?}", prog.name(owner), v.unchecked, v.unsupported);
            let name = prog.name(owner).to_string();
            run.errors.extend(v.errors.iter().map(|e| (name.clone(), e.code, e.notes.clone())));
            run.fv_only.extend(v.fv_only.iter().map(|e| (name.clone(), e.code, e.notes.clone())));
            run.fv_records.extend(v.fv_records);
        }
        crate::borrowck::dataflow::FORCE_GENERAL.with(|f| f.set(false));
        (run.bodies, _, run.closure_copy_hits) = TRACE.with(|t| t.borrow_mut().take()).unwrap();
        run
    }

    #[test]
    fn shared_cfg_and_lazy_dominators_match_eager() {
        let (prog, tcx, user) = load(r#"
            pub struct Packet;
            pub union Word { pub small: u8, pub wide: u32 }
            pub fn one(x: u8) -> u8 { x }
            pub fn cycle(mut n: u32) -> u32 { while n > 1 { n -= 2; } n }
            pub fn moved(x: Packet) -> (Packet, Packet) { (x, x) }
            pub fn partial() -> u8 { let w: Word; w.small = 1; unsafe { w.small } }
            pub fn reinit(mut w: Word) -> u8 {
                let _old = w;
                w.small = 1;
                unsafe { w.small }
            }
            pub fn two_phase(v: &mut Vec<usize>) { v.push(v.len()); }
            pub fn conflict(v: &mut Vec<usize>) { let r = &v[0]; v.push(v.len()); let _x = *r; }
            pub fn indices(v: &mut Vec<u32>, i: usize) {
                let a = &mut v[i]; let b = &mut v[i + 1]; *a += *b;
            }
        "#, Some("disjoint-index"));
        let fast = run(&prog, &tcx, user, false);
        let eager = run(&prog, &tcx, user, true);
        assert!(fast.body("one").single_block && !fast.body("cycle").single_block);
        for name in ["one", "cycle"] {
            assert!(!fast.body(name).used_dominators && eager.body(name).used_dominators, "{name}");
        }
        for body in &fast.bodies {
            assert_eq!(body.errors, eager.body(&body.name).errors, "{}", body.name);
            assert_eq!(body.used_mut, eager.body(&body.name).used_mut, "{}", body.name);
        }
        assert_eq!(fast.errors, eager.errors);
        assert_eq!(fast.codes("moved"), ["E0382"]);
        assert!(fast.codes("conflict").contains(&"E0502"));
        assert_eq!(fast.codes("partial"), ["E0381"], "first assignment to a field of an uninitialized union");
        for name in ["one", "cycle", "two_phase", "indices", "reinit"] {
            assert!(fast.codes(name).is_empty(), "{name}: {:?}", fast.codes(name));
        }
        assert!(fast.body("indices").used_dominators);
    }

    /// Bodies without a loan and bodies of one block are checked without solving `Borrows`, or without
    /// solving anything: the verdicts, spans and used `mut`s are those of the general solution.
    #[test]
    fn chk1_zero_borrow_and_single_block_dataflow_parity() {
        let (prog, tcx, user) = load(r#"
            pub struct S;
            fn take(_: S) {}
            pub fn moved(c: bool) { let s = S; if c { take(s); } take(s); }
            pub fn uninit(c: bool) -> u8 { let x: u8; if c { x = 1; } x }
            pub fn twice(c: bool) -> u8 { let x = 1u8; if c { x = 2; } x }
            pub fn flow(c: bool) -> u8 { let x; if c { x = 1u8; } else { x = 2; } x }
            pub fn flow_mut(c: bool) -> u8 { let mut x; if c { x = 1u8; } else { x = 2; } x }
            pub fn reassigned(c: bool) -> u8 { let mut x = 1u8; if c { x = 2; } x }
            pub fn one_uninit() -> u8 { let x: u8; x }
            pub fn one_moved() -> (S, S) { let s = S; (s, s) }
            pub fn one_twice() -> u8 { let x = 1u8; x = 2; x }
            pub fn one_two_muts() -> u8 { let mut v = 0u8; let a = &mut v; let b = &mut v; *a = 1; *b }
            pub fn one_scoped() -> u8 { let a; { let b = 3u8; a = b; } { let b = 4u8; let _c = b; } a }
            pub fn one_reborrow(v: &mut u8) -> u8 { let a = &mut *v; *a = 1; let b = &*v; *b }
        "#, None);
        let fast = run(&prog, &tcx, user, false);
        let general = run(&prog, &tcx, user, true);
        // the shortcuts were taken, and only by the fast run
        assert!(general.bodies.iter().all(|c| !c.single_block && !c.no_loans), "{:?}", general.bodies);
        for name in ["moved", "uninit", "twice", "flow", "flow_mut", "reassigned"] {
            let c = fast.body(name);
            assert!(c.no_loans && !c.single_block, "`{name}` is a body of several blocks without a loan: {c:?}");
        }
        for name in ["one_uninit", "one_moved", "one_twice", "one_scoped"] {
            let c = fast.body(name);
            assert!(c.single_block && c.no_loans, "`{name}` is one block without a loan: {c:?}");
        }
        for name in ["one_two_muts", "one_reborrow"] {
            let c = fast.body(name);
            assert!(c.single_block && !c.no_loans, "`{name}` is one block with loans: {c:?}");
        }
        // bit for bit the general solution's errors (code and span) and used `mut`s, body by body
        let verdict = |r: &Run| r.bodies.iter().map(|c| (c.name.clone(), c.errors.clone(), c.used_mut.clone())).collect::<Vec<_>>();
        assert_eq!(verdict(&fast), verdict(&general), "a shortcut changed a verdict");
        assert_eq!(fast.errors, general.errors, "a shortcut changed a diagnostic");
        // and they are the right ones
        for (name, code) in [("moved", "E0382"), ("uninit", "E0381"), ("twice", "E0384"), ("one_uninit", "E0381"), ("one_moved", "E0382"),
            ("one_twice", "E0384"), ("one_two_muts", "E0499")] {
            assert_eq!(fast.codes(name), [code], "`{name}`");
        }
        for name in ["flow", "flow_mut", "reassigned", "one_scoped", "one_reborrow", "take"] {
            assert!(fast.codes(name).is_empty(), "`{name}` is accepted (initialization is flow-sensitive): {:?}", fast.codes(name));
        }
        assert!(fast.body("flow_mut").used_mut.is_empty(), "each branch initializes `x` once: its `mut` stays unused");
        assert_eq!(fast.body("reassigned").used_mut, ["x"], "a reassignment uses the `mut`");
    }

    /// Field views read the body's feeds and look `Default` up at the first conflict that asks, not per body.
    #[test]
    fn chk1_lazy_field_views_fires_identically_on_conflict() {
        let (prog, tcx, user) = load(r#"
            pub struct S { pub a: u32, pub b: u32 }
            pub fn bump(s: &mut S) { s.b += 1; }
            pub fn conflict(s: &mut S) -> u32 { let first = &s.a; bump(s); *first }
            pub fn clean(s: &mut S) -> u32 { let first = &s.a; let v = *first; bump(s); v }
            pub fn no_loan(a: u32, b: u32) -> u32 { if a > b { a } else { b } }
        "#, Some("field-views,two-phase"));
        let r = run(&prog, &tcx, user, false);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        // the conflict is accepted with its field view, worded and recorded as it was
        assert_eq!(r.fv_only.len(), 1, "{:?}", r.fv_only);
        let (name, code, notes) = &r.fv_only[0];
        assert_eq!((name.as_str(), *code), ("conflict", "E0502"));
        assert!(notes.iter().any(|n| n == "accepted with field views (relaxed Rust): `bump` uses mutably `s.b`"), "{notes:?}");
        assert_eq!(r.fv_records.len(), 1);
        assert!(r.fv_records[0].default, "`u32: Default`: the exported field borrow may take the field");
        // which read the feeds and looked `Default` up; the bodies without a conflict did neither
        assert_eq!(r.body("conflict").fv, Some((true, true)));
        assert_eq!(r.body("clean").fv, Some((false, false)), "no conflict asks nothing");
        assert_eq!(r.body("bump").fv, None, "a body without a loan has no field-view run");
        assert_eq!(r.body("no_loan").fv, None);
    }

    struct NoDrops<'a> { tcx: &'a Tcx }
    impl crate::borrowck::type_check::liveness::LivenessOps for NoDrops<'_> {
        fn dropck_outlives(&mut self, _: TyId, _: Span) -> crate::borrowck::type_check::liveness::DropckData { Default::default() }
        fn free_regions_for_liveness(&mut self, value: crate::consts::GenericArg) -> Vec<crate::types::RegionId> {
            let crate::consts::GenericArg::Type(ty) = value else { return vec![] };
            let found = RefCell::new(vec![]);
            self.tcx.tys.map_regions(ty, &|r, _| { found.borrow_mut().push(r); r }, 0);
            found.into_inner()
        }
        fn push_region_constraints(&mut self, _: &mut crate::borrowck::type_check::MirTypeckRegionConstraints, _: crate::borrowck::type_check::Locations, _: Span,
            _: crate::borrowck::constraints::ConstraintCategory, _: &crate::next_solver::type_op::QueryRegionConstraints) { unreachable!("no dropck constraints") }
    }

    /// Polonius' facts (live-region variances, deferred liveness) are collected only where Polonius can run:
    /// NLL's liveness is the same without them, the relaxed `polonius` verdict still has them, and asking
    /// whether the verification sample is on does not move the sample.
    #[test]
    fn chk1_polonius_gating_and_verify_sampling() {
        use crate::borrowck::type_check::{liveness, MirTypeckRegionConstraints};
        use crate::borrowck::universal_regions::{RegionClassification as Class, UniversalRegions};
        // fn f(_1: &'1 mut i32) { _2 = &'2 mut *_1; *_2 = 0; _3 = *_1 }
        let tcx = Tcx::new();
        let prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let (i32_, rty) = (tcx.tys.i32_, |r| tcx.tys.intern(TyKind::Ref(true, tcx.tys.i32_, tcx.tys.intern_region(RegionKind::ReVar(r)))));
        let mut arena = MirArena::default();
        let deref_id = arena.projs.intern_slice(&[PlaceElem::Deref]);
        let deref = |l| Place { local: Local(l), proj: deref_id };
        let zero = arena.constant(ConstOperand { span: Span::default(), user_ty: None, const_: Const::Val(ConstValue::ZeroSized, i32_) });
        let statements = [
            arena.assign(Place::local(Local(2)), Rvalue::Ref(Region(2), BorrowKind::Mut { kind: MutBorrowKind::Default }, deref(1))),
            arena.assign(deref(2), Rvalue::Use(zero)),
            arena.assign(Place::local(Local(3)), Rvalue::Use(Operand::Copy(deref(1)))),
        ];
        let mut body = Body { phase: MirPhase::Analysis(AnalysisPhase::Initial), source: MirSource { owner: DefId(0), kind: BodyKind::Fn },
            basic_blocks: vec![BasicBlockData { statements: statements.into_iter().map(|kind| Statement { kind, source_info: SourceInfo::default() }).collect(),
                terminator: Some(Terminator { kind: TerminatorKind::Return, source_info: SourceInfo::default() }), is_cleanup: false }],
            local_decls: [tcx.tys.unit, rty(1), rty(2), i32_].iter().enumerate().map(|(i, &ty)| LocalDecl { ty, mutability: Mutability::Mut,
                source_info: SourceInfo::default(), user_ty: vec![], local_info: LocalInfo::Boring,
                kind: match i { 0 => LocalKind::Return, 1 => LocalKind::Arg, _ => LocalKind::UserVar } }).collect(),
            source_scopes: vec![SourceScopeData { span: Span::default(), parent_scope: None }], user_type_annotations: vec![], span: Span::default(), upvars: Vec::new(),
            allocs: AllocMap::default(), var_debug_info: vec![], arg_count: 1, spread_arg: None, promoted: vec![], coroutine: None, arena };
        let moves = MoveData::gather_moves(&mut body, &prog, &tcx, TypingEnv::fully_monomorphized(&prog), &|_| true);
        let universals = UniversalRegions::new(0, None, vec![(0, Class::Global), (1, Class::External)]);
        let locations = crate::borrowck::mir_nll::LocationMap::new(&body);
        let generate = |has_loans: bool| {
            let mut constraints = MirTypeckRegionConstraints::new(locations.num_points());
            let (mut polonius, mut overflows) = (crate::borrowck::polonius::PoloniusContext::default(), vec![]);
            liveness::generate(liveness::LivenessCx { tcx: &tcx, prog: &prog, infcx: &mut NoDrops { tcx: &tcx }, body: &body, moves: &moves, universals: &universals,
                locations: &locations, has_loans, constraints: &mut constraints, polonius: &mut polonius, overflows: &mut overflows });
            assert!(overflows.is_empty());
            let live: Vec<Option<Vec<usize>>> = (0..3).map(|r| constraints.liveness_constraints.point_liveness(r).map(|points| points.iter().collect())).collect();
            (live, polonius)
        };
        let (nll_live, nll) = generate(false);
        let (loans_live, with_loans) = generate(true);
        assert!(nll.live_region_variances.is_empty() && nll.boring_nll_locals.is_empty(), "NLL collects nothing for Polonius");
        assert!(with_loans.live_region_variances.iter().any(Option::is_some) && !with_loans.boring_nll_locals.is_empty(), "Polonius still gets its facts");
        assert_eq!(nll_live, loans_live, "the regions' live points do not depend on them");
        assert!(nll_live[2].as_ref().is_some_and(|points| !points.is_empty()), "the borrow's region is live where its reference is used");

        // the relaxed `polonius` verdict through the driver (which asks for the facts where the crate has the
        // feature and the body borrows): NLL problem case #3 is accepted, a real overlap is not
        let source = r#"
            pub fn get_or(slot: &mut Option<u32>) -> &mut u32 {
                match slot.as_mut() { Some(v) => return v, None => {} }
                *slot = Some(0);
                slot.as_mut().unwrap()
            }
            pub fn overlap(v: &mut u32) -> u32 { let a = &mut *v; let b = &mut *v; *a += 1; *b }
        "#;
        let (prog, tcx, user) = load(source, Some("polonius"));
        let relaxed = run(&prog, &tcx, user, false);
        assert!(relaxed.codes("get_or").is_empty(), "Polonius accepts the conditional return: {:?}", relaxed.errors);
        assert!(relaxed.fv_only.iter().any(|e| e.0 == "get_or"), "and it is reported as accepted only in relaxed Rust");
        assert_eq!(relaxed.codes("overlap"), ["E0499"]);
        let (prog, tcx, user) = load(source, None);
        let strict = run(&prog, &tcx, user, false);
        assert!(!strict.codes("get_or").is_empty() && strict.fv_only.is_empty(), "strict Rust is NLL: {:?}", strict.errors);
        assert_eq!(strict.codes("overlap"), ["E0499"]);

        // the sample: every `rate`th body asked about; asking whether it is on counts none
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let sampled: Vec<bool> = (0..7).map(|_| { let _ = verify_polonius_enabled(); verify_polonius_sample_at(3, &counter) }).collect();
        assert_eq!(sampled, [true, false, false, true, false, false, true]);
        assert!(!verify_polonius_sample_at(0, &counter) && counter.load(std::sync::atomic::Ordering::Relaxed) == 7, "a sample that is off counts nothing");
        let before = VERIFY_POLONIUS_COUNTER.load(std::sync::atomic::Ordering::Relaxed);
        let enabled = (0..5).map(|_| verify_polonius_enabled()).all(|on| on == (verify_polonius_rate() != 0));
        assert!(enabled, "on exactly when RELAX_POLONIUS_VERIFY names a rate");
        if verify_polonius_rate() == 0 { assert_eq!(VERIFY_POLONIUS_COUNTER.load(std::sync::atomic::Ordering::Relaxed), before); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::DefId;

    /// P1-4: a constant of a lazily parsed fn body (a body-local MIR owner, here holding a
    /// closure) is its skeleton owner's crate's, so relaxed Rust's features reach it as its fn.
    #[test]
    fn lazy_body_local_anon_const_relaxed_polonius_lookup() {
        let mut session = crate::Session::default();
        session.options.relaxed = Some("polonius".into());
        let dir = std::env::temp_dir().join(format!("relax-r2-relaxed-{}-{}", std::process::id(), crate::conc::thread_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("lib.rs");
        std::fs::write(&root, "#![no_std]\n").unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(session));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        let krate = prog.load_crate("probe", root.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let path = dir.join("lazy.rs");
        let path = path.to_str().unwrap();
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("probe", path, "probe", &cfg));
        let scope = relax_front::macros::MacroScope::new(prog.macros.clone());
        let text = b"pub fn f() -> usize { let a = [0u8; { let _c = || 2usize; 2 }]; a.len() }\n".to_vec();
        let (pf, _) = crate::parser::parse_owned_ctx(&prog.session, text, None, 2021, Some(scope), "probe", Some(ctx), true).unwrap();
        let module = prog.crates[krate as usize].root_mod;
        prog.add_generated_file(path, pf, krate, module).unwrap();
        prog.resolve_imports();
        std::fs::remove_dir_all(&dir).unwrap();
        let f = (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.def(d).kind == crate::program::DefKind::Fn && prog.name(d) == "f").unwrap();
        assert!(prog.fn_is_lazy(f));
        let consts = prog.owner_body_anon_consts(f);
        assert_eq!(consts.len(), 1, "the repeat count is the body's constant");
        let (count, _) = consts[0];
        assert!(count.is_body_local() && count.0 as usize >= prog.defs.len());
        assert!(prog.opened_body_defs().any(|(_, def)| def.kind == crate::program::DefKind::Closure && def.parent == count), "the constant holds a closure");
        assert!(relaxed_feature_of(&prog, f, "polonius"));
        assert!(relaxed_feature_of(&prog, count, "polonius"), "the body-local constant is its owner's crate's");
        assert!(!relaxed_feature_of(&prog, count, "disjoint-index"));
        assert!(!relaxed_feature_of(&prog, DefId(prog.defs.len() as u32), "polonius"), "an id of no definition is strict");
    }
}
