// ported from N:rustc_borrowck/src/lib.rs @8d1a764 (BorrowckInferCtxt, :651-736)
use super::constraints::RegionVid;
use super::region_infer::NllRegionVariableOrigin;
use super::renumber::RegionCtxt;
use crate::fxhash::HashMap;
use crate::infer::InferCtxt;
use crate::next_solver::type_op::{ParamEnvAnd, TypeOp, TypeOpOutput};
use crate::next_solver::{NoSolution, ParamEnv};
use crate::program::{DefId, Program};
use crate::tcx::{Tcx, TypingMode};
use crate::types::{RegionId, RegionKind, TyId, TyKind};
use std::cell::RefCell;
use std::rc::Rc;

/// The part of a body that type ops read: dense point numbering (statements then terminator, per block),
/// the span of each point, and the allocations constants refer to.
#[derive(Clone, Debug)]
pub struct MirView { offsets: Vec<usize>, spans: Vec<Span>, allocs: crate::mir::AllocMap }

#[derive(Default)]
pub struct GroupBorrowckCache {
    /// `type_is_sized_modulo_regions` per type: the environment is the body's throughout.
    pub sized_cache: HashMap<TyId, bool>,
    /// Closed types (`closed_cacheable_forbidden`) whose `Copy` proof succeeded and left nothing behind.
    pub copy_cache: crate::fxhash::HashSet<TyId>,
    /// Closed types whose well-formedness proof succeeded and left nothing behind.
    pub wf_cache: crate::fxhash::HashSet<TyId>,
    /// Per ADT without generic arguments: how deep its fields nest when all of them drop trivially
    /// (`trivial_dropck_height`), `None` when one does not or the ADT has a destructor.
    pub trivial_dropck_adts: HashMap<DefId, Option<u32>>,
    pub pure_dropck_cache: HashMap<TyId, crate::next_solver::dropck_outlives::DropckOutlivesResult>,
}

pub struct GroupBorrowckEnv {
    pub typing_mode: TypingMode,
    pub param_env: ParamEnv,
    pub param_env_id: Option<crate::tcx::ParamEnvId>,
    pub cache: Rc<RefCell<GroupBorrowckCache>>,
}

pub struct BorrowckInferCtxt<'tcx> {
    pub infcx: InferCtxt<'tcx>,
    pub prog: &'tcx Program,
    pub root_def_id: DefId,
    pub param_env: ParamEnv,
    param_env_id: std::cell::OnceCell<crate::tcx::ParamEnvId>,
    pub tainted_by_errors: std::cell::Cell<bool>,
    /// A type op of the body failed (custom.rs scrape_region_constraints): the root's potentially
    /// region-dependent goals are re-proven (`check_potentially_region_dependent_goals`).
    pub type_op_failed: std::cell::Cell<bool>,
    /// What the first failing type op was asked, for the report when no error explains the failure.
    pub type_op_failure: RefCell<Option<String>>,
    encountered_re_error: std::cell::Cell<bool>,
    pub universal_regions: Option<super::universal_regions::UniversalRegions>,
    pub region_bound_pairs: Vec<(TyId, RegionId)>,
    /// What location-aware type ops need of the body being checked, recorded by `observe_body`.
    pub mir_view: Option<MirView>,
    /// The views of the bodies being checked around the current one (a promoted's parent).
    mir_views_outer: Vec<Option<MirView>>,
    pub reg_var_to_origin: RefCell<HashMap<RegionVid, RegionCtxt>>,
    /// The typeck root's body being checked (driver.rs check_group sets it): its closures'
    /// written signatures are read from it, not from the typeck query, which holds no body for a
    /// dependency check's root (check.rs typeck_unstored) and would type-check it again.
    pub root_typeck: Option<&'tcx crate::typeck::Body>,
    group_cache: Rc<RefCell<GroupBorrowckCache>>,
    /// How often a proof was answered by `copy_cache` / `wf_cache`, and a drop by `trivial_dropck_height`.
    #[cfg(test)]
    pub(crate) fast_hits: std::cell::Cell<(u32, u32, u32)>,
    /// Structural WF proofs, fully discharged clause lists, and pure dropck results.
    #[cfg(test)]
    pub(crate) structural_hits: std::cell::Cell<(u32, u32, u32)>,
}

/// What a type must not hold for a proof about it to be remembered for the body: with none of
/// these it names no region, parameter, placeholder, inference variable, opaque type or alias, so
/// the same proof asked again has the same answer and constrains nothing.
#[inline]
fn closed_cacheable_forbidden() -> crate::types::TypeFlags {
    use crate::types::TypeFlags as F;
    F::HAS_REGIONS | F::HAS_BOUND_VARS | F::HAS_PARAM | F::HAS_PLACEHOLDER | F::HAS_ANY_INFER | F::HAS_TY_OPAQUE | F::HAS_ALIAS | F::HAS_ERROR
}

#[inline]
fn wf_bail_flags() -> crate::types::TypeFlags {
    use crate::types::TypeFlags as F;
    F::HAS_ALIAS | F::HAS_TY_OPAQUE | F::HAS_NON_REGION_INFER | F::HAS_ERROR | F::HAS_BOUND_VARS
}

#[derive(Default)]
struct StructuralWfBuf {
    type_outlives: Vec<(TyId, RegionId)>,
    region_outlives: Vec<(RegionId, RegionId)>,
}

impl StructuralWfBuf {
    fn len(&self) -> (usize, usize) { (self.type_outlives.len(), self.region_outlives.len()) }
    fn truncate(&mut self, (t, r): (usize, usize)) {
        self.type_outlives.truncate(t);
        self.region_outlives.truncate(r);
    }
    fn is_empty(&self) -> bool { self.type_outlives.is_empty() && self.region_outlives.is_empty() }

    // One proof may emit constraints before a sibling or enclosing proof needs the solver.
    fn try_with(&mut self, prove: impl FnOnce(&mut Self) -> bool) -> bool {
        let mark = self.len();
        if prove(self) { return true; }
        self.truncate(mark);
        false
    }

    fn push_type_outlives(&mut self, tys: &crate::types::Types, ty: TyId, region: RegionId) {
        use crate::types::TypeFlags as F;
        if tys.flags(ty).intersects(F::HAS_FREE_REGIONS | F::HAS_PARAM | F::HAS_PLACEHOLDER) {
            self.type_outlives.push((ty, region));
        }
    }
}

/// Types that are `Copy` by a built-in impl without a where-clause or an outlives requirement
/// (`&'r T` for every `T` and `'r`; `&mut T` is not), and arrays and tuples of them.
fn trivially_copy_for_borrowck(tys: &crate::types::Types, ty: TyId) -> bool {
    match tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Int(_) | TyKind::Float(_)
        | TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Ptr(..) | TyKind::Ref(false, ..) => true,
        TyKind::Array(elem, _) => trivially_copy_for_borrowck(tys, *elem),
        TyKind::Tuple(ts) => tys.list(*ts).iter().all(|&t| trivially_copy_for_borrowck(tys, t)),
        _ => false,
    }
}

impl GroupBorrowckEnv {
    pub fn new(tcx: &Tcx, prog: &Program, def_id: DefId, args: &[TyId]) -> Self {
        let typing_mode = TypingMode::borrowck(tcx, prog, def_id);
        let arg_of = |ty: TyId| match tcx.tys.kind(ty) {
            TyKind::Const(ct) => crate::consts::GenericArg::Const(*ct),
            _ => crate::consts::GenericArg::Type(ty),
        };
        // The body checked with its own parameters (every check but a monomorphic one) has the
        // declaration's environment itself: nothing to instantiate, and its interned identity is known.
        let identity = if args.is_empty() { None } else {
            let indices = tcx.generic_indices_of(prog, def_id);
            let mut full = indices.identity_args(&tcx.tys);
            let mut same = true;
            for (i, &ty) in args.iter().enumerate() {
                let slot = &mut full[indices.types_consts[i] as usize];
                let arg = arg_of(ty);
                same &= *slot == arg;
                *slot = arg;
            }
            (!same).then_some(full)
        };
        let (param_env, param_env_id) = match identity {
            None => {
                let id = tcx.param_env_id(prog, def_id);
                (tcx.param_env_by_id(id).clone(), Some(id))
            }
            Some(full) => {
                let result = tcx.param_env(prog, def_id);
                let mut clauses = Vec::new();
                for p in &*result.clauses { clauses.push(tcx.instantiate_predicate(prog, def_id, &full, p)); }
                (ParamEnv { clauses: clauses.into() }, None)
            }
        };
        Self { typing_mode, param_env, param_env_id, cache: Default::default() }
    }
}

impl<'tcx> BorrowckInferCtxt<'tcx> {
    pub fn new(tcx: &'tcx Tcx, prog: &'tcx Program, def_id: DefId, root_def_id: DefId, args: &[TyId]) -> Self {
        Self::with_group_env(tcx, prog, root_def_id, &GroupBorrowckEnv::new(tcx, prog, def_id, args))
    }
    pub fn with_group_env(tcx: &'tcx Tcx, prog: &'tcx Program, root_def_id: DefId, group: &GroupBorrowckEnv) -> Self {
        let infcx = InferCtxt::for_item(tcx, prog, group.typing_mode, root_def_id);
        let param_env_id = group.param_env_id.map(std::cell::OnceCell::from).unwrap_or_default();
        let param_env = group.param_env.clone();
        let group_cache = Rc::clone(&group.cache);
        #[cfg(test)]
        let group_cache = if super::dataflow::force_general() { Rc::default() } else { group_cache };
        BorrowckInferCtxt { group_cache,
            #[cfg(test)] fast_hits: Default::default(),
            #[cfg(test)] structural_hits: Default::default(),
            infcx, prog, root_def_id, param_env, param_env_id, tainted_by_errors: std::cell::Cell::new(false), type_op_failed: std::cell::Cell::new(false), type_op_failure: RefCell::new(None), encountered_re_error: std::cell::Cell::new(false), universal_regions: None, region_bound_pairs: Vec::new(), mir_view: None, mir_views_outer: Vec::new(), reg_var_to_origin: RefCell::new(HashMap::default()), root_typeck: None }
    }

    pub(crate) fn param_env_id(&self) -> crate::tcx::ParamEnvId {
        *self.param_env_id.get_or_init(|| self.tcx.intern_param_env(self.param_env.clone()))
    }

    pub fn next_region_var(&self, get_ctxt_fn: impl Fn() -> RegionCtxt) -> RegionId {
        let next_region = self.infcx.next_region_var();
        self.record_origin(next_region, get_ctxt_fn);
        next_region
    }

    pub fn next_nll_region_var(&self, origin: NllRegionVariableOrigin, get_ctxt_fn: impl Fn() -> RegionCtxt) -> RegionId {
        let next_region = self.infcx.next_nll_region_var(origin);
        self.record_origin(next_region, get_ctxt_fn);
        next_region
    }

    fn record_origin(&self, region: RegionId, get_ctxt_fn: impl Fn() -> RegionCtxt) {
        if cfg!(debug_assertions) {
            let RegionKind::ReVar(vid) = self.infcx.tcx.tys.region_kind(region) else { unreachable!() };
            assert!(self.reg_var_to_origin.borrow_mut().insert(vid as RegionVid, get_ctxt_fn()).is_none());
        }
    }

    pub fn fully_perform<Q>(&self, q: Q) -> Result<TypeOpOutput<<ParamEnvAnd<Q> as TypeOp>::Output>, NoSolution>
    where ParamEnvAnd<Q>: TypeOp {
        ParamEnvAnd { param_env: self.param_env_id(), value: q }.fully_perform(&self.infcx, self.prog)
    }
}

impl<'tcx> std::ops::Deref for BorrowckInferCtxt<'tcx> {
    type Target = InferCtxt<'tcx>;
    fn deref(&self) -> &InferCtxt<'tcx> { &self.infcx }
}

use super::type_check::{BorrowckTypeOps, ClauseOwner, FnSig, PolyFnSig, Locations, MirTypeckRegionConstraints, UserType};
use super::constraints::ConstraintCategory;
use crate::consts::GenericArg;
use crate::mir::{self, Location, Span, Body, PlaceTy, FieldIdx, AggregateKind, Rvalue, ConstOperand};
use crate::lang_items::LangItem;
use crate::types::{UniverseIndex, AliasTyKind};
use crate::types::variance::V;
use crate::next_solver::dropck_outlives::{norm_bail_flags, predicate_has_aliases_or_non_region_infer};
use crate::next_solver::{Goal, Predicate, PredicateKind, ClauseKind, Term};
use crate::next_solver::type_op::{Normalize, NormalizeClauses, ProvePredicate, CustomTypeOp, AscribeUserType};

impl<'tcx> BorrowckInferCtxt<'tcx> {
    /// type_check/mod.rs: the driver supplies the renumbered body's universal
    /// region map and implied bounds before location-aware operations begin.
    pub fn configure_mir(&mut self, body: &Body, universals: super::universal_regions::UniversalRegions, region_bound_pairs: Vec<(TyId, RegionId)>) {
        self.observe_body(body);
        self.universal_regions = Some(universals);
        self.region_bound_pairs = region_bound_pairs;
    }

