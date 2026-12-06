// ported from N:rustc_borrowck/src/region_infer/region_context.rs @8d1a764
use crate::types::{AliasTy, AliasTyKind};
use super::{NllRegionVariableOrigin as Origin, RegionDefinition, RegionErrorKind, Advisory, TypeTest, VerifyBound, ConstraintSccs, ReverseSccs};
use super::values::{LivenessValues, PlaceholderIndices, RegionElement, RegionValues};
use crate::borrowck::constraints::{ConstraintCategory as Category, OutlivesConstraint, OutlivesConstraintSet, RegionVid, ReturnConstraint};
use crate::borrowck::constraints::graph::ConstraintGraph;
use crate::borrowck::handle_placeholders::{LoweredConstraints, RegionTracker};
use crate::borrowck::type_check::free_region_relations::UniversalRegionRelations;
use std::collections::VecDeque;
use crate::types::{TyId, TyKind, RegionId, RegionKind};
use crate::tcx::Tcx;
use crate::program::Program;

pub struct RegionInferenceContext {
    pub definitions: Vec<RegionDefinition>,
    pub constraint_sccs: ConstraintSccs,
    pub scc_values: RegionValues,
    pub universal_region_relations: UniversalRegionRelations,
    pub errors: Vec<RegionErrorKind>,
    pub advisory_failures: Vec<usize>,
    pub propagated_outlives_requirements: Vec<OutlivesConstraint>,
    pub propagated_type_requirements: Vec<super::ClosureTypeRequirement>,
    constraints: OutlivesConstraintSet,
    constraint_graph: std::cell::OnceCell<ConstraintGraph>,
    scc_annotations: Vec<RegionTracker>,
    liveness_constraints: LivenessValues,
}
impl RegionInferenceContext {
    pub fn solve(tcx: &Tcx, prog: &Program, lowered: LoweredConstraints, universal_region_relations: UniversalRegionRelations,
        liveness_constraints: LivenessValues, num_points: usize, type_tests: &[TypeTest], advisories: &[Advisory], nested: bool) -> Self {
        let LoweredConstraints { definitions, constraint_sccs, scc_annotations, outlives_constraints } = lowered;
        let mut placeholders = PlaceholderIndices::default();
        let mut has_placeholders = false;
        for d in &definitions { if let Origin::Placeholder(p) = d.origin { placeholders.insert(p); has_placeholders = true; } }
        let mut scc_values = RegionValues::new(constraint_sccs.num_sccs(), num_points, definitions.iter().enumerate().filter(|(_,d)| d.origin == Origin::FreeRegion).map(|(r,_)|r as RegionVid).collect(), placeholders);
        for (r, d) in definitions.iter().enumerate() {
            let r = r as RegionVid;
            let scc = constraint_sccs.scc(r);
            match d.origin {
                Origin::FreeRegion => scc_values.add_free_region(scc, r),
                Origin::Placeholder(p) => scc_values.add_placeholder(scc, p),
                Origin::Existential => (),
            }
            if let Some(live) = liveness_constraints.point_liveness(r) { scc_values.merge_liveness(scc, live); }
        }
        let constraint_graph = std::cell::OnceCell::new();
        let mut this = Self { definitions, constraint_sccs, scc_values, universal_region_relations,
            errors: vec![], advisory_failures: vec![], propagated_outlives_requirements: vec![], propagated_type_requirements: vec![], constraints: outlives_constraints,
            constraint_graph, scc_annotations, liveness_constraints };
        this.propagate_constraints();
        if !type_tests.is_empty() { this.check_type_tests(tcx, prog, type_tests, nested); }
        this.check_advisories(advisories, nested);
        // Without constraints every free region's value is itself alone, and `'static`'s is every free
        // region: each outlives what its value holds (reflexively; `'static` outlives them all), so
        // only a placeholder (whose value may hold liveness points) can still fail.
        if !this.constraints.is_empty() || has_placeholders { this.check_universal_regions(tcx, nested); }
        this
    }
    fn propagate_constraints(&mut self) {
        let fr_static = self.universal_region_relations.universal_regions.fr_static;
        let static_scc = ((fr_static as usize) < self.definitions.len()).then(|| self.constraint_sccs.scc(fr_static));
        let mut propagate = |a| {
            if Some(a) == static_scc && self.scc_values.is_all_points(a) {
                self.scc_values.fill_all(a);
            } else {
                for &b in self.constraint_sccs.successors(a) { self.scc_values.add_region(a, b); }
            }
        };
        // Without constraints only `'static` has successors (handle_placeholders.rs).
        if self.constraints.is_empty() {
            if let Some(a) = static_scc { propagate(a); }
        } else {
            for a in self.constraint_sccs.all_sccs() {
                crate::preempt::point();
                propagate(a);
            }
        }
    }
    pub fn liveness_constraints(&self) -> &LivenessValues { &self.liveness_constraints }
    pub fn outlives_constraints(&self) -> &OutlivesConstraintSet { &self.constraints }
    pub fn with_liveness(&self, tcx: &Tcx, prog: &Program, liveness: LivenessValues, num_points: usize, tests: &[TypeTest], advisories: &[Advisory], nested: bool) -> Self {
        let lowered = LoweredConstraints { definitions: self.definitions.clone(), constraint_sccs: self.constraint_sccs.clone(),
            scc_annotations: self.scc_annotations.clone(), outlives_constraints: self.constraints.clone() };
        Self::solve(tcx, prog, lowered, self.universal_region_relations.clone(), liveness, num_points, tests, advisories, nested)
    }
    pub fn region_contains_all_points(&self, r: RegionVid) -> bool {
        self.scc_values.is_all_points(self.constraint_sccs.scc(r))
    }
    pub fn first_point_not_in_region(&self, r: RegionVid, lo: usize, hi: usize) -> Option<usize> {
        self.scc_values.first_absent_in(self.constraint_sccs.scc(r), lo, hi)
    }
    pub fn region_contains_point(&self, r: RegionVid, point: usize) -> bool { self.scc_values.contains_point(self.constraint_sccs.scc(r), point) }
    pub fn universal_regions_outlived_by(&self, r: RegionVid) -> impl Iterator<Item=RegionVid> + '_ {
        self.scc_values.universal_regions_outlived_by(self.constraint_sccs.scc(r))
    }
    pub fn eval_equal(&self, a: RegionVid, b: RegionVid) -> bool { self.eval_outlives(a,b) && self.eval_outlives(b,a) }
    pub fn eval_outlives(&self, sup: RegionVid, sub: RegionVid) -> bool {
        let a = self.constraint_sccs.scc(sup);
        let b = self.constraint_sccs.scc(sub);
        if a == b { return true; }
        let relations = &self.universal_region_relations;
        let fr_static = relations.universal_regions.fr_static;
        if sub != fr_static && !self.scc_annotations[a as usize].can_name_all_placeholders(self.scc_annotations[b as usize]) {
            return self.eval_outlives(sup, fr_static);
        }
        if !self.scc_values.universal_regions_outlived_by(b).all(|r1| {
            self.scc_values.universal_regions_outlived_by(a).any(|r2| relations.outlives(r2,r1))
        }) { return false; }
        relations.universal_regions.is_universal_region(sup) || self.scc_values.contains_points(a,b)
    }
    fn to_region_vid(&self, tys: &crate::types::Types, r: RegionId) -> RegionVid {
        match tys.region_kind(r) {
            RegionKind::ReVar(v) => v as RegionVid,
            RegionKind::ReStatic => self.universal_region_relations.universal_regions.fr_static,
            _ => panic!("type-test region was not renumbered"),
        }
    }
    fn eval_verify_bound(&self, tcx: &Tcx, prog: &Program, generic_ty: TyId, lower: RegionVid, bound: &VerifyBound) -> bool {
        match bound {
            VerifyBound::IfEq { ty, bound } => {
                let generic_ty = self.normalize_to_scc_representatives(&tcx.tys,generic_ty);
                let ty = self.normalize_to_scc_representatives(&tcx.tys,*ty);
                let bound = match tcx.tys.region_kind(*bound) {
                    RegionKind::ReBound(..) => *bound,
                    _ => tcx.tys.intern_region(RegionKind::ReVar(self.scc_annotations[self.constraint_sccs.scc(self.to_region_vid(&tcx.tys,*bound)) as usize].representative.rvid())),
                };
                extract_verify_if_eq(tcx,prog,ty,bound,generic_ty).is_some_and(|r| {
                    let (sup, nvars) = (self.to_region_vid(&tcx.tys,r), self.constraint_sccs.num_vars());
                    assert!((sup as usize) < nvars && (lower as usize) < nvars, "IfEq verify bound: sup {sup} ({:?}) lower {lower} of {nvars} region variables; generic_ty {generic_ty:?} ty {ty:?} bound {bound:?}", tcx.tys.region_kind(r));
                    self.eval_outlives(sup,lower)
                })
            }
            VerifyBound::IsEmpty => self.scc_values.elements_contained_in(self.constraint_sccs.scc(lower)).next().is_none(),
            VerifyBound::OutlivedBy(r) => {
                let nvars = self.constraint_sccs.num_vars();
                assert!((*r as usize) < nvars && (lower as usize) < nvars, "OutlivedBy verify bound: bound region {r} lower {lower} of {nvars} region variables; generic_ty {generic_ty:?}");
                self.eval_outlives(*r, lower)
            }
            VerifyBound::AnyBound(bs) => bs.iter().any(|b| self.eval_verify_bound(tcx,prog,generic_ty,lower,b)),
            VerifyBound::AllBounds(bs) => bs.iter().all(|b| self.eval_verify_bound(tcx,prog,generic_ty,lower,b)),
        }
    }
    fn normalize_to_scc_representatives(&self, tys: &crate::types::Types, ty: TyId) -> TyId {
        tys.map_regions(ty,&|r,_| match tys.region_kind(r) {
            RegionKind::ReBound(..) => r,
            _ => tys.intern_region(RegionKind::ReVar(self.scc_annotations[self.constraint_sccs.scc(self.to_region_vid(tys,r)) as usize].representative.rvid())),
        },0)
    }
    fn check_type_tests(&mut self, tcx: &Tcx, prog: &Program, tests: &[TypeTest], nested: bool) {
        let mut failed = vec![];
        for (test,t) in tests.iter().enumerate() {
            if self.eval_verify_bound(tcx,prog,t.generic_kind,t.lower_bound,&t.verify_bound) { continue; }
            if nested && self.try_promote_type_test(tcx,t) { continue; }
            failed.push((tcx.tys.erase_all_regions(t.generic_kind),test));
        }
        let static_scc = self.constraint_sccs.scc(self.universal_region_relations.universal_regions.fr_static);
        let mut reported = crate::fxhash::HashSet::default();
        for &(ty,test) in &failed {
            let t = &tests[test];
            if self.constraint_sccs.scc(t.lower_bound) != static_scc && failed.iter().any(|&(other,i)|
                ty == other && tests[i].span == t.span && self.constraint_sccs.scc(tests[i].lower_bound) == static_scc) { continue; }
            if reported.insert((ty,t.lower_bound,t.span)) { self.errors.push(RegionErrorKind::TypeTest { test }); }
        }
    }
    fn check_advisories(&mut self, advisories: &[Advisory], nested: bool) {
        // A closure body's requirement needs its parent environment; propagating advisories is out of scope.
        if nested || advisories.is_empty() { return; }
        let mut reported = crate::fxhash::HashSet::default();
        // the SCCs each SCC is contained in (the reverse of `successors`), built for the first advisory that does
        // not hold as solved
        let mut containers: Option<ReverseSccs> = None;
        for (index, a) in advisories.iter().enumerate() {
            if self.eval_outlives(a.sup, a.sub) { continue; }
            let containers = containers.get_or_insert_with(|| self.constraint_sccs.reverse());
            if !self.advisory_would_fail(a, containers) { continue; }
            if reported.insert((self.constraint_sccs.scc(a.sup), self.constraint_sccs.scc(a.sub), a.span)) { self.advisory_failures.push(index); }
        }
    }
    /// Whether `sup: sub`, added as a constraint, would make a universal region outlive one it is not known to: the
    /// universal regions whose SCC contains `sup`'s (its own included) would then hold the universal regions `sub`'s
    /// value holds. An inference region in `sup` grows to meet the requirement, as it would under the constraint, so
    /// it alone never fails it. (A requirement met only by a longer loan, not by a universal region, is not seen.)
    fn advisory_would_fail(&self, a: &Advisory, containers: &ReverseSccs) -> bool {
        let sccs = &self.constraint_sccs;
        let held: Vec<RegionVid> = self.scc_values.universal_regions_outlived_by(sccs.scc(a.sub)).collect();
        if held.is_empty() { return false; }
        let mut seen = vec![false; sccs.num_sccs()];
        let mut stack = vec![sccs.scc(a.sup)];
        seen[sccs.scc(a.sup) as usize] = true;
        while let Some(s) = stack.pop() {
            for &c in containers.predecessors(s) { if !seen[c as usize] { seen[c as usize] = true; stack.push(c); } }
        }
        let relations = &self.universal_region_relations;
        relations.universal_regions.universal_regions_iter()
            .any(|u| seen[sccs.scc(u) as usize] && held.iter().any(|&x| u != x && !relations.outlives(u, x)))
    }
    fn try_promote_type_test(&mut self, tcx: &Tcx, test: &TypeTest) -> bool {
        let Some(subject) = self.try_promote_type_test_subject(tcx,test.generic_kind) else { return false; };
        let scc = self.constraint_sccs.scc(test.lower_bound);
        let universal_regions = &self.universal_region_relations.universal_regions;
        // A placeholder from a higher universe in the lower bound requires `'static`.
        if self.scc_values.elements_contained_in(scc).any(|e| matches!(e,RegionElement::PlaceholderRegion(_))) {
            self.propagated_type_requirements.push(super::ClosureTypeRequirement { subject, outlived_free_region: universal_regions.fr_static, blame_span: test.span });
            return true;
        }
        // For each region outlived by the lower bound, the non-local upper bounds of it; (rustc
        // asserts only that some universal region is outlived, a region may have no non-local bound).
        let mut found_outlived_universal_region = false;
        let mut bounds = Vec::new();
        for ur in self.scc_values.universal_regions_outlived_by(scc) {
            found_outlived_universal_region = true;
            bounds.extend(self.universal_region_relations.non_local_upper_bounds(ur));
        }
        assert!(found_outlived_universal_region, "promotable type test without a universal lower bound");
        self.propagated_type_requirements.extend(bounds.into_iter().map(|outlived_free_region|
            super::ClosureTypeRequirement { subject,outlived_free_region,blame_span:test.span }));
        true
    }
    fn try_promote_type_test_subject(&self, tcx: &Tcx, ty: TyId) -> Option<TyId> {
        let failed = std::cell::Cell::new(false);
        let ty = tcx.tys.map_regions(ty,&|r,_| {
            if matches!(tcx.tys.region_kind(r),RegionKind::ReBound(..)) { return r; }
            let vid = self.to_region_vid(&tcx.tys,r);
            self.universal_regions_outlived_by(vid)
                .filter(|&ur| !self.universal_region_relations.universal_regions.is_local_free_region(ur))
                .find(|&ur| self.eval_equal(ur,vid))
                .map(|ur| tcx.tys.intern_region(RegionKind::ReVar(ur)))
                .unwrap_or_else(|| { failed.set(true); r })
        },0);
        if failed.get() { None } else { Some(ty) }
    }
    fn check_universal_regions(&mut self, tcx: &Tcx, nested: bool) {
        for fr in 0..self.definitions.len() as RegionVid {
            match self.definitions[fr as usize].origin {
                Origin::FreeRegion => self.check_universal_region(tcx, fr, nested),
                Origin::Placeholder(p) => self.check_bound_universal_region(fr, p),
                Origin::Existential => (),
            }
        }
    }
    fn check_universal_region(&mut self, tcx: &Tcx, longer_fr: RegionVid, nested: bool) {
        let scc = self.constraint_sccs.scc(longer_fr);
        let representative = self.scc_annotations[scc as usize].representative.rvid();
        let (single, collected);
        let shorter_regions: &[RegionVid] = if representative != longer_fr { single = [representative]; &single } else {
            // (the usual body: every region it outlives is one it is known to outlive, nothing is collected)
            if self.scc_values.universal_regions_outlived_by(scc).all(|s| self.universal_region_relations.outlives(longer_fr, s)) { return; }
            collected = self.scc_values.universal_regions_outlived_by(scc).collect::<Vec<_>>(); &collected
        };
        let mut error_reported = false;
        for &shorter_fr in shorter_regions {
            if self.universal_region_relations.outlives(longer_fr, shorter_fr) { continue; }
            if nested && self.try_propagate_universal_region_error(tcx, longer_fr, shorter_fr) { continue; }
            self.errors.push(RegionErrorKind::RegionError { longer_fr, shorter_fr, is_reported: !error_reported });
            error_reported = true;
        }
    }
    fn try_propagate_universal_region_error(&mut self, tcx: &Tcx, longer: RegionVid, shorter: RegionVid) -> bool {
        let minus = self.universal_region_relations.non_local_lower_bounds(longer);
        if minus.is_empty() { return false; }
        let plus = self.universal_region_relations.non_local_upper_bounds(shorter);
        let mut constraints = vec![];
        for a in minus { for &b in &plus { constraints.push((a,b)); } }
        let subset: Vec<_> = constraints.iter().copied().filter(|&(a,b)| self.eval_outlives(a,b)).collect();
        let propagated = if subset.is_empty() { constraints } else { subset };
        assert!(!propagated.is_empty());
        let blame = self.best_blame_constraint(tcx,longer,Origin::FreeRegion,shorter).expect("propagated region relation has no constraint path");
        self.propagated_outlives_requirements.extend(propagated.into_iter().map(|(sup,sub)| OutlivesConstraint { sup,sub,..blame }));
        true
    }
    fn check_bound_universal_region(&mut self, longer_fr: RegionVid, placeholder: crate::types::RegionId) {
        let scc = self.constraint_sccs.scc(longer_fr);
        if let Some(element) = self.scc_values.elements_contained_in(scc).find(|e| *e != RegionElement::PlaceholderRegion(placeholder)) {
            let illegally_outlived_r = match element {
                RegionElement::RootUniversalRegion(r) => r,
                RegionElement::PlaceholderRegion(p) => self.definitions.iter().position(|d| d.origin == Origin::Placeholder(p)).unwrap() as RegionVid,
                RegionElement::Location(p) => self.constraint_path_to(longer_fr, |r| self.liveness_constraints.is_live_at_point_eagerly(r,p), true).unwrap().1,
            };
            self.errors.push(RegionErrorKind::PlaceholderOutlivesIllegalRegion { longer_fr, illegally_outlived_r });
        }
    }
    pub fn constraint_path_to(&self, from: RegionVid, target: impl Fn(RegionVid) -> bool, include_placeholder_static: bool)
        -> Option<(Vec<OutlivesConstraint>, RegionVid)> {
        self.find_constraint_path_between_regions_inner(true, from, &target, include_placeholder_static)
            .or_else(|| self.find_constraint_path_between_regions_inner(false, from, &target, include_placeholder_static))
    }
    fn find_constraint_path_between_regions_inner(&self, ignore_opaque: bool, from: RegionVid,
        target: &impl Fn(RegionVid) -> bool, include_placeholder_static: bool) -> Option<(Vec<OutlivesConstraint>,RegionVid)> {
        let mut context = vec![None; self.definitions.len()];
        let mut visited = vec![false; self.definitions.len()];
        visited[from as usize] = true;
        let mut deque = VecDeque::from([from]);
        let fr_static = self.universal_region_relations.universal_regions.fr_static;
        while let Some(r) = deque.pop_front() {
            crate::preempt::point();
            if target(r) {
                let mut path = vec![];
                let mut p = r;
                while p != from {
                    let c: OutlivesConstraint = context[p as usize].unwrap(); p = c.sup; path.push(c);
                }
                path.reverse(); return Some((path,r));
            }
            let mut handle = |c: OutlivesConstraint| {
                let sub = c.sub as usize;
                if !visited[sub] { visited[sub] = true; context[sub] = Some(c); deque.push_back(c.sub); }
            };
            if r == fr_static {
                for sub in 0..self.definitions.len() as RegionVid { handle(OutlivesConstraint { sup: r, sub, location: None, span: Default::default(), category: Category::Internal, from_closure: false }); }
            } else {
                let graph = self.constraint_graph.get_or_init(|| self.constraints.graph(self.definitions.len()));
                for c in graph.outgoing_edges_from_graph(r, &self.constraints) {
                    if (!include_placeholder_static && matches!(c.category, Category::OutlivesUnnameablePlaceholder(_)))
                        || (ignore_opaque && c.category == Category::OpaqueType) { continue; }
                    handle(c);
                }
            }
        }
        None
    }
    pub fn best_blame_constraint(&self, tcx: &Tcx, from: RegionVid, from_origin: Origin, to: RegionVid) -> Option<OutlivesConstraint> {
        let mut path = self.constraint_path_to(from, |r| r == to, true)?.0;
        if let Some(unnameable) = path.iter().find_map(|c| match c.category { Category::OutlivesUnnameablePlaceholder(r) => Some(r), _ => None }) {
            if unnameable != from { path = self.constraint_path_to(from, |r| r == unnameable, false)?.0; }
        }
        let blame_source = from_origin == Origin::FreeRegion;
        // N:region_infer/region_context.rs:711-727: an implicit unsizing coercion to an ADT
        // over a trait object ranks just after returns when blaming `'static`, unless a
        // type annotation is on the path.
        let fr_static = self.universal_region_relations.universal_regions.fr_static;
        let annotated = path.iter().any(|c| matches!(c.category, Category::TypeAnnotation(_)));
        let interest = |c: &OutlivesConstraint| match c.category {
            Category::Cast { unsize_to: Some(unsize_ty), is_implicit_coercion: true, .. }
                if to == fr_static
                    && matches!(tcx.tys.kind(unsize_ty), TyKind::Adt(_, args, _) if tcx.tys.list(*args).iter().any(|&a| matches!(tcx.tys.kind(a), TyKind::Dyn(..))))
                    && !annotated => 1,
            category => category.interest(),
        };
        let best = if blame_source { path.iter().enumerate().rev().min_by_key(|(_,c)| interest(c)) }
            else { path.iter().enumerate().min_by_key(|(_,c)| interest(c)) }?;
        if matches!(best.1.category, Category::Return(_)) && path.get(best.0 + 1).is_some_and(|c| c.category == Category::OpaqueType) { return Some(path[best.0 + 1]); }
        let mut blamed = path[best.0];
        if blamed.category == Category::Return(ReturnConstraint::Normal) {
            if let Some(field) = path.iter().find_map(|c| if let Category::ClosureUpvar(f) = c.category { Some(f) } else { None }) {
                blamed.category = Category::Return(ReturnConstraint::ClosureUpvar(field));
            }
        }
        Some(blamed)
    }
}

