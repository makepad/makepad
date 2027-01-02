// ported from N:rustc_borrowck/src/type_check/mod.rs @8d1a764
//! MIR type check: relates the types of every assignment, call, cast, aggregate,
//! annotation and constant, producing C0a outlives constraints with their
//! locations, categories and file-qualified spans. Inference, normalization,
//! trait proving and region allocation are N01's (`BorrowckTypeOps`); each such
//! operation converts its own region constraints into the sink it is given.
pub mod free_region_relations;
pub mod canonical;
pub(crate) mod inhabitedness;
pub mod constraint_conversion;
mod input_output;
pub mod liveness;
mod relate_tys;
mod binder_scope;
#[cfg(test)]
pub(crate) use binder_scope::{held_targets, hold_alias, set_aside, split_aside, BinderFrame, HeldAlias};
pub use binder_scope::{scope_closes, scope_rollbacks};

use super::borrowck_errors::{BorrowckError, ErrorKind};
use super::constraints::{AnnotationSource, ConstraintCategory, OutlivesConstraint, OutlivesConstraintSet,
    RegionVid, ReturnConstraint};
use super::fast_path::{CpuTimer, NllPhaseNs};
use super::mir_nll::LocationMap;
use super::polonius::PoloniusContext;
use super::universal_regions::UniversalRegions;
use crate::mir::move_paths::MoveData;
use super::region_infer::{Advisory, NllRegionVariableOrigin, TypeTest};
use super::region_infer::values::{LivenessValues, PlaceholderIndices};
use crate::lang_items::LangItem;
use crate::consts::GenericArg;
use crate::mir::visit::{MutatingUseContext, NonMutatingUseContext, NonUseContext, PlaceContext, Visitor};
use crate::mir::*;
use crate::program::{DefId, Program};
use crate::tcx::Tcx;
use crate::types::fold::BoundVarReplacer;
use crate::types::variance::V;
use crate::types::{FnHeader, RegionId, RegionKind, Safety, TyId, TyKind, UniverseIndex};
pub use relate_tys::NoSolution;

/// rustc_middle FnSig with its binder skipped: inputs/output may contain
/// `ReBound(0, _)` for the late-bound regions of a `PolyFnSig`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FnSig { pub inputs: Vec<TyId>, pub output: TyId, pub header: FnHeader }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolyFnSig { pub sig: FnSig, pub bound_regions: u32 }

pub use crate::types::user_type::{CanonicalUserType, UserArgs, UserType, UserTypeKind};

/// The definitions whose clauses `normalize_and_prove_instantiated_clauses` instantiates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClauseOwner { Def(DefId), Closure(ClosureId), Coroutine(ClosureId) }

/// `crate::DeferredClosureRequirements` entry: the nested body is checked later
/// and its requirements applied at these locations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredClosureRequirement { pub def: ClauseOwner, pub args: Vec<GenericArg>, pub locations: Locations }

/// N:diagnostics/bound_region_errors.rs UniverseInfo: why a universe was created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UniverseInfo {
    RelateTys { expected: TyId, found: TyId },
    /// rustc `UniverseInfo::TypeOp(Rc<dyn TypeOpInfo>)`: the type op that created the universe,
    /// with the universe it started in (`base_universe`), for the higher-ranked error rerun.
    TypeOp(std::sync::Arc<TypeOpErrorInfo>),
    Other,
}
/// rustc `TypeOpInfo` data: the op's input and the universe the rerun's placeholders start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeOpErrorInfo { pub base_universe: UniverseIndex, pub input: crate::next_solver::type_op::TypeOpInput }

/// A `span_mirbug!`: the MIR is ill-typed. It taints the body, never accepts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirBug { pub span: Span, pub message: String }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionRollbackToken {
    pub opaques: crate::infer::opaque_types::OpaqueTypeStorageEntries,
    pub ty_var_mutations: u64,
    pub const_var_mutations: u64,
}

/// The operations N01 supplies: N:lib.rs:651-736 (BorrowckInferCtxt), rustc_infer's
/// region/type variables and generalization, N:type_check/canonical.rs (type ops run
/// through `fully_perform_op`, whose region constraints are converted into `out` by
/// N:type_check/constraint_conversion.rs at the given locations and category), and the
/// typed queries of rustc_middle that need region-preserving native answers.
pub trait BorrowckTypeOps: liveness::LivenessOps {
    fn universe(&self) -> UniverseIndex;
    fn create_next_universe(&mut self) -> UniverseIndex;
    /// The region variables created so far (`RegionVid`s are below it).
    fn num_region_vars(&self) -> usize;
    fn region_rollback_token(&self) -> Option<RegionRollbackToken> { None }
    fn can_rollback_region_vars(&self, _token: RegionRollbackToken) -> bool { false }
    fn truncate_region_vars(&mut self, _prev_len: usize) {}
    /// `next_nll_region_var_in_universe`; the result is a `ReVar` region.
    fn next_nll_region_var(&mut self, origin: NllRegionVariableOrigin, universe: UniverseIndex) -> RegionId;
    /// UniversalRegions::to_region_vid: `ReVar(v)` is `v`; universal regions map to their vids.
    fn to_region_vid(&self, r: RegionId) -> RegionVid;
    fn encountered_re_error(&self) -> bool;
    /// A type op failed (NoSolution): the body is tainted. Read only by the ground elision's verify mode.
    fn type_op_failed(&self) -> bool { false }
    fn shallow_resolve(&mut self, ty: TyId) -> TyId;
    fn shallow_resolve_const(&mut self, ct: crate::consts::Const) -> crate::consts::Const;
    fn next_ty_var(&mut self, span: Span) -> TyId;
    /// rustc_infer generalize.rs:124 instantiate_var up to `union_var_term`: generalizes
    /// `source` for `variance`, binds `vid`, returns the generalized type for the caller to relate.
    fn generalize_ty_var(&mut self, vid: u32, variance: V, source: TyId, span: Span) -> Result<TyId, NoSolution>;
    /// Opaque relations (N:type_check/relate_tys.rs relate_opaques, next-solver alias-relate),
    /// with the opaque storage of the root's inference context.
    fn relate_opaque(&mut self, out: &mut MirTypeckRegionConstraints, a: TyId, variance: V, b: TyId,
        locations: Locations, category: ConstraintCategory) -> Result<(), NoSolution>;
    fn prove_trait_ref(&mut self, out: &mut MirTypeckRegionConstraints, trait_: LangItem, args: &[GenericArg],
        locations: Locations, category: ConstraintCategory);
    /// `prove_clause(ClauseKind::WellFormed(ty))`.
    fn prove_wf(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, locations: Locations, category: ConstraintCategory);
    /// `ty: region` through constraint conversion (`outer`: the operation's category, `category` the obligation's):
    /// a binder scope's held alias obligation, submitted again when the scope closes.
    fn type_must_outlive(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, region: RegionId, locations: Locations, span: Span,
        outer: ConstraintCategory, category: ConstraintCategory);
    /// Whether `owner` certainly declares no clause: `normalize_and_prove_instantiated_clauses` then does
    /// nothing, whatever the arguments, and the caller need not build them. (`false`: not known.)
    fn has_no_clauses(&self, _owner: ClauseOwner) -> bool { false }
    fn normalize_and_prove_instantiated_clauses(&mut self, out: &mut MirTypeckRegionConstraints, owner: ClauseOwner,
        args: &[GenericArg], locations: Locations);
    fn normalize(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, locations: Locations) -> TyId;
    /// Err is an ErrorGuaranteed already reported by the operation.
    fn deeply_normalize_sig(&mut self, out: &mut MirTypeckRegionConstraints, sig: &FnSig, location: Location) -> Result<FnSig, ()>;
    fn struct_tail(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, location: Location) -> TyId;
    /// rustc_infer `instantiate_canonical`: the canonical annotation's variables become fresh
    /// inference variables (regions: NLL variables in `out`'s universe).
    fn instantiate_canonical_user_type(&mut self, span: Span, user: &CanonicalUserType) -> UserType;
    fn ascribe_user_type(&mut self, out: &mut MirTypeckRegionConstraints, inferred: TyId, user: UserType, span: Span);
    fn ascribe_user_type_skip_wf(&mut self, out: &mut MirTypeckRegionConstraints, inferred: TyId, user: TyId, span: Span);
    /// `closure_user_provided_sig` of a closure-like body, canonical vars and binder
    /// instantiated with fresh variables (input_output.rs:48-56); None for other bodies.
    fn closure_user_provided_sig(&mut self, body: &Body) -> Option<FnSig>;
    /// `fn_sig` of a FnDef with its early-bound (type and lifetime) arguments instantiated.
    fn fn_def_sig(&self, def: DefId, args: &[TyId], regions: crate::types::RegionArgsId) -> PolyFnSig;
    /// The declared (unnormalized, region-preserving) type of field `field` of `base`.
    fn field_ty(&self, base: PlaceTy, field: FieldIdx) -> Option<TyId>;
    /// Field types of an ADT/closure/coroutine aggregate; Err is the field count.
    fn aggregate_field_ty(&mut self, out: &mut MirTypeckRegionConstraints, kind: &AggregateKind, field: FieldIdx,
        location: Location) -> Result<TyId, usize>;
    /// Rvalue::ty for forms typed by queries: ThreadLocalRef, Discriminant, PtrMetadata, Cmp,
    /// ShallowInitBox, Repeat with a non-literal length and ADT/closure/coroutine aggregates.
    fn rvalue_query_ty(&self, body: &Body, rvalue: &Rvalue) -> TyId;
    /// The type an ADT, closure or coroutine aggregate makes.
    fn aggregate_query_ty(&self, kind: &AggregateKind) -> TyId;
    /// The type of an unevaluated constant (`type_of(def)` instantiated with `args`).
    fn unevaluated_const_ty(&self, def: DefId, args: &[GenericArg]) -> TyId;
    /// `ConstOperand::check_static_ptr`: the static this constant points to.
    fn static_ptr(&self, constant: &ConstOperand) -> Option<DefId>;
    /// `type_of(static)` instantiated and normalized.
    fn static_ty(&mut self, out: &mut MirTypeckRegionConstraints, def: DefId, locations: Locations) -> TyId;
    fn type_is_sized_modulo_regions(&mut self, ty: TyId) -> bool;
    fn is_privately_uninhabited(&mut self, ty: TyId) -> bool;
    /// `(argument index, name)` of simd_shuffle/simd_insert/simd_extract.
    fn simd_const_arg(&self, def: DefId) -> Option<(usize, &'static str)>;
    /// (identity args of the typeck root, the closure's parent args) for #98589.
    fn closure_parent_args(&self, def: ClauseOwner, args: &[GenericArg]) -> (Vec<GenericArg>, Vec<GenericArg>);
    fn unsized_fn_params(&self) -> bool;
    /// `def_kind == AnonConst && anon_const_kind == NonTypeSystemInline`.
    fn is_inline_const(&self, def: DefId) -> bool;
    /// A promoted body is type checked in its parent's context: location-aware ops number points and
    /// read spans in the body being checked, so the context follows `enter_body`/`leave_body`.
    fn enter_body(&mut self, _body: &Body) {}
    fn leave_body(&mut self) {}
}

/// Where region constraints are required to hold (mod.rs:346).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locations {
    /// Everywhere, e.g. user annotations and the signature; the span is the annotation's.
    All(Span),
    /// At a single location, where references flow from one spot to another.
    Single(Location),
}
impl Locations {
    pub fn from_location(&self) -> Option<Location> {
        match self { Locations::All(_) => None, Locations::Single(l) => Some(*l) }
    }
    pub fn span(&self, body: &Body) -> Span {
        match self { Locations::All(span) => *span, Locations::Single(l) => source_info(body, *l).span }
    }
}
pub fn source_info(body: &Body, l: Location) -> &SourceInfo {
    let block = &body.basic_blocks[l.block.0 as usize];
    match block.statements.get(l.statement_index) {
        Some(s) => &s.source_info,
        None => &block.terminator.as_ref().expect("location past an unfinished block").source_info,
    }
}
fn to_locations(l: Location) -> Locations { Locations::Single(l) }