    /// Records the (renumbered) body's location numbering, spans and allocations. Called by the driver
    /// after renumbering, before any location-aware type op runs.
    pub fn observe_body(&mut self, body: &Body) {
        let mut offsets = vec![0];
        let mut spans = vec![];
        for block in &body.basic_blocks {
            spans.extend(block.statements.iter().map(|s| s.source_info.span));
            spans.push(block.terminator.as_ref().map_or(Span::default(), |t| t.source_info.span));
            offsets.push(spans.len());
        }
        self.mir_view = Some(MirView { offsets, spans, allocs: body.allocs.clone() });
    }
    fn view(&self) -> &MirView { self.mir_view.as_ref().expect("MIR type ops require observe_body") }
    pub(crate) fn location_point(&self, at: Location) -> usize {
        let v = self.view();
        let (start, end) = (v.offsets[at.block.0 as usize], v.offsets[at.block.0 as usize + 1]);
        assert!(start + at.statement_index < end, "MIR location outside body");
        start + at.statement_index
    }
    pub(crate) fn location_span(&self, at: Location) -> Span { self.view().spans[self.location_point(at)] }
    pub(crate) fn locations_span(&self, locations: Locations) -> Span {
        match locations { Locations::All(s) => s, Locations::Single(l) => self.location_span(l) }
    }

    fn fully_perform_op<Op: TypeOp>(&self, out: &mut MirTypeckRegionConstraints, locations: Locations, category: ConstraintCategory, op: Op) -> Result<Op::Output, NoSolution> {
        // `TypeOp::try_fast_path` (rustc asks it inside the op's scrape): its answer registers nothing,
        // constrains no region, opens no universe and touches no opaque type, so the bookkeeping below
        // has nothing to record for it.
        if let Some(output) = op.try_fast_path(&self.infcx, self.prog) { return Ok(output); }
        let span = self.locations_span(locations);
        let before = self.infcx.universe();
        let input = op.input();
        let input_dbg = nosolution_trace().then(|| input.clone());
        let opaques_before = self.infcx.inner.borrow_mut().opaque_types().num_entries();
        let result = super::type_check::canonical::fully_perform_op_raw(self,
            self.universal_regions.as_ref().expect("MIR type ops require universal regions"), &self.region_bound_pairs,
            &self.param_env.clauses, out, locations, span, category, op);
        // The uses of opaque types the op registered are at this location.
        self.infcx.inner.borrow_mut().opaque_types().set_span_since(opaques_before, (span.lo, span.hi));
        if result.is_err() {
            self.tainted_by_errors.set(true);
            self.type_op_failed.set(true);
            if self.type_op_failure.borrow().is_none() {
                let show = |t| crate::typeck::ty_to_string(false, self.prog, &self.tcx, t);
                let what = match &input {
                    crate::next_solver::type_op::TypeOpInput::Normalize(_, t) => format!("normalize `{}`", show(*t)),
                    crate::next_solver::type_op::TypeOpInput::ProvePredicate(_, p) => format!("prove {:?}", p.kind),
                    crate::next_solver::type_op::TypeOpInput::AscribeUserType(_, t, _) => format!("ascribe a user type to `{}`", show(*t)),
                    crate::next_solver::type_op::TypeOpInput::DropckOutlives(_, t) => format!("the drop outlives of `{}`", show(*t)),
                    crate::next_solver::type_op::TypeOpInput::Custom => "a relation of the body's types".to_string(),
                };
                *self.type_op_failure.borrow_mut() = Some(what);
            }
            if let Some(input_dbg) = &input_dbg {
                let show = |t| crate::typeck::ty_to_string(false, self.prog, &self.tcx, t);
                let what = match input_dbg {
                    crate::next_solver::type_op::TypeOpInput::Normalize(_, t) => format!("normalize {}", show(*t)),
                    crate::next_solver::type_op::TypeOpInput::ProvePredicate(_, p) => format!("prove {:?}", p.kind),
                    other => format!("{other:?}"),
                };
                eprintln!("NOSOLUTION {} @ {:?}: {what}", self.prog.def_path(self.root_def_id), span);
            }
        }
        if self.infcx.universe().0 > before.0 {
            let info = std::sync::Arc::new(super::type_check::TypeOpErrorInfo { base_universe: before, input });
            for u in before.0 + 1..=self.infcx.universe().0 { out.universe_causes.push((UniverseIndex(u), super::type_check::UniverseInfo::TypeOp(info.clone()))); }
        }
        result
    }

    /// Everything a type op can leave behind in the body's check: the constraints and universes it
    /// adds, the region variables and opaque-type entries it makes, and the failure flags.
    fn type_op_effects(&self, out: &MirTypeckRegionConstraints) -> ([usize; 6], crate::infer::opaque_types::OpaqueTypeStorageEntries, [bool; 3]) {
        ([out.outlives_constraints.len(), out.type_tests.len(), out.advisories.len(), out.universe_causes.len(),
            out.placeholder_index_to_region.len(), self.infcx.num_region_vars()],
            self.infcx.inner.borrow_mut().opaque_types().num_entries(),
            [self.type_op_failed.get(), self.tainted_by_errors.get(), self.encountered_re_error.get()])
    }

    /// `prove` once per closed type of the body: a proof that succeeded and left nothing behind
    /// (`type_op_effects`) is not asked again. The same predicate in the same environment, about a
    /// type that names nothing the body can change, has the same answer and again leaves nothing.
    fn prove_once(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, copy: bool, predicate: Predicate, locations: Locations, category: ConstraintCategory) {
        let cacheable = !self.tcx.tys.flags(ty).intersects(closed_cacheable_forbidden());
        if cacheable && (if copy { self.group_cache.borrow().copy_cache.contains(&ty) } else { self.group_cache.borrow().wf_cache.contains(&ty) }) {
            #[cfg(test)] { let (c, w, d) = self.fast_hits.get(); self.fast_hits.set(if copy { (c + 1, w, d) } else { (c, w + 1, d) }); }
            return;
        }
        let before = cacheable.then(|| self.type_op_effects(out));
        let result = self.fully_perform_op(out, locations, category, ParamEnvAnd { param_env: self.param_env_id(), value: ProvePredicate { predicate } });
        if let Some(before) = before {
            let after = self.type_op_effects(out);
            if result.is_ok() && after == before { if copy { self.group_cache.borrow_mut().copy_cache.insert(ty); } else { self.group_cache.borrow_mut().wf_cache.insert(ty); } }
        }
    }

    /// Types that are well-formed with nothing to prove and no region to constrain: on top of the
    /// solver's own rule (`fast_path::trivially_wf`), tuples and arrays of such types whose
    /// elements are trivially sized, an ADT without generic arguments or where-clauses, and a
    /// reference to a closed such type (`T: 'r` then has no component, whatever `'r` is).
    fn borrowck_trivially_wf(&self, ty: TyId, depth: u32) -> bool {
        if depth > 8 { return false; }
        use crate::next_solver::eval_ctxt::fast_path::has_trivial_sizedness;
        let tys = &self.tcx.tys;
        match tys.kind(ty) {
            TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never | TyKind::Param(_)
            | TyKind::Placeholder(_) | TyKind::Bound(..) | TyKind::IntVar(_) | TyKind::FloatVar(_) => true,
            TyKind::Ptr(_, inner) => self.borrowck_trivially_wf(*inner, depth + 1),
            TyKind::Slice(inner) => self.borrowck_trivially_wf(*inner, depth + 1) && has_trivial_sizedness(&self.infcx, self.prog, *inner, false),
            TyKind::Array(inner, len) => matches!(tys.const_kind(*len), crate::consts::ConstKind::Value(v) if v.ty == tys.usize_)
                && self.borrowck_trivially_wf(*inner, depth + 1) && has_trivial_sizedness(&self.infcx, self.prog, *inner, false),
            TyKind::Tuple(ts) => {
                let list = tys.list(*ts);
                list.iter().enumerate().all(|(i, &t)| self.borrowck_trivially_wf(t, depth + 1)
                    && (i + 1 == list.len() || has_trivial_sizedness(&self.infcx, self.prog, t, false)))
            }
            TyKind::FnPtr(ps, ret, ..) => tys.list(*ps).iter().all(|&t| self.borrowck_trivially_wf(t, depth + 1)) && self.borrowck_trivially_wf(*ret, depth + 1),
            TyKind::Adt(def, args, regions) => tys.list(*args).is_empty() && tys.region_args(*regions).is_empty()
                && (def.0 as usize) < self.prog.defs.len() && self.tcx.own_clauses_of(self.prog, *def).is_empty(),
            TyKind::Ref(_, inner, _) => !tys.flags(*inner).intersects(closed_cacheable_forbidden()) && self.borrowck_trivially_wf(*inner, depth + 1),
            _ => false,
        }
    }

    fn commit_structural_wf(&mut self, out: &mut MirTypeckRegionConstraints, buf: &StructuralWfBuf,
        locations: Locations, category: ConstraintCategory) {
        use crate::next_solver::type_op::{QueryRegionConstraint, QueryRegionConstraints, RegionConstraint};
        use crate::tcx::outlives::OutlivesPredicate;
        if buf.is_empty() { return; }
        let mut constraints = Vec::with_capacity(buf.region_outlives.len() + buf.type_outlives.len());
        let mut push = |pred| constraints.push(QueryRegionConstraint {
            constraint: RegionConstraint::Outlives(pred), category: ConstraintCategory::Boring, visible_for_leak_check: false,
        });
        for &(a, b) in &buf.region_outlives {
            if a != b { push(OutlivesPredicate::Region(a, b)); }
        }
        for &(ty, r) in &buf.type_outlives { push(OutlivesPredicate::Type(ty, r)); }
        if !constraints.is_empty() {
            let span = self.locations_span(locations);
            super::type_check::liveness::LivenessOps::push_region_constraints(self, out, locations, span, category,
                &QueryRegionConstraints { constraints });
        }
    }

    fn sized_holds(&self, ty: TyId, meta: bool) -> bool {
        let item = if meta { LangItem::MetaSized } else { LangItem::Sized };
        self.tcx.lang_items.get(item).is_none_or(|d|
            crate::next_solver::eval_ctxt::fast_path::sizedness_holds(&self.infcx, self.prog, self.param_env_id(), d, meta, ty))
    }

    fn try_prove_wf_structural(&self, ty: TyId, depth: u32, buf: &mut StructuralWfBuf) -> bool {
        use crate::consts::ConstKind;
        use crate::tcx::outlives::OutlivesPredicate;
        let tys = &self.tcx.tys;
        buf.try_with(|buf| {
            if depth > 16 { return false; }
            if let TyKind::Closure(_, _, args) = *tys.kind(ty) {
                if self.tcx.is_coroutine(ty) { return false; }
                if let TyKind::FnDef(def, args, regions) = *tys.kind(args.parent_args) {
                    if def.0 as usize >= self.prog.defs.len() { return false; }
                    if !self.clauses_empty(def) {
                        let full = self.tcx.complete_args(self.prog, def, tys.list(args), regions);
                        if !self.try_discharge_def_clauses(def, &full, depth + 1, buf) { return false; }
                    }
                }
                return self.try_prove_wf_structural(args.tupled_upvars_ty, depth + 1, buf);
            }
            if tys.flags(ty).intersects(wf_bail_flags()) { return false; }
            match *tys.kind(ty) {
                TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never
                | TyKind::Param(_) | TyKind::Placeholder(_) => true,
                TyKind::Ptr(_, t) => self.try_prove_wf_structural(t, depth + 1, buf),
                TyKind::Slice(t) => self.sized_holds(t, false) && self.try_prove_wf_structural(t, depth + 1, buf),
                TyKind::Array(t, n) => matches!(tys.const_kind(n), ConstKind::Value(v) if v.ty == tys.usize_)
                    && self.sized_holds(t, false) && self.try_prove_wf_structural(t, depth + 1, buf),
                TyKind::Tuple(ts) => {
                    let ts = tys.list(ts);
                    ts.iter().enumerate().all(|(i, &t)| (i + 1 == ts.len() || self.sized_holds(t, false))
                        && self.try_prove_wf_structural(t, depth + 1, buf))
                }
                TyKind::FnPtr(ps, ret, ..) => tys.list(ps).iter().all(|&t| self.try_prove_wf_structural(t, depth + 1, buf))
                    && self.try_prove_wf_structural(ret, depth + 1, buf),
                TyKind::Ref(_, t, r) => {
                    if !self.try_prove_wf_structural(t, depth + 1, buf) { return false; }
                    buf.push_type_outlives(tys, t, r);
                    true
                }
                TyKind::Adt(def, args, regions) => {
                    if def.0 as usize >= self.prog.defs.len() { return false; }
                    let info = self.tcx.adt_wf_info(self.prog, def);
                    if !info.clauses.is_empty() || !info.inferred_outlives.is_empty() {
                        let full = self.tcx.complete_args(self.prog, def, tys.list(args), regions);
                        for pred in &info.clauses {
                            let pred = self.tcx.instantiate_predicate(self.prog, def, &full, pred);
                            if !self.try_discharge_clause(&pred, depth + 1, buf) { return false; }
                        }
                        for &pred in &info.inferred_outlives {
                            let clause = match pred {
                                OutlivesPredicate::Region(a, b) => ClauseKind::RegionOutlives(a, b),
                                OutlivesPredicate::Type(t, r) => ClauseKind::TypeOutlives(t, r),
                            };
                            let pred = Predicate::dummy(PredicateKind::Clause(clause));
                            let inst = self.tcx.instantiate_predicate(self.prog, def, &full, &pred);
                            if crate::next_solver::wf::predicate_has_escaping_bound_vars(tys, &inst) { continue; }
                            match inst.kind {
                                PredicateKind::Clause(ClauseKind::RegionOutlives(a, b)) => buf.region_outlives.push((a, b)),
                                PredicateKind::Clause(ClauseKind::TypeOutlives(t, r)) => {
                                    if tys.flags(t).intersects(norm_bail_flags()) { return false; }
                                    buf.push_type_outlives(tys, t, r);
                                }
                                _ => unreachable!("instantiating an outlives predicate preserves its kind"),
                            }
                        }
                    }
                    tys.list(args).iter().all(|&arg| match *tys.kind(arg) {
                        TyKind::Const(c) => matches!(tys.const_kind(c), ConstKind::Value(_)),
                        _ => self.try_prove_wf_structural(arg, depth + 1, buf),
                    })
                }
                _ => false,
            }
        })
    }

