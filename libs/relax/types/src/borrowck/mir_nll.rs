// ported from N:rustc_borrowck/src/nll.rs @8d1a764 (compute_regions)
use super::constraints::OutlivesConstraintSet;
use super::dataflow::RegionScope;
use super::fast_path::{CpuTimer, NllPhaseNs};
use super::handle_placeholders::compute_sccs_applying_placeholder_outlives_constraints;
use super::region_infer::{Advisory, RegionDefinition, RegionInferenceContext, TypeTest};
use super::region_infer::values::LivenessValues;
use super::type_check::free_region_relations::UniversalRegionRelations;
use crate::mir::{Body, Location, Region};
use crate::program::Program;
use crate::tcx::Tcx;

/// Dense MIR location numbering, including every terminator. Shared with C-NLL5.
#[derive(Clone, Default)]
pub struct LocationMap { offsets: std::sync::Arc<[usize]> }
impl LocationMap {
    pub fn new(body: &Body) -> Self {
        let mut offsets = vec![0];
        for block in &body.basic_blocks { offsets.push(offsets.last().unwrap() + block.statements.len() + 1); }
        Self { offsets: offsets.into() }
    }
    pub fn num_points(&self) -> usize { self.offsets.last().copied().unwrap_or(0) }
    pub fn point(&self, at: Location) -> usize {
        let b = at.block.0 as usize;
        let point = self.offsets[b] + at.statement_index;
        assert!(point < self.offsets[b + 1]);
        point
    }
    pub fn location(&self, point: usize) -> Location {
        assert!(point < self.num_points());
        let block = self.offsets.partition_point(|&offset| offset <= point) - 1;
        Location { block: crate::mir::BasicBlock(block as u32), statement_index: point - self.offsets[block] }
    }
    pub fn successors(&self, body: &Body, point: usize) -> Vec<usize> {
        use crate::mir::visit::Visitor;
        let at = self.location(point);
        let block = &body.basic_blocks[at.block.0 as usize];
        if at.statement_index < block.statements.len() { return vec![point + 1]; }
        struct Targets<'a> { map: &'a LocationMap, points: Vec<usize> }
        impl Visitor for Targets<'_> {
            fn visit_target(&mut self, block: &crate::mir::BasicBlock, _: bool, _: Location) {
                self.points.push(self.map.point(Location { block: *block, statement_index: 0 }));
            }
        }
        let mut targets = Targets { map: self, points: vec![] };
        targets.visit_terminator(&body.arena, block.terminator.as_ref().unwrap(), at);
        targets.points
    }
    /// Each point's predecessors, in point order. Built per block: a statement's successor is the
    /// next point, only a terminator's targets are walked (a list per point and a block search
    /// per point cost borrowck an allocation and more for every MIR location).
    pub fn predecessors(&self, body: &Body) -> Predecessors {
        let n = self.num_points();
        // (successor, predecessor), in ascending predecessor order
        let mut edges = Vec::with_capacity(n + body.basic_blocks.len());
        for b in 0..body.basic_blocks.len() {
            let (start, end) = (self.offsets[b], self.offsets[b + 1]);
            for p in start..end - 1 { edges.push((p + 1, p)); }
            for q in self.successors(body, end - 1) { edges.push((q, end - 1)); }
        }
        let mut starts = vec![0usize; n + 1];
        for &(q, _) in &edges { starts[q + 1] += 1; }
        for i in 0..n { starts[i + 1] += starts[i]; }
        let mut fill = starts[..n].to_vec();
        let mut points = vec![0usize; edges.len()];
        for (q, p) in edges { points[fill[q]] = p; fill[q] += 1; }
        Predecessors { starts, points }
    }
    pub fn matches(&self, body: &Body) -> bool { self.offsets.len() == body.basic_blocks.len() + 1 && self.offsets.windows(2)
        .zip(&body.basic_blocks).all(|(bounds, block)| bounds[1] - bounds[0] == block.statements.len() + 1) }
}
/// The points before each point (`LocationMap::predecessors`): one flat list, a point's own in
/// point order.
pub struct Predecessors { starts: Vec<usize>, points: Vec<usize> }
impl Predecessors {
    /// The positions of `p`'s predecessors (`at`).
    pub fn range(&self, p: usize) -> std::ops::Range<usize> { self.starts[p]..self.starts[p + 1] }
    pub fn at(&self, i: usize) -> usize { self.points[i] }
}
impl std::ops::Index<usize> for Predecessors {
    type Output = [usize];
    fn index(&self, p: usize) -> &[usize] { &self.points[self.range(p)] }
}
/// C-NLL5 supplies renumbered type-check/liveness output; no BIR producer is used.
pub struct RegionInput {
    pub polonius: super::polonius::PoloniusContext,
    /// Prior type-check/normalization failure taints the root even with no region errors.
    pub tainted_by_errors: bool,
    pub definitions: Vec<RegionDefinition>,
    pub outlives: OutlivesConstraintSet,
    pub relations: UniversalRegionRelations,
    pub liveness: LivenessValues,
    pub type_tests: Vec<TypeTest>,
    pub advisories: Vec<Advisory>,
    /// Why each universe was created (diagnostics of placeholder errors).
    pub universe_causes: Vec<(UniverseIndex, super::type_check::UniverseInfo)>,
}
pub struct MirRegionResult {
    pub polonius: super::polonius::PoloniusContext,
    pub nested: bool,
    pub tainted_by_errors: bool,
    pub regioncx: RegionInferenceContext,
    pub locations: LocationMap,
    pub type_tests: Vec<TypeTest>,
    pub advisories: Vec<Advisory>,
    pub universe_causes: Vec<(UniverseIndex, super::type_check::UniverseInfo)>,
}
impl RegionScope for MirRegionResult {
    fn location_map(&self) -> Option<&LocationMap> { Some(&self.locations) }
    fn uses_loan_liveness(&self) -> bool { self.regioncx.liveness_constraints().live_loans().is_some() }
    fn contains_all_points(&self, region: Region) -> bool { self.regioncx.region_contains_all_points(region.0 as RegionVid) }
    fn first_point_not_in_region(&self, region: Region, block: crate::mir::BasicBlock, start: usize, end: usize) -> Option<usize> {
        let base = self.locations.point(Location { block, statement_index: 0 });
        self.regioncx.first_point_not_in_region(region.0 as RegionVid, base + start, base + end).map(|p| p - base)
    }
    fn is_loan_live_at(&self, loan: usize, at: Location) -> Option<bool> {
        self.regioncx.liveness_constraints().live_loans().map(|loans| loans.contains(self.locations.point(at), loan))
    }
    fn contains_point(&self, region: Region, at: Location) -> bool {
        self.regioncx.region_contains_point(region.0 as RegionVid, self.locations.point(at))
    }
}
pub fn compute_regions(tcx: &Tcx, prog: &Program, body: &Body, input: RegionInput, nested: bool) -> MirRegionResult {
    compute_regions_with_locations(tcx, prog, body, LocationMap::new(body), input, nested)
}
pub fn compute_regions_with_locations(tcx: &Tcx, prog: &Program, body: &Body, locations: LocationMap, input: RegionInput, nested: bool) -> MirRegionResult {
    debug_assert!(locations.matches(body));
    let lowered = compute_sccs_applying_placeholder_outlives_constraints(
        input.definitions, input.outlives, input.relations.universal_regions.fr_static);
    let regioncx = RegionInferenceContext::solve(tcx, prog, lowered, input.relations, input.liveness,
        locations.num_points(), &input.type_tests, &input.advisories, nested);
    MirRegionResult { polonius: input.polonius, nested, tainted_by_errors: input.tainted_by_errors, regioncx, locations, type_tests: input.type_tests, advisories: input.advisories, universe_causes: input.universe_causes }
}