/// MirTypeckRegionConstraints (mod.rs:274).
#[derive(Clone, Debug)]
pub struct MirTypeckRegionConstraints {
    /// Candidates for downgrading after all body constraints have been collected.
    pub eliminated_placeholders: Vec<RegionVid>,
    pub placeholder_indices: PlaceholderIndices,
    /// The representative `ReVar` of each placeholder index.
    pub placeholder_index_to_region: Vec<RegionId>,
    /// Liveness of regions the type checker creates (late-bound call-site regions etc.).
    pub liveness_constraints: LivenessValues,
    pub outlives_constraints: OutlivesConstraintSet,
    /// Insertion-ordered (FxIndexMap in nightly).
    pub universe_causes: Vec<(UniverseIndex, UniverseInfo)>,
    pub type_tests: Vec<TypeTest>,
    pub advisories: Vec<Advisory>,
    /// The open binder scopes that assume an alias outlives one of their placeholders, innermost last, with the
    /// alias obligations each holds until it closes (`binder_scope.rs`).
    binder_frames: Vec<binder_scope::BinderFrame>,
}
impl MirTypeckRegionConstraints {
    pub fn new(num_points: usize) -> Self {
        Self { eliminated_placeholders: Vec::new(), placeholder_indices: Default::default(), placeholder_index_to_region: vec![],
            liveness_constraints: LivenessValues::new(0, num_points), outlives_constraints: Default::default(),
            universe_causes: vec![], type_tests: vec![], advisories: vec![], binder_frames: vec![] }
    }
    /// The region for a placeholder (an interned `RePlaceholder`), created once.
    pub fn placeholder_region(&mut self, infcx: &mut dyn BorrowckTypeOps, tcx: &Tcx, placeholder: RegionId) -> RegionId {
        let index = self.placeholder_indices.insert(placeholder);
        if let Some(&r) = self.placeholder_index_to_region.get(index) { return r; }
        let RegionKind::RePlaceholder { universe, .. } = tcx.tys.region_kind(placeholder) else { panic!("not a placeholder") };
        let region = infcx.next_nll_region_var(NllRegionVariableOrigin::Placeholder(placeholder), universe);
        self.placeholder_index_to_region.push(region);
        region
    }
}

/// MirTypeckResults (mod.rs:262). Region-bound pairs, known type-outlives and the
/// universal relations stay with N01's `free_region_relations::create` caller.
pub struct MirTypeckResults {
    pub constraints: MirTypeckRegionConstraints,
    pub deferred_closure_requirements: Vec<DeferredClosureRequirement>,
    /// Live-region variances and the deferred (NLL-boring, Polonius-relevant) locals of liveness.
    pub polonius: PoloniusContext,
    /// Overflows while adding drop-check rules (E0320), reported by the caller.
    pub dropck_overflows: Vec<liveness::DropckOverflow>,
    pub errors: Vec<BorrowckError>,
    pub mir_bugs: Vec<MirBug>,
    pub tainted_by_errors: bool,
}

/// What `type_check` takes besides the body: the signature normalized by
/// `free_region_relations::create` (inputs, then output), the universal yield/resume types
/// of a coroutine, the universal regions, and the body's move data (for drop liveness).
pub struct TypeckInputs<'a> {
    pub normalized_inputs_and_output: &'a [TyId],
    pub universal_yield_resume: Option<(TyId, TyId)>,
    pub universals: &'a UniversalRegions,
    pub moves: &'a MoveData,
    /// `borrow_set.len() != 0`.
    pub has_loans: bool,
    /// The constraints so far: normalizing the signature (`free_region_relations::create`) comes first.
    pub constraints: MirTypeckRegionConstraints,
}

/// `type_check` (mod.rs:97).
pub fn type_check(tcx: &Tcx, prog: &Program, infcx: &mut dyn BorrowckTypeOps, body: &Body, inputs: TypeckInputs<'_>) -> MirTypeckResults {
    type_check_with_locations(tcx, prog, infcx, body, LocationMap::new(body), inputs)
}
pub fn type_check_with_locations(tcx: &Tcx, prog: &Program, infcx: &mut dyn BorrowckTypeOps,
    body: &Body, location_map: LocationMap, inputs: TypeckInputs<'_>) -> MirTypeckResults {
    type_check_with_phases::<false>(tcx, prog, infcx, body, location_map, inputs, None)
}

pub(super) fn type_check_with_phases<const PHASES: bool>(tcx: &Tcx, prog: &Program, infcx: &mut dyn BorrowckTypeOps,
    body: &Body, location_map: LocationMap, inputs: TypeckInputs<'_>, phases: Option<&NllPhaseNs>) -> MirTypeckResults {
    let walk_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.typeck_walk_ns);
    let mut typeck = TypeChecker {
        tcx, prog, infcx, last_span: Span::default(), body, promoted: &body.promoted, annotations: &body.user_type_annotations, defining: body.source.clone(),
        location_map, reported_errors: vec![],
        constraints: inputs.constraints,
        deferred_closure_requirements: vec![], errors: vec![], mir_bugs: vec![], tainted_by_errors: false,
    };
    typeck.check_user_type_annotations();
    typeck.visit_body(body);
    typeck.equate_inputs_and_outputs(inputs.normalized_inputs_and_output, inputs.universal_yield_resume);
    typeck.check_signature_annotation();
    drop(walk_timer);
    let mut polonius = PoloniusContext::default();
    let mut dropck_overflows = vec![];
    let live_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.liveness_ns);
    liveness::generate(liveness::LivenessCx { tcx, prog, infcx: &mut *typeck.infcx, body, moves: inputs.moves, universals: inputs.universals,
        locations: &typeck.location_map, has_loans: inputs.has_loans, constraints: &mut typeck.constraints, polonius: &mut polonius,
        overflows: &mut dropck_overflows });
    drop(live_timer);
    let mut tainted_by_errors = typeck.tainted_by_errors || !typeck.mir_bugs.is_empty() || !typeck.errors.is_empty();
    // A region error from type check clears the constraints that would only repeat it.
    if typeck.infcx.encountered_re_error() {
        typeck.constraints.outlives_constraints = Default::default();
        typeck.constraints.type_tests = Default::default();
        tainted_by_errors = true;
    }
    MirTypeckResults { constraints: typeck.constraints, deferred_closure_requirements: typeck.deferred_closure_requirements,
        polonius, dropck_overflows, errors: typeck.errors, mir_bugs: typeck.mir_bugs, tainted_by_errors }
}

/// The MIR type checker (mod.rs:224).
pub struct TypeChecker<'a> {
    tcx: &'a Tcx,
    prog: &'a Program,
    infcx: &'a mut dyn BorrowckTypeOps,
    last_span: Span,
    body: &'a Body,
    /// The root's promoted bodies (user type annotations are shared with them).
    promoted: &'a [Body],
    /// User type annotations are shared between the main MIR and the MIR of all of its promoted bodies.
    annotations: &'a [CanonicalUserTypeAnnotation],
    /// The defining body (the root, also while a promoted is checked).
    defining: MirSource,
    location_map: LocationMap,
    reported_errors: Vec<(TyId, Span)>,
    constraints: MirTypeckRegionConstraints,
    deferred_closure_requirements: Vec<DeferredClosureRequirement>,
    errors: Vec<BorrowckError>,
    mir_bugs: Vec<MirBug>,
    /// An error type was related (an earlier error was reported).
    tainted_by_errors: bool,
}

impl<'a> TypeChecker<'a> {
    fn mirbug(&mut self, message: String) {
        self.mir_bugs.push(MirBug { span: self.last_span, message });
    }
    /// The ground elision's mode (`RELAX_BORROWCK_ELIDE_GROUND`; a const thread-local read).
    #[inline(always)]
    fn elide(&self) -> ElideGround { elide_ground_mode() }
    fn effects(&self) -> Effects {
        let c = &self.constraints;
        Effects {
            counts: [c.outlives_constraints.len(), c.type_tests.len(), c.advisories.len(), c.universe_causes.len(),
                c.placeholder_index_to_region.len(), self.infcx.num_region_vars(), self.mir_bugs.len(), self.errors.len(),
                self.deferred_closure_requirements.len()],
            flags: [self.tainted_by_errors, self.infcx.encountered_re_error(), self.infcx.type_op_failed()],
            rollback: self.infcx.region_rollback_token(),
        }
    }
    /// Verify mode: the full path of an elided site (run since `before`) must have left nothing behind.
    fn check_elided(&self, before: Effects, site: &str, ty: TyId, location: Location) {
        #[cfg(test)]
        ELIDE_VERIFIED.with(|n| n.set(n.get() + 1));
        crate::borrowck::fast_path::ELIDE_SITES_VERIFIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let after = self.effects();
        if before == after { return; }
        // (counted: a panic here only leaves the body unchecked)
        crate::borrowck::fast_path::verify_fail(format!("elide-ground divergence at {site} ({location:?}, {:?}): {before:?} became {after:?}, of `{}` (flags {:?}) in {}",
            self.last_span, crate::typeck::ty_to_string(false, self.prog, self.tcx, ty), self.tcx.tys.flags(ty), self.prog.def_path(self.body.source.owner)));
    }
    fn is_user_variable(&self, l: Local) -> bool {
        let flags = self.body.local_decls.flags(l);
        flags.kind() == LocalKind::UserVar || flags.is_user_variable()
    }
    /// The category of a write to the return place of the defining body.
    fn return_category(&self) -> ConstraintCategory {
        match self.defining.kind {
            BodyKind::Static => ConstraintCategory::UseAsStatic,
            BodyKind::Const | BodyKind::InlineConst | BodyKind::AnonConst => ConstraintCategory::UseAsConst,
            _ => ConstraintCategory::Return(ReturnConstraint::Normal),
        }
    }

    /// Equate the inferred type and the annotated type for user type annotations.
    fn check_user_type_annotations(&mut self) {
        let body = self.body;
        for annotation in &body.user_type_annotations {
            let user = self.infcx.instantiate_canonical_user_type(annotation.span, &annotation.user_ty);
            self.infcx.ascribe_user_type(&mut self.constraints, annotation.inferred_ty, user, annotation.span);
        }
    }

    /// Try to relate `sub <: sup`.
    fn sub_types(&mut self, sub: TyId, sup: TyId, locations: Locations, category: ConstraintCategory) -> Result<(), NoSolution> {
        // The sup type is usually the "expected" type in diagnostics.
        self.relate_types(sup, V::Contra, sub, locations, category)
    }
    fn eq_types(&mut self, expected: TyId, found: TyId, locations: Locations, category: ConstraintCategory) -> Result<(), NoSolution> {
        self.relate_types(expected, V::Inv, found, locations, category)
    }

    fn relate_type_and_user_type(&mut self, a: TyId, v: V, user_ty: &UserTypeProjection, locations: Locations,
        category: ConstraintCategory) -> Result<(), NoSolution> {
        let annotated_type = self.annotations[user_ty.base.0 as usize].inferred_ty;
        let mut curr_projected_ty = PlaceTy::from_ty(annotated_type);
        for proj in &user_ty.projection {
            // The dummy local and types of a ProjectionKind are never read by projection_ty.
            curr_projected_ty = match *proj {
                UserTypeProjectionElem::Field(field) => {
                    let Some(ty) = self.infcx.field_ty(curr_projected_ty, field) else { return Err(NoSolution) };
                    PlaceTy::from_ty(self.infcx.normalize(&mut self.constraints, ty, locations))
                }
                UserTypeProjectionElem::Deref => curr_projected_ty.projection_ty(self.tcx, &PlaceElem::Deref).ok_or(NoSolution)?,
                UserTypeProjectionElem::Index => curr_projected_ty.projection_ty(self.tcx, &PlaceElem::Index(Local(0))).ok_or(NoSolution)?,
                UserTypeProjectionElem::ConstantIndex { offset, min_length, from_end } => {
                    let elem = PlaceElem::try_constant_index(offset, min_length, from_end).ok_or(NoSolution)?;
                    curr_projected_ty.projection_ty(self.tcx, &elem).ok_or(NoSolution)?
                }
                UserTypeProjectionElem::Subslice { from, to, from_end } => {
                    let elem = PlaceElem::try_subslice(from, to, from_end).ok_or(NoSolution)?;
                    curr_projected_ty.projection_ty(self.tcx, &elem).ok_or(NoSolution)?
                }
                UserTypeProjectionElem::Downcast(name, variant) =>
                    curr_projected_ty.projection_ty(self.tcx, &PlaceElem::Downcast(name, variant)).ok_or(NoSolution)?,
                // rustc: unreachable in a user type projection.
                UserTypeProjectionElem::OpaqueCast | UserTypeProjectionElem::Subtype => return Err(NoSolution),
            };
        }
        let ty = curr_projected_ty.ty;
        self.relate_types(ty, crate::types::variance::xform(v, V::Contra), a, locations, category)
    }