// ported from N:rustc_infer/src/infer/outlives/test_type_match.rs @8d1a764
pub(super) fn extract_verify_if_eq(tcx: &Tcx, prog: &Program, pattern: TyId, bound: RegionId, value: TyId) -> Option<RegionId> {
    let mut matcher = MatchAgainstHigherRankedOutlives { tcx, prog, map: Default::default() };
    if !matcher.tys(pattern,value,0) { return None; }
    Some(match tcx.tys.region_kind(bound) {
        RegionKind::ReBound(0,b) => matcher.map.get(&b).copied().unwrap_or_else(|| tcx.tys.intern_region(RegionKind::ReStatic)),
        RegionKind::ReBound(..) => panic!("escaping verify-if-eq bound"),
        _ => bound,
    })
}
struct MatchAgainstHigherRankedOutlives<'a> {
    tcx: &'a Tcx,
    prog: &'a Program,
    map: crate::fxhash::HashMap<crate::types::BoundVar,RegionId>,
}
impl MatchAgainstHigherRankedOutlives<'_> {
    fn regions(&mut self, pattern: RegionId, value: RegionId, depth: u32) -> bool {
        match self.tcx.tys.region_kind(pattern) {
            RegionKind::ReBound(d,b) if d == depth => *self.map.entry(b).or_insert(value) == value,
            _ => pattern == value,
        }
    }
    fn list(&mut self, a: &[TyId], b: &[TyId], depth: u32) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(&a,&b)| self.tys(a,b,depth))
    }
    fn args(&mut self, d: crate::program::DefId, a: &[TyId], b: &[TyId], ar: crate::types::RegionArgsId, br: crate::types::RegionArgsId, depth: u32, variances: bool) -> bool {
        let tcx = self.tcx;
        let indices = if variances { tcx.adts.get(&d).map(|a| a.generic_indices())
            .or_else(|| tcx.fn_sig(self.prog, d).map(|s| s.generic_indices())) } else { None };
        let bi = |i| tcx.variances_of(self.prog, d).get(i) == Some(&crate::types::variance::V::Bi);
        if a.len() != b.len() || !a.iter().zip(b).enumerate().all(|(i,(&a,&b))|
            indices.and_then(|g| g.types_consts.get(i)).is_some_and(|&i| bi(i as usize)) || self.tys(a,b,depth)) { return false; }
        let ar = tcx.tys.region_args(ar); let br = tcx.tys.region_args(br);
        ar.len() == br.len() && ar.iter().zip(br.iter()).enumerate().all(|(i,(&a,&b))|
            indices.and_then(|g| g.lifetimes.get(i)).is_some_and(|&i| bi(i as usize)) || self.regions(a,b,depth))
    }
    // Native const arguments participate in the same higher-ranked matching.
    // rustc_infer/src/infer/outlives/test_type_match.rs:207-216 @8d1a764.
    fn consts(&mut self, a: crate::consts::Const, b: crate::consts::Const, depth: u32) -> bool {
        use crate::consts::{ConstKind, GenericArg, ValTreeKind};
        if a == b { return true; }
        let tys = &self.tcx.tys;
        match (tys.const_kind(a),tys.const_kind(b)) {
            (ConstKind::Infer(_),_) | (_,ConstKind::Infer(_)) => panic!("unresolved const inference"),
            (ConstKind::Error,_) | (_,ConstKind::Error) => true,
            (ConstKind::Alias(ar,a),ConstKind::Alias(br,b)) => {
                debug_assert_eq!(ar,br);
                if a.kind != b.kind || tys.list(a.args).len() != tys.list(b.args).len() { return false; }
                for (&a,&b) in tys.list(a.args).iter().zip(tys.list(b.args).iter()) {
                    let matched = match (a,b) {
                        (GenericArg::Type(a),GenericArg::Type(b)) => self.tys(a,b,depth),
                        (GenericArg::Lifetime(a),GenericArg::Lifetime(b)) => self.regions(a,b,depth),
                        (GenericArg::Const(a),GenericArg::Const(b)) => self.consts(a,b,depth),
                        _ => false,
                    };
                    if !matched { return false; }
                }
                true
            }
            (ConstKind::Value(a),ConstKind::Value(b)) => match (a.valtree.kind(),b.valtree.kind()) {
                (ValTreeKind::Leaf(a),ValTreeKind::Leaf(b)) => a == b,
                (ValTreeKind::Branch(a),ValTreeKind::Branch(b)) => {
                    if a.len() != b.len() { return false; }
                    for i in 0..a.len() { if !self.consts(a[i],b[i],depth) { return false; } }
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }
    fn tys(&mut self, a: TyId, b: TyId, depth: u32) -> bool {
        let tys = &self.tcx.tys;
        if matches!(tys.kind(a),TyKind::Error | TyKind::Bound(..)) { return false; }
        if a == b { return true; }
        match (tys.kind(a),tys.kind(b)) {
            (TyKind::Ref(am,a,ar),TyKind::Ref(bm,b,br)) => am == bm && self.regions(*ar,*br,depth) && self.tys(*a,*b,depth),
            (TyKind::Ptr(am,a),TyKind::Ptr(bm,b)) => am == bm && self.tys(*a,*b,depth),
            (TyKind::Slice(a),TyKind::Slice(b)) => self.tys(*a,*b,depth),
            (TyKind::Tuple(a),TyKind::Tuple(b)) => self.list(tys.list(*a),tys.list(*b),depth),
            (TyKind::Const(a),TyKind::Const(b)) => self.consts(*a,*b,depth),
            (TyKind::Array(a,an),TyKind::Array(b,bn)) => self.tys(*a,*b,depth) && self.consts(*an,*bn,depth),
            (TyKind::Adt(ad,a,ar),TyKind::Adt(bd,b,br)) | (TyKind::FnDef(ad,a,ar),TyKind::FnDef(bd,b,br)) =>
                ad == bd && self.args(*ad,tys.list(*a),tys.list(*b),*ar,*br,depth,true),
            (TyKind::Alias(_, AliasTy { kind: ak, args: a, regions: ar }),TyKind::Alias(_, AliasTy { kind: bk, args: b, regions: br }))
                if matches!(ak, AliasTyKind::Projection { .. } | AliasTyKind::Opaque { .. }) => ak == bk && {
                    // Relate<AliasTy> (rustc_type_ir/src/relate.rs:224-240): opaques and RPITIT
                    // projections relate through their declared variances (opt_alias_variances,
                    // rustc_middle/src/ty/util.rs:954-974; bivariant arguments are skipped), other
                    // projections invariantly.
                    let declared = self.tcx.alias_declared_variances(self.prog, *ak);
                    let bi = |region: bool, i: usize| declared.as_ref().is_some_and(|(indices, vs)| {
                        let indices = if region { &indices.lifetimes } else { &indices.types_consts };
                        indices.get(i).is_some_and(|&i| vs.get(i as usize) == Some(&crate::types::variance::V::Bi))
                    });
                    let ar = tys.region_args(*ar); let br = tys.region_args(*br);
                    tys.list(*a).len() == tys.list(*b).len() && ar.len() == br.len()
                        && tys.list(*a).iter().zip(tys.list(*b)).enumerate().all(|(i,(&a,&b))| bi(false,i) || self.tys(a,b,depth))
                        && ar.iter().zip(br.iter()).enumerate().all(|(i,(&a,&b))| bi(true,i) || self.regions(a,b,depth))
                },
            (TyKind::FnPtr(a,ao,ah,_),TyKind::FnPtr(b,bo,bh,_)) => ah == bh && self.list(tys.list(*a),tys.list(*b),depth+1) && self.tys(*ao,*bo,depth+1),
            (TyKind::Closure(af, ae, crate::types::ClosureArgs { parent_args: ao, closure_kind_ty: ak, closure_sig_as_fn_ptr_ty: a, tupled_upvars_ty: au }),TyKind::Closure(bf, be, crate::types::ClosureArgs { parent_args: bo, closure_kind_ty: bk, closure_sig_as_fn_ptr_ty: b, tupled_upvars_ty: bu })) => af == bf && ae == be
                && self.tys(*ak,*bk,depth) && self.tys(*a,*b,depth) && self.tys(*au,*bu,depth) && self.tys(*ao,*bo,depth),
            (TyKind::Dyn(ad,a,ab,ar,al,_,aa),TyKind::Dyn(bd,b,bb,br,bl,_,ba)) => ad == bd && aa == ba
                && self.args(*ad,tys.list(*a),tys.list(*b),*ar,*br,depth+1,false) && self.regions(*al,*bl,depth)
                && tys.list(*ab).len() == tys.list(*bb).len() && tys.list(*ab).iter().zip(tys.list(*bb)).all(|((ad,a,_),(bd,b,_))| ad == bd && self.tys(*a,*b,depth+1)),
            _ => false,
        }
    }
}

#[cfg(test)]
mod chk1_tests {
    use super::*;
    use crate::borrowck::constraints::graph::CsrGraph;
    use crate::borrowck::constraints::ConstraintSccIndex;
    use crate::borrowck::handle_placeholders::{compute_sccs_applying_placeholder_outlives_constraints as lower, SccAnnotations};
    use crate::borrowck::universal_regions::{RegionClassification as Class, UniversalRegions};
    use crate::types::{BoundVar, UniverseIndex};

    fn definition(origin: Origin, universe: u32) -> RegionDefinition { RegionDefinition { origin, universe: UniverseIndex(universe), external_name: None } }
    fn constraints(edges: &[(RegionVid, RegionVid)]) -> OutlivesConstraintSet {
        let mut set = OutlivesConstraintSet::default();
        for &(sup, sub) in edges { set.push(OutlivesConstraint { sup, sub, category: Category::Assignment, location: None, span: Default::default(), from_closure: false }); }
        set
    }
    fn successors(graph: &CsrGraph, node: RegionVid) -> Vec<RegionVid> { graph.successors(node).collect() }

    /// Seed the old solver's rows independently and union every successor, including those of 'static.
    fn compare_edge_propagation(cx: &RegionInferenceContext, points: usize) {
        let sccs = &cx.constraint_sccs;
        let mut ps = PlaceholderIndices::default();
        let mut free = Vec::new();
        for (v, d) in cx.definitions.iter().enumerate() {
            match d.origin {
                Origin::FreeRegion => free.push(v as RegionVid),
                Origin::Placeholder(p) => { ps.insert(p); }
                Origin::Existential => {}
            }
        }
        let mut expected = RegionValues::new(sccs.num_sccs(), points, free, ps);
        for (v, d) in cx.definitions.iter().enumerate() {
            let v = v as RegionVid;
            let row = sccs.scc(v);
            match d.origin {
                Origin::FreeRegion => expected.add_free_region(row, v),
                Origin::Placeholder(p) => expected.add_placeholder(row, p),
                Origin::Existential => {}
            }
            if let Some(live) = cx.liveness_constraints.point_liveness(v) { expected.merge_liveness(row, live); }
        }
        for row in sccs.all_sccs() {
            for &from in sccs.successors(row) { expected.add_region(row, from); }
            assert!(cx.scc_values.elements_contained_in(row).eq(expected.elements_contained_in(row)), "SCC {row}, {points} points");
        }
    }

    #[test]
    fn static_scc_fast_fill_matches_edge_propagation() {
        let (tcx, prog) = (Tcx::new(), Program::new(&std::sync::Arc::new(crate::Session::default())));
        let p = tcx.tys.intern_region(RegionKind::RePlaceholder { universe: UniverseIndex(1), var: BoundVar(0) });
        let defs = [definition(Origin::FreeRegion, 0), definition(Origin::FreeRegion, 0),
            definition(Origin::Existential, 1), definition(Origin::Placeholder(p), 1)];
        for points in [0, 3] {
            for all in [false, true] {
                for edges in [&[][..], &[(2, 1)][..]] {
                    let mut live = LivenessValues::new(4, points);
                    if all { live.add_all_points(0); }
                    if points != 0 { live.add_point(2, 1); }
                    let u = UniversalRegions::new(0, None, vec![(0, Class::Global), (1, Class::External)]);
                    let cx = RegionInferenceContext::solve(&tcx, &prog, lower(defs.to_vec(), constraints(edges), 0),
                        UniversalRegionRelations::create(u, 4, &[]), live, points, &[], &[], false);
                    compare_edge_propagation(&cx, points);
                }
            }
        }
    }

    #[test]
    fn static_scc_fill_all_with_downgraded_placeholder() {
        use crate::borrowck::mir_nll::scope_tests::{item, placeholder};
        let (prog, tcx) = crate::borrowck::type_check_tests::collect("fn f() {}");
        let (mut infcx, body, mut mir) = item(&tcx, &prog, "f");
        let dead = placeholder(&tcx, &mut infcx, &mut mir.constraints);
        let live = placeholder(&tcx, &mut infcx, &mut mir.constraints);
        let s = mir.universals.fr_static;
        mir.constraints.eliminated_placeholders.extend([dead, live]);
        mir.constraints.outlives_constraints.extend_from_set(constraints(&[(s, live)]));
        mir.constraints.liveness_constraints.add_all_points(s);
        let result = crate::borrowck::mir_nll::compute_regions(&tcx, &prog, &body, mir.into_region_input(&infcx), false);
        let cx = result.regioncx;
        assert_eq!(cx.definitions[dead as usize].origin, Origin::Existential);
        let Origin::Placeholder(p) = cx.definitions[live as usize].origin else { panic!("live placeholder downgraded") };
        let row = cx.constraint_sccs.scc(s);
        assert!(cx.scc_values.is_all_points(row));
        assert_eq!(cx.scc_values.elements_contained_in(row).filter(|e| matches!(e, RegionElement::PlaceholderRegion(_))).collect::<Vec<_>>(),
            [RegionElement::PlaceholderRegion(p)]);
        compare_edge_propagation(&cx, result.locations.num_points());
    }

    /// The region graph in compressed rows, `'static`'s edges held by no row, and the solve of a body without
    /// constraints: the SCCs, their values and the errors are those of the general construction and solve.
    #[test]
    fn chk1_csr_region_graph_empty_and_static_incoming_cycle() {
        let tys = crate::types::Types::new();
        let placeholder = tys.intern_region(RegionKind::RePlaceholder { universe: UniverseIndex(1), var: BoundVar(0) });
        let (tcx, prog) = (Tcx::new(), Program::new(&std::sync::Arc::new(crate::Session::default())));

        // rows keep the constraints' order (and their repeats); the reverse graph has no `'static` rule
        let set = constraints(&[(2, 1), (2, 3), (1, 3), (2, 1), (0, 3)]);
        let forward = CsrGraph::from_outlives(&set, 4, false, 0);
        assert_eq!((0..4).map(|r| successors(&forward, r)).collect::<Vec<_>>(), [vec![0, 1, 2, 3], vec![3], vec![1, 3, 1], vec![]]);
        let reverse = CsrGraph::from_outlives(&set, 4, true, 0);
        assert_eq!((0..4).map(|r| successors(&reverse, r)).collect::<Vec<_>>(), [vec![], vec![2, 2], vec![], vec![2, 1, 0]]);
        assert_eq!(successors(&set.graph(4).region_graph(&set, 0), 2), [1, 3, 1]);

        // no constraint: the SCCs written down directly are the construction's, annotations included
        for (n, fr_static) in [(0usize, 0 as RegionVid), (1, 0), (5, 0), (5, 2), (5, 4), (3, 7)] {
            let mut definitions = vec![definition(Origin::Existential, 0); n];
            if (fr_static as usize) < n { definitions[fr_static as usize].origin = Origin::FreeRegion; }
            if n == 5 { definitions[(fr_static as usize + 2) % 5] = definition(Origin::Placeholder(placeholder), 1); }
            let empty = OutlivesConstraintSet::default();
            let mut annotations = SccAnnotations::init(&definitions);
            let sccs = ConstraintSccs::new_with_annotation(&CsrGraph::from_outlives(&empty, n, false, fr_static), &mut annotations);
            let constructed = annotations.scc_to_annotation;
            let direct = lower(definitions.clone(), empty, fr_static);
            assert_eq!(direct.constraint_sccs, sccs, "{n} regions, 'static is {fr_static}");
            assert_eq!(direct.scc_annotations, constructed, "{n} regions, 'static is {fr_static}");
            assert_eq!(direct.constraint_sccs.reverse(), sccs.reverse());
            assert!(direct.outlives_constraints.is_empty(), "no placeholder constraint is added");
            if (fr_static as usize) < n {
                let static_scc = sccs.scc(fr_static);
                let last = n as ConstraintSccIndex - 1;
                assert_eq!((static_scc, sccs.successors(static_scc)), (last, &(0..last).collect::<Vec<_>>()[..]), "'static completes last, over every other SCC");
            }
        }

        // no constraint: the solve. The general one is asked through a constraint `'static: r`, which the graph
        // already holds: same graph, but a set that is not empty.
        for fr_static in [0, 2] {
            let (n, points): (RegionVid, usize) = (5, 4);
            let other = (fr_static + 1) % n;
            let existential = (fr_static + 3) % n;
            let solve = |edges: &[(RegionVid, RegionVid)]| {
                let mut definitions = vec![definition(Origin::Existential, 0); n as usize];
                definitions[fr_static as usize].origin = Origin::FreeRegion;
                definitions[other as usize].origin = Origin::FreeRegion;
                let relations = UniversalRegionRelations::create(UniversalRegions::new(fr_static, None, vec![(fr_static, Class::Global), (other, Class::External)]), n as usize, &[]);
                // (`'static` is given no point of its own: its value is what it outlives)
                let mut live = LivenessValues::new(n as usize, points);
                for r in (0..n).filter(|&r| r != fr_static) { live.add_point(r, r as usize % points); }
                let tests = [
                    TypeTest { generic_kind: tcx.tys.i32_, lower_bound: other, span: Default::default(), verify_bound: VerifyBound::OutlivedBy(existential) },
                    TypeTest { generic_kind: tcx.tys.i32_, lower_bound: other, span: Default::default(), verify_bound: VerifyBound::OutlivedBy(fr_static) },
                ];
                RegionInferenceContext::solve(&tcx, &prog, lower(definitions, constraints(edges), fr_static), relations, live, points, &tests, &[], false)
            };
            let (fast, general) = (solve(&[]), solve(&[(fr_static, existential)]));
            assert!(fast.outlives_constraints().is_empty() && !general.outlives_constraints().is_empty());
            assert_eq!(fast.constraint_sccs, general.constraint_sccs);
            assert_eq!(fast.constraint_sccs.reverse(), general.constraint_sccs.reverse());
            for r in 0..n {
                let outlived = |cx: &RegionInferenceContext| cx.universal_regions_outlived_by(r).collect::<Vec<_>>();
                assert_eq!(outlived(&fast), outlived(&general), "'static is {fr_static}, region {r}");
                for p in 0..points { assert_eq!(fast.region_contains_point(r, p), general.region_contains_point(r, p), "'static is {fr_static}, region {r} at {p}"); }
                // and they are the right ones: a region holds its own point, `'static` every region's
                let expected: Vec<usize> = if r == fr_static { (0..n).filter(|&x| x != fr_static).map(|x| x as usize % points).collect() } else { vec![r as usize % points] };
                for p in 0..points { assert_eq!(fast.region_contains_point(r, p), expected.contains(&p)); }
            }
            let mut of_static: Vec<RegionVid> = fast.universal_regions_outlived_by(fr_static).collect();
            of_static.sort_unstable();
            let mut both = [fr_static, other];
            both.sort_unstable();
            assert_eq!(of_static, both);
            assert_eq!(fast.universal_regions_outlived_by(other).collect::<Vec<_>>(), [other]);
            // the type tests are still evaluated: the existential region does not outlive the free one, `'static` does
            assert_eq!(format!("{:?}", fast.errors), format!("{:?}", general.errors));
            assert!(matches!(fast.errors[..], [RegionErrorKind::TypeTest { test: 0 }]), "{:?}", fast.errors);
        }

        // `'a: 'static`: the constraint 1 -> 0 closes a cycle with the edge 0 -> 1 that no row holds
        let definitions = vec![definition(Origin::FreeRegion, 0), definition(Origin::FreeRegion, 0)];
        let lowered = lower(definitions, constraints(&[(1, 0)]), 0);
        assert_eq!((lowered.constraint_sccs.scc(0), lowered.constraint_sccs.scc(1), lowered.constraint_sccs.num_sccs()), (0, 0, 1));
        let reverse = lowered.constraint_sccs.reverse();
        assert_eq!((reverse.num_sccs(), reverse.predecessors(0)), (1, &[][..]));
        let relations = UniversalRegionRelations::create(UniversalRegions::new(0, None, vec![(0, Class::Global), (1, Class::External)]), 2, &[]);
        let cx = RegionInferenceContext::solve(&tcx, &prog, lowered, relations, LivenessValues::new(2, 1), 1, &[], &[], false);
        assert!(matches!(cx.errors[..], [RegionErrorKind::RegionError { longer_fr: 1, shorter_fr: 0, is_reported: true }]), "{:?}", cx.errors);
    }

    /// The hot edge walk and the cold blamed walk of the constraint graph give the same edges, in the same order,
    /// in both directions; the CSR region graph and the `u32` SCC graph agree with them, on a cycle, `'static` and
    /// a placeholder's rewrite.
    #[test]
    fn scc_targets_u32_and_hot_graph_edges_parity() {
        use crate::borrowck::constraints::{OutlivesEdge, LOC_ALL};
        let placeholder = crate::types::Types::new().intern_region(RegionKind::RePlaceholder { universe: UniverseIndex(1), var: BoundVar(0) });
        // 0 'static, 1 a free region, 2 and 3 a cycle of existentials, 4 a placeholder that 3 cannot name.
        let definitions = vec![definition(Origin::FreeRegion, 0), definition(Origin::FreeRegion, 0), definition(Origin::Existential, 0),
            definition(Origin::Existential, 0), definition(Origin::Placeholder(placeholder), 1)];
        let n = definitions.len();
        let given: [(RegionVid, RegionVid, Option<usize>); 6] = [(1, 2, Some(3)), (2, 3, None), (3, 2, Some(0)), (3, 4, Some(1)), (2, 1, None), (1, 2, Some(7))];
        let mut set = OutlivesConstraintSet::default();
        for (i, &(sup, sub, location)) in given.iter().enumerate() {
            set.push(OutlivesConstraint { sup, sub, location, span: crate::mir::Span { file: 2, lo: i as u32, hi: i as u32 + 1 },
                category: if i % 2 == 0 { Category::Assignment } else { Category::Usage }, from_closure: i == 5 });
        }
        let parity = |set: &OutlivesConstraintSet, what: &str| {
            for reverse in [false, true] {
                let graph = if reverse { set.reverse_graph(n) } else { set.graph(n) };
                for r in 0..n as RegionVid {
                    let hot: Vec<OutlivesEdge> = graph.outgoing_edges(r, set).collect();
                    let cold: Vec<OutlivesConstraint> = graph.outgoing_edges_from_graph(r, set).collect();
                    let order: Vec<usize> = (0..set.len()).filter(|&i| (if reverse { set.edges[i].sub } else { set.edges[i].sup }) == r).collect();
                    assert_eq!(hot, order.iter().map(|&i| set.edges[i]).collect::<Vec<_>>(), "{what}: hot edges of {r}, reverse {reverse}");
                    assert_eq!(cold.iter().map(|c| OutlivesEdge { sup: c.sup, sub: c.sub, loc: OutlivesEdge::pack_loc(c.location) }).collect::<Vec<_>>(), hot,
                        "{what}: cold edges of {r}, reverse {reverse}");
                    for (c, &i) in cold.iter().zip(&order) {
                        assert_eq!((c.span, c.category, c.from_closure), (set.blame[i].span, set.blame[i].category, set.blame[i].from_closure),
                            "{what}: blame of constraint {i}");
                    }
                    // The CSR region graph: `'static` (forward) reaches every region without an edge of its own.
                    let csr = CsrGraph::from_outlives(set, n, reverse, 0);
                    let expected: Vec<RegionVid> = if !reverse && r == 0 { (0..n as RegionVid).collect() }
                        else { hot.iter().map(|e| if reverse { e.sup } else { e.sub }).collect() };
                    assert_eq!(successors(&csr, r), expected, "{what}: CSR successors of {r}, reverse {reverse}");
                }
            }
        };
        parity(&set, "given");
        assert_eq!(set.edges.iter().filter(|e| e.loc == LOC_ALL).count(), 2, "`Locations::All` packs to LOC_ALL");

        // The SCCs: the cycle is one SCC, `'static`'s SCC completes last and has every other SCC as a successor,
        // and the `u32` successor rows are the reverse rows read backwards.
        let mut annotations = SccAnnotations::init(&definitions);
        let sccs = ConstraintSccs::new_with_annotation(&CsrGraph::from_outlives(&set, n, false, 0), &mut annotations);
        assert_eq!(sccs.scc(1), sccs.scc(2), "1: 2 and 2: 1");
        assert_eq!(sccs.scc(2), sccs.scc(3), "the cycle 2: 3: 2");
        assert_ne!(sccs.scc(3), sccs.scc(4));
        let static_scc: ConstraintSccIndex = sccs.scc(0);
        assert_eq!(static_scc as usize, sccs.num_sccs() - 1, "'static completes last");
        let of_static: &[ConstraintSccIndex] = sccs.successors(static_scc);
        let mut of_static = of_static.to_vec();
        of_static.sort_unstable();
        assert_eq!(of_static, (0..static_scc).collect::<Vec<_>>(), "'static outlives every other SCC");
        let reverse = sccs.reverse();
        for s in sccs.all_sccs() {
            for &t in sccs.successors(s) { assert!(reverse.predecessors(t).contains(&s), "SCC edge {s} -> {t} in the reverse rows"); }
        }

        // The placeholder's rewrite appends `rep: 'static` with its blame, keeping the lockstep and the parity.
        let lowered = lower(definitions.clone(), set.clone(), 0);
        let rewritten = &lowered.outlives_constraints;
        assert_eq!((rewritten.edges.len(), rewritten.blame.len()), (set.len() + 1, set.len() + 1), "one constraint added, in lockstep");
        let added = rewritten.get(set.len());
        assert_eq!((added.sub, added.location, added.category), (0, None, Category::OutlivesUnnameablePlaceholder(4)));
        assert_eq!(&rewritten.edges[..set.len()], &set.edges[..], "the given edges stay as they are");
        parity(rewritten, "rewritten");
        assert_eq!(lowered.constraint_sccs.scc(added.sup), lowered.constraint_sccs.scc(0), "the leaking SCC joins 'static");
    }
}