    fn try_discharge_def_clauses(&self, def: DefId, args: &[GenericArg], depth: u32, buf: &mut StructuralWfBuf) -> bool {
        buf.try_with(|buf| self.tcx.clauses_of(self.prog, def).iter().all(|pred| {
            let inst = self.tcx.instantiate_predicate(self.prog, def, args, pred);
            self.try_discharge_clause(&inst, depth, buf)
        }))
    }

    fn try_discharge_clause(&self, pred: &Predicate, depth: u32, buf: &mut StructuralWfBuf) -> bool {
        use crate::types::TypeFlags as F;
        let tys = &self.tcx.tys;
        buf.try_with(|buf| {
            if depth > 16 || !pred.bound_vars.is_empty() || pred.flags(tys) & (F::HAS_BOUND_VARS | F::HAS_ERROR).bits() != 0
                || predicate_has_aliases_or_non_region_infer(tys, pred) { return false; }
            match &pred.kind {
                PredicateKind::Clause(ClauseKind::Trait(t)) if t.polarity == crate::next_solver::ClausePolarity::Positive => {
                    if let Some(&GenericArg::Type(ty)) = tys.list(t.trait_ref.args).first() {
                        let def = t.trait_ref.def_id;
                        for (item, meta) in [(LangItem::Sized, false), (LangItem::MetaSized, true)] {
                            if self.tcx.lang_items.get(item) == Some(def) && self.sized_holds(ty, meta) { return true; }
                        }
                        if self.tcx.lang_items.get(LangItem::Copy) == Some(def) && (trivially_copy_for_borrowck(tys, ty)
                            || (!tys.flags(ty).intersects(closed_cacheable_forbidden()) && self.group_cache.borrow().copy_cache.contains(&ty))) { return true; }
                    }
                    self.param_env.clauses.contains(pred)
                }
                PredicateKind::Clause(ClauseKind::RegionOutlives(a, b)) => { buf.region_outlives.push((*a, *b)); true }
                PredicateKind::Clause(ClauseKind::TypeOutlives(t, r)) => { buf.push_type_outlives(tys, *t, *r); true }
                PredicateKind::Clause(ClauseKind::WellFormed(Term::Ty(t))) => self.try_prove_wf_structural(*t, depth + 1, buf),
                _ => false,
            }
        })
    }

    /// `tcx.clauses_of(def).is_empty()`, without building the list.
    fn clauses_empty(&self, def: DefId) -> bool {
        use crate::program::DefKind;
        let d = self.prog.def(def);
        self.tcx.own_clauses_of(self.prog, def).is_empty()
            && (!matches!(d.kind, DefKind::AssocFn | DefKind::AssocTy | DefKind::AssocConst) || self.clauses_empty(d.parent))
    }

    /// How deep `ty` nests through tuples, arrays and ADTs without generic arguments before every
    /// leaf drops trivially (`trivial_dropck_outlives`); `None` when a leaf does not, an ADT has a
    /// destructor (or is `Box` / `PhantomData`), or the nesting passes `budget`. The drop data of such
    /// a type is empty and its computation, at most `budget` levels deep, cannot overflow.
    fn trivial_dropck_height(&mut self, ty: TyId, budget: u32) -> Option<u32> {
        if crate::next_solver::dropck_outlives::trivial_dropck_outlives(self.tcx, ty) { return Some(0); }
        if budget == 0 { return None; }
        let tys = &self.tcx.tys;
        let below = match *tys.kind(ty) {
            TyKind::Tuple(ts) => {
                let mut height = 0;
                for &t in tys.list(ts) { height = height.max(self.trivial_dropck_height(t, budget - 1)?); }
                height
            }
            TyKind::Array(elem, _) | TyKind::Slice(elem) => self.trivial_dropck_height(elem, budget - 1)?,
            TyKind::Adt(def, args, regions) if tys.list(args).is_empty() && tys.region_args(regions).is_empty() => {
                let cached = self.group_cache.borrow().trivial_dropck_adts.get(&def).copied();
                if let Some(known) = cached { known? } else {
                    let tcx = self.tcx;
                    let adt = tcx.adts.get(&def)?;
                    if adt.is_phantom_data() || adt.is_box() || tcx.adt_destructor(def).is_some() {
                        self.group_cache.borrow_mut().trivial_dropck_adts.insert(def, None);
                        return None;
                    }
                    // (an ADT met again below itself is not known yet: not trivial)
                    self.group_cache.borrow_mut().trivial_dropck_adts.insert(def, None);
                    let cap = Self::TRIVIAL_DROPCK_DEPTH.min(self.infcx.recursion_limit(self.prog) as u32);
                    let mut height = Some(0u32);
                    'fields: for variant in &adt.variants {
                        for field in &variant.fields {
                            match self.trivial_dropck_height(field.ty, cap.saturating_sub(1)) {
                                Some(h) => height = height.map(|x| x.max(h)),
                                None => { height = None; break 'fields; }
                            }
                        }
                    }
                    self.group_cache.borrow_mut().trivial_dropck_adts.insert(def, height);
                    height?
                }
            }
            _ => return None,
        };
        (below < budget).then_some(below + 1)
    }
    fn pure_dropck(&self, ty: TyId, limit: usize) -> Option<crate::next_solver::dropck_outlives::DropckOutlivesResult> {
        use crate::types::TypeFlags as F;
        let cacheable = !self.tcx.tys.flags(ty).intersects(F::HAS_REGIONS | F::HAS_NON_REGION_INFER | F::HAS_TY_OPAQUE | F::HAS_ALIAS);
        if cacheable {
            if let Some(result) = self.group_cache.borrow().pure_dropck_cache.get(&ty) { return Some(result.clone()); }
        }
        let (result, saw_coroutine) = crate::next_solver::dropck_outlives::try_dropck_outlives_pure(self.tcx, self.prog, ty, limit)?;
        if cacheable && !saw_coroutine {
            self.group_cache.borrow_mut().pure_dropck_cache.insert(ty, result.clone());
        }
        Some(result)
    }
    /// The nesting `trivial_dropck_height` follows: deeper types take the `DropckOutlives` type op.
    const TRIVIAL_DROPCK_DEPTH: u32 = 4;

    fn clause_owner(&self, owner: ClauseOwner) -> DefId {
        match owner {
            ClauseOwner::Def(def) => def,
            ClauseOwner::Closure(id) | ClauseOwner::Coroutine(id) => {
                use relax_front::def_collector::NodeId;
                if id.expr & crate::tcx::ASYNC_FN_BODY == 0 {
                    return self.prog.node_def_in_owner(Some(self.root_def_id), id.file, NodeId::Closure(crate::ast::ExprId(id.expr))).expect("closure definition");
                }
                let key = (id.file, id.expr);
                if let Some(def) = self.tcx.async_body_defs.get(&key) { return def; }
                let root = self.prog.def(self.root_def_id);
                let def = (root.file == id.file)
                    .then(|| self.prog.node_def_in_owner(Some(self.root_def_id), root.file, NodeId::AsyncBody(root.item)))
                    .flatten()
                    .or_else(|| self.prog.async_body_def_by_block(id.file, id.expr & !crate::tcx::ASYNC_FN_BODY))
                    .expect("async body definition");
                self.tcx.async_body_defs.insert(key, def);
                def
            },
        }
    }

    fn nominal_ty(&self, def: DefId, args: &[GenericArg]) -> TyId {
        let mut compact = Vec::new(); let mut regions = Vec::new();
        for arg in args { match *arg {
            GenericArg::Type(ty) => compact.push(ty), GenericArg::Const(c) => compact.push(self.tcx.tys.intern(TyKind::Const(c))), GenericArg::Lifetime(r) => regions.push(r),
        } }
        self.tcx.tys.intern(TyKind::Adt(def, self.tcx.tys.mk_list(&compact), self.tcx.tys.intern_region_args(&regions)))
    }

    /// ty_kind/closure.rs: ClosureArgs consists of its parent's args and the
    /// synthetic kind, signature and tupled-upvars types, in that order.
    fn closure_ty(&self, id: mir::ClosureId, args: &[GenericArg]) -> TyId {
        let n = args.len().checked_sub(3).expect("closure synthetic arguments");
        let type_arg = |i| match args[i] { GenericArg::Type(t) => t, _ => panic!("closure synthetic argument is not a type") };
        let mut parent = Vec::new(); let mut regions = Vec::new();
        for arg in &args[..n] { match *arg { GenericArg::Type(t) => parent.push(t), GenericArg::Const(c) => parent.push(self.tcx.tys.intern(TyKind::Const(c))), GenericArg::Lifetime(r) => regions.push(r) } }
        let mut root = self.clause_owner(ClauseOwner::Closure(id));
        while matches!(self.prog.def(root).kind, crate::program::DefKind::Closure | crate::program::DefKind::OpaqueTy) || BorrowckTypeOps::is_inline_const(self, root) { root = self.prog.def(root).parent; }
        let owner = self.tcx.tys.intern(TyKind::FnDef(root, self.tcx.tys.mk_list(&parent), self.tcx.tys.intern_region_args(&regions)));
        let closure_args = crate::types::ClosureArgs { parent_args: owner, closure_kind_ty: type_arg(n), closure_sig_as_fn_ptr_ty: type_arg(n + 1), tupled_upvars_ty: type_arg(n + 2) };
        self.tcx.tys.intern(TyKind::Closure(id.file, id.expr, closure_args))
    }

    pub(crate) fn operand_ty(&self, body: &Body, operand: &mir::Operand) -> TyId {
        match operand {
            mir::Operand::Copy(p) | mir::Operand::Move(p) => p.ty(body, self.tcx).expect("typed MIR place").ty,
            mir::Operand::Constant(c) => match &body.arena[*c].const_ {
                mir::Const::Val(_, ty) | mir::Const::Ty(ty, _) | mir::Const::Unevaluated { ty, .. } => *ty,
            },
            mir::Operand::RuntimeChecks(_) => self.tcx.tys.bool_,
        }
    }
}