    /// Check a promoted body in this context and transfer its constraints to `location`.
    fn check_promoted(&mut self, promoted_body: &'a Body, location: Location) {
        let parent_body = std::mem::replace(&mut self.body, promoted_body);
        let parent_map = std::mem::replace(&mut self.location_map, LocationMap::new(promoted_body));
        let mut constraints = OutlivesConstraintSet::default();
        let mut liveness_constraints = LivenessValues::new(0, self.location_map.num_points());
        let mut deferred = vec![];
        let swap = |this: &mut Self, c: &mut OutlivesConstraintSet, l: &mut LivenessValues, d: &mut Vec<_>| {
            std::mem::swap(&mut this.constraints.outlives_constraints, c);
            std::mem::swap(&mut this.constraints.liveness_constraints, l);
            std::mem::swap(&mut this.deferred_closure_requirements, d);
        };
        swap(self, &mut constraints, &mut liveness_constraints, &mut deferred);
        self.infcx.enter_body(promoted_body);
        self.visit_body(promoted_body);
        self.infcx.leave_body();
        self.body = parent_body;
        self.location_map = parent_map;
        swap(self, &mut constraints, &mut liveness_constraints, &mut deferred);
        let locations = to_locations(location);
        let point = self.location_map.point(location);
        for mut constraint in constraints.iter() {
            constraint.location = Some(point);
            if let ConstraintCategory::Return(_) | ConstraintCategory::UseAsConst | ConstraintCategory::UseAsStatic = constraint.category {
                // "Returning" from a promoted is an assignment to a temporary.
                constraint.category = ConstraintCategory::Boring;
            }
            self.constraints.outlives_constraints.push(constraint);
        }
        // Nested bodies of the promoted are instantiated at this location; their returns stay returns.
        for mut requirement in deferred {
            requirement.locations = locations;
            self.deferred_closure_requirements.push(requirement);
        }
        for region in liveness_constraints.live_regions() {
            self.constraints.liveness_constraints.add_point(region, point);
        }
    }

    fn operand_ty(&self, op: &Operand) -> TyId {
        match op {
            Operand::Copy(place) | Operand::Move(place) => self.place_ty(place).ty,
            Operand::Constant(c) => self.const_ty(&self.body.arena[*c]),
            Operand::RuntimeChecks(_) => self.tcx.tys.bool_,
        }
    }
    /// `constant.const_.ty()` (mod.rs:1733): the type the constant is used at; for a promoted it is
    /// the use site's, not the promoted body's return type, which is related to it below.
    fn const_ty(&self, c: &ConstOperand) -> TyId { c.const_.ty(&self.tcx.tys) }
    fn place_ty(&self, place: &Place) -> PlaceTy {
        place.ty(self.body, self.tcx).expect("ill-formed MIR place")
    }
    /// rustc_middle mir/tcx.rs Rvalue::ty.
    fn rvalue_ty(&self, rv: &Rvalue) -> TyId {
        let tys = &self.tcx.tys;
        match rv {
            Rvalue::Use(op) | Rvalue::UnaryOp(UnOp::Not | UnOp::Neg, op) => self.operand_ty(op),
            Rvalue::Repeat(op, len) => match try_to_target_usize(&self.body.arena[*len]) {
                Some(n) => tys.intern(TyKind::Array(self.operand_ty(op), tys.const_usize(n))),
                None => self.infcx.rvalue_query_ty(self.body, rv),
            },
            Rvalue::Ref(region, kind, place) => {
                let r = tys.intern_region(RegionKind::ReVar(region.0));
                tys.intern(TyKind::Ref(matches!(kind, BorrowKind::Mut { .. }), self.place_ty(place).ty, r))
            }
            Rvalue::RawPtr(kind, place) => tys.intern(TyKind::Ptr(*kind == RawPtrKind::Mut, self.place_ty(place).ty)),
            Rvalue::Cast(_, _, ty) => *ty,
            Rvalue::BinaryOp(op, ops) => {
                let lhs = self.operand_ty(&ops.0);
                match op {
                    BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Ne | BinOp::Ge | BinOp::Gt => tys.bool_,
                    BinOp::AddWithOverflow | BinOp::SubWithOverflow | BinOp::MulWithOverflow => tys.intern(TyKind::Tuple(tys.mk_list(&[lhs, tys.bool_]))),
                    BinOp::Cmp => self.infcx.rvalue_query_ty(self.body, rv),
                    _ => lhs,
                }
            }
            Rvalue::CopyForDeref(place) => self.place_ty(place).ty,
            Rvalue::Aggregate(kind, ops) => match &self.body.arena[*kind] {
                AggregateKind::Array(ty) => tys.intern(TyKind::Array(*ty, tys.const_usize(ops.len() as u64))),
                AggregateKind::Tuple => tys.intern(TyKind::Tuple(tys.mk_list(&self.body.arena[*ops].iter().map(|op| self.operand_ty(op)).collect::<Vec<_>>()))),
                kind => self.infcx.aggregate_query_ty(kind),
            },
            Rvalue::ThreadLocalRef(_) | Rvalue::Discriminant(_) | Rvalue::UnaryOp(UnOp::PtrMetadata, _) => self.infcx.rvalue_query_ty(self.body, rv),
        }
    }

    /// `prove_wf(ty)` (category Boring) unless `ty` is ground and well formed with nothing to prove.
    fn prove_wf_unless_trivial(&mut self, ty: TyId, locations: Locations, location: Location, elide: ElideGround, site: &str) {
        if elide != ElideGround::Off && is_ground_region_free(&self.tcx.tys, ty) && is_trivially_wf_ground(self.tcx, self.prog, ty, 0) {
            if elide == ElideGround::Verify {
                let before = self.effects();
                self.infcx.prove_wf(&mut self.constraints, ty, locations, ConstraintCategory::Boring);
                self.check_elided(before, site, ty, location);
            }
            return;
        }
        self.infcx.prove_wf(&mut self.constraints, ty, locations, ConstraintCategory::Boring);
    }

    fn check_call_dest(&mut self, sig: &FnSig, destination: &Place, is_diverging: bool, term_location: Location) {
        if is_diverging {
            if !self.infcx.is_privately_uninhabited(self.tcx.tys.erase_regions(sig.output)) {
                self.mirbug(format!("call to non-diverging function {sig:?} w/o dest"));
            }
        } else {
            let dest_ty = self.place_ty(destination).ty;
            // a ground result written to a place of its own type: nothing to normalize or relate
            let elide = self.elide();
            if elide != ElideGround::Off && dest_ty == sig.output && is_ground_region_free(&self.tcx.tys, dest_ty) && !self.infcx.unsized_fn_params() {
                if elide == ElideGround::On { return; }
                let before = self.effects();
                self.relate_call_dest(sig, destination, dest_ty, term_location);
                return self.check_elided(before, "call destination", dest_ty, term_location);
            }
            self.relate_call_dest(sig, destination, dest_ty, term_location);
        }
    }

    /// The call's result related to its destination (normalized), the destination's sizedness.
    fn relate_call_dest(&mut self, sig: &FnSig, destination: &Place, dest_ty: TyId, term_location: Location) {
        let dest_ty = self.infcx.normalize(&mut self.constraints, dest_ty, to_locations(term_location));
        let category = match as_local(destination) {
            Some(Local(0)) => self.return_category(),
            Some(l) if !self.is_user_variable(l) => ConstraintCategory::Boring,
            // The return type of a call is interesting for diagnostics.
            _ => ConstraintCategory::Assignment,
        };
        if let Err(terr) = self.sub_types(sig.output, dest_ty, to_locations(term_location), category) {
            self.mirbug(format!("call dest mismatch ({dest_ty:?} <- {:?}): {terr:?}", sig.output));
        }
        // Without unsized_fn_params this is visit_local_decl's check.
        if self.infcx.unsized_fn_params() {
            let span = source_info(self.body, term_location).span;
            self.ensure_place_sized(dest_ty, span);
        }
    }

    fn check_call_inputs(&mut self, func: &Operand, sig: &FnSig, args: &[Operand], term_location: Location, call_source: CallSource) {
        if args.len() < sig.inputs.len() || (args.len() > sig.inputs.len() && !sig.header.c_variadic) {
            self.mirbug(format!("call to {sig:?} with wrong # of args"));
        }
        let func_ty = self.operand_ty(func);
        if let TyKind::FnDef(def, ..) = *self.tcx.tys.kind(func_ty) {
            // Some SIMD intrinsics need a particular argument to be a constant.
            if let Some((idx, _name)) = self.infcx.simd_const_arg(def) {
                if !matches!(args.get(idx), Some(Operand::Constant(_))) {
                    let span = source_info(self.body, term_location).span;
                    self.errors.push(BorrowckError::new(ErrorKind::SimdIntrinsicArgConst, span));
                }
            }
        }
        let elide = self.elide();
        let mut category = None;
        for (n, (&fn_arg, op_arg)) in sig.inputs.iter().zip(args).enumerate() {
            let op_arg_ty = self.operand_ty(op_arg);
            // a ground argument of the parameter's own type: nothing to normalize or relate
            let ground = elide != ElideGround::Off && op_arg_ty == fn_arg && is_ground_region_free(&self.tcx.tys, op_arg_ty);
            if ground && elide == ElideGround::On { continue; }
            let before = ground.then(|| self.effects());
            let op_arg_ty = self.infcx.normalize(&mut self.constraints, op_arg_ty, to_locations(term_location));
            let category = *category.get_or_insert_with(|| if from_hir_call(call_source) {
                ConstraintCategory::CallArgument(Some(self.tcx.tys.erase_regions(func_ty)))
            } else {
                ConstraintCategory::Boring
            });
            if let Err(terr) = self.sub_types(op_arg_ty, fn_arg, to_locations(term_location), category) {
                self.mirbug(format!("bad arg #{n:?} ({fn_arg:?} <- {op_arg_ty:?}): {terr:?}"));
            }
            if let Some(before) = before { self.check_elided(before, "call argument", fn_arg, term_location); }
        }
    }

    fn check_iscleanup(&mut self, block_data: &BasicBlockData) {
        let is_cleanup = block_data.is_cleanup;
        let Some(term) = &block_data.terminator else { return };
        let arena = &self.body.arena;
        match &term.kind {
            TerminatorKind::Goto { target } => self.assert_iscleanup(*target, is_cleanup),
            TerminatorKind::SwitchInt { targets, .. } => {
                let targets = &arena[*targets];
                for &target in arena[targets.targets].iter().chain([&targets.otherwise]) { self.assert_iscleanup(target, is_cleanup); }
            }
            TerminatorKind::UnwindResume => if !is_cleanup { self.mirbug("resume on non-cleanup block!".into()) },
            TerminatorKind::UnwindTerminate(_) => if !is_cleanup { self.mirbug("terminate on non-cleanup block!".into()) },
            TerminatorKind::Return => if is_cleanup { self.mirbug("return on cleanup block".into()) },
            TerminatorKind::TailCall(_) => if is_cleanup { self.mirbug("tailcall on cleanup block".into()) },
            TerminatorKind::CoroutineDrop => if is_cleanup { self.mirbug("coroutine_drop in cleanup block".into()) },
            TerminatorKind::Yield(id) => {
                let YieldTerm { resume, drop, .. } = &arena[*id];
                if is_cleanup { self.mirbug("yield in cleanup block".into()) }
                self.assert_iscleanup(*resume, is_cleanup);
                if let Some(drop) = drop { self.assert_iscleanup(*drop, is_cleanup); }
            }
            TerminatorKind::Unreachable => {}
            TerminatorKind::Drop(_) | TerminatorKind::Assert(_) => {
                let (target, unwind) = match term.kind {
                    TerminatorKind::Drop(id) => (arena[id].target, arena[id].unwind),
                    TerminatorKind::Assert(id) => (arena[id].target, arena[id].unwind),
                    _ => unreachable!(),
                };
                self.assert_iscleanup(target, is_cleanup);
                self.assert_iscleanup_unwind(unwind, is_cleanup);
            }
            TerminatorKind::Call(id) => {
                let CallTerm { target, unwind, .. } = &arena[*id];
                if let Some(target) = target { self.assert_iscleanup(*target, is_cleanup); }
                self.assert_iscleanup_unwind(*unwind, is_cleanup);
            }
            TerminatorKind::FalseEdge { real_target, imaginary_target } => {
                self.assert_iscleanup(*real_target, is_cleanup);
                self.assert_iscleanup(*imaginary_target, is_cleanup);
            }
            TerminatorKind::FalseUnwind { real_target, unwind } => {
                self.assert_iscleanup(*real_target, is_cleanup);
                self.assert_iscleanup_unwind(*unwind, is_cleanup);
            }
            // Its targets are not represented; visit_terminator already reported it.
            TerminatorKind::InlineAsm(_) => {}
        }
    }
    fn assert_iscleanup(&mut self, bb: BasicBlock, iscleanuppad: bool) {
        if self.body.basic_blocks[bb.0 as usize].is_cleanup != iscleanuppad {
            self.mirbug(format!("cleanuppad mismatch: {bb:?} should be {iscleanuppad:?}"));
        }
    }
    fn assert_iscleanup_unwind(&mut self, unwind: UnwindAction, is_cleanup: bool) {
        match unwind {
            UnwindAction::Cleanup(unwind) => {
                if is_cleanup { self.mirbug("unwind on cleanup block".into()) }
                self.assert_iscleanup(unwind, true);
            }
            UnwindAction::Continue => if is_cleanup { self.mirbug("unwind on cleanup block".into()) },
            UnwindAction::Unreachable | UnwindAction::Terminate(_) => {}
        }
    }