// ---------------------------------------------------------------------------------------------
// The MIR front half of N:nll.rs `compute_regions`: universal regions from the native signature,
// N:type_check/free_region_relations.rs `create`, renumbering and `type_check`, assembled into the
// `RegionInput` that `compute_regions` solves. The body is the builder's analysis MIR.
// ---------------------------------------------------------------------------------------------
use super::constraints::RegionVid;
use super::implied_bounds::ImpliedBounds;
use super::region_infer::NllRegionVariableOrigin;
use super::type_check::{self, BorrowckTypeOps, MirTypeckRegionConstraints, MirTypeckResults, TypeckInputs};
use super::polonius::PoloniusContext;
use super::type_check::liveness::DropckOverflow;
use super::universal_regions::{SignatureRegions, UniversalRegions};
use super::borrowck_errors::BorrowckError;
use crate::mir::move_paths::MoveData;
use crate::mir::{BodyKind, Span};
use crate::types::{RegionId, RegionKind, TyId, TyKind, UniverseIndex};

/// What the driver needs of N01's inference context beyond the type operations.
pub trait RegionDriverOps: BorrowckTypeOps {
    /// The origin and universe `next_nll_region_var*` recorded for `vid`.
    fn region_var_info(&self, vid: RegionVid) -> (NllRegionVariableOrigin, UniverseIndex);
    fn all_region_var_infos(&self) -> Vec<(NllRegionVariableOrigin, UniverseIndex)> {
        (0..self.num_region_vars() as RegionVid).map(|vid| self.region_var_info(vid)).collect()
    }
    /// True when the context holds no opaque-type entries (conservative `false` by default).
    fn has_no_opaque_types(&self) -> bool { false }
    /// Returns Some after marking every vid in the subject, lower bound and verify bound.
    fn mark_type_test_region_vars(&self, _test: &TypeTest, _mark: &mut dyn FnMut(RegionVid)) -> Option<()> { None }
    /// `renumber_mir`: every free region of the body and of its promoted bodies becomes a fresh variable.
    fn renumber(&mut self, body: &mut Body);
    /// Called with the renumbered body before the type check: location-aware ops read its numbering,
    /// spans and allocations through the context, not through a reference to the body.
    fn observe_body(&mut self, _body: &Body) {}
    /// The universal regions and the region-bound pairs (`T: 'r` facts) that location-aware type ops convert against.
    fn install_universals(&mut self, universals: &UniversalRegions, region_bound_pairs: &[(TyId, RegionId)]);
    /// `mir_borrowck_implied_outlives_bounds` of the declaration (implied_bounds.rs:27-118): the implied
    /// bounds of the signature and the normalized inputs and output.
    fn implied_bounds(&mut self, sig: &SignatureRegions, nested: bool) -> (ImpliedBounds, Vec<TyId>);
    /// `DeeplyNormalize` of a signature type, constraints holding everywhere (`Locations::All(span)`, Internal).
    fn normalize_signature_ty(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, span: Span) -> TyId;
}