impl BorrowckTypeOps for BorrowckInferCtxt<'_> {
    fn region_rollback_token(&self) -> Option<super::type_check::RegionRollbackToken> {
        let mut inner = self.infcx.inner.borrow_mut();
        Some(super::type_check::RegionRollbackToken {
            opaques: inner.opaque_types().num_entries(),
            ty_var_mutations: inner.type_variables().mutations(),
            const_var_mutations: inner.const_unification_table().mutations(),
        })
    }
    fn can_rollback_region_vars(&self, token: super::type_check::RegionRollbackToken) -> bool {
        let mut inner = self.infcx.inner.borrow_mut();
        inner.region_obligations().is_empty()
            && inner.opaque_types().num_entries() == token.opaques
            && inner.type_variables().mutations() == token.ty_var_mutations
            && inner.const_unification_table().mutations() == token.const_var_mutations
            && inner.unwrap_region_constraints().is_clean_for_rollback()
    }
    fn truncate_region_vars(&mut self, prev_len: usize) {
        let mut inner = self.infcx.inner.borrow_mut();
        assert!(inner.region_obligations().is_empty());
        let mut regions = inner.unwrap_region_constraints();
        let old_len = regions.num_region_vars();
        regions.truncate_vars(prev_len);
        if cfg!(debug_assertions) {
            let mut origins = self.reg_var_to_origin.borrow_mut();
            for vid in prev_len as RegionVid..old_len as RegionVid { origins.remove(&vid); }
        }
    }
    fn universe(&self) -> UniverseIndex { self.infcx.universe() }
    fn num_region_vars(&self) -> usize { self.infcx.num_region_vars() }
    fn create_next_universe(&mut self) -> UniverseIndex { self.infcx.create_next_universe() }
    fn next_nll_region_var(&mut self, origin: NllRegionVariableOrigin, universe: UniverseIndex) -> RegionId { self.infcx.next_nll_region_var_in_universe(origin, universe) }
    fn to_region_vid(&self, r: RegionId) -> RegionVid {
        if let RegionKind::ReVar(v) = self.tcx.tys.region_kind(r) { return v as RegionVid; }
        if self.tcx.tys.region_kind(r) == RegionKind::ReError { self.encountered_re_error.set(true); }
        self.universal_regions.as_ref().expect("MIR universal regions").to_region_vid(&self.tcx.tys, r)
    }
    fn encountered_re_error(&self) -> bool { self.encountered_re_error.get() }
    fn type_op_failed(&self) -> bool { self.type_op_failed.get() }
    fn shallow_resolve(&mut self, ty: TyId) -> TyId { self.infcx.shallow_resolve(ty) }
    fn shallow_resolve_const(&mut self, ct: crate::consts::Const) -> crate::consts::Const { self.infcx.shallow_resolve_const(ct) }
    fn next_ty_var(&mut self, _: Span) -> TyId { self.infcx.next_ty_var() }
    fn generalize_ty_var(&mut self, vid: u32, variance: V, source: TyId, _: Span) -> Result<TyId, NoSolution> {
        self.infcx.generalize_ty_var(self.prog, vid, variance, source).map_err(|_| NoSolution)
    }
    fn relate_opaque(&mut self, out: &mut MirTypeckRegionConstraints, a: TyId, variance: V, b: TyId, locations: Locations, category: ConstraintCategory) -> Result<(), NoSolution> {
        let env = self.param_env_id();
        // rustc_borrowck/src/type_check/relate_tys.rs `register_goals` proves the goals at the relation's
        // locations with its category. A call whose result is returned uses `Return`.
        // At the definition site, `equate_hidden_types` adds `OpaqueType` constraints at every location.
        self.fully_perform_op(out, locations, category, CustomTypeOp::new(|ocx: &mut crate::next_solver::fulfill::ObligationCtxt<'_, '_>| {
            let goals = ocx.infcx.at(ocx.prog, env).relate(a, variance, b).map_err(|_| NoSolution)?;
            ocx.register_obligations(goals); Ok(())
        }))
    }
    fn prove_trait_ref(&mut self, out: &mut MirTypeckRegionConstraints, trait_: LangItem, args: &[GenericArg], locations: Locations, category: ConstraintCategory) {
        // A program without core has no `Sized` or `Copy` lang item and nothing of them to prove: sizedness is the
        // solver's (trait_goals.rs), and building chose each copy without the trait.
        let Some(def) = self.tcx.lang_items.get(trait_) else { return };
        // `try_fast_path`'s sizedness rule (prove_predicate.rs:13), asked before the predicate is built
        if let (LangItem::Sized | LangItem::MetaSized, Some(&GenericArg::Type(ty))) = (trait_, args.first()) {
            if crate::next_solver::eval_ctxt::fast_path::sizedness_holds(&self.infcx, self.prog, self.param_env_id(), def, trait_ == LangItem::MetaSized, ty) { return; }
        }
        if let (LangItem::Copy, Some(&GenericArg::Type(ty))) = (trait_, args.first()) {
            // built-in, unconditional `Copy`: nothing to prove and no region to constrain
            if trivially_copy_for_borrowck(&self.tcx.tys, ty) { return; }
            return self.prove_once(out, ty, true, crate::next_solver::collect::trait_predicate(&self.tcx.tys, def, &args), locations, category);
        }
        let predicate = crate::next_solver::collect::trait_predicate(&self.tcx.tys, def, &args);
        let _ = self.fully_perform_op(out, locations, category, ParamEnvAnd { param_env: self.param_env_id(), value: ProvePredicate { predicate } });
    }
    fn type_must_outlive(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, region: RegionId, locations: Locations, span: Span,
        outer: ConstraintCategory, category: ConstraintCategory) {
        let universals = self.universal_regions.as_ref().expect("MIR type ops require universal regions");
        super::type_check::constraint_conversion::ConstraintConversion::new(self, universals, &self.region_bound_pairs, &self.param_env.clauses,
            locations, span, outer, out).convert_type_outlives(ty, region, category);
    }
    fn prove_wf(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, locations: Locations, category: ConstraintCategory) {
        if self.borrowck_trivially_wf(ty, 0) { return; }
        let cacheable = !self.tcx.tys.flags(ty).intersects(closed_cacheable_forbidden());
        if cacheable && self.group_cache.borrow().wf_cache.contains(&ty) {
            #[cfg(test)] { let (c, w, d) = self.fast_hits.get(); self.fast_hits.set((c, w + 1, d)); }
            return;
        }
        let mut buf = StructuralWfBuf::default();
        if self.try_prove_wf_structural(ty, 0, &mut buf) {
            if cacheable && buf.is_empty() { self.group_cache.borrow_mut().wf_cache.insert(ty); }
            self.commit_structural_wf(out, &buf, locations, category);
            #[cfg(test)] { let (w, c, d) = self.structural_hits.get(); self.structural_hits.set((w + 1, c, d)); }
            return;
        }
        let predicate = Predicate::dummy(PredicateKind::Clause(ClauseKind::WellFormed(Term::Ty(ty))));
        self.prove_once(out, ty, false, predicate, locations, category);
    }
    fn has_no_clauses(&self, owner: ClauseOwner) -> bool {
        matches!(owner, ClauseOwner::Def(def) if self.clauses_empty(def))
    }
    fn normalize_and_prove_instantiated_clauses(&mut self, out: &mut MirTypeckRegionConstraints, owner: ClauseOwner, args: &[GenericArg], locations: Locations) {
        // canonical.rs:143: each clause is normalized, which defines no opaque type (`NormalizeClauses`), then
        // proved; proving one relates the body's opaque types like any other relation of the body, so a callee's
        // `impl Trait` output met by the hidden type typeck gave the call is a use of it, not a failure.
        let def = self.clause_owner(owner);
        // no clause: nothing is normalized, nothing is registered, no region is constrained
        if self.clauses_empty(def) { return; }
        let env = self.param_env_id();
        let category = ConstraintCategory::Predicate(self.locations_span(locations), def);
        let clauses: Vec<_> = self.tcx.clauses_of(self.prog, def).iter().map(|p| self.tcx.instantiate_predicate(self.prog, def, args, p)).collect();
        let clauses = if clauses.iter().any(|p| predicate_has_aliases_or_non_region_infer(&self.tcx.tys, p)) {
            let Ok(normalized) = self.fully_perform_op(out, locations, category, ParamEnvAnd { param_env: env, value: NormalizeClauses { clauses } }) else { return };
            normalized
        } else { clauses };
        let mut buf = StructuralWfBuf::default();
        let remaining: Vec<_> = clauses.into_iter().filter(|p| !self.try_discharge_clause(p, 0, &mut buf)).collect();
        self.commit_structural_wf(out, &buf, locations, category);
        if remaining.is_empty() {
            #[cfg(test)] { let (w, c, d) = self.structural_hits.get(); self.structural_hits.set((w, c + 1, d)); }
            return;
        }
        let _ = self.fully_perform_op(out, locations, category, CustomTypeOp::new(|ocx: &mut crate::next_solver::fulfill::ObligationCtxt<'_, '_>| {
            for predicate in remaining { ocx.register_obligation(Goal { param_env: env.clone(), predicate }); }
            Ok(())
        }));
    }
    fn normalize(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, locations: Locations) -> TyId {
        self.fully_perform_op(out, locations, ConstraintCategory::Boring, ParamEnvAnd { param_env: self.param_env_id(), value: Normalize { value: ty } }).unwrap_or(ty)
    }
    fn deeply_normalize_sig(&mut self, out: &mut MirTypeckRegionConstraints, sig: &FnSig, at: Location) -> Result<FnSig, ()> {
        // normalize.rs:15 try_fast_path: a signature without aliases is its own normalization, and no
        // fn pointer type is made for it (normalize_type_op's own fast path, taken before interning).
        let tys = &self.tcx.tys;
        if sig.inputs.iter().chain([&sig.output]).all(|&t| !tys.may_project(t) && !tys.has_opaque(t)) { return Ok(sig.clone()); }
        let value = self.tcx.tys.intern(TyKind::FnPtr(self.tcx.tys.mk_list(&sig.inputs), sig.output, sig.header, 0));
        let ty = self.fully_perform_op(out, Locations::Single(at), ConstraintCategory::Boring, ParamEnvAnd { param_env: self.param_env_id(), value: Normalize { value } }).map_err(|_| ())?;
        let TyKind::FnPtr(inputs, output, header, _) = self.tcx.tys.kind(ty) else { unreachable!() };
        Ok(FnSig { inputs: self.tcx.tys.list(*inputs).to_vec(), output: *output, header: *header })
    }
    /// rustc_middle/src/ty/util.rs:256-311 struct_tail_raw (pattern types are feature-gated):
    /// the crate's recursion limit, and its error when reached.
    fn struct_tail(&mut self, out: &mut MirTypeckRegionConstraints, mut ty: TyId, at: Location) -> TyId {
        let limit = self.recursion_limit(self.prog);
        // Limit::value_within_limit: iterations 0..=limit
        for _ in 0..=limit {
            match self.tcx.tys.kind(ty) {
                TyKind::Adt(def, args, rs) if self.prog.def(*def).kind == crate::program::DefKind::Struct => {
                    let Some(field) = self.tcx.adts[def].variants[0].fields.last() else { return ty; };
                    let args = self.tcx.complete_args(self.prog, *def, self.tcx.tys.list(*args), *rs);
                    let tail = self.tcx.instantiate_ty(self.prog, *def, &args, field.ty);
                    ty = BorrowckTypeOps::normalize(self, out, tail, Locations::Single(at));
                }
                TyKind::Tuple(ts) if !ts.is_empty() => ty = *self.tcx.tys.list(*ts).last().unwrap(),
                _ => return ty,
            }
        }
        let suggested = if limit == 0 { 2 } else { limit * 2 };
        self.errors.report(self.cause, format!("reached the recursion limit finding the struct tail for `{}` (consider increasing the recursion limit by adding a `#![recursion_limit = \"{}\"]`)",
            crate::typeck::ty_to_string(false, self.prog, self.tcx, ty), suggested));
        self.tainted_by_errors.set(true); self.tcx.tys.error
    }
    /// type_check/mod.rs check_user_type_annotations: `instantiate_canonical` -- every canonical
    /// variable becomes a fresh inference variable (regions are `Misc` variables, which
    /// the region driver reads as existential).
    fn instantiate_canonical_user_type(&mut self, _: Span, user: &crate::types::user_type::CanonicalUserType) -> UserType {
        crate::next_solver::canonical::user_type::instantiate_user_type(&self.infcx, user)
    }
    /// type_check/mod.rs ascribe_user_type: the `AscribeUserType` type op at `Locations::All(span)`.
    fn ascribe_user_type(&mut self, out: &mut MirTypeckRegionConstraints, inferred: TyId, user: UserType, span: Span) {
        let op = ParamEnvAnd { param_env: self.param_env_id(), value: AscribeUserType { mir_ty: inferred, user_ty: user } };
        let _ = self.fully_perform_op(out, Locations::All(span), ConstraintCategory::Boring, op);
    }
    fn ascribe_user_type_skip_wf(&mut self, out: &mut MirTypeckRegionConstraints, inferred: TyId, user: TyId, span: Span) {
        let env = self.param_env_id();
        let _ = self.fully_perform_op(out, Locations::All(span), ConstraintCategory::Boring, CustomTypeOp::new(|ocx: &mut crate::next_solver::fulfill::ObligationCtxt<'_, '_>| {
            let user = ocx.normalize_ty(&env, user); ocx.eq(&env, user, inferred)
        }));
    }
    /// input_output.rs:42-56: the closure's written signature, canonical variables and the
    /// `FnPtr` binder instantiated with fresh variables.
    fn closure_user_provided_sig(&mut self, body: &Body) -> Option<FnSig> {
        let mir::BodyKind::Closure(expr) = body.source.kind else { return None };
        let typeck = self.root_typeck.expect("a closure body is borrow-checked with its typeck root's body (driver.rs check_group)");
        let canonical = typeck.user_provided_sigs.get(&expr)?.clone();
        let sig = crate::next_solver::canonical::user_type::instantiate_user_signature(&self.infcx, &canonical);
        let TyKind::FnPtr(inputs, output, header, bound) = *self.tcx.tys.kind(sig) else { unreachable!("closure signature is a FnPtr") };
        let regions: Vec<_> = (0..bound).map(|_| self.infcx.next_region_var()).collect();
        let replace = |r: RegionId, depth| match self.tcx.tys.region_kind(r) {
            RegionKind::ReBound(d, var) if d == depth => regions[var.0 as usize],
            RegionKind::ReBound(d, var) if d > depth => self.tcx.tys.intern_region(RegionKind::ReBound(d - 1, var)),
            _ => r,
        };
        let inputs = self.tcx.tys.list(inputs).iter().map(|&t| self.tcx.tys.map_regions(t, &replace, 0)).collect();
        Some(FnSig { inputs, output: self.tcx.tys.map_regions(output, &replace, 0), header })
    }
    fn fn_def_sig(&self, def: DefId, args: &[TyId], regions: crate::types::RegionArgsId) -> PolyFnSig {
        let args = self.tcx.complete_args(self.prog, def, args, regions);
        let sig = self.tcx.fn_item_sig(self.prog, def).expect("FnDef signature");
        let (inputs, output) = self.tcx.instantiate_sig_tys(self.prog, def, &args, sig.params(&self.tcx.tys), sig.ret);
        PolyFnSig { sig: FnSig { inputs, output, header: sig.header }, bound_regions: sig.bound_regions }
    }
    fn field_ty(&self, base: PlaceTy, field: FieldIdx) -> Option<TyId> {
        match self.tcx.tys.kind(base.ty) {
            TyKind::Adt(def, args, rs) => {
                let adt = self.tcx.adts.get(def)?;
                let v = if adt.is_enum() { base.variant_index?.0 as usize } else { 0 };
                let field = adt.variants.get(v)?.fields.get(field.0 as usize)?;
                Some(self.tcx.instantiate_ty(self.prog, *def, &self.tcx.complete_args(self.prog, *def, self.tcx.tys.list(*args), *rs), field.ty))
            }
            TyKind::Tuple(ts) => self.tcx.tys.list(*ts).get(field.0 as usize).copied(),
            TyKind::Closure(_, _, args) => match self.tcx.tys.kind(args.tupled_upvars_ty) { TyKind::Tuple(ts) => self.tcx.tys.list(*ts).get(field.0 as usize).copied(), _ => None },
            _ => None,
        }
    }
    fn aggregate_field_ty(&mut self, out: &mut MirTypeckRegionConstraints, kind: &AggregateKind, field: FieldIdx, at: Location) -> Result<TyId, usize> {
        match kind {
            AggregateKind::Adt(def, variant, args, _, active) => {
                let fields = &self.tcx.adts[def].variants[variant.0 as usize].fields;
                let field = fields.get(active.unwrap_or(field).0 as usize).ok_or(fields.len())?;
                let ty = self.tcx.instantiate_ty(self.prog, *def, self.tcx.tys.list(*args), field.ty);
                Ok(BorrowckTypeOps::normalize(self, out, ty, Locations::Single(at)))
            }
            AggregateKind::Closure(id, args) | AggregateKind::Coroutine(id, args) | AggregateKind::CoroutineClosure(id, args) => {
                let ty = self.closure_ty(*id, self.tcx.tys.list(*args));
                let TyKind::Closure(_, _, args) = self.tcx.tys.kind(ty) else { unreachable!() };
                let TyKind::Tuple(ts) = self.tcx.tys.kind(args.tupled_upvars_ty) else { panic!("resolved upvars") };
                self.tcx.tys.list(*ts).get(field.0 as usize).copied().ok_or(self.tcx.tys.list(*ts).len())
            }
            AggregateKind::Array(ty) => Ok(*ty),
            AggregateKind::Tuple | AggregateKind::RawPtr(..) => unreachable!("checked without an aggregate-field query"),
        }
    }
    fn aggregate_query_ty(&self, kind: &AggregateKind) -> TyId {
        match kind {
            AggregateKind::Adt(def, _, args, ..) => self.nominal_ty(*def, self.tcx.tys.list(*args)),
            AggregateKind::Closure(id, args) | AggregateKind::Coroutine(id, args) | AggregateKind::CoroutineClosure(id, args) => self.closure_ty(*id, self.tcx.tys.list(*args)),
            _ => unreachable!("structural aggregate does not require a query"),
        }
    }
    // rustc_middle/src/mir/statement.rs:821-877, ty/sty.rs:1710-1862.
    fn rvalue_query_ty(&self, body: &Body, rvalue: &Rvalue) -> TyId {
        let tys = &self.tcx.tys;
        match rvalue {
            Rvalue::ThreadLocalRef(def) => {
                let d = self.prog.def(*def);
                let crate::ast::ItemKind::Static(mutable, _, _) = self.prog.files[d.file as usize].ast.item(d.item).kind else { unreachable!("static declaration") };
                let ty = self.tcx.const_ty(self.prog, *def).expect("static type");
                if mutable { tys.intern(TyKind::Ptr(true, ty)) }
                else if d.kind == crate::program::DefKind::ForeignStatic { tys.intern(TyKind::Ptr(false, ty)) }
                else { tys.intern(TyKind::Ref(false, ty, tys.intern_region(RegionKind::ReStatic))) }
            },
            Rvalue::Aggregate(kind, _) => self.aggregate_query_ty(&body.arena[*kind]),
            Rvalue::Discriminant(place) => {
                let ty = place.ty(body, self.tcx).expect("typed discriminant place").ty;
                match tys.kind(ty) {
                    TyKind::Adt(def, ..) if self.tcx.adts[def].is_enum() => tys.intern(TyKind::Int(self.tcx.adts[def].repr_int.unwrap_or(crate::program::Prim::Isize))),
                    TyKind::Closure(..) if self.tcx.is_coroutine(ty) => tys.u32_,
                    TyKind::Param(_) | TyKind::Alias(..) | TyKind::Infer(_) => {
                        let Some(ad) = self.require_lang_item(LangItem::Discriminant) else { return tys.error; };
                        self.tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: ad }, &[GenericArg::Type(ty)])
                    }
                    _ => tys.u8_,
                }
            }
            Rvalue::UnaryOp(mir::UnOp::PtrMetadata, operand) => {
                let pointer = self.operand_ty(body, operand);
                let mut tail = match tys.kind(pointer) { TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) => *t, _ => panic!("metadata of non-pointer") };
                let mut depth = 0;
                loop {
                    // sty.rs:1846-1861 -> util.rs:266-279 struct_tail_raw's limit and error
                    let limit = self.recursion_limit(self.prog);
                    if depth > limit {
                        self.errors.report(self.cause, format!("reached the recursion limit finding the struct tail for `{}` (consider increasing the recursion limit by adding a `#![recursion_limit = \"{}\"]`)",
                            crate::typeck::ty_to_string(false, self.prog, self.tcx, tail), if limit == 0 { 2 } else { limit * 2 }));
                        return tys.error;
                    }
                    depth += 1;
                    match tys.kind(tail) {
                        TyKind::Adt(def, args, rs) if self.prog.def(*def).kind == crate::program::DefKind::Struct => {
                            let Some(field) = self.tcx.adts[def].variants[0].fields.last() else { break; };
                            tail = self.tcx.instantiate_ty(self.prog, *def, &self.tcx.complete_args(self.prog, *def, tys.list(*args), *rs), field.ty);
                        }
                        TyKind::Tuple(ts) if !ts.is_empty() => tail = *tys.list(*ts).last().unwrap(),
                        _ => break,
                    }
                }
                match tys.kind(tail) {
                    TyKind::Str | TyKind::Slice(_) => tys.usize_,
                    TyKind::Dyn(..) => self.nominal_ty(match self.require_lang_item(LangItem::DynMetadata) { Some(def) => def, None => return tys.error }, &[GenericArg::Type(tail)]),
                    TyKind::Param(_) | TyKind::Alias(..) => self.tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: match self.require_lang_item(LangItem::Metadata) { Some(def) => def, None => return tys.error } }, &[GenericArg::Type(tail)]),
                    _ => tys.unit,
                }
            }
            Rvalue::BinaryOp(mir::BinOp::Cmp, _) => self.nominal_ty(match self.require_lang_item(LangItem::OrderingEnum) { Some(def) => def, None => return tys.error }, &[]),
            Rvalue::Repeat(op, count) => {
                let ct = match &body.arena[*count] {
                    mir::Const::Ty(_, ct) => *ct,
                    mir::Const::Val(mir::ConstValue::Scalar(mir::Scalar::Int(int)), _) => tys.const_usize(u64::try_from(int.bits()).expect("usize length")),
                    mir::Const::Unevaluated { def, args, promoted, .. } => {
                        assert!(promoted.is_none(), "array length cannot be a promoted reference");
                        use crate::consts::{ConstKind, AliasConst, AliasConstKind, IsRigid};
                        let kind = match self.prog.def(*def).kind {
                            crate::program::DefKind::AnonConst => AliasConstKind::Anon { def_id: *def },
                            crate::program::DefKind::AssocConst if self.prog.def(self.prog.def(*def).parent).kind == crate::program::DefKind::Trait => AliasConstKind::Projection { def_id: *def },
                            crate::program::DefKind::AssocConst => AliasConstKind::InherentImpl { def_id: *def },
                            crate::program::DefKind::Const => AliasConstKind::Free { def_id: *def },
                            _ => panic!("array length constant definition"),
                        };
                        tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst { kind, args: *args }))
                    },
                    _ => panic!("array length is not a scalar"),
                };
                tys.mk_array(self.operand_ty(body, op), ct)
            }
            _ => unreachable!("rvalue has a structural type"),
        }
    }
    fn is_privately_uninhabited(&mut self, ty: TyId) -> bool {
        !super::type_check::inhabitedness::inhabited_ignore_module(self, ty)
    }
    fn unevaluated_const_ty(&self, def: DefId, args: &[GenericArg]) -> TyId {
        let ty = self.tcx.type_of(self.prog, def).expect("constant declaration type");
        self.tcx.instantiate_ty(self.prog, def, args, ty)
    }
    /// `ConstOperand::check_static_ptr` over the body's allocation table.
    fn static_ptr(&self, constant: &ConstOperand) -> Option<DefId> {
        constant.const_.check_static_ptr(&self.view().allocs)
    }
    fn static_ty(&mut self, out: &mut MirTypeckRegionConstraints, def: DefId, locations: Locations) -> TyId {
        let ty = self.tcx.const_ty(self.prog, def).expect("static declaration type");
        BorrowckTypeOps::normalize(self, out, ty, locations)
    }
    fn type_is_sized_modulo_regions(&mut self, ty: TyId) -> bool {
        let Some(def) = self.tcx.lang_items.get(LangItem::Sized) else { return true };
        if let Some(&sized) = self.group_cache.borrow().sized_cache.get(&ty) { return sized; }
        // `try_fast_path`'s sizedness rule first: it holds without a goal
        let sized = crate::next_solver::eval_ctxt::fast_path::sizedness_holds(&self.infcx, self.prog, self.param_env_id(), def, false, ty)
            || self.infcx.evaluate_obligation(self.prog, Goal { param_env: self.param_env_id(), predicate: crate::next_solver::collect::trait_predicate(&self.tcx.tys, def, &[GenericArg::Type(ty)]) }).must_apply_modulo_regions();
        // (the answer for a type with an opaque type or an inference variable can change as the body is checked)
        if !self.tcx.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_TY_OPAQUE | crate::types::TypeFlags::HAS_NON_REGION_INFER) { self.group_cache.borrow_mut().sized_cache.insert(ty, sized); }
        sized
    }
    fn simd_const_arg(&self, def: DefId) -> Option<(usize, &'static str)> {
        if !self.tcx.fn_item_sig(self.prog, def).is_some_and(|s| s.header.abi == crate::types::Abi::RelaxIntrinsic) { return None; }
        match self.prog.name(def) { "simd_shuffle" => Some((2, "simd_shuffle")), "simd_insert" => Some((1, "simd_insert")), "simd_extract" => Some((1, "simd_extract")), _ => None }
    }
    fn closure_parent_args(&self, def: ClauseOwner, args: &[GenericArg]) -> (Vec<GenericArg>, Vec<GenericArg>) {
        let closure = self.clause_owner(def);
        let mut root = closure;
        while matches!(self.prog.def(root).kind, crate::program::DefKind::Closure | crate::program::DefKind::OpaqueTy) || BorrowckTypeOps::is_inline_const(self, root) { root = self.prog.def(root).parent; }
        let identity = self.tcx.generic_indices_of(self.prog, root).identity_args(&self.tcx.tys);
        let parent = args[..identity.len()].to_vec(); (identity, parent)
    }
    fn unsized_fn_params(&self) -> bool { false } // DEBLOAT: unstable unsized_fn_params.
    fn enter_body(&mut self, body: &Body) {
        let outer = self.mir_view.take();
        self.mir_views_outer.push(outer);
        self.observe_body(body);
    }
    fn leave_body(&mut self) { self.mir_view = self.mir_views_outer.pop().expect("leave_body matches enter_body"); }
    fn is_inline_const(&self, def: DefId) -> bool { matches!(self.prog.def_node(def), Some((_, relax_front::def_collector::NodeId::InlineConst(_)))) }
}