    fn ensure_place_sized(&mut self, ty: TyId, span: Span) {
        // Sized does not depend on regions.
        let erased_ty = self.tcx.tys.erase_regions(ty);
        if !self.infcx.type_is_sized_modulo_regions(erased_ty) && !self.reported_errors.contains(&(ty, span)) {
            // Every unsized rvalue evaluates through a temp, return slot or local.
            self.reported_errors.push((ty, span));
            self.errors.push(BorrowckError::new(ErrorKind::UnsizedMove, span));
        }
    }

    /// If this rvalue supports a user-given type annotation, return it.
    fn rvalue_user_ty(&self, rvalue: &Rvalue) -> Option<UserTypeAnnotationIndex> {
        match rvalue {
            Rvalue::Aggregate(kind, _) => match &self.body.arena[*kind] {
                AggregateKind::Adt(_, _, _, user_ty, _) => *user_ty,
                _ => None,
            },
            _ => None,
        }
    }

    fn check_aggregate_rvalue(&mut self, kind: &AggregateKind, operands: &[Operand], location: Location) {
        self.prove_aggregate_predicates(kind, location);
        match kind {
            // A tuple's field types are its operands' types.
            AggregateKind::Tuple => return,
            AggregateKind::RawPtr(..) => {
                self.mirbug("RawPtr should only be in runtime MIR".into());
                return;
            }
            _ => {}
        }
        for (i, operand) in operands.iter().enumerate() {
            let field_ty = match kind {
                AggregateKind::Array(ty) => Ok(*ty),
                _ => self.infcx.aggregate_field_ty(&mut self.constraints, kind, FieldIdx(i as u32), location),
            };
            let field_ty = match field_ty {
                Ok(ty) => ty,
                Err(field_count) => {
                    self.mirbug(format!("accessed field #{i} but variant only has {field_count}"));
                    continue;
                }
            };
            let operand_ty = self.operand_ty(operand);
            // a ground operand of the field's own type: nothing to normalize or relate
            let elide = self.elide();
            let ground = elide != ElideGround::Off && operand_ty == field_ty && is_ground_region_free(&self.tcx.tys, operand_ty);
            if ground && elide == ElideGround::On { continue; }
            let before = ground.then(|| self.effects());
            let operand_ty = self.infcx.normalize(&mut self.constraints, operand_ty, to_locations(location));
            if let Err(terr) = self.sub_types(operand_ty, field_ty, to_locations(location), ConstraintCategory::Boring) {
                self.mirbug(format!("{operand_ty:?} is not a subtype of {field_ty:?}: {terr:?}"));
            }
            if let Some(before) = before { self.check_elided(before, "aggregate field", field_ty, location); }
        }
    }

    /// Constraints of a borrow `&'a P` at `location`: reborrowing through a
    /// reference requires its region to outlive the borrow's.
    fn add_reborrow_constraint(&mut self, location: Location, borrow_region: Region, borrowed_place: &Place) {
        let category = match crate::borrowck::path_utils::is_upvar_field_projection(self.tcx, self.body, borrowed_place) {
            Some(field) => ConstraintCategory::ClosureUpvar(field),
            None => ConstraintCategory::Boring,
        };
        let point = self.location_map.point(location);
        let span = source_info(self.body, location).span;
        // (only a dereference constrains: the bases are typed up to the outermost one)
        if !self.body.arena.projs.is_indirect(borrowed_place.proj) { return; }
        let body = self.body;
        let elems = body.arena.projs.elems(borrowed_place.proj);
        let Some(last_deref) = elems.iter().rposition(|elem| *elem == PlaceElem::Deref) else { return };
        let bases = self.projection_bases(borrowed_place, last_deref + 1);
        for i in (0..=last_deref).rev() {
            if elems[i] != PlaceElem::Deref { continue; }
            let base_ty = bases.as_slice()[i].ty;
            match *self.tcx.tys.kind(base_ty) {
                TyKind::Ref(mutbl, _, ref_region) => {
                    let sup = self.infcx.to_region_vid(ref_region);
                    self.constraints.outlives_constraints.push(OutlivesConstraint {
                        sup, sub: borrow_region.0 as RegionVid, location: Some(point), span, category, from_closure: false,
                    });
                    // A shared reference need not stay valid for the whole borrow;
                    // a mutable one must, or `&mut *x` could clone `&mut T` out of `&&mut T`.
                    if !mutbl { break; }
                }
                // Deref of a raw pointer is guaranteed valid.
                TyKind::Ptr(..) => break,
                // Deref of Box needs the base to be valid: propagate.
                TyKind::Adt(def, ..) if self.tcx.adts.get(&def).is_some_and(|a| a.is_box()) => {}
                _ => self.mirbug(format!("unexpected deref ty {base_ty:?} in {borrowed_place:?}")),
            }
        }
    }

    /// The type each of the first `count` projections of `place` applies to: `[i]` is the type of
    /// `place.local` projected by `projection[..i]`. One forward pass, on the stack for the usual depth.
    fn projection_bases(&self, place: &Place, count: usize) -> ProjectionBases {
        let mut ty = PlaceTy::from_ty(self.body.local_decls.ty(place.local));
        assert!(self.tcx.tys.contains(ty.ty), "ill-formed MIR place");
        let mut bases = if count <= 8 { ProjectionBases::Stack([ty; 8], count) } else { ProjectionBases::Heap(Vec::with_capacity(count)) };
        for (i, elem) in self.body.arena.projs.elems(place.proj)[..count].iter().enumerate() {
            match &mut bases { ProjectionBases::Stack(tys, _) => tys[i] = ty, ProjectionBases::Heap(tys) => tys.push(ty) }
            if i + 1 < count { ty = ty.projection_ty(self.tcx, elem).expect("ill-formed MIR place"); }
        }
        bases
    }

    fn prove_aggregate_predicates(&mut self, kind: &AggregateKind, location: Location) {
        let (owner, args) = match kind {
            AggregateKind::Adt(def, _, args, _, _) => {
                // (an ADT without where-clauses, the usual one, has nothing to instantiate or prove)
                if !self.infcx.has_no_clauses(ClauseOwner::Def(*def)) {
                    self.infcx.normalize_and_prove_instantiated_clauses(&mut self.constraints, ClauseOwner::Def(*def), self.tcx.tys.list(*args), to_locations(location));
                }
                return;
            }
            // Closures carry requirements on the free regions of their creator, like where
            // clauses on the closure struct; they are checked here where it is instantiated.
            AggregateKind::Closure(id, args) | AggregateKind::CoroutineClosure(id, args) => (ClauseOwner::Closure(*id), self.prove_closure_bounds(ClauseOwner::Closure(*id), self.tcx.tys.list(*args), location)),
            AggregateKind::Coroutine(id, args) => (ClauseOwner::Coroutine(*id), self.prove_closure_bounds(ClauseOwner::Coroutine(*id), self.tcx.tys.list(*args), location)),
            AggregateKind::Array(_) | AggregateKind::Tuple | AggregateKind::RawPtr(..) => return,
        };
        self.infcx.normalize_and_prove_instantiated_clauses(&mut self.constraints, owner, &args, to_locations(location));
    }

    fn prove_closure_bounds(&mut self, def: ClauseOwner, args: &[GenericArg], location: Location) -> Vec<GenericArg> {
        // Propagated requirements are applied once the nested body has been checked.
        self.deferred_closure_requirements.push(DeferredClosureRequirement { def, args: args.to_vec(), locations: to_locations(location) });
        // Equate closure args to regions inherited from the typeck root (#98589).
        let (typeck_root_args, parent_args) = self.infcx.closure_parent_args(def, args);
        assert_eq!(typeck_root_args.len(), parent_args.len());
        if self.eq_args(&typeck_root_args, &parent_args, to_locations(location), ConstraintCategory::BoringNoLocation).is_err() {
            self.mirbug(format!("could not relate closure to parent {typeck_root_args:?} != {parent_args:?}"));
        }
        args.to_vec()
    }