pub struct MirNllInput<'a> {
    pub sig: &'a SignatureRegions,
    /// The body is a closure/coroutine/inline const nested in a typeck root.
    pub nested: bool,
    /// `def_span` of the defining item: the location of the signature's constraints.
    pub def_span: Span,
    pub moves: &'a MoveData,
    /// `borrow_set.len() != 0`.
    pub has_loans: bool,
}

/// Everything the type check found besides the region constraints.
pub struct MirTypeckSummary {
    pub errors: Vec<BorrowckError>,
    pub mir_bugs: Vec<super::type_check::MirBug>,
    pub dropck_overflows: Vec<DropckOverflow>,
    pub deferred_closure_requirements: Vec<super::type_check::DeferredClosureRequirement>,
}

/// N:CollectRegionConstraintsResult without its inference context: the type check of one body,
/// before its region constraints are solved. The root applies nested bodies' requirements and
/// defining opaque uses to `constraints` first.
pub struct MirTypeck {
    pub locations: LocationMap,
    pub universals: UniversalRegions,
    /// Relations known to hold between universals, as variables.
    pub known: Vec<(RegionVid, RegionVid)>,
    /// `known[..n_explicit_known]` are the param-env's outlives clauses.
    pub n_explicit_known: usize,
    pub constraints: MirTypeckRegionConstraints,
    pub polonius: PoloniusContext,
    pub tainted_by_errors: bool,
    pub summary: MirTypeckSummary,
    /// The free regions of a closure body's environment type (the closure type's region slots),
    /// as written before renumbering. A nested use maps them to its instantiation by position.
    pub closure_slots: Vec<RegionId>,
    /// How many of the erased slots precede the signature's regions in the closure type (those of its parent's
    /// arguments, which a coroutine's hidden type has erased): the signature's k-th erased region is the
    /// (offset + k)-th.
    pub closure_sig_erased_offset: usize,
}
impl MirTypeck {
    /// The inputs of region inference: the definitions of every variable that exists now.
    pub fn region_input(&self, infcx: &dyn RegionDriverOps) -> RegionInput { self.clone_for_regions().into_region_input(infcx) }
    fn clone_for_regions(&self) -> MirTypeck {
        MirTypeck { locations: self.locations.clone(), universals: self.universals.clone(), known: self.known.clone(), n_explicit_known: self.n_explicit_known, constraints: self.constraints.clone(),
            polonius: self.polonius.clone(), tainted_by_errors: self.tainted_by_errors,
            summary: MirTypeckSummary { errors: vec![], mir_bugs: vec![], dropck_overflows: vec![], deferred_closure_requirements: vec![] },
            closure_slots: vec![], closure_sig_erased_offset: 0 }
    }
    /// The definition of every region variable that exists now.
    pub fn definitions(&self, infcx: &dyn RegionDriverOps) -> Vec<RegionDefinition> {
        let mut defs: Vec<_> = infcx.all_region_var_infos().into_iter().enumerate().map(|(vid, (origin, universe))| {
            let external_name = match origin {
                NllRegionVariableOrigin::FreeRegion => self.universals.external_name(vid as RegionVid),
                NllRegionVariableOrigin::Placeholder(p) => Some(p),
                NllRegionVariableOrigin::Existential => None,
            };
            RegionDefinition { origin, universe, external_name }
        }).collect();
        if self.constraints.eliminated_placeholders.is_empty() || !infcx.has_no_opaque_types() {
            return defs;
        }
        let mut referenced = crate::mir::dataflow::bitset::BitSet::new_empty(defs.len());
        // Hot: the edges alone, never the blame.
        for e in &self.constraints.outlives_constraints.edges { referenced.insert(e.sup as usize); referenced.insert(e.sub as usize); }
        for a in &self.constraints.advisories { referenced.insert(a.sup as usize); referenced.insert(a.sub as usize); }
        for vid in self.constraints.liveness_constraints.live_regions() { referenced.insert(vid as usize); }
        for t in &self.constraints.type_tests {
            if infcx.mark_type_test_region_vars(t, &mut |v| { referenced.insert(v as usize); }).is_none() { return defs; }
        }
        for &vid in &self.constraints.eliminated_placeholders {
            let vid = vid as usize;
            if vid < defs.len() && !referenced.contains(vid) && matches!(defs[vid].origin, NllRegionVariableOrigin::Placeholder(_)) {
                defs[vid] = RegionDefinition { origin: NllRegionVariableOrigin::Existential, universe: UniverseIndex::ROOT, external_name: None };
            }
        }
        defs
    }
    /// The relations known between the universal regions, for `num_regions` variables.
    pub fn relations(&self, num_regions: usize) -> super::type_check::free_region_relations::UniversalRegionRelations {
        super::type_check::free_region_relations::UniversalRegionRelations::create_with(self.universals.clone(), num_regions, &self.known, self.n_explicit_known)
    }
    pub fn into_region_input(self, infcx: &dyn RegionDriverOps) -> RegionInput {
        let definitions = self.definitions(infcx);
        let relations = self.relations(definitions.len());
        let MirTypeckRegionConstraints { outlives_constraints, liveness_constraints, type_tests, advisories, universe_causes, .. } = self.constraints;
        RegionInput { polonius: self.polonius, tainted_by_errors: self.tainted_by_errors, definitions, outlives: outlives_constraints,
            relations, liveness: liveness_constraints, type_tests, advisories, universe_causes }
    }
}