#[cfg(test)]
mod round33_tests {
    use super::*;
    use crate::borrowck::type_check::{BorrowckTypeOps, MirTypeckRegionConstraints};

    /// front-bck audit 1.12 / N:rustc_middle/src/ty/util.rs:256-311: the struct tail walk takes
    /// the crate's `#![recursion_limit]` (iterations 0..=limit) and reports reaching it.
    #[test]
    fn round33_struct_tail_recursion_limit() {
        let source = br#"
            #![no_std]
            #![recursion_limit = "4"]
            fn f() {}
        "#;
        let dir = std::env::temp_dir().join(format!("relax-r33-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(&file, source).unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        prog.load_crate("r33tail", file.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), Vec::new()).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        std::fs::remove_dir_all(&dir).unwrap();
        let def = |n| (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == n).unwrap();
        let f = def("f");
        let slice = tcx.tys.intern(TyKind::Slice(tcx.tys.u8_));
        // tuple layers: the walk is the same, without the (MIR-located) field normalization
        let nest = |n: usize| (0..n).fold(slice, |t, _| tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[tcx.tys.u8_, t]))));
        let at = crate::mir::Location { block: crate::mir::BasicBlock(0), statement_index: 0 };
        let mut infcx = BorrowckInferCtxt::new(&tcx, &prog, f, f, &[]);
        let mut out = MirTypeckRegionConstraints::new(0);
        // four layers: iterations 0..=3 walk them, iteration 4 sees the tail
        assert_eq!(BorrowckTypeOps::struct_tail(&mut infcx, &mut out, nest(4), at), slice);
        assert!(!infcx.tainted_by_errors.get());
        let mut infcx = BorrowckInferCtxt::new(&tcx, &prog, f, f, &[]);
        // five: iteration 5 is past the limit before it sees the tail (Limit::value_within_limit)
        assert_eq!(BorrowckTypeOps::struct_tail(&mut infcx, &mut out, nest(5), at), tcx.tys.error);
        assert!(infcx.tainted_by_errors.get(), "reaching the limit is a reported error");
    }
}