    fn check_cast(&mut self, cast_kind: CastKind, op: &Operand, ty: TyId, location: Location) {
        let tcx = self.tcx;
        let tys = &tcx.tys;
        let cast = |implicit: bool| ConstraintCategory::Cast { is_raw_ptr_dyn_type_cast: false, is_implicit_coercion: implicit, unsize_to: None };
        let locations = to_locations(location);
        let ty_from = self.operand_ty(op);
        match cast_kind {
            CastKind::PointerCoercion(PointerCoercion::ReifyFnPointer(_), source) => {
                let implicit = source == CoercionSource::Implicit;
                let Some(mut src_sig) = self.fn_sig(ty_from) else { return self.mirbug(format!("reify of non-function {ty_from:?}")) };
                // Target safety: a safe fn item may be reified to an unsafe fn pointer.
                let TyKind::FnPtr(_, _, target_hdr, _) = *tys.kind(ty) else { return self.mirbug(format!("reify to {ty:?}")) };
                // type_check/mod.rs:1047-1057: a safe #[target_feature] fn item is safe where
                // the body has its features
                if let TyKind::FnDef(def_id, _, _) = *tys.kind(ty_from) {
                    if tcx.fn_item_sig(self.prog, def_id).is_some_and(|s| s.safe_target_features())
                        && target_hdr.safety == Safety::Safe
                        && tcx.adjust_target_feature_sig(self.prog, def_id, self.body.source.owner) {
                        src_sig.sig.header.safety = Safety::Safe;
                    }
                }
                if src_sig.sig.header.safety == Safety::Safe && target_hdr.safety == Safety::Unsafe {
                    src_sig.sig.header.safety = Safety::Unsafe;
                }
                // The fn item's signature is not WF-checked through the FnDef type, and reifying it to a
                // pointer throws away the bounds its body assumes: the target's binder is opened with
                // placeholders (assuming its inputs and output well formed), the source's with fresh
                // variables, and the instantiated source signature is proven well formed, unnormalized and
                // normalized (`binder_scope`; rustc issue 25860, its non-higher-ranked case rustc's #129021).
                let mut scope = self.open_binder_scope();
                let target = self.enter_fn_ptr_binder(&mut scope, ty, locations, cast(implicit));
                let sig = self.instantiate_with_fresh_vars(&src_sig);
                let src_ty = mk_fn_ptr(self.tcx, &sig, 0);
                self.infcx.prove_wf(&mut self.constraints, src_ty, locations, cast(implicit));
                let normalized = self.infcx.normalize(&mut self.constraints, src_ty, locations);
                if normalized != src_ty { self.infcx.prove_wf(&mut self.constraints, normalized, locations, cast(implicit)); }
                if let Err(terr) = self.sub_types(normalized, target, locations, cast(implicit)) {
                    self.mirbug(format!("equating {normalized:?} with {ty:?} yields {terr:?}"));
                }
                self.close_binder_scope(scope);
            }
            CastKind::PointerCoercion(PointerCoercion::ClosureFnPointer(_), source) => {
                // Relax closure types carry their un-tupled signature as a FnPtr.
                let TyKind::Closure(_, _, crate::types::ClosureArgs { closure_sig_as_fn_ptr_ty: sig, .. }) = *tys.kind(ty_from) else { return self.mirbug(format!("closure cast of {ty_from:?}")) };
                let TyKind::FnPtr(inputs, output, header, n) = tys.kind(sig).clone() else { return self.mirbug(format!("closure signature {sig:?}")) };
                // signature_unclosure: the target pointer's safety (nightly's payload) is the target type's.
                let safety = match tys.kind(ty) { TyKind::FnPtr(_, _, h, _) => h.safety, _ => header.safety };
                let ty_fn_ptr_from = tys.intern(TyKind::FnPtr(inputs, output, FnHeader { safety, ..FnHeader::RUST }, n));
                if let Err(terr) = self.sub_types(ty_fn_ptr_from, ty, locations, cast(source == CoercionSource::Implicit)) {
                    self.mirbug(format!("equating {ty_fn_ptr_from:?} with {ty:?} yields {terr:?}"));
                }
            }
            CastKind::PointerCoercion(PointerCoercion::UnsafeFnPointer, source) => {
                let Some(sig) = self.fn_sig(ty_from) else { return self.mirbug(format!("unsafe fn cast of {ty_from:?}")) };
                // The fn_sig query may hold unnormalized types.
                let fn_ptr = self.infcx.normalize(&mut self.constraints, mk_fn_ptr(self.tcx, &sig.sig, sig.bound_regions), locations);
                let TyKind::FnPtr(inputs, output, header, n) = tys.kind(fn_ptr).clone() else { return self.mirbug(format!("normalized signature {fn_ptr:?}")) };
                let ty_fn_ptr_from = tys.intern(TyKind::FnPtr(inputs, output, FnHeader { safety: Safety::Unsafe, ..header }, n));
                if let Err(terr) = self.sub_types(ty_fn_ptr_from, ty, locations, cast(source == CoercionSource::Implicit)) {
                    self.mirbug(format!("equating {ty_fn_ptr_from:?} with {ty:?} yields {terr:?}"));
                }
            }
            CastKind::PointerCoercion(PointerCoercion::Unsize, source) => {
                let unsize_to = erase_region_vars(self.tcx, ty);
                self.infcx.prove_trait_ref(&mut self.constraints, LangItem::CoerceUnsized, &[GenericArg::Type(ty_from), GenericArg::Type(ty)], locations,
                    ConstraintCategory::Cast { is_raw_ptr_dyn_type_cast: false, is_implicit_coercion: source == CoercionSource::Implicit, unsize_to: Some(unsize_to) });
            }
            CastKind::PointerCoercion(PointerCoercion::MutToConstPointer, source) => {
                let TyKind::Ptr(true, from) = *tys.kind(ty_from) else { return self.mirbug(format!("unexpected base type for cast {ty:?}")) };
                let TyKind::Ptr(false, to) = *tys.kind(ty) else { return self.mirbug(format!("unexpected target type for cast {ty:?}")) };
                if let Err(terr) = self.sub_types(from, to, locations, cast(source == CoercionSource::Implicit)) {
                    self.mirbug(format!("relating {from:?} with {to:?} yields {terr:?}"));
                }
            }
            CastKind::PointerCoercion(PointerCoercion::ArrayToPointer, source) => {
                let Some((elem, from_mut)) = (match *tys.kind(ty_from) {
                    TyKind::Ptr(m, array) => match *tys.kind(array) { TyKind::Array(elem, _) => Some((elem, m)), _ => None },
                    _ => None,
                }) else { return self.mirbug(format!("ArrayToPointer cast from unexpected type {ty_from:?}")) };
                let TyKind::Ptr(to_mut, to) = *tys.kind(ty) else { return self.mirbug(format!("ArrayToPointer cast to unexpected type {ty:?}")) };
                if to_mut && !from_mut { return self.mirbug(format!("ArrayToPointer cast from const {ty:?} to mut {to:?}")); }
                if let Err(terr) = self.sub_types(elem, to, locations, cast(source == CoercionSource::Implicit)) {
                    self.mirbug(format!("relating {elem:?} with {to:?} yields {terr:?}"));
                }
            }
            CastKind::PointerExposeProvenance => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Ptr(_) | CastTy::FnPtr), Some(CastTy::Int(IntLike::Int)))) {
                self.mirbug(format!("Invalid PointerExposeProvenance cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::PointerWithExposedProvenance => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Int(IntLike::Int)), Some(CastTy::Ptr(_)))) {
                self.mirbug(format!("Invalid PointerWithExposedProvenance cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::IntToInt => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Int(_)), Some(CastTy::Int(_)))) {
                self.mirbug(format!("Invalid IntToInt cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::IntToFloat => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Int(IntLike::Int)), Some(CastTy::Float))) {
                self.mirbug(format!("Invalid IntToFloat cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::FloatToInt => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Float), Some(CastTy::Int(IntLike::Int)))) {
                self.mirbug(format!("Invalid FloatToInt cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::FloatToFloat => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::Float), Some(CastTy::Float))) {
                self.mirbug(format!("Invalid FloatToFloat cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::FnPtrToPtr => if !matches!((self.cast_ty(ty_from), self.cast_ty(ty)), (Some(CastTy::FnPtr), Some(CastTy::Ptr(_)))) {
                self.mirbug(format!("Invalid FnPtrToPtr cast {ty_from:?} -> {ty:?}"));
            },
            CastKind::PtrToPtr => {
                let (Some(CastTy::Ptr(src)), Some(CastTy::Ptr(dst))) = (self.cast_ty(ty_from), self.cast_ty(ty)) else {
                    return self.mirbug(format!("Invalid PtrToPtr cast {ty_from:?} -> {ty:?}"));
                };
                if self.infcx.type_is_sized_modulo_regions(dst) {
                    // Wide to thin pointer cast; may occur in an environment with impossible clauses.
                    self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Sized, &[GenericArg::Type(dst)], locations, cast(true));
                } else {
                    let src_tail = self.infcx.struct_tail(&mut self.constraints, src, location);
                    let dst_tail = self.infcx.struct_tail(&mut self.constraints, dst, location);
                    if let (TyKind::Dyn(..), TyKind::Dyn(..)) = (tys.kind(src_tail), tys.kind(dst_tail)) {
                        // Relax trait objects always have a principal (tcx rejects `dyn Send`), so this
                        // is nightly's (Some, Some) arm: trait arguments are invariant, only the
                        // object lifetime is subtyped (#136702). Auto traits are hir typeck's.
                        let src_obj = without_auto_traits(self.tcx, src_tail);
                        let dst_obj = without_auto_traits(self.tcx, dst_tail);
                        let category = ConstraintCategory::Cast { is_raw_ptr_dyn_type_cast: true, is_implicit_coercion: false, unsize_to: None };
                        if let Err(terr) = self.sub_types(src_obj, dst_obj, locations, category) {
                            self.mirbug(format!("dyn pointer cast {src_obj:?} -> {dst_obj:?}: {terr:?}"));
                        }
                    }
                }
            }
            // Pattern types are not represented, so no Transmute is permitted in analysis MIR.
            CastKind::Transmute => self.mirbug(format!("Unexpected CastKind::Transmute {ty_from:?} -> {ty:?}, which is not permitted in Analysis MIR")),
        }
    }

    fn cast_ty(&self, t: TyId) -> Option<CastTy> {
        Some(match self.tcx.tys.kind(t) {
            TyKind::Int(_) => CastTy::Int(IntLike::Int),
            TyKind::Bool | TyKind::Char => CastTy::Int(IntLike::Other),
            TyKind::Adt(def, ..) if self.tcx.adts.get(def).is_some_and(|a| a.is_enum && a.variants.iter().all(|v| v.fields.is_empty())) => CastTy::Int(IntLike::Other),
            TyKind::Float(_) => CastTy::Float,
            TyKind::FnPtr(..) => CastTy::FnPtr,
            TyKind::Ptr(_, t) => CastTy::Ptr(*t),
            _ => return None,
        })
    }

    /// `func_ty.fn_sig(tcx)` for FnDef and FnPtr.
    fn fn_sig(&self, func_ty: TyId) -> Option<PolyFnSig> {
        match self.tcx.tys.kind(func_ty) {
            TyKind::FnPtr(inputs, output, header, n) => Some(PolyFnSig { sig: FnSig { inputs: self.tcx.tys.list(*inputs).to_vec(), output: *output, header: *header }, bound_regions: *n }),
            TyKind::FnDef(def, args, regions) => Some(self.infcx.fn_def_sig(*def, self.tcx.tys.list(*args), *regions)),
            _ => None,
        }
    }
    /// `instantiate_binder_with_fresh_vars(HigherRankedType)`.
    fn instantiate_with_fresh_vars(&mut self, sig: &PolyFnSig) -> FnSig {
        let tcx = self.tcx;
        let tys = &tcx.tys;
        let infcx = &mut *self.infcx;
        let universe = infcx.universe();
        let mut replacer = BoundVarReplacer::new(|_| infcx.next_nll_region_var(NllRegionVariableOrigin::Existential, universe),
            |b| panic!("unexpected bound type {b:?} in a fn signature"));
        FnSig { inputs: sig.sig.inputs.iter().map(|&t| replacer.instantiate(tys, t)).collect(),
            output: replacer.instantiate(tys, sig.sig.output), header: sig.sig.header }
    }
}

impl<'a> TypeChecker<'a> {
    fn visit_body_checked(&mut self, body: &'a Body) {
        for i in 0..body.local_decls.len() {
            self.check_local_decl(Local(i as u32), &body.local_decls);
        }
        for i in 0..body.local_decls.len() {
            self.prove_local_wf(Local(i as u32), &body.local_decls);
        }
        for (b, block_data) in body.basic_blocks.iter().enumerate() {
            let mut location = Location { block: BasicBlock(b as u32), statement_index: 0 };
            for stmt in &block_data.statements {
                self.check_statement(stmt, location);
                location.statement_index += 1;
            }
            if let Some(term) = &block_data.terminator { self.check_terminator(term, location); }
            self.check_iscleanup(block_data);
        }
    }

    /// An assignment's relation: both sides normalized, the rvalue's type a subtype of the place's.
    /// Returns the normalized (place, rvalue) types.
    fn relate_assignment(&mut self, place: &Place, place_ty: TyId, rv_ty: TyId, location: Location) -> (TyId, TyId) {
        // Assignments to temporaries are lowering artifacts, not user-caused.
        let category = match as_local(place) {
            Some(Local(0)) => self.return_category(),
            Some(l) if matches!(self.body.local_decls.local_info(l), LocalInfo::AggregateTemp) => ConstraintCategory::Usage,
            Some(l) if !self.is_user_variable(l) => ConstraintCategory::Boring,
            _ => ConstraintCategory::Assignment,
        };
        let place_ty = self.infcx.normalize(&mut self.constraints, place_ty, to_locations(location));
        let rv_ty = self.infcx.normalize(&mut self.constraints, rv_ty, to_locations(location));
        if let Err(terr) = self.sub_types(rv_ty, place_ty, to_locations(location), category) {
            self.mirbug(format!("bad assignment ({place_ty:?} = {rv_ty:?}): {terr:?}"));
        }
        (place_ty, rv_ty)
    }

    fn check_statement(&mut self, stmt: &Statement, location: Location) {
        let body = self.body;
        self.super_statement(&body.arena, stmt, location);
        match &stmt.kind {
            StatementKind::Assign(place, rv) => {
                let rv = &body.arena[*rv];
                let place_ty = self.place_ty(place).ty;
                let rv_ty = self.rvalue_ty(rv);
                // A ground value assigned to a place of its own type: nothing to normalize or relate.
                // Sizedness is still proven unless the type is trivially sized (`*p = ..` of `str`).
                let elide = self.elide();
                if elide != ElideGround::Off && place_ty == rv_ty && is_ground_region_free(&self.tcx.tys, place_ty) && self.rvalue_user_ty(rv).is_none() {
                    let prove_sized = !self.infcx.unsized_fn_params();
                    let skip_sized = prove_sized && is_trivially_sized_ground(self.tcx, place_ty, 0);
                    if elide == ElideGround::Verify {
                        let before = self.effects();
                        self.relate_assignment(place, place_ty, rv_ty, location);
                        if skip_sized {
                            self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Sized, &[GenericArg::Type(place_ty)], to_locations(location), ConstraintCategory::SizedBound);
                        }
                        self.check_elided(before, "assignment", place_ty, location);
                    }
                    if prove_sized && !skip_sized {
                        self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Sized, &[GenericArg::Type(place_ty)], to_locations(location), ConstraintCategory::SizedBound);
                    }
                    return;
                }
                let (place_ty, rv_ty) = self.relate_assignment(place, place_ty, rv_ty, location);
                        if let Some(index) = self.rvalue_user_ty(rv) {
                    if let Err(terr) = self.relate_type_and_user_type(rv_ty, V::Inv, &UserTypeProjection { base: index, projection: vec![] },
                        to_locations(location), ConstraintCategory::TypeAnnotation(AnnotationSource::GenericArg)) {
                        self.mirbug(format!("bad user type on rvalue ({index:?} = {rv_ty:?}): {terr:?}"));
                    }
                }
                if !self.infcx.unsized_fn_params() {
                    self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Sized, &[GenericArg::Type(place_ty)], to_locations(location), ConstraintCategory::SizedBound);
                }
            }
            StatementKind::AscribeUserType(place, projection, variance) => {
                let projection = &body.arena[*projection];
                let place_ty = self.place_ty(place).ty;
                if let Err(terr) = self.relate_type_and_user_type(place_ty, mir_variance(*variance), projection,
                    Locations::All(stmt.source_info.span), ConstraintCategory::TypeAnnotation(AnnotationSource::Ascription)) {
                    self.mirbug(format!("bad type assert ({place_ty:?} <: {:?} with projections {:?}): {terr:?}", projection.base, projection.projection));
                }
            }
            StatementKind::Intrinsic(NonDivergingIntrinsic::Assume(..)) | StatementKind::FakeRead(..) | StatementKind::StorageLive(..)
            | StatementKind::StorageDead(..) | StatementKind::ConstEvalCounter | StatementKind::PlaceMention(..) | StatementKind::Nop
            | StatementKind::BackwardIncompatibleDropHint { .. } => {}
            StatementKind::Intrinsic(NonDivergingIntrinsic::CopyNonOverlapping(_)) | StatementKind::SetDiscriminant { .. } => {
                self.mirbug("Statement not allowed in this MIR phase".into());
            }
        }
    }

    fn check_terminator(&mut self, term: &Terminator, term_location: Location) {
        let body = self.body;
        self.super_terminator(&body.arena, term, term_location);
        let tcx = self.tcx;
        let tys = &tcx.tys;
        match &term.kind {
            TerminatorKind::Goto { .. } | TerminatorKind::UnwindResume | TerminatorKind::UnwindTerminate(_)
            | TerminatorKind::Return | TerminatorKind::CoroutineDrop | TerminatorKind::Unreachable
            | TerminatorKind::Drop(_) | TerminatorKind::FalseEdge { .. } | TerminatorKind::FalseUnwind { .. } => {}
            // Operands are not represented; nothing may be accepted unchecked.
            TerminatorKind::InlineAsm(_) => self.mirbug("inline assembly operands are not represented in MIR".into()),
            TerminatorKind::SwitchInt { discr, .. } => {
                let switch_ty = self.operand_ty(discr);
                if !matches!(tys.kind(switch_ty), TyKind::Int(_) | TyKind::Char | TyKind::Bool) {
                    self.mirbug(format!("bad SwitchInt discr ty {switch_ty:?}"));
                }
            }
            TerminatorKind::Call(_) | TerminatorKind::TailCall(_) => {
                let (func, args) = term.callee(&body.arena).expect("a call");
                let (call_source, destination, is_diverging) = match term.kind.as_call(&body.arena) {
                    Some(call) => (call.call_source, call.destination, call.target.is_none()),
                    None => (CallSource::Normal, Place::local(Local(0)), false),
                };
                let func_ty = self.operand_ty(func);
                let Some(sig) = self.fn_sig(func_ty) else { return self.mirbug(format!("call to non-function {func_ty:?}")) };
                let elide = self.elide();
                let locations = to_locations(term_location);
                // Late-bound regions become fresh region variables, live at the call.
                let mut late_bound = vec![];
                // (a signature without bound variables is its own instantiation)
                let unbound = elide != ElideGround::Off && sig.bound_regions == 0
                    && sig.sig.inputs.iter().chain([&sig.sig.output]).all(|&t| !tys.flags(t).intersects(crate::types::TypeFlags::HAS_BOUND_VARS));
                let unnormalized_sig = if unbound && elide == ElideGround::On { sig.sig } else {
                    let infcx = &mut *self.infcx;
                    let universe = infcx.universe();
                    let mut replacer = BoundVarReplacer::new(|_| {
                        let r = infcx.next_nll_region_var(NllRegionVariableOrigin::Existential, universe);
                        late_bound.push(r);
                        r
                    }, |b| panic!("unexpected bound type {b:?} in a fn signature"));
                    let instantiated = FnSig { inputs: sig.sig.inputs.iter().map(|&t| replacer.instantiate(tys, t)).collect(),
                        output: replacer.instantiate(tys, sig.sig.output), header: sig.sig.header };
                    if unbound {
                        assert!(late_bound.is_empty() && instantiated == sig.sig, "elide-ground divergence at the call's binder ({term_location:?}): {:?} became {instantiated:?}", sig.sig);
                    }
                    instantiated
                };
                // WF of the signature before normalization: `<&'a &'b () as Trait>::Assoc`
                // normalizes away its `'b: 'a` bound (#91068). (A ground type well formed with nothing
                // to prove is skipped.)
                for &ty in unnormalized_sig.inputs.iter().chain([&unnormalized_sig.output]) {
                    self.prove_wf_unless_trivial(ty, locations, term_location, elide, "call signature WF");
                }
                // (a signature without aliases is its own normalization)
                let unaliased = elide != ElideGround::Off && unnormalized_sig.inputs.iter().chain([&unnormalized_sig.output])
                    .all(|&t| !tys.flags(t).intersects(crate::types::TypeFlags::HAS_ALIAS | crate::types::TypeFlags::HAS_TY_PROJECTION | crate::types::TypeFlags::HAS_TY_OPAQUE));
                let sig = if unaliased && elide == ElideGround::On { unnormalized_sig } else {
                    let before = (unaliased && elide == ElideGround::Verify).then(|| self.effects());
                    let Ok(sig) = self.infcx.deeply_normalize_sig(&mut self.constraints, &unnormalized_sig, term_location) else { return };
                    if let Some(before) = before {
                        assert!(sig == unnormalized_sig, "elide-ground divergence at the call's normalization ({term_location:?}): {unnormalized_sig:?} became {sig:?}");
                        self.check_elided(before, "call signature normalization", unnormalized_sig.output, term_location);
                    }
                    // WF(sig) does not imply WF(normalized(sig)) with built-in Fn impls (#114936).
                    if sig != unnormalized_sig {
                        for &ty in sig.inputs.iter().chain([&sig.output]) {
                            self.infcx.prove_wf(&mut self.constraints, ty, locations, ConstraintCategory::Boring);
                        }
                    }
                    sig
                };
                self.check_call_dest(&sig, &destination, is_diverging, term_location);
                // The late-bound regions instantiated at the call must be live there.
                let point = self.location_map.point(term_location);
                for r in late_bound {
                    let vid = self.infcx.to_region_vid(r);
                    self.constraints.liveness_constraints.add_point(vid, point);
                }
                self.check_call_inputs(func, &sig, args, term_location, call_source);
            }
            TerminatorKind::Assert(id) => {
                let AssertTerm { cond, msg, .. } = &body.arena[*id];
                let cond_ty = self.operand_ty(cond);
                if cond_ty != tys.bool_ { self.mirbug(format!("bad Assert ({cond_ty:?}, not bool")); }
                if let AssertKind::BoundsCheck { len, index } = msg {
                    if self.operand_ty(len) != tys.usize_ { self.mirbug(format!("bounds-check length non-usize {len:?}")); }
                    if self.operand_ty(index) != tys.usize_ { self.mirbug(format!("bounds-check index non-usize {index:?}")); }
                }
            }
            TerminatorKind::Yield(id) => {
                let YieldTerm { value, resume_arg, .. } = &body.arena[*id];
                match self.body.coroutine.as_ref().map(|c| (c.yield_ty, c.resume_ty)) {
                    None => self.mirbug("yield in non-coroutine".into()),
                    Some((yield_ty, resume_ty)) => {
                        let value_ty = self.operand_ty(value);
                        if let Err(terr) = self.sub_types(value_ty, yield_ty, to_locations(term_location), ConstraintCategory::Yield) {
                            self.mirbug(format!("type of yield value is {value_ty:?}, but the yield type is {yield_ty:?}: {terr:?}"));
                        }
                        let resume_place_ty = self.place_ty(resume_arg).ty;
                        if let Err(terr) = self.sub_types(resume_ty, resume_place_ty, to_locations(term_location), ConstraintCategory::Yield) {
                            self.mirbug(format!("type of resume place is {resume_place_ty:?}, but the resume type is {resume_ty:?}: {terr:?}"));
                        }
                    }
                }
            }
        }
    }

    fn check_local_decl(&mut self, local: Local, decls: &LocalDecls) {
        let body = self.body;
        self.visit_local_decl(&body.arena.projs, local, decls);
        let decl_ty = decls.ty(local);
        for user_ty in decls.user_tys_of(local) {
            let span = self.annotations[user_ty.base.0 as usize].span;
            let ty = if !matches!(decls.local_info(local), LocalInfo::User(BindingForm::Var(var)) if matches!(var.binding_mode, BindingMode(ByRef::Yes(_), _))) {
                decl_ty
            } else if let TyKind::Ref(_, rty, _) = *self.tcx.tys.kind(decl_ty) {
                // `let ref x: T = ..`: the annotation is on the referent.
                rty
            } else {
                self.mirbug(format!("{local:?} with ref binding has wrong type {:?}", decl_ty));
                continue;
            };
            if let Err(terr) = self.relate_type_and_user_type(ty, V::Inv, user_ty, Locations::All(span),
                ConstraintCategory::TypeAnnotation(AnnotationSource::Declaration)) {
                self.mirbug(format!("bad user type on variable {local:?}: {:?} != {:?} ({terr:?})", decl_ty, user_ty.base));
            }
        }
        // With unsized_fn_params this is check_call_dest's; arguments and return
        // values (ADT constructors lack `Self: Sized`) are not required Sized here.
        if !self.infcx.unsized_fn_params() && matches!(self.local_kind(local), LocalKind::Temp | LocalKind::UserVar) {
            self.ensure_place_sized(decl_ty, decls.source_info(local).span);
        }
    }
    /// Every value the body holds is of a well-formed type: a temporary's or variable's type is proven WF
    /// everywhere. rustc proves it only for annotated types, so subtyping can shrink a type below what its
    /// definition requires: `let mut s = S(&STATIC); s.0 = short;` with `struct S<T: 'static>(T)` gives an
    /// `S<&'short u8>` whose impls assume `T: 'static` (rustc issue 164250). The type check proved the trait
    /// parts with regions erased, so a type without free regions has nothing left to prove. Arguments and the
    /// return place have the signature's types, proven by the item's own WF check.
    fn prove_local_wf(&mut self, local: Local, decls: &LocalDecls) {
        let ty = decls.ty(local);
        if !matches!(self.local_kind(local), LocalKind::Temp) || !self.tcx.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_FREE_REGIONS) {
            return;
        }
        self.infcx.prove_wf(&mut self.constraints, ty, Locations::All(decls.source_info(local).span), ConstraintCategory::Boring);
    }
    fn local_kind(&self, local: Local) -> LocalKind {
        if local.0 == 0 { LocalKind::Return } else if local.0 <= self.body.arg_count { LocalKind::Arg } else { LocalKind::Temp }
    }

    fn check_rvalue(&mut self, rvalue: &Rvalue, location: Location) {
        let tcx = self.tcx;
        let tys = &tcx.tys;
        let locations = to_locations(location);
        match rvalue {
            Rvalue::Aggregate(kind, ops) => self.check_aggregate_rvalue(&self.body.arena[*kind], &self.body.arena[*ops], location),
            Rvalue::Repeat(operand, len) => {
                let array_ty = self.rvalue_ty(rvalue);
                self.infcx.prove_wf(&mut self.constraints, array_ty, locations, ConstraintCategory::Boring);
                // A length that may exceed one copies the element.
                if try_to_target_usize(&self.body.arena[*len]).is_none_or(|len| len > 1) {
                    if let Operand::Move(place) = operand {
                        let ty = self.place_ty(place).ty;
                        self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Copy, &[GenericArg::Type(ty)], locations, ConstraintCategory::CopyBound);
                    }
                }
            }
            Rvalue::Cast(kind, op, ty) => self.check_cast(*kind, op, *ty, location),
            Rvalue::Ref(region, _, borrowed_place) => self.add_reborrow_constraint(location, *region, borrowed_place),
            Rvalue::BinaryOp(BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, ops) => {
                let ty_left = self.operand_ty(&ops.0);
                let ty_right = self.operand_ty(&ops.1);
                match tys.kind(ty_left) {
                    // Types with regions are comparable if they have a common supertype.
                    TyKind::Ptr(..) | TyKind::FnPtr(..) => {
                        let common_ty = self.infcx.next_ty_var(source_info(self.body, location).span);
                        if let Err(err) = self.sub_types(ty_left, common_ty, locations, ConstraintCategory::CallArgument(None)) {
                            self.mirbug(format!("Could not equate type variable with {ty_left:?}: {err:?}"));
                        }
                        if let Err(terr) = self.sub_types(ty_right, common_ty, locations, ConstraintCategory::CallArgument(None)) {
                            self.mirbug(format!("unexpected comparison types {ty_left:?} and {ty_right:?} yields {terr:?}"));
                        }
                    }
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_) if ty_left == ty_right => {}
                    // Other types are compared by trait methods.
                    _ => self.mirbug(format!("unexpected comparison types {ty_left:?} and {ty_right:?}")),
                }
            }
            Rvalue::Use(_) | Rvalue::UnaryOp(..) | Rvalue::CopyForDeref(_) | Rvalue::BinaryOp(..) | Rvalue::RawPtr(..)
            | Rvalue::ThreadLocalRef(..) | Rvalue::Discriminant(..) => {}
        }
    }

    fn check_operand(&mut self, op: &Operand, location: Location) {
        let Operand::Constant(constant) = op else { return };
        let constant = &self.body.arena[*constant];
        // mod.rs:1707: super_operand visits the constant (visit_const_operand) before the
        // inline-const bounds are proven.
        self.check_const_operand(constant, location);
        if let Const::Unevaluated { def, args, promoted: None, .. } = &constant.const_ {
            // Inline consts are closures of their parent: prove their bounds here.
            if self.infcx.is_inline_const(*def) {
                // InlineConstArgs: the root's arguments, then the constant's type
                let args = self.tcx.tys.list(*args);
                let mut inline_args = args.to_vec();
                inline_args.push(GenericArg::Type(self.const_ty(constant)));
                self.prove_closure_bounds(ClauseOwner::Def(*def), &inline_args, location);
                self.infcx.normalize_and_prove_instantiated_clauses(&mut self.constraints, ClauseOwner::Def(*def), args, to_locations(location));
            }
        }
    }

    fn check_const_operand(&mut self, constant: &ConstOperand, location: Location) {
        let ty = self.const_ty(constant);
        let point = self.location_map.point(location);
        let mut live = vec![];
        for_each_free_region(self.tcx, ty, &mut |r| live.push(r));
        for r in live {
            let vid = self.infcx.to_region_vid(r);
            self.constraints.liveness_constraints.add_point(vid, point);
        }
        let locations = to_locations(location);
        if let Some(index) = constant.user_ty {
            if let Err(terr) = self.relate_type_and_user_type(ty, V::Inv, &UserTypeProjection { base: index, projection: vec![] },
                locations, ConstraintCategory::TypeAnnotation(AnnotationSource::GenericArg)) {
                self.mirbug(format!("bad constant user type {index:?} vs {ty:?}: {terr:?}"));
            }
        } else {
            match &constant.const_ {
                Const::Unevaluated { promoted: Some(promoted), .. } => {
                    let promoted_bodies: &'a [Body] = self.promoted;
                    let promoted_body = &promoted_bodies[promoted.0 as usize];
                    self.check_promoted(promoted_body, location);
                    let promoted_ty = promoted_body.local_decls.ty_at(0);
                    if let Err(terr) = self.eq_types(ty, promoted_ty, locations, ConstraintCategory::Boring) {
                        self.mirbug(format!("bad promoted type ({ty:?}: {promoted_ty:?}): {terr:?}"));
                    }
                }
                // An anonymous constant (array length, inline const) has no declared type: its type is the one
                // typeck inferred for its body, which is `ty` itself, so there is nothing to relate.
                Const::Unevaluated { def, promoted: None, .. } if self.prog.def(*def).kind == crate::program::DefKind::AnonConst => {}
                Const::Unevaluated { def, args, promoted: None, .. } => {
                    let span = locations.span(self.body);
                    self.infcx.ascribe_user_type(&mut self.constraints, ty, UserType::new(UserTypeKind::TypeOf(*def, UserArgs { args: self.tcx.tys.list(*args).to_vec(), user_self_ty: None })), span);
                }
                // mod.rs:1761-1766: an unevaluated type-system constant is ascribed TypeOf(def, args);
                // a const parameter or a value gets nothing.
                Const::Ty(_, ct) => if let crate::consts::ConstKind::Alias(_, alias) = self.tcx.tys.const_kind(*ct) {
                    let span = locations.span(self.body);
                    self.infcx.ascribe_user_type(&mut self.constraints, ty, UserType::new(UserTypeKind::TypeOf(alias.kind.def_id(), UserArgs { args: self.tcx.tys.list(alias.args).to_vec(), user_self_ty: None })), span);
                },
                Const::Val(..) => {
                    if let Some(static_def) = self.infcx.static_ptr(constant) {
                        let normalized_ty = self.infcx.static_ty(&mut self.constraints, static_def, locations);
                        let literal_ty = match *self.tcx.tys.kind(ty) {
                            TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) => t,
                            _ => return self.mirbug(format!("static pointer constant of type {ty:?}")),
                        };
                        if let Err(terr) = self.eq_types(literal_ty, normalized_ty, locations, ConstraintCategory::Boring) {
                            self.mirbug(format!("bad static type {constant:?} ({terr:?})"));
                        }
                    }
                }
            }
            if let TyKind::FnDef(def, args, regions) = self.tcx.tys.kind(ty).clone() {
                if !self.infcx.has_no_clauses(ClauseOwner::Def(def)) {
                    self.infcx.normalize_and_prove_instantiated_clauses(&mut self.constraints, ClauseOwner::Def(def), &self.tcx.complete_args(self.prog, def, self.tcx.tys.list(args), regions), locations);
                }
                let elide = self.elide();
                for t in self.tcx.tys.list(args).iter().copied() {
                    self.prove_wf_unless_trivial(t, locations, location, elide, "fn item argument WF");
                }
            }
        }
    }

    fn check_place(&mut self, place: &Place, context: PlaceContext, location: Location) {
        let projected_context = if !place.proj.is_empty() && context.is_use() {
            if context.is_mutating_use() { PlaceContext::MutatingUse(MutatingUseContext::Projection) }
            else { PlaceContext::NonMutatingUse(NonMutatingUseContext::Projection) }
        } else { context };
        // super_projection: innermost base last.
        if !place.proj.is_empty() {
            let body = self.body;
            let elems = body.arena.projs.elems(place.proj);
            let bases = self.projection_bases(place, elems.len());
            for i in (0..elems.len()).rev() {
                self.check_projection_elem(bases.as_slice()[i], &elems[i], projected_context, location);
            }
        }
        if context == PlaceContext::NonMutatingUse(NonMutatingUseContext::Copy) {
            // `T: Copy` is proven, not tested modulo regions: its impl's bounds apply (#29149).
            let ty = self.place_ty(place).ty;
            // (a ground scalar, pointer, fn, or array or tuple of them: Copy by a built-in impl, nothing to prove)
            let elide = self.elide();
            let trivial = elide != ElideGround::Off && is_ground_region_free(&self.tcx.tys, ty) && is_trivially_copy_ground(&self.tcx.tys, ty, 0);
            if trivial && elide == ElideGround::On { return; }
            let before = trivial.then(|| self.effects());
            self.infcx.prove_trait_ref(&mut self.constraints, LangItem::Copy, &[GenericArg::Type(ty)], to_locations(location), ConstraintCategory::CopyBound);
            if let Some(before) = before { self.check_elided(before, "copy", ty, location); }
        }
    }

    fn check_projection_elem(&mut self, base_ty: PlaceTy, elem: &PlaceElem, context: PlaceContext, location: Location) {
        let locations = to_locations(location);
        match elem {
            // These add no constraints; the MIR validator checks their invariants.
            PlaceElem::Deref | PlaceElem::Index(_) | PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. }
            | PlaceElem::Downcast(..) => {}
            PlaceElem::Field(field, fty) => {
                // a ground field type that is the base's declared one: nothing to normalize or relate
                // (a mismatch or a missing field takes the full path, which reports it)
                let elide = self.elide();
                let before = if elide != ElideGround::Off && is_ground_region_free(&self.tcx.tys, *fty) && self.infcx.field_ty(base_ty, *field) == Some(*fty) {
                    if elide == ElideGround::On { return; }
                    Some(self.effects())
                } else { None };
                self.relate_field(base_ty, *field, *fty, context, locations);
                if let Some(before) = before { self.check_elided(before, "field", *fty, location); }
            }
            PlaceElem::OpaqueCast(ty) => {
                let ty = self.infcx.normalize(&mut self.constraints, *ty, locations);
                if let Err(terr) = self.relate_types(ty, ambient_variance(context), base_ty.ty, locations,
                    ConstraintCategory::TypeAnnotation(AnnotationSource::OpaqueCast)) {
                    self.mirbug(format!("bad opaque cast ({ty:?}: {:?}): {terr:?}", base_ty.ty));
                }
            }
            PlaceElem::Subtype(_) => self.mirbug("Subtype projections are runtime MIR".into()),
        }
    }

    /// A field projection's relation: the declared field type (normalized) related to the MIR's (normalized).
    fn relate_field(&mut self, base_ty: PlaceTy, field: FieldIdx, fty: TyId, context: PlaceContext, locations: Locations) {
        let fty = self.infcx.normalize(&mut self.constraints, fty, locations);
        let Some(ty) = self.infcx.field_ty(base_ty, field) else {
            return self.mirbug(format!("bad field access {field:?} of {:?}", base_ty.ty));
        };
        let ty = self.infcx.normalize(&mut self.constraints, ty, locations);
        if let Err(terr) = self.relate_types(ty, ambient_variance(context), fty, locations, ConstraintCategory::Boring) {
            self.mirbug(format!("bad field access ({ty:?}: {fty:?}): {terr:?}"));
        }
    }
}