/// Replace the regions of `ty` by the variables of the universal regions they name; a region
/// the signature does not declare (typeck's leftover inference variables, erased regions) is
/// a fresh existential variable, one per original region.
fn map_to_vids(tcx: &Tcx, universals: &UniversalRegions, infcx: &mut dyn BorrowckTypeOps, fresh: &mut Vec<(RegionId, RegionId)>, ty: TyId) -> TyId {
    let tys = &tcx.tys;
    let found = std::cell::RefCell::new(vec![]);
    tys.map_regions(ty, &|r, depth| { if !matches!(tys.region_kind(r), RegionKind::ReBound(d, _) if d < depth) { found.borrow_mut().push(r); } r }, 0);
    let mut replacement: Vec<(RegionId, RegionId)> = vec![];
    for r in found.into_inner() {
        if replacement.iter().any(|x| x.0 == r) { continue; }
        let mapped = match universals.indices.iter().find(|(o, _)| *o == r) {
            Some(&(_, vid)) => tys.intern_region(RegionKind::ReVar(vid as u32)),
            None if tys.region_kind(r) == RegionKind::ReErased => RegionId::ERASED,
            None => match fresh.iter().find(|x| x.0 == r) {
                Some(&(_, v)) => v,
                None => { let v = infcx.next_nll_region_var(NllRegionVariableOrigin::Existential, UniverseIndex::ROOT); fresh.push((r, v)); v }
            },
        };
        replacement.push((r, mapped));
    }
    let infcx = std::cell::RefCell::new(infcx);
    tys.map_regions(ty, &|r, depth| {
        if matches!(tys.region_kind(r), RegionKind::ReBound(d, _) if d < depth) { return r; }
        match replacement.iter().find(|x| x.0 == r) {
            // Each erased occurrence is its own region.
            Some(&(_, m)) if m == RegionId::ERASED => infcx.borrow_mut().next_nll_region_var(NllRegionVariableOrigin::Existential, UniverseIndex::ROOT),
            Some(&(_, m)) => m,
            None => r,
        }
    }, 0)
}