#[cfg(test)]
mod chk1_tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::{def, load, run};
    use crate::borrowck::type_check::liveness::LivenessOps;
    use crate::borrowck::universal_regions::{RegionClassification as Class, UniversalRegions};

    /// The context of `f`'s body with `regions` region variables, the first of them `'static`.
    fn infcx_of<'t>(tcx: &'t Tcx, prog: &'t Program, f: DefId, regions: u32) -> BorrowckInferCtxt<'t> {
        let mut infcx = BorrowckInferCtxt::new(tcx, prog, f, f, &[]);
        for r in 0..regions {
            infcx.infcx.next_nll_region_var(if r == 0 { NllRegionVariableOrigin::FreeRegion } else { NllRegionVariableOrigin::Existential });
        }
        infcx.universal_regions = Some(UniversalRegions::new(0, None, vec![(0, Class::Global)]));
        infcx
    }
    fn adt(tcx: &Tcx, prog: &Program, name: &str, args: &[TyId]) -> TyId {
        tcx.tys.intern(TyKind::Adt(def(prog, name), tcx.tys.mk_list(args), tcx.tys.intern_region_args(&[])))
    }
    fn reference(tcx: &Tcx, mutable: bool, ty: TyId, var: u32) -> TyId {
        tcx.tys.intern(TyKind::Ref(mutable, ty, tcx.tys.intern_region(RegionKind::ReVar(var))))
    }
    fn everywhere() -> Locations { Locations::All(Span::default()) }
    fn prove_copy(infcx: &mut BorrowckInferCtxt<'_>, out: &mut MirTypeckRegionConstraints, ty: TyId) {
        BorrowckTypeOps::prove_trait_ref(infcx, out, LangItem::Copy, &[GenericArg::Type(ty)], everywhere(), ConstraintCategory::CopyBound);
    }

    /// The built-in `Copy` types are answered without a proof; `&mut T` and a struct without the impl are
    /// still proven, and rejected.
    #[test]
    fn chk1_copy_fast_path_rejects_mut_ref_and_non_copy_adt() {
        let (prog, tcx, user) = load(r#"
            pub struct NotCopy;
            pub fn mut_twice(r: &mut i32) { let a = r; let b = r; *a = 1; *b = 2; }
            pub fn adt_twice(n: NotCopy) -> (NotCopy, NotCopy) { let a = n; let b = n; (a, b) }
            pub fn shared_twice(r: &NotCopy) -> (&NotCopy, &NotCopy) { let a = r; let b = r; (a, b) }
            pub fn array_twice(v: [f64; 4]) -> ([f64; 4], [f64; 4]) { let a = v; let b = v; (a, b) }
        "#, None);
        let checked = run(&prog, &tcx, user, false);
        assert_eq!(checked.codes("mut_twice"), ["E0382"], "`&mut i32` is moved, not copied");
        assert_eq!(checked.codes("adt_twice"), ["E0382"]);
        assert!(checked.codes("shared_twice").is_empty() && checked.codes("array_twice").is_empty(), "{:?}", checked.errors);

        let tys = &tcx.tys;
        let not_copy = adt(&tcx, &prog, "NotCopy", &[]);
        let (shared, array) = (reference(&tcx, false, not_copy, 1), tys.mk_array(tys.f64_, tys.const_usize(4)));
        let unique = reference(&tcx, true, tys.i32_, 1);
        assert!(trivially_copy_for_borrowck(tys, shared), "`&'r T` is `Copy` whatever `T` is");
        assert!(trivially_copy_for_borrowck(tys, array) && trivially_copy_for_borrowck(tys, tys.intern(TyKind::Tuple(tys.mk_list(&[shared, tys.f64_])))));
        assert!(!trivially_copy_for_borrowck(tys, unique) && !trivially_copy_for_borrowck(tys, not_copy));
        assert!(!trivially_copy_for_borrowck(tys, tys.intern(TyKind::Tuple(tys.mk_list(&[tys.f64_, unique])))), "a tuple is `Copy` only if every field is");

        // the fast path proves nothing: no op runs, nothing is cached, nothing is left behind
        let mut infcx = infcx_of(&tcx, &prog, def(&prog, "shared_twice"), 2);
        let mut out = MirTypeckRegionConstraints::new(0);
        let before = infcx.type_op_effects(&out);
        prove_copy(&mut infcx, &mut out, shared);
        prove_copy(&mut infcx, &mut out, array);
        assert!(infcx.type_op_effects(&out) == before && infcx.group_cache.borrow().copy_cache.is_empty() && infcx.fast_hits.get() == (0, 0, 0));
        // the others are proven by the solver each time, fail each time, and are never cached
        for ty in [unique, not_copy] {
            for _ in 0..2 {
                infcx.type_op_failed.set(false);
                prove_copy(&mut infcx, &mut out, ty);
                assert!(infcx.type_op_failed.get(), "`{}` is not `Copy`", crate::typeck::ty_to_string(false, &prog, &tcx, ty));
            }
        }
        assert!(infcx.group_cache.borrow().copy_cache.is_empty() && infcx.fast_hits.get() == (0, 0, 0));
    }

    /// A proof is remembered only for a closed type and only when it left nothing behind: a `Copy` impl with
    /// a region bound constrains the regions of every copy.
    #[test]
    fn multifn_group_cache_reuse() {
        let closure = "let _f = |v: Wrap<i32>, t: T| (v, v, t);";
        let source = format!(r#"
            pub struct Wrap<T>(pub T);
            impl<T: Copy> Copy for Wrap<T> {{}}
            impl<T: Copy> Clone for Wrap<T> {{ fn clone(&self) -> Self {{ *self }} }}
            pub fn root<T>(_: T) {{ {} }}
        "#, closure.repeat(8));
        let (prog, tcx, user) = load(&source, None);
        let shared = run(&prog, &tcx, user, false);
        let isolated = run(&prog, &tcx, user, true);
        assert!(shared.errors.is_empty(), "{:?}", shared.errors);
        assert_eq!(shared.errors, isolated.errors);
        assert_eq!(shared.bodies.iter().filter(|b| b.name == "root").count(), 9);
        assert_eq!(crate::mir::build::driver_borrowck::borrowck_all(&prog, &tcx, false), 0,
            "the whole-program driver must check the same closure group");
        let f = def(&prog, "root");
        let body = tcx.typeck(&prog, f);
        let hits = |run: &crate::borrowck::check::chk1_tests::Run| run.closure_copy_hits.iter()
            .filter_map(|&(owner, hits)| (owner == f).then_some(hits)).collect::<Vec<_>>();
        let (shared_hits, isolated_hits) = (hits(&shared), hits(&isolated));
        assert_eq!(shared_hits.len(), 8);
        assert_eq!(isolated_hits.len(), 8);
        assert_eq!(shared_hits[0], isolated_hits[0]);
        for i in 1..8 {
            assert!(shared_hits[i] > isolated_hits[i], "sibling {i}: shared {shared_hits:?}, isolated {isolated_hits:?}");
        }
        let group = GroupBorrowckEnv::new(&tcx, &prog, f, &body.args);
        let ty = adt(&tcx, &prog, "Wrap", &[tcx.tys.i32_]);
        let mut cx = BorrowckInferCtxt::with_group_env(&tcx, &prog, f, &group);
        assert!(cx.pure_dropck(ty, cx.infcx.recursion_limit(&prog)).is_some());
        assert!(group.cache.borrow().pure_dropck_cache.contains_key(&ty));
        let key = (body.file, *body.closure_sigs.keys().next().unwrap());
        tcx.coroutines.insert(key, ());
        let coroutine = tcx.tys.intern(TyKind::Closure(key.0, key.1, crate::types::ClosureArgs {
            parent_args: tcx.tys.unit, closure_kind_ty: tcx.tys.unit, closure_sig_as_fn_ptr_ty: tcx.tys.unit,
            tupled_upvars_ty: tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[ty]))),
        }));
        assert!(cx.is_trivially_empty_dropck(coroutine));
        tcx.coroutine_witness_needs_drop.insert(key, true);
        assert_eq!(cx.dropck_outlives(coroutine, Span::default()).kinds, [GenericArg::Type(ty)]);
        assert!(!group.cache.borrow().pure_dropck_cache.contains_key(&coroutine));
    }

    #[test]
    fn chk1_copy_cache_preserves_region_constrained_copy_impl() {
        let (prog, tcx, user) = load(r#"
            pub struct Wrap<T>(pub T);
            impl<T: 'static> Copy for Wrap<T> {}
            impl<T: 'static> Clone for Wrap<T> { fn clone(&self) -> Self { *self } }
            pub fn closed(w: Wrap<i32>) -> (Wrap<i32>, Wrap<i32>) { let a = w; let b = w; (a, b) }
            pub fn bounded<'a>(w: Wrap<&'a i32>) -> (Wrap<&'a i32>, Wrap<&'a i32>) { let a = w; let b = w; (a, b) }
        "#, None);
        let checked = run(&prog, &tcx, user, false);
        assert!(checked.codes("closed").is_empty(), "{:?}", checked.errors);
        assert!(!checked.codes("bounded").is_empty(), "copying `Wrap<&'a i32>` requires `'a: 'static`");

        let mut infcx = infcx_of(&tcx, &prog, def(&prog, "closed"), 2);
        let mut out = MirTypeckRegionConstraints::new(0);
        // closed: proven once, then answered from the cache
        let closed = adt(&tcx, &prog, "Wrap", &[tcx.tys.i32_]);
        for hits in 0..3 {
            prove_copy(&mut infcx, &mut out, closed);
            assert!(!infcx.type_op_failed.get() && infcx.group_cache.borrow().copy_cache.contains(&closed));
            assert_eq!(infcx.fast_hits.get().0, hits);
        }
        assert!(out.outlives_constraints.is_empty());
        // with a region: proven every time, and every proof constrains the region again
        let bounded = adt(&tcx, &prog, "Wrap", &[reference(&tcx, false, tcx.tys.i32_, 1)]);
        for proofs in 1..=2 {
            prove_copy(&mut infcx, &mut out, bounded);
            assert_eq!(out.outlives_constraints.len(), proofs, "`'1: 'static` at each copy");
            assert!(out.outlives_constraints.edges.iter().all(|e| (e.sup, e.sub) == (1, 0)));
        }
        assert!(!infcx.group_cache.borrow().copy_cache.contains(&bounded) && infcx.fast_hits.get().0 == 2 && !infcx.type_op_failed.get());
    }

    /// Structural well-formedness is answered without a proof only where nothing can be required: an unsized
    /// tuple prefix and a reference whose pointee has a region still go to the solver.
    #[test]
    fn chk1_wf_fast_path_rejects_unsized_tuple_prefix_and_bad_ref_outlives() {
        let (prog, tcx, _) = load(r#"
            pub struct Point3 { pub x: f64, pub y: f64, pub z: f64 }
            pub struct Bounded<T: Copy>(pub T);
            pub struct Sorted where u8: Ord { pub v: u8 }
            pub fn f() {}
        "#, None);
        let tys = &tcx.tys;
        let tuple = |ts: &[TyId]| tys.intern(TyKind::Tuple(tys.mk_list(ts)));
        let point = adt(&tcx, &prog, "Point3", &[]);
        let slice = tys.intern(TyKind::Slice(tys.u8_));
        let unsized_prefix = tuple(&[slice, tys.u8_]);
        let nested_ref = reference(&tcx, false, reference(&tcx, false, tys.u8_, 2), 1);
        let mut infcx = infcx_of(&tcx, &prog, def(&prog, "f"), 3);
        for ty in [point, reference(&tcx, false, point, 1), reference(&tcx, true, point, 2), tuple(&[tys.f64_, point]), tuple(&[tys.u8_, slice]),
            tys.mk_array(point, tys.const_usize(4)), reference(&tcx, false, tuple(&[point, tys.mk_array(tys.f64_, tys.const_usize(3))]), 1)] {
            assert!(infcx.borrowck_trivially_wf(ty, 0), "`{}` is well-formed with nothing to prove", crate::typeck::ty_to_string(false, &prog, &tcx, ty));
        }
        for ty in [unsized_prefix, nested_ref, adt(&tcx, &prog, "Bounded", &[tys.u8_]), adt(&tcx, &prog, "Sorted", &[]),
            reference(&tcx, false, adt(&tcx, &prog, "Bounded", &[tys.u8_]), 1), tys.mk_array(slice, tys.const_usize(2))] {
            assert!(!infcx.borrowck_trivially_wf(ty, 0), "`{}` has something to prove", crate::typeck::ty_to_string(false, &prog, &tcx, ty));
        }
        let mut out = MirTypeckRegionConstraints::new(0);
        let before = infcx.type_op_effects(&out);
        BorrowckTypeOps::prove_wf(&mut infcx, &mut out, reference(&tcx, false, point, 1), everywhere(), ConstraintCategory::Boring);
        assert!(infcx.type_op_effects(&out) == before && infcx.group_cache.borrow().wf_cache.is_empty(), "`&'r Point3`: no proof, nothing cached");
        // `&'1 &'2 u8` requires `'2: '1`, at every proof
        for proofs in 1..=2 {
            BorrowckTypeOps::prove_wf(&mut infcx, &mut out, nested_ref, everywhere(), ConstraintCategory::Boring);
            assert_eq!(out.outlives_constraints.edges.iter().map(|e| (e.sup, e.sub)).collect::<Vec<_>>(), vec![(2, 1); proofs]);
        }
        // a closed type with a where-clause is proven once
        let bounded = adt(&tcx, &prog, "Bounded", &[tys.u8_]);
        for hits in 0..2 {
            BorrowckTypeOps::prove_wf(&mut infcx, &mut out, bounded, everywhere(), ConstraintCategory::Boring);
            assert!(infcx.group_cache.borrow().wf_cache.contains(&bounded) && infcx.fast_hits.get().1 == hits && !infcx.type_op_failed.get());
        }
        // `([u8], u8)` is not well-formed: rejected by the solver, each time
        for _ in 0..2 {
            infcx.type_op_failed.set(false);
            BorrowckTypeOps::prove_wf(&mut infcx, &mut out, unsized_prefix, everywhere(), ConstraintCategory::Boring);
            assert!(infcx.type_op_failed.get() && !infcx.group_cache.borrow().wf_cache.contains(&unsized_prefix));
        }
    }

    /// Plain data has the empty drop data without the type op; a destructor, a generic ADT and a type nested
    /// deeper than the shortcut follows still take it, so the overflow and the dangling drop are still found.
    #[test]
    fn chk1_dropck_fast_path_preserves_e0320_and_may_dangle() {
        let (prog, tcx, user) = load(r#"
            pub struct Point3 { pub x: f64, pub y: f64, pub z: f64 }
            pub struct Seg(pub Point3, pub Point3);
            pub struct Tri { pub a: Seg, pub b: [Seg; 2] }
            pub struct Mesh(pub Tri);
            pub struct Scene(pub Mesh);
            pub struct Named { pub name: String }
            pub struct Loud;
            impl Drop for Loud { fn drop(&mut self) {} }
            pub struct Loop<T>(pub Option<Box<Loop<(T, T)>>>);
            pub struct Guard<'a, T>(pub &'a mut T);
            impl<'a, T> Drop for Guard<'a, T> { fn drop(&mut self) {} }
            pub fn dangle() { let _g; let mut v = 0u8; _g = Guard(&mut v); }
            pub fn plain() -> f64 { let p = Point3 { x: 0.0, y: 1.0, z: 2.0 }; let q = Seg(Point3 { x: 0.0, y: 0.0, z: 0.0 }, p); q.1.y }
        "#, None);
        let checked = run(&prog, &tcx, user, false);
        assert_eq!(checked.codes("dangle"), ["E0597"], "`v` is dropped while the guard's destructor can still use it: {:?}", checked.errors);
        assert!(checked.codes("plain").is_empty(), "{:?}", checked.errors);

        let mut infcx = infcx_of(&tcx, &prog, def(&prog, "plain"), 1);
        let ty = |name: &str| adt(&tcx, &prog, name, &[]);
        let mut hits = 0;
        // plain data up to the depth the shortcut follows (Point3 1, Seg 2, Tri 4 through its array): no type op
        for name in ["Point3", "Seg", "Tri", "Seg", "Point3"] {
            let data = infcx.dropck_outlives(ty(name), Span::default());
            hits += 1;
            assert!(data.kinds.is_empty() && data.overflows.is_empty() && data.region_constraint_data.is_none());
            assert_eq!(infcx.fast_hits.get().2, hits, "`{name}`");
        }
        // deeper, with a destructor, or with a field that drops: the type op, with the same empty answer for plain data
        for name in ["Mesh", "Scene", "Loud", "Named"] {
            let data = infcx.dropck_outlives(ty(name), Span::default());
            assert!(data.overflows.is_empty() && data.region_constraint_data.is_none());
            assert_eq!(infcx.fast_hits.get().2, hits, "`{name}` takes the type op");
        }
        // a type whose drop rules never end (E0320) is never answered here: the overflow stays the type op's to find
        let looped = adt(&tcx, &prog, "Loop", &[tcx.tys.u8_]);
        let cap = BorrowckInferCtxt::TRIVIAL_DROPCK_DEPTH;
        assert!(infcx.trivial_dropck_height(looped, cap).is_none() && infcx.trivial_dropck_height(ty("Scene"), cap).is_none());
        assert_eq!(infcx.trivial_dropck_height(ty("Tri"), cap), Some(4));
        assert!(infcx.trivial_dropck_height(ty("Tri"), 3).is_none(), "under a smaller recursion limit the shortcut follows less");
        assert!(!infcx.tainted_by_errors.get());
    }
    #[test]
    fn structural_wf_matches_solver_generic_adts_and_closures() {
        let (prog, tcx, user) = load(r#"
            pub trait HasItem { type Item; }
            pub trait Marker {}
            pub struct NeedsCopy<T: Copy>(pub T);
            pub struct NeedsMarker<T: Marker>(pub T);
            pub struct Borrowed<'a, T>(pub &'a T);
            pub struct Two<'a, 'b: 'a>(pub &'a u8, pub &'b u8);
            pub struct WrapTwo<'a, 'b>(pub Two<'a, 'b>);
            pub struct Projected<'a, T: HasItem>(pub &'a T::Item);
            pub fn shapes<'a, 'b, T: HasItem, U>(_: Option<&'a T>, _: Result<&'a T, &'b U>,
                _: Vec<&'a T>, _: Box<&'a T>, _: &'a [T], _: for<'r> fn(&'r T)) {}
            pub fn too_short<'a, T>(r: &'a T) -> Borrowed<'static, T> { Borrowed(r) }
        "#, None);
        let tys = &tcx.tys;
        let f = def(&prog, "shapes");
        let t = tys.intern(TyKind::Param(0));
        let u = tys.intern(TyKind::Param(1));
        let r = tys.intern_region(RegionKind::ReVar(1));
        let sig = tcx.fn_item_sig(&prog, f).unwrap();
        let mut cases: Vec<_> = sig.params(&tcx.tys).iter().map(|&ty|
            tys.instantiate_bound_regions(ty, |v| tys.intern_region(RegionKind::ReVar(v.0 + 1)))).collect();
        let higher_ranked = *cases.last().unwrap();
        let upvars = tys.intern(TyKind::Tuple(tys.mk_list(&[reference(&tcx, true, t, 1)])));
        let closure = tys.intern(TyKind::Closure(prog.def(f).file, 0, crate::types::ClosureArgs {
            parent_args: tys.intern(TyKind::FnDef(f, tys.mk_list(&[t, u]), tys.intern_region_args(&[]))),
            closure_kind_ty: tys.u8_, closure_sig_as_fn_ptr_ty: higher_ranked, tupled_upvars_ty: upvars,
        }));
        let with_region = |name| tys.intern(TyKind::Adt(def(&prog, name), tys.mk_list(&[t]), tys.intern_region_args(&[r])));
        let inferred = with_region("Borrowed");
        let r2 = tys.intern_region(RegionKind::ReVar(2));
        let two = tys.intern(TyKind::Adt(def(&prog, "Two"), tys.mk_list(&[]), tys.intern_region_args(&[r, r2])));
        let wrap_two = tys.intern(TyKind::Adt(def(&prog, "WrapTwo"), tys.mk_list(&[]), tys.intern_region_args(&[r, r2])));
        let projected = with_region("Projected");
        let copy = adt(&tcx, &prog, "NeedsCopy", &[t]);
        let marker = adt(&tcx, &prog, "NeedsMarker", &[t]);
        cases.extend([inferred, two, wrap_two, closure, projected, copy, marker]);
        let probe = infcx_of(&tcx, &prog, f, 3);
        for ty in [higher_ranked, projected, copy, marker] {
            let mut buf = StructuralWfBuf::default();
            assert!(!probe.try_prove_wf_structural(ty, 0, &mut buf), "must defer {}", crate::typeck::ty_to_string(false, &prog, &tcx, ty));
            assert!(buf.is_empty());
        }
        // A failed sibling cannot leak even a successful prefix's outlives requirement.
        let mut buf = StructuralWfBuf::default();
        buf.region_outlives.push((r, r));
        let mixed = tys.intern(TyKind::Tuple(tys.mk_list(&[reference(&tcx, true, t, 1), marker])));
        assert!(!probe.try_prove_wf_structural(mixed, 0, &mut buf));
        assert_eq!(buf.len(), (0, 1));
        for ty in cases {
            let mut fast = infcx_of(&tcx, &prog, f, 3);
            let solver = infcx_of(&tcx, &prog, f, 3);
            let mut actual = MirTypeckRegionConstraints::new(0);
            let mut expected = MirTypeckRegionConstraints::new(0);
            let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::WellFormed(Term::Ty(ty))));
            let op = ParamEnvAnd { param_env: solver.param_env_id(), value: ProvePredicate { predicate: pred } };
            let rejected = solver.fully_perform_op(&mut expected, everywhere(), ConstraintCategory::Usage, op).is_err();
            fast.prove_wf(&mut actual, ty, everywhere(), ConstraintCategory::Usage);
            let name = crate::typeck::ty_to_string(false, &prog, &tcx, ty);
            assert_eq!(fast.type_op_failed.get(), rejected, "{name}");
            assert_eq!(rejected, ty == copy || ty == marker, "{name}");
            let edges = |out: &MirTypeckRegionConstraints| out.outlives_constraints.iter()
                .map(|c| (c.sup, c.sub, c.category, c.span, c.location)).collect::<crate::fxhash::HashSet<_>>();
            let tests = |out: &MirTypeckRegionConstraints| out.type_tests.iter()
                .map(|t| (t.generic_kind, t.lower_bound, format!("{:?}", t.verify_bound))).collect::<crate::fxhash::HashSet<_>>();
            assert_eq!(edges(&actual), edges(&expected), "{name}");
            assert_eq!(tests(&actual), tests(&expected), "{name}");
            if ty == inferred || ty == closure {
                assert!(fast.structural_hits.get().0 > 0 && !actual.type_tests.is_empty(), "{name}");
            }
            if ty == two || ty == wrap_two {
                assert!(fast.structural_hits.get().0 > 0 && !actual.outlives_constraints.is_empty(), "{name}");
            }
        }
        let checked = run(&prog, &tcx, user, false);
        assert!(!checked.codes("too_short").is_empty(), "returning the short borrow as static must fail");
    }

    #[test]
    fn clause_prefilter_discharges_sized_and_env_clauses() {
        let (prog, tcx, _) = load(r#"
            pub fn caller<T: Clone + Sized>() { let _f = || callee::<T>(); }
            pub fn callee<T: Clone + Sized>() {}
            pub fn needs_copy<T: Copy>() {}
        "#, None);
        let mut cx = infcx_of(&tcx, &prog, def(&prog, "caller"), 1);
        let t = GenericArg::Type(tcx.tys.intern(TyKind::Param(0)));
        let mut out = MirTypeckRegionConstraints::new(0);
        cx.normalize_and_prove_instantiated_clauses(&mut out, ClauseOwner::Def(def(&prog, "callee")), &[t], everywhere());
        assert_eq!(cx.structural_hits.get().1, 1);
        assert!(!cx.type_op_failed.get());
        cx.normalize_and_prove_instantiated_clauses(&mut out, ClauseOwner::Def(def(&prog, "needs_copy")), &[t], everywhere());
        assert!(cx.type_op_failed.get());
        assert_eq!(cx.structural_hits.get().1, 1);
    }

    /// A goal without regions can still fail on regions, behind an impl's higher-ranked clause,
    /// which the type check, blind to regions, accepts: every body that asks it is rejected here.
    #[test]
    fn a_region_free_goal_can_fail_on_regions() {
        let (prog, tcx, user) = load(r#"
            pub trait Tr {}
            pub trait Stat {}
            impl<'a> Stat for &'a u8 where 'a: 'static {}
            pub struct W;
            impl Tr for W where for<'x> &'x u8: Stat {}
            pub fn needs<T: Tr>() {}
            pub fn first() { needs::<W>() }
            pub fn second() { needs::<W>() }
        "#, None);
        let checked = run(&prog, &tcx, user, false);
        for name in ["first", "second"] { assert!(!checked.codes(name).is_empty(), "{name} is accepted"); }
    }

    #[test]
    fn clause_prefilter_rejects_negative_sized_polarity() {
        let (prog, tcx, _) = load("pub fn f() {}", None);
        let cx = infcx_of(&tcx, &prog, def(&prog, "f"), 1);
        let mut buf = StructuralWfBuf::default();
        for item in [LangItem::Sized, LangItem::MetaSized, LangItem::Copy] {
            let mut p = crate::next_solver::collect::trait_predicate(&tcx.tys, tcx.lang_items.get(item).unwrap(), &[GenericArg::Type(tcx.tys.u8_)]);
            assert!(cx.try_discharge_clause(&p, 0, &mut buf));
            let PredicateKind::Clause(ClauseKind::Trait(t)) = &mut p.kind else { unreachable!() };
            t.polarity = crate::next_solver::ClausePolarity::Negative;
            assert!(!cx.try_discharge_clause(&p, 0, &mut buf));
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn structural_wf_rejects_mistyped_const_generic_adt() {
        let (prog, tcx, _) = load("pub struct Buf<const N: u8>; pub fn f() {}", None);
        let mut cx = infcx_of(&tcx, &prog, def(&prog, "f"), 1);
        let arg = tcx.tys.intern(TyKind::Const(tcx.tys.const_usize(1)));
        let ty = adt(&tcx, &prog, "Buf", &[arg]);
        assert!(!cx.try_prove_wf_structural(ty, 0, &mut StructuralWfBuf::default()));
        cx.prove_wf(&mut MirTypeckRegionConstraints::new(0), ty, everywhere(), ConstraintCategory::Boring);
        assert!(cx.type_op_failed.get() && !cx.group_cache.borrow().wf_cache.contains(&ty));
    }

    #[test]
    fn dropck_pure_matches_solver_may_dangle_and_e0320() {
        use crate::next_solver::dropck_outlives::{compute_dropck_outlives_inner, try_dropck_outlives_pure};
        use crate::next_solver::fulfill::ObligationCtxt;
        let (prog, tcx, _) = load(r#"
            pub struct Strict<T>(pub T);
            impl<T> Drop for Strict<T> { fn drop(&mut self) {} }
            pub struct Eyepatch<T>(pub T);
            unsafe impl<#[may_dangle] T> Drop for Eyepatch<T> { fn drop(&mut self) {} }
            pub struct Loop<T>(pub Option<Box<Loop<(T, T)>>>);
            pub trait HasItem { type Item; }
            pub fn cases<'a, T: HasItem>(_: Vec<&'a T>, _: Box<&'a T>, _: Strict<&'a T>, _: Eyepatch<&'a T>,
                _: core::marker::PhantomData<&'a T>, _: Loop<u8>, _: T::Item) {}
        "#, None);
        let f = def(&prog, "cases");
        let mut cx = infcx_of(&tcx, &prog, f, 2);
        let args: Vec<_> = tcx.fn_item_sig(&prog, f).unwrap().params(&tcx.tys).iter().map(|&t|
            tcx.tys.instantiate_bound_regions(t, |_| tcx.tys.intern_region(RegionKind::ReVar(1)))).collect();
        for (i, &ty) in args[..6].iter().enumerate() {
            let mut ocx = ObligationCtxt::new(&cx.infcx, &prog);
            let expected = compute_dropck_outlives_inner(&mut ocx, &cx.param_env_id(), ty, 4).unwrap();
            let (pure, saw_coroutine) = try_dropck_outlives_pure(&tcx, &prog, ty, 4).unwrap();
            assert!(!saw_coroutine);
            assert_eq!(pure, expected, "drop requirements of argument {i}");
            assert_eq!(!pure.overflows.is_empty(), i == 5, "only Loop overflows");
            if i == 2 { assert_eq!(pure.kinds, [GenericArg::Type(reference(&tcx, false, tcx.tys.intern(TyKind::Param(0)), 1))]); }
            if i == 3 || i == 4 { assert!(pure.kinds.is_empty()); }
        }
        assert!(try_dropck_outlives_pure(&tcx, &prog, args[6], 4).is_none());
        cx.dropck_outlives(args[2], Span::default());
        assert_eq!(cx.structural_hits.get().2, 1);
    }

    #[test]
    fn is_trivially_empty_dropck_respects_small_recursion_limit() {
        let (prog, tcx, user) = load(r#"
            #![recursion_limit = "2"]
            pub struct Plain<T>(pub T);
            pub struct Leaf;
            pub fn nested(_: Plain<Plain<Plain<u8>>>) {}
            pub fn arrays(_: [[[Leaf; 1]; 1]; 1]) {}
        "#, None);
        for name in ["nested", "arrays"] {
            let f = def(&prog, name);
            let ty = tcx.fn_item_sig(&prog, f).unwrap().params(&tcx.tys)[0];
            let mut cx = infcx_of(&tcx, &prog, f, 1);
            assert_eq!(cx.infcx.recursion_limit(&prog), 2);
            if name == "arrays" {
                assert_eq!(cx.trivial_dropck_height(ty, BorrowckInferCtxt::TRIVIAL_DROPCK_DEPTH), Some(4));
            }
            assert!(!cx.is_trivially_empty_dropck(ty), "{name}");
            assert!(!cx.tainted_by_errors.get());
            assert_eq!(cx.dropck_outlives(ty, Span::default()).overflows.len(), 1);
        }
        let checked = run(&prog, &tcx, user, false);
        for name in ["nested", "arrays"] { assert!(checked.codes(name).contains(&"E0320"), "{:?}", checked.errors); }
    }

    #[test]
    fn adt_dtorck_constraint_recursive_by_value_adt_cycle() {
        use crate::next_solver::dropck_outlives::adt_dtorck_constraint;
        let (prog, tcx, _) = load(r#"
            pub struct Rec(pub Rec);
            pub struct A<T>(pub B<T>);
            pub struct B<T>(pub A<T>, pub T);
            impl<T> Drop for B<T> { fn drop(&mut self) {} }
        "#, None);
        let rec = def(&prog, "Rec");
        let a = def(&prog, "A");
        let b = def(&prog, "B");
        let before = tcx.dtorck_constraints.mem_stats(|_, _| 0).0;
        assert!(adt_dtorck_constraint(&tcx, &prog, rec, 8).outlives.is_empty());
        let param = GenericArg::Type(tcx.tys.intern(TyKind::Param(0)));
        assert_eq!(adt_dtorck_constraint(&tcx, &prog, a, 8).outlives, [param]);
        assert_eq!(adt_dtorck_constraint(&tcx, &prog, b, 8).outlives, [param]);
        assert_eq!(tcx.dtorck_constraints.mem_stats(|_, _| 0).0 - before, 3, "one completed entry per ADT, no cycle placeholders");
    }

    #[test]
    fn hot_reload_invalidates_adt_wf_info_and_dtorck_constraints() {
        use crate::next_solver::dropck_outlives::adt_dtorck_constraint;
        use std::sync::Arc;
        let (prog, mut tcx, _) = load(r#"
            pub struct Watch<'a, T>(pub &'a T);
            impl<'a, T> Drop for Watch<'a, T> { fn drop(&mut self) {} }
        "#, None);
        let def = def(&prog, "Watch");
        let wf = |tcx: &Tcx| tcx.adt_wf_info(&prog, def);
        let dropck = |tcx: &Tcx| adt_dtorck_constraint(tcx, &prog, def, 8);
        let (mut info, mut constraint) = (wf(&tcx), dropck(&tcx));
        assert!(!info.inferred_outlives.is_empty() && !constraint.outlives.is_empty());
        for site in 0..3 {
            assert!(Arc::ptr_eq(&info, &wf(&tcx)) && Arc::ptr_eq(&constraint, &dropck(&tcx)));
            let inferred = tcx.inferred_outlives.get(&def).unwrap();
            tcx.async_body_defs.insert((0, crate::tcx::ASYNC_FN_BODY), def);
            match site {
                0 => tcx.publish_declarations(None),
                1 => tcx.invalidate_check(&[]),
                _ => assert!(tcx.retire_extra_memos() >= 4),
            }
            assert!(tcx.adt_wf_info.get(&def).is_none() && tcx.dtorck_constraints.get(&(def, 8)).is_none());
            assert!(tcx.inferred_outlives.get(&def).is_none());
            if site != 0 { assert!(tcx.async_body_defs.get(&(0, crate::tcx::ASYNC_FN_BODY)).is_none()); }
            let (new_info, new_constraint) = (wf(&tcx), dropck(&tcx));
            let new_inferred = tcx.inferred_outlives.get(&def).unwrap();
            assert!(!Arc::ptr_eq(&new_info, &info) && !Arc::ptr_eq(&new_constraint, &constraint));
            assert!(!Arc::ptr_eq(&new_inferred, &inferred));
            assert_eq!(new_inferred, inferred);
            assert_eq!(new_info.clauses, info.clauses);
            assert_eq!(new_info.inferred_outlives, info.inferred_outlives);
            assert_eq!(new_constraint, constraint);
            (info, constraint) = (new_info, new_constraint);
        }
    }

}

// N01's context for liveness (type_check/liveness/trace.rs, for_liveness.rs).
impl super::type_check::liveness::LivenessOps for BorrowckInferCtxt<'_> {
    fn is_trivially_empty_dropck(&mut self, ty: TyId) -> bool {
        let limit = self.infcx.recursion_limit(self.prog);
        let cap = Self::TRIVIAL_DROPCK_DEPTH.min(limit as u32);
        self.trivial_dropck_height(ty, cap).is_some()
            || self.pure_dropck(ty, limit)
                .is_some_and(|r| r.kinds.is_empty() && r.overflows.is_empty())
    }

    /// trace.rs compute_drop_data: the `DropckOutlives` type op in the body's environment. A failing
    /// query reports and yields no kinds and no constraints.
    fn dropck_outlives(&mut self, ty: TyId, span: Span) -> super::type_check::liveness::DropckData {
        use crate::next_solver::dropck_outlives::DropckOutlives;
        // Plain data (`struct Point { x: f64, y: f64 }`, tuples and arrays of it): the empty drop data,
        // without the type op, its region scrape or the drop-constraint cache.
        let limit = self.infcx.recursion_limit(self.prog);
        let cap = Self::TRIVIAL_DROPCK_DEPTH.min(limit as u32);
        if self.trivial_dropck_height(ty, cap).is_some() {
            #[cfg(test)] { let (c, w, d) = self.fast_hits.get(); self.fast_hits.set((c, w, d + 1)); }
            return Default::default();
        }
        if let Some(output) = self.pure_dropck(ty, limit) {
            #[cfg(test)] { let (w, c, d) = self.structural_hits.get(); self.structural_hits.set((w, c, d + 1)); }
            return super::type_check::liveness::DropckData { kinds: output.kinds, overflows: output.overflows, region_constraint_data: None };
        }
        let op = ParamEnvAnd { param_env: self.param_env_id(), value: DropckOutlives { dropped_ty: ty } };
        match op.fully_perform(&self.infcx, self.prog) {
            Ok(TypeOpOutput { output, constraints }) => super::type_check::liveness::DropckData { kinds: output.kinds, overflows: output.overflows, region_constraint_data: constraints },
            Err(_) => {
                let _ = span;
                self.errors.report(self.cause, format!("failed to compute the drop requirements of `{}`", crate::typeck::ty_to_string(false, self.prog, self.tcx, ty)));
                self.tainted_by_errors.set(true);
                Default::default()
            }
        }
    }
    /// for_liveness.rs FreeRegionsVisitor: free regions that must be live, except that an alias
    /// with a unique outlives bound in its item bounds or the environment needs only that
    /// region, one with a `'static` bound none, and otherwise its non-bivariant arguments.
    fn free_regions_for_liveness(&mut self, value: GenericArg) -> Vec<RegionId> {
        use crate::types::fold::TypeFolder;
        let tys = &self.tcx.tys;
        let mut visitor = FreeRegionsVisitor { cx: &*self, found: Vec::new() };
        match value {
            GenericArg::Lifetime(r) => visitor.region(r),
            GenericArg::Type(ty) => { visitor.fold_ty(tys, ty, 0); }
            GenericArg::Const(c) => { visitor.fold_const(tys, c, 0); }
        }
        visitor.found
    }
    fn push_region_constraints(&mut self, out: &mut MirTypeckRegionConstraints, locations: Locations, span: Span, category: ConstraintCategory,
        data: &crate::next_solver::type_op::QueryRegionConstraints) {
        let universals = self.universal_regions.as_ref().expect("MIR type ops require universal regions");
        super::type_check::constraint_conversion::ConstraintConversion::new(self, universals, &self.region_bound_pairs, &self.param_env.clauses,
            locations, span, category, out).convert_all(data);
    }
}

struct FreeRegionsVisitor<'a, 'tcx> { cx: &'a BorrowckInferCtxt<'tcx>, found: Vec<RegionId> }
impl FreeRegionsVisitor<'_, '_> {
    fn region(&mut self, r: RegionId) {
        // ignore bound regions, keep visiting
        if !matches!(self.cx.tcx.tys.region_kind(r), RegionKind::ReBound(..)) { self.found.push(r); }
    }
}
impl crate::types::fold::TypeFolder for FreeRegionsVisitor<'_, '_> {
    fn fold_flags(&self) -> Option<crate::types::TypeFlags> { Some(crate::types::TypeFlags::HAS_FREE_REGIONS) }
    fn fold_region(&mut self, _: &crate::types::Types, r: RegionId, depth: u32) -> RegionId {
        if !matches!(self.cx.tcx.tys.region_kind(r), RegionKind::ReBound(d, _) if d >= depth) { self.region(r); }
        r
    }
    fn fold_ty(&mut self, tys: &crate::types::Types, ty: TyId, depth: u32) -> TyId {
        if !tys.flags(ty).intersects(crate::types::TypeFlags::HAS_FREE_REGIONS) { return ty; }
        // (#117455: alias bounds are not considered on types with escaping bound vars)
        if tys.has_vars_bound_at_or_above(ty, depth) { return crate::types::fold::super_fold_ty(tys, ty, self, depth); }
        let TyKind::Alias(_, alias) = *tys.kind(ty) else { return crate::types::fold::super_fold_ty(tys, ty, self, depth); };
        let (tcx, prog) = (self.cx.tcx, self.cx.prog);
        let def = alias.kind.def_id();
        let args = tcx.complete_args(prog, def, tys.list(alias.args), alias.regions);
        let mut bounds = Vec::new();
        let from_item = tcx.item_bounds(prog, def).iter().map(|p| tcx.instantiate_predicate(prog, def, &args, p)).collect::<Vec<_>>();
        for clause in from_item.iter().chain(self.cx.param_env.clauses.iter()) {
            let PredicateKind::Clause(ClauseKind::TypeOutlives(subject, bound)) = clause.kind else { continue };
            if !clause.has_bound_vars(tys) {
                // (rustc compares the types; Relax's aliases also carry a rigidness bit the bounds do not share)
                if tys.set_aliases_to_non_rigid(subject) == tys.set_aliases_to_non_rigid(ty) { bounds.push(bound); }
            } else if let Some(r) = crate::infer::outlives::test_type_match::extract_verify_if_eq(tcx, prog, clause, ty) {
                bounds.push(r);
            }
        }
        let static_ = tys.intern_region(RegionKind::ReStatic);
        if bounds.contains(&static_) {
            // the alias captures no regions
        } else if let Some(&r) = bounds.first().filter(|r| bounds[1..].iter().all(|o| o == *r)) {
            self.region(r);
        } else {
            let variances = tcx.opt_alias_variances(prog, alias.kind);
            for (idx, arg) in args.iter().enumerate() {
                if variances.as_ref().map(|v| v[idx]) == Some(crate::types::variance::V::Bi) { continue; }
                match *arg {
                    GenericArg::Lifetime(r) => { crate::types::fold::TypeFolder::fold_region(self, tys, r, depth); }
                    GenericArg::Type(t) => { self.fold_ty(tys, t, depth); }
                    GenericArg::Const(c) => { self.fold_const(tys, c, depth); }
                }
            }
        }
        ty
    }
}

/// RELAX_NOSOLUTION_TRACE=1: print each failed MIR type op's input. Read once, since
/// `fully_perform_op` asks for every op and the copy of the input is made only when it is set.
fn nosolution_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NOSOLUTION_TRACE").is_some())
}