impl<'a> Visitor for TypeChecker<'a> {
    fn visit_span(&mut self, span: &Span) {
        if *span != Span::default() { self.last_span = *span; }
    }
    fn visit_body(&mut self, body: &Body) {
        assert!(std::ptr::eq(self.body, body));
        let body: &'a Body = self.body;
        self.visit_body_checked(body);
    }
    fn visit_rvalue(&mut self, arena: &MirArena, rv: &Rvalue, at: Location) {
        self.super_rvalue(arena, rv, at);
        self.check_rvalue(rv, at);
    }
    fn visit_operand(&mut self, arena: &MirArena, op: &Operand, at: Location) {
        self.super_operand(arena, op, at);
        self.check_operand(op, at);
    }
    fn visit_place(&mut self, projs: &ProjTable, place: &Place, context: PlaceContext, at: Location) {
        self.super_place(projs, place, context, at);
        self.check_place(place, context, at);
    }
}

/// PlaceContext::ambient_variance (rustc_middle mir/visit.rs:1461).
fn ambient_variance(context: PlaceContext) -> V {
    match context {
        PlaceContext::MutatingUse(_) => V::Inv,
        PlaceContext::NonUse(NonUseContext::StorageDead | NonUseContext::StorageLive | NonUseContext::VarDebugInfo | NonUseContext::BackwardIncompatibleDropHint) => V::Inv,
        PlaceContext::NonMutatingUse(_) => V::Co,
        PlaceContext::NonUse(NonUseContext::AscribeUserTy(variance)) => mir_variance(variance),
    }
}
fn mir_variance(v: Variance) -> V {
    match v { Variance::Covariant => V::Co, Variance::Contravariant => V::Contra, Variance::Invariant => V::Inv, Variance::Bivariant => V::Bi }
}
fn as_local(place: &Place) -> Option<Local> { place.proj.is_empty().then_some(place.local) }