/// N:nll.rs `compute_regions` up to the region inference solve: `UniversalRegions::new`,
/// `free_region_relations::create`, `renumber_mir`, and `type_check` with its liveness.
/// `body` is renumbered in place.
pub fn type_check_body(tcx: &Tcx, prog: &Program, infcx: &mut dyn RegionDriverOps, body: &mut Body, input: &MirNllInput<'_>) -> MirTypeck {
    type_check_body_with_phases::<false>(tcx, prog, infcx, body, input, None)
}

pub(super) fn type_check_body_with_phases<const PHASES: bool>(tcx: &Tcx, prog: &Program, infcx: &mut dyn RegionDriverOps,
    body: &mut Body, input: &MirNllInput<'_>, phases: Option<&NllPhaseNs>) -> MirTypeck {
    let setup_timer = CpuTimer::phase::<PHASES>(phases, |p| &p.setup_renumber_ns);
    let sig = input.sig;
    // Universal regions precede every other region variable.
    let universals = UniversalRegions::from_signature(tcx, sig, || {
        let r = infcx.next_nll_region_var(NllRegionVariableOrigin::FreeRegion, UniverseIndex::ROOT);
        infcx.to_region_vid(r)
    });
    // The signature as the body sees it: the implicit environment argument, the inputs, the output.
    let raw: Vec<TyId> = sig.implicit_input.into_iter().chain(sig.inputs.iter().copied()).chain([sig.output]).collect();
    let (implied, _normalized_by_query) = infcx.implied_bounds(sig, input.nested);
    // The region-bound pairs are over the universal regions' variables (rustc builds them from the NLL
    // universals): the signature's own region identities (a closure's typeck-written `ReVar`s among them)
    // are mapped here, so that a later `ReVar(v)` always means the variable `v` of this context.
    let region_bound_pairs: Vec<(TyId, RegionId)> = implied.type_outlives.iter().map(|&(t, r)| {
        let known = |r: RegionId| universals.indices.iter().find(|(o, _)| *o == r).map(|&(_, v)| tcx.tys.intern_region(RegionKind::ReVar(v as u32)));
        (tcx.tys.map_regions(t, &|r, _| known(r).unwrap_or(r), 0), known(r).unwrap_or(r))
    }).collect();
    infcx.install_universals(&universals, &region_bound_pairs);
    let locations = LocationMap::new(body);
    let mut constraints = MirTypeckRegionConstraints::new(locations.num_points());
    let mut fresh = vec![];
    let mut normalized_inputs_and_output = vec![];
    for &ty in &raw {
        let mapped = map_to_vids(tcx, &universals, infcx, &mut fresh, ty);
        normalized_inputs_and_output.push(infcx.normalize_signature_ty(&mut constraints, mapped, input.def_span));
    }
    // The coroutine's universal yield and resume types, as the builder wrote them before renumbering.
    let universal_yield_resume = body.coroutine.as_ref().map(|c| (
        map_to_vids(tcx, &universals, infcx, &mut fresh, c.yield_ty), map_to_vids(tcx, &universals, infcx, &mut fresh, c.resume_ty)));
    // Relations known to hold between universals: implied bounds and where clauses.
    let mut n_explicit_known = 0;
    let known: Vec<(RegionVid, RegionVid)> = implied.outlives.iter().enumerate().filter_map(|(i, &(a, b))| {
        let vid = |r| universals.indices.iter().find(|(o, _)| *o == r).map(|x| x.1);
        let pair = (vid(a)?, vid(b)?);
        if i < implied.explicit_outlives { n_explicit_known += 1; }
        Some(pair)
    }).collect();
    let closure_slots = if matches!(body.source.kind, BodyKind::Closure(_)) { body.local_decls.get_ty(1).map_or(vec![], |env| {
        let env = match tcx.tys.kind(env) { TyKind::Ref(_, t, _) => *t, _ => env };
        free_regions_in_order(tcx, env)
    }) } else if matches!(body.source.kind, BodyKind::InlineConst) {
        // an inline constant's own argument is its type (InlineConstArgs `ty`): the creator instantiates it
        free_regions_in_order(tcx, body.local_decls.ty_at(0))
    } else { vec![] };

    let closure_sig_erased_offset = if matches!(body.source.kind, BodyKind::Closure(_)) { body.local_decls.get_ty(1).map_or(0, |env| {
        let env = match tcx.tys.kind(env) { TyKind::Ref(_, t, _) => *t, _ => env };
        match tcx.tys.kind(env) {
            TyKind::Closure(_, _, args) => [args.parent_args, args.closure_kind_ty].iter().flat_map(|&t| free_regions_in_order(tcx, t)).filter(|&r| r == RegionId::ERASED).count(),
            _ => 0,
        }
    }) } else { 0 };

    infcx.renumber(body);
    infcx.observe_body(body);
    drop(setup_timer);
    let results = type_check::type_check_with_phases::<PHASES>(tcx, prog, infcx, body, locations.clone(), TypeckInputs {
        normalized_inputs_and_output: &normalized_inputs_and_output, universal_yield_resume,
        universals: &universals, moves: input.moves, has_loans: input.has_loans, constraints }, phases);
    let MirTypeckResults { constraints, polonius, tainted_by_errors, errors, mir_bugs, dropck_overflows, deferred_closure_requirements } = results;
    MirTypeck { locations, universals, known, n_explicit_known, constraints, polonius, tainted_by_errors,
        summary: MirTypeckSummary { errors, mir_bugs, dropck_overflows, deferred_closure_requirements }, closure_slots, closure_sig_erased_offset }
}