/// RELAX_BORROWCK_ELIDE_GROUND: whether the type check skips the relations, normalizations and
/// proofs of a site whose types are ground (no region, binder, parameter, placeholder, inference
/// variable, alias or error: nothing to constrain, nothing to normalize). `0`/`off`/`false`: every
/// site takes the full path; `verify`: elidable sites take the full path too, and a full path that
/// leaves any effect (a constraint, a region variable, a MIR bug, an error, a failed type op) is
/// reported as a divergence (a panic naming the site).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElideGround { Off, On, Verify }
thread_local! {
    /// 0: not read yet; 1 off, 2 on, 3 verify (the environment, read once per thread; tests set it).
    static ELIDE_GROUND: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}
pub(crate) fn elide_ground_mode() -> ElideGround {
    ELIDE_GROUND.with(|m| {
        let mut v = m.get();
        if v == 0 {
            v = match std::env::var("RELAX_BORROWCK_ELIDE_GROUND").as_deref() {
                Ok("0" | "off" | "false") => 1,
                Ok("verify") => 3,
                _ => 2,
            };
            m.set(v);
        }
        match v { 1 => ElideGround::Off, 3 => ElideGround::Verify, _ => ElideGround::On }
    })
}
#[cfg(test)]
thread_local! {
    /// The elided sites whose full path verify mode compared, on this thread.
    static ELIDE_VERIFIED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
/// This thread's mode from now on (None: the environment's again).
#[cfg(test)]
pub(crate) fn set_elide_ground_mode(mode: Option<ElideGround>) {
    ELIDE_GROUND.with(|m| m.set(match mode { None => 0, Some(ElideGround::Off) => 1, Some(ElideGround::On) => 2, Some(ElideGround::Verify) => 3 }));
}

/// What a type must not hold for a site of it to be elided (as `closed_cacheable_forbidden`, with projections).
#[inline(always)]
fn mir_check_needed() -> crate::types::TypeFlags {
    use crate::types::TypeFlags as F;
    F::HAS_REGIONS | F::HAS_BOUND_VARS | F::HAS_PARAM | F::HAS_PLACEHOLDER | F::HAS_ANY_INFER | F::HAS_TY_INFER
        | F::HAS_TY_OPAQUE | F::HAS_TY_PROJECTION | F::HAS_ALIAS | F::HAS_ERROR
}
/// A type without regions, bound variables, parameters, placeholders, inference variables, aliases or
/// errors: relating it to itself constrains nothing and normalizing it changes nothing.
#[inline(always)]
fn is_ground_region_free(tys: &crate::types::Types, ty: TyId) -> bool {
    !tys.flags(ty).intersects(mir_check_needed())
}
/// A ground type that is `Sized` without a proof: scalars, pointers, fn items and pointers, arrays,
/// closures, enums, unions, and tuples and structs whose tail is (a struct's tail as declared, ground).
fn is_trivially_sized_ground(tcx: &Tcx, ty: TyId, depth: u32) -> bool {
    if depth > 8 { return false; }
    let tys = &tcx.tys;
    match tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Ptr(..)
        | TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Array(..) | TyKind::Closure(..) => true,
        TyKind::Tuple(ts) => tys.list(*ts).last().is_none_or(|&t| is_trivially_sized_ground(tcx, t, depth + 1)),
        TyKind::Adt(def, ..) => tcx.adts.get(def).is_some_and(|a| a.is_enum || a.is_union
            || a.variants.first().and_then(|v| v.fields.last()).is_none_or(|f| is_ground_region_free(tys, f.ty) && is_trivially_sized_ground(tcx, f.ty, depth + 1))),
        _ => false,
    }
}
/// A ground type that is `Copy` by a built-in impl without a where-clause (never an ADT: its impl may not exist).
fn is_trivially_copy_ground(tys: &crate::types::Types, ty: TyId, depth: u32) -> bool {
    if depth > 8 { return false; }
    match tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Int(_) | TyKind::Float(_) | TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Ptr(..) => true,
        TyKind::Array(elem, _) => is_trivially_copy_ground(tys, *elem, depth + 1),
        TyKind::Tuple(ts) => tys.list(*ts).iter().all(|&t| is_trivially_copy_ground(tys, t, depth + 1)),
        _ => false,
    }
}
/// A ground type that is well formed with nothing to prove (`borrowck_trivially_wf` for ground types):
/// never an ADT with arguments or where-clauses (a higher-ranked bound of one can fail).
fn is_trivially_wf_ground(tcx: &Tcx, prog: &Program, ty: TyId, depth: u32) -> bool {
    if depth > 8 { return false; }
    let tys = &tcx.tys;
    match tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never => true,
        TyKind::Ptr(_, inner) => is_trivially_wf_ground(tcx, prog, *inner, depth + 1),
        TyKind::Slice(inner) => is_trivially_wf_ground(tcx, prog, *inner, depth + 1) && is_trivially_sized_ground(tcx, *inner, depth + 1),
        TyKind::Array(inner, len) => matches!(tys.const_kind(*len), crate::consts::ConstKind::Value(v) if v.ty == tys.usize_)
            && is_trivially_wf_ground(tcx, prog, *inner, depth + 1) && is_trivially_sized_ground(tcx, *inner, depth + 1),
        TyKind::Tuple(ts) => {
            let list = tys.list(*ts);
            list.iter().enumerate().all(|(i, &t)| is_trivially_wf_ground(tcx, prog, t, depth + 1)
                && (i + 1 == list.len() || is_trivially_sized_ground(tcx, t, depth + 1)))
        }
        TyKind::FnPtr(ps, ret, ..) => tys.list(*ps).iter().all(|&t| is_trivially_wf_ground(tcx, prog, t, depth + 1))
            && is_trivially_wf_ground(tcx, prog, *ret, depth + 1),
        TyKind::Adt(def, args, regions) => tys.list(*args).is_empty() && tys.region_args(*regions).is_empty()
            && (def.0 as usize) < prog.defs.len()
            && tcx.adts.get(def).is_some_and(|a| a.generic_indices().types_consts.is_empty() && a.generic_indices().lifetimes.is_empty())
            && tcx.own_clauses_of(prog, *def).is_empty(),
        _ => false,
    }
}
/// What a type check step left behind (the ground elision's verify mode compares it around a full path).
#[derive(Debug, PartialEq, Eq)]
struct Effects { counts: [usize; 9], flags: [bool; 3], rollback: Option<RegionRollbackToken> }
/// CallSource::from_hir_call.
fn from_hir_call(source: CallSource) -> bool { matches!(source, CallSource::Normal) }
fn try_to_target_usize(c: &Const) -> Option<u64> {
    match c {
        Const::Val(ConstValue::Scalar(Scalar::Int(int)), _) => u64::try_from(int.bits()).ok(),
        Const::Val(..) | Const::Ty(..) | Const::Unevaluated { .. } => None,
    }
}
fn mk_fn_ptr(tcx: &Tcx, sig: &FnSig, bound_regions: u32) -> TyId {
    tcx.tys.intern(TyKind::FnPtr(tcx.tys.mk_list(&sig.inputs), sig.output, sig.header, bound_regions))
}
fn without_auto_traits(tcx: &Tcx, t: TyId) -> TyId {
    match tcx.tys.kind(t).clone() {
        TyKind::Dyn(d, args, bindings, rs, r, n, _) => tcx.tys.intern(TyKind::Dyn(d, args, bindings, rs, r, n, crate::types::List::EMPTY)),
        _ => t,
    }
}
/// `fold_regions(ty, |r| if ReVar { re_erased } else { r })`.
fn erase_region_vars(tcx: &Tcx, t: TyId) -> TyId {
    let tys = &tcx.tys;
    tys.map_regions(t, &|r, _| if matches!(tys.region_kind(r), RegionKind::ReVar(_)) { RegionId::ERASED } else { r }, 0)
}
/// `tcx.for_each_free_region`: regions not bound inside `t`.
fn for_each_free_region(tcx: &Tcx, t: TyId, f: &mut dyn FnMut(RegionId)) {
    let tys = &tcx.tys;
    // (every region but a bound one is a free or an erased one)
    if !tys.flags(t).intersects(crate::types::TypeFlags::HAS_FREE_REGIONS | crate::types::TypeFlags::HAS_RE_ERASED) { return; }
    let found = std::cell::RefCell::new(vec![]);
    tys.map_regions(t, &|r, _| {
        if !matches!(tys.region_kind(r), RegionKind::ReBound(..)) { found.borrow_mut().push(r); }
        r
    }, 0);
    for r in found.into_inner() { f(r); }
}