/// `tcx.for_each_free_region`: the regions of `ty` not bound inside it, in visiting order.
pub fn free_regions_in_order(tcx: &Tcx, ty: TyId) -> Vec<RegionId> {
    let tys = &tcx.tys;
    let found = std::cell::RefCell::new(vec![]);
    tys.map_regions(ty, &|r, depth| { if !matches!(tys.region_kind(r), RegionKind::ReBound(d, _) if d < depth) { found.borrow_mut().push(r); } r }, 0);
    found.into_inner()
}

impl RegionDriverOps for super::infer_ctxt::BorrowckInferCtxt<'_> {
    fn has_no_opaque_types(&self) -> bool {
        self.infcx.inner.borrow_mut().opaque_types().is_empty()
    }
    fn all_region_var_infos(&self) -> Vec<(NllRegionVariableOrigin, UniverseIndex)> {
        self.infcx.inner.borrow_mut().unwrap_region_constraints().all_var_infos(&self.tcx.tys)
            .into_iter().map(|(origin, universe)| (match origin {
                crate::infer::region_constraints::RegionVariableOrigin::Nll(nll) => nll,
                crate::infer::region_constraints::RegionVariableOrigin::Misc => NllRegionVariableOrigin::Existential,
            }, universe)).collect()
    }
    fn mark_type_test_region_vars(&self, test: &TypeTest, mark: &mut dyn FnMut(RegionVid)) -> Option<()> {
        use super::region_infer::VerifyBound;
        use crate::types::Types;
        fn region(tys: &Types, r: RegionId, mark: &mut dyn FnMut(RegionVid)) {
            if let RegionKind::ReVar(v) = tys.region_kind(r) { mark(v); }
        }
        fn subject(tys: &Types, t: TyId, mark: &mut dyn FnMut(RegionVid)) {
            let mark = std::cell::RefCell::new(mark);
            tys.map_regions(t, &|r, _| { region(tys, r, *mark.borrow_mut()); r }, 0);
        }
        fn bound(tys: &Types, b: &VerifyBound, mark: &mut dyn FnMut(RegionVid)) {
            match b {
                VerifyBound::IfEq { ty, bound } => { subject(tys, *ty, mark); region(tys, *bound, mark); }
                VerifyBound::OutlivedBy(v) => mark(*v),
                VerifyBound::AnyBound(bs) | VerifyBound::AllBounds(bs) => bs.for_each(|b| bound(tys, b, mark)),
                VerifyBound::IsEmpty => {}
            }
        }
        mark(test.lower_bound);
        subject(&self.tcx.tys, test.generic_kind, mark);
        bound(&self.tcx.tys, &test.verify_bound, mark);
        Some(())
    }
    fn region_var_info(&self, vid: RegionVid) -> (NllRegionVariableOrigin, UniverseIndex) {
        use crate::infer::region_constraints::RegionVariableOrigin;
        let origin = match self.infcx.region_var_origin(vid as u32) {
            RegionVariableOrigin::Nll(origin) => origin,
            RegionVariableOrigin::Misc => NllRegionVariableOrigin::Existential,
        };
        let region = self.tcx.tys.intern_region(RegionKind::ReVar(vid as u32));
        (origin, self.infcx.inner.borrow_mut().unwrap_region_constraints().universe(&self.tcx.tys, region))
    }
    fn renumber(&mut self, body: &mut Body) {
        let mut promoted = std::mem::take(&mut body.promoted);
        super::renumber::renumber_mir(self, body, &mut promoted);
        body.promoted = promoted;
    }
    fn observe_body(&mut self, body: &Body) { super::infer_ctxt::BorrowckInferCtxt::observe_body(self, body); }
    fn install_universals(&mut self, universals: &UniversalRegions, region_bound_pairs: &[(TyId, RegionId)]) {
        self.universal_regions = Some(universals.clone());
        self.region_bound_pairs = region_bound_pairs.to_vec();
    }
    fn implied_bounds(&mut self, sig: &SignatureRegions, nested: bool) -> (ImpliedBounds, Vec<TyId>) {
        let (tcx, prog) = (self.tcx, self.prog);
        // The environment's implicit argument only contributes bounds: it is last in the query.
        let raw: Vec<TyId> = sig.inputs.iter().copied().chain([sig.output]).chain(sig.implicit_input).collect();
        let (mut bounds, normalized) = super::implied_bounds::mir_borrowck_implied_outlives_bounds(
            tcx, prog, self.root_def_id, self.infcx.typing_mode.get(), &self.param_env_id(), nested, &sig.contract.predicates, &raw, &sig.contract.assumed_wf)
            .unwrap_or_else(|_| super::implied_bounds::query_failed(tcx, prog, self.root_def_id, &sig.contract.predicates, &raw));
        // The query's external variables are the closure's universal regions; every other placeholder is residual.
        if nested { bounds.retain_instantiated_query_bounds(tcx, &sig.query_placeholders); } else { bounds.instantiate_query_bounds(tcx, &[]); }
        (bounds, normalized)
    }
    fn normalize_signature_ty(&mut self, out: &mut MirTypeckRegionConstraints, ty: TyId, span: Span) -> TyId {
        use crate::next_solver::type_op::{NormalizeSignature, ParamEnvAnd};
        let op = ParamEnvAnd { param_env: self.param_env_id(), value: NormalizeSignature { value: ty } };
        let universals = self.universal_regions.as_ref().expect("install_universals precedes signature normalization");
        match super::type_check::canonical::fully_perform_op_raw(self, universals, &self.region_bound_pairs, &self.param_env.clauses, out,
            super::type_check::Locations::All(span), span, super::constraints::ConstraintCategory::Internal, op) {
            Ok(ty) => ty,
            Err(_) => {
                self.tainted_by_errors.set(true);
                self.type_op_failed.set(true);
                if self.type_op_failure.borrow().is_none() {
                    *self.type_op_failure.borrow_mut() = Some(format!("normalize the signature type `{}`", crate::typeck::ty_to_string(false, self.prog, &self.tcx, ty)));
                }
                self.tcx.tys.error
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod scope_tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::def;
    use crate::borrowck::infer_ctxt::BorrowckInferCtxt;
    use crate::borrowck::region_infer::VerifyBound;
    use crate::borrowck::type_check_tests::collect;
    use crate::types::BoundVar;

    /// Run the front half on a real item; callers can add constraints before the final solve.
    pub(crate) fn item<'a>(tcx: &'a Tcx, prog: &'a Program, name: &str) -> (BorrowckInferCtxt<'a>, Body, MirTypeck) {
        use crate::mir::build::{build_mir, BuildCx, BuildRoot};
        use crate::tcx::{EvalCx, EvalState, TypingEnv};
        let owner = def(prog, name);
        let env = TypingEnv::fully_monomorphized(prog);
        let state = EvalState::new();
        let eval = EvalCx::new(prog, tcx, env, &state);
        let typed = tcx.typeck(prog, owner);
        assert!(typed.errors.is_empty(), "{name}: {:?}", typed.errors);
        let root = BuildRoot::new(BuildCx { tcx, prog, env, eval: &eval }, &typed).unwrap();
        let mut body = build_mir(&root, crate::borrowck::body::CheckedBody::item(prog, owner).unwrap()).unwrap();
        let mut infcx = BorrowckInferCtxt::new(tcx, prog, owner, owner, &[]);
        let sig = SignatureRegions::function(tcx, prog, owner).unwrap();
        let moves = MoveData::gather_moves(&mut body, prog, tcx, env, &|_| true);
        let input = MirNllInput { sig: &sig, moves: &moves, def_span: body.span, has_loans: false, nested: false };
        let mir = type_check_body(tcx, prog, &mut infcx, &mut body, &input);
        assert!(mir.summary.mir_bugs.is_empty(), "{name}: {:?}", mir.summary.mir_bugs);
        (infcx, body, mir)
    }

    pub(crate) fn placeholder(tcx: &Tcx, infcx: &mut dyn BorrowckTypeOps, constraints: &mut MirTypeckRegionConstraints) -> RegionVid {
        let universe = infcx.create_next_universe();
        let p = tcx.tys.intern_region(RegionKind::RePlaceholder { universe, var: BoundVar(0) });
        let r = constraints.placeholder_region(infcx, tcx, p);
        infcx.to_region_vid(r)
    }

    #[test]
    fn opaque_entry_preserves_placeholders_in_key_and_hidden_type() {
        use crate::consts::GenericArg;
        use crate::infer::opaque_types::{OpaqueTypeKey, ProvisionalHiddenType};
        let (prog, tcx) = collect("trait Bound<'a> {} fn opaque<'a: 'a>(x: &'a u32) -> impl Bound<'a> { loop {} } fn f() {}");
        let (mut infcx, _, mut mir) = item(&tcx, &prog, "f");
        let vids = std::array::from_fn(|_| placeholder(&tcx, &mut infcx, &mut mir.constraints));
        let original = mir.definitions(&infcx);
        mir.constraints.eliminated_placeholders.extend(vids);
        let empty = mir.definitions(&infcx);
        for v in vids { assert_eq!(empty[v as usize].origin, NllRegionVariableOrigin::Existential); }

        let [arg, hidden] = vids.map(|v| tcx.tys.intern_region(RegionKind::ReVar(v as u32)));
        let opaque = prog.opaque_types_defined_by[&def(&prog, "opaque")][0];
        let key = OpaqueTypeKey { def_id: opaque, args: tcx.tys.mk_list(&[GenericArg::Lifetime(arg); 2]) };
        let ty = tcx.tys.intern(TyKind::Ref(false, tcx.tys.u32_, hidden));
        infcx.infcx.inner.borrow_mut().opaque_types().register(key, ProvisionalHiddenType::new(ty));

        let defs = mir.definitions(&infcx);
        for v in vids {
            let v = v as usize;
            assert_eq!((defs[v].origin, defs[v].universe, defs[v].external_name),
                (original[v].origin, original[v].universe, original[v].external_name), "opaque capture of region {v}");
        }
    }

    #[test]
    fn downgrade_preserves_referenced_placeholder_in_all_builds() {
        use crate::borrowck::constraints::{ConstraintCategory, OutlivesConstraint};
        let (prog, tcx) = collect("fn f() {}");
        let (mut infcx, _, mut mir) = item(&tcx, &prog, "f");
        let first = infcx.num_region_vars();
        let mut candidates = Vec::new();
        for _ in 0..11 { candidates.push(placeholder(&tcx, &mut infcx, &mut mir.constraints)); }
        let original = mir.definitions(&infcx);
        let c = &mut mir.constraints;
        c.eliminated_placeholders = candidates.clone();
        let reg = |i: usize| tcx.tys.intern_region(RegionKind::ReVar(candidates[i] as u32));
        let ty = |i| tcx.tys.intern(TyKind::Ref(false, tcx.tys.i32_, reg(i)));
        c.outlives_constraints.push(OutlivesConstraint { sup: candidates[0], sub: candidates[1], location: None,
            span: Default::default(), category: ConstraintCategory::Usage, from_closure: false });
        c.type_tests.push(TypeTest { lower_bound: candidates[2], generic_kind: ty(3), span: Default::default(),
            verify_bound: VerifyBound::AllBounds(FromIterator::from_iter([VerifyBound::OutlivedBy(candidates[4]),
                VerifyBound::AnyBound(FromIterator::from_iter([VerifyBound::IfEq { ty: ty(5), bound: reg(6) }]))])) });
        c.advisories.push(Advisory { sup: candidates[7], sub: candidates[8], span: Default::default(),
            category: ConstraintCategory::Usage, callable: crate::infer::outlives::components::Callable::Closure });
        c.liveness_constraints.add_point(candidates[9], 0);
        let defs = mir.definitions(&infcx);
        for &v in &candidates[..10] {
            let v = v as usize;
            assert_eq!((defs[v].origin, defs[v].universe, defs[v].external_name),
                (original[v].origin, original[v].universe, original[v].external_name), "referenced placeholder {}", v - first);
        }
        let mut fake = crate::borrowck::type_check_tests::Fake::new(&tcx, 0);
        fake.regions = infcx.all_region_var_infos();
        let conservative = mir.definitions(&fake);
        for &v in &candidates { assert_eq!(conservative[v as usize].origin, original[v as usize].origin, "driver cannot inspect the type test"); }

        let dead = defs[candidates[10] as usize];
        assert_eq!((dead.origin, dead.universe, dead.external_name), (NllRegionVariableOrigin::Existential, UniverseIndex::ROOT, None));
    }
}