/// `TypeChecker::projection_bases`.
enum ProjectionBases { Stack([PlaceTy; 8], usize), Heap(Vec<PlaceTy>) }
impl ProjectionBases {
    fn as_slice(&self) -> &[PlaceTy] { match self { ProjectionBases::Stack(tys, n) => &tys[..*n], ProjectionBases::Heap(tys) => tys } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntLike { Int, Other }
/// rustc_middle ty/cast.rs CastTy (Int covers bool/char/C-like enums).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CastTy { Int(IntLike), Float, FnPtr, Ptr(TyId) }

#[cfg(test)]
mod ground_elision_tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::{load, run};

    /// The ground elision accepts and rejects what the full type check does: lifetimes, `'static` bounds,
    /// higher-ranked fn pointers, `&'a T` copies, non-`Copy` structs, projections and erroring bodies give
    /// the same verdicts with the elision off, on, and in verify mode, where every elided site's full path
    /// is run and must leave nothing behind (a divergence panics).
    #[test]
    fn borrowck_type_check_ground_elision_matches_full_on_lifetimes_and_hrtb() {
        let (prog, tcx, user) = load(r#"
            pub trait Tr { type Assoc; fn get(&self) -> Self::Assoc; }
            impl Tr for u32 { type Assoc = u64; fn get(&self) -> u64 { *self as u64 } }
            pub struct NotCopy { pub a: u32, pub b: [u8; 4] }
            pub struct Holder<'a> { pub r: &'a u32, pub n: u32 }
            pub struct Static<T: 'static>(pub T);
            pub enum Shape { Dot, Line(u32, u32) }
            fn helper(a: u32, b: u32) -> u32 { a * b }
            pub fn ground(x: u32, y: (u8, bool), n: NotCopy) -> u32 {
                let a = x; let b = helper(a, 2) + 1; let c = y;
                let s = NotCopy { a: b, b: [c.0; 4] };
                let shape = Shape::Line(s.a, n.a);
                let w = match shape { Shape::Dot => 0, Shape::Line(p, q) => p + q };
                w + n.b[0] as u32 + if c.1 { 1 } else { 0 }
            }
            pub fn hrtb(f: for<'a> fn(&'a u8) -> &'a u8, v: u8) -> u8 { *f(&v) }
            pub fn refs<'a>(h: Holder<'a>, r: &'a u32) -> &'a u32 { let n = h.n; let q = r; let _m = n + *h.r; q }
            pub fn copies<'a>(r: &'a u32, p: *const u32) -> (&'a u32, &'a u32, *const u32) { (r, r, p) }
            pub fn proj<T: Tr>(t: T) -> T::Assoc { t.get() }
            pub fn proj_ground(x: u32) -> <u32 as Tr>::Assoc { x.get() }
            pub fn statics(x: &'static u32) -> Static<&'static u32> { Static(x) }
            pub fn bad_borrow(v: &mut [u32; 2]) -> u32 { let first = &v[0]; let m = &mut *v; m[1] = 1; *first }
            pub fn bad_move(n: NotCopy) -> (NotCopy, NotCopy) { let a = n; let b = n; (a, b) }
            pub fn bad_lifetime<'a>(x: &'a u32) -> &'static u32 { x }
            fn need_static<T: 'static>(t: T) -> T { t }
            pub fn bad_static<'a>(x: &'a u32) -> &'a u32 { need_static(x) }
        "#, None);
        let mut runs = Vec::new();
        for mode in [ElideGround::Off, ElideGround::On, ElideGround::Verify] {
            set_elide_ground_mode(Some(mode));
            let verified = ELIDE_VERIFIED.with(|n| n.get());
            let r = run(&prog, &tcx, user, false);
            let compared = ELIDE_VERIFIED.with(|n| n.get()) - verified;
            if mode == ElideGround::Verify {
                assert!(compared > 20, "verify mode compared the full path at only {compared} elided sites");
            } else {
                assert_eq!(compared, 0, "{mode:?} runs no full path for comparison");
            }
            let mut errors: Vec<_> = r.errors.iter().map(|e| (e.0.clone(), e.1)).collect();
            errors.sort();
            let bodies: Vec<_> = r.bodies.iter().map(|b| (b.name.clone(), b.errors.clone(), b.used_mut.clone())).collect();
            runs.push((mode, errors, bodies));
        }
        set_elide_ground_mode(None);
        let (_, off_errors, off_bodies) = &runs[0];
        for name in ["bad_borrow", "bad_move", "bad_lifetime", "bad_static"] {
            assert!(off_errors.iter().any(|e| e.0 == name), "the full check rejects `{name}`: {off_errors:?}");
        }
        for name in ["ground", "hrtb", "refs", "copies", "proj", "proj_ground", "statics", "helper", "need_static"] {
            assert!(!off_errors.iter().any(|e| e.0 == name), "the full check accepts `{name}`: {off_errors:?}");
        }
        for (mode, errors, bodies) in &runs[1..] {
            assert_eq!(errors, off_errors, "{mode:?}: the same errors as the full check");
            assert_eq!(bodies, off_bodies, "{mode:?}: the same body verdicts as the full check");
        }
    }
}
