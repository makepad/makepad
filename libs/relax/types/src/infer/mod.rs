// ported from N:rustc_infer/src/infer/mod.rs @8d1a764
pub mod diagnostics;
pub mod free_regions;
pub mod lexical_region_resolve;
pub mod outlives;
pub mod fresh_args;
pub mod type_variable;
pub mod relate;
pub mod at;
pub mod resolve;
pub mod typing_mode;
pub mod region_constraints;
pub mod snapshot;
pub mod opaque_types;
pub mod unify_key;
use crate::tcx::{Tcx, TypingMode};
use crate::types::{RegionId, TyId, TyKind, UniverseIndex};
use crate::next_solver::canonical::CanonicalizerState;
use crate::next_solver::scratch::{recycle_vec, PooledInferStorage};
use std::cell::{Cell, RefCell};
use std::panic::Location;

#[derive(Default)]
pub struct InferCtxtInner {
    type_variable_storage: type_variable::TypeVariableStorage,
    region_constraint_storage: Option<region_constraints::RegionConstraintStorage>,
    region_obligations: Vec<(TyId, RegionId, u32)>,
    /// rustc infer/mod.rs `hir_typeck_potentially_region_dependent_goals`: goals HIR typeck proved
    /// that may depend on the identity of their regions (fulfill.rs); writeback records them.
    hir_typeck_potentially_region_dependent_goals: Vec<crate::next_solver::fulfill::PredicateObligation>,
    opaque_type_storage: opaque_types::OpaqueTypeStorage,
    const_unification_storage: unify_key::ConstUnificationStorage,
    int_unification_storage: unify_key::IntUnificationStorage,
    float_unification_storage: unify_key::FloatUnificationStorage,
    undo_log: snapshot::undo_log::InferCtxtUndoLogs,
}

impl InferCtxtInner {
    pub(crate) fn new_kept() -> Self {
        Self {
            type_variable_storage: type_variable::TypeVariableStorage::new_kept(),
            region_constraint_storage: Some(region_constraints::RegionConstraintStorage::new_kept()),
            undo_log: snapshot::undo_log::InferCtxtUndoLogs::new_kept(),
            ..Default::default()
        }
    }

    pub(crate) fn reset_for_pool(&mut self) {
        self.type_variable_storage.reset_for_pool();
        if let Some(regions) = &mut self.region_constraint_storage {
            regions.reset_for_pool();
        } else {
            self.region_constraint_storage = Some(Default::default());
        }
        recycle_vec(&mut self.region_obligations, 128);
        recycle_vec(&mut self.hir_typeck_potentially_region_dependent_goals, 64);
        self.opaque_type_storage.reset_for_pool();
        self.const_unification_storage.reset_for_pool();
        self.int_unification_storage.reset_for_pool();
        self.float_unification_storage.reset_for_pool();
        self.undo_log.reset_for_pool();
    }

    pub fn region_obligations(&self) -> &[(TyId, RegionId, u32)] { &self.region_obligations }
    pub fn const_unification_table(&mut self) -> unify_key::ConstUnificationTable<'_> { self.const_unification_storage.with_log(&mut self.undo_log) }
    pub fn int_unification_table(&mut self) -> unify_key::IntUnificationTable<'_> { self.int_unification_storage.with_log(&mut self.undo_log) }
    pub fn float_unification_table(&mut self) -> unify_key::FloatUnificationTable<'_> { self.float_unification_storage.with_log(&mut self.undo_log) }
    pub fn type_variables(&mut self) -> type_variable::TypeVariableTable<'_> { self.type_variable_storage.with_log(&mut self.undo_log) }
    pub fn unwrap_region_constraints(&mut self) -> region_constraints::RegionConstraintCollector<'_> { self.region_constraint_storage.as_mut().expect("regions already resolved").with_log(&mut self.undo_log) }
    pub fn opaque_types(&mut self) -> opaque_types::OpaqueTypeTable<'_> { self.opaque_type_storage.with_log(&mut self.undo_log) }
}

pub struct InferCtxt<'a> {
    pooled: bool,
    pub tcx: &'a Tcx,
    pub typing_mode: Cell<TypingMode>,
    pub recursion_limit: crate::tcx::RecursionLimit,
    /// the body whose crate root attributes `recursion_limit` read and checked last (NO_DEF: none)
    recursion_read: Cell<crate::program::DefId>,
    pub skip_leak_check: bool,
    pub cause: crate::next_solver::fulfill::ObligationCause,
    /// rustc `InferCtxt::in_hir_typeck`; set only for the bodies of checked crates (whose borrowck
    /// can report from the goals it records).
    pub in_hir_typeck: bool,
    /// The span of the root obligation being proven (the solver's `origin_span`): the origin of the region obligations it registers.
    pub origin_span: Cell<u32>,
    pub errors: diagnostics::DiagCtxt,
    pub(crate) diagnostic_checkpoint: diagnostics::DiagnosticCheckpoint,
    tainted: Cell<bool>,
    first_taint: Cell<Option<&'static Location<'static>>>,
    pub(crate) coherence_crate: Option<u32>,
    /// The crate whose code is solved (`Program::crate_sees`): impls of crates outside its
    /// dependency graph are not candidates. None = every crate (codegen of concrete types).
    pub impl_view: Option<u32>,
    pub inner: RefCell<InferCtxtInner>,
    /// The next solver's forward-compatibility rerun: a root goal that overflows is evaluated once
    /// more at twice the recursion limit (rustc 1.99.1 with -Znext-solver proves a 60-deep `Send`
    /// goal under `recursion_limit = "32"`). Off where stable rustc already solved with the next
    /// solver before: coherence (orphan and overlap checks) and impossible clauses.
    pub rerun_overflow_at_twice_the_limit: bool,
    universe: Cell<UniverseIndex>,
    pub(crate) lexical_region_resolutions: RefCell<Option<lexical_region_resolve::LexicalRegionResolutions>>,
    pub(crate) canonicalizer_state: RefCell<crate::next_solver::canonical::CanonicalizerState>,
}

impl<'a> InferCtxt<'a> {
    /// rustc_infer/src/infer/mod.rs:1088: errors emitted through this context's taintable
    /// handle (`dcx()`, :724) or observed as error types (set_tainted_by_errors).
    pub fn tainted_by_errors(&self) -> bool { self.tainted.get() || self.errors.tainted_with_errors() }
    #[track_caller]
    pub fn set_tainted_by_errors(&self) {
        if self.first_taint.get().is_none() { self.first_taint.set(Some(Location::caller())); }
        self.tainted.set(true);
    }
    pub fn first_taint(&self) -> Option<&'static Location<'static>> { self.first_taint.get() }
    pub fn register_ty_outlives(&self, ty: TyId, region: RegionId) {
        // rustc_infer outlives/obligations.rs register_type_outlives_constraint: a global type
        // (no params, inference variables, placeholders or non-'static free regions) has no
        // component lifetime checking cares about. Registering it anyway put a `T: 'static`
        // into the response of every auto-trait goal of matrix-sdk's cyclic Client/Room graph,
        // so no cycle head reached its fixpoint on the first pass (Robrix: 61k reruns, 16M goals).
        if self.tcx.tys.is_global(ty) { return; }
        let mut inner = self.inner.borrow_mut();
        inner.region_obligations.push((ty, region, self.origin_span.get()));
        inner.undo_log.push(snapshot::undo_log::UndoLog::PushRegionObligation);
    }
    /// rustc infer/mod.rs push_hir_typeck_potentially_region_dependent_goal.
    pub fn push_hir_typeck_potentially_region_dependent_goal(&self, goal: crate::next_solver::fulfill::PredicateObligation) {
        let mut inner = self.inner.borrow_mut();
        inner.undo_log.push(snapshot::undo_log::UndoLog::PushHirTypeckPotentiallyRegionDependentGoal);
        inner.hir_typeck_potentially_region_dependent_goals.push(goal);
    }
    pub fn take_hir_typeck_potentially_region_dependent_goals(&self) -> Vec<crate::next_solver::fulfill::PredicateObligation> {
        let mut inner = self.inner.borrow_mut();
        assert!(!inner.undo_log.in_snapshot());
        std::mem::take(&mut inner.hir_typeck_potentially_region_dependent_goals)
    }
    pub fn new(tcx: &'a Tcx, typing_mode: TypingMode, recursion_limit: crate::tcx::RecursionLimit) -> Self {
        let inner = InferCtxtInner { region_constraint_storage: Some(Default::default()), ..Default::default() };
        Self::with_storage(tcx, typing_mode, recursion_limit, inner, CanonicalizerState::default(), false)
    }

    pub(crate) fn new_pooled(tcx: &'a Tcx, typing_mode: TypingMode, recursion_limit: crate::tcx::RecursionLimit) -> Self {
        let storage = PooledInferStorage::take();
        Self::with_storage(tcx, typing_mode, recursion_limit, storage.inner, storage.canonicalizer, true)
    }

    fn with_storage(tcx: &'a Tcx, typing_mode: TypingMode, recursion_limit: crate::tcx::RecursionLimit,
        inner: InferCtxtInner, canonicalizer: CanonicalizerState, pooled: bool) -> Self {
        Self { pooled, tcx, typing_mode: Cell::new(typing_mode), recursion_limit, recursion_read: Cell::new(crate::program::NO_DEF), skip_leak_check: false, cause: Default::default(), in_hir_typeck: false, origin_span: Cell::new(0), errors: tcx.dcx.into_taintable(), diagnostic_checkpoint: tcx.dcx.checkpoint(), tainted: Cell::new(false), first_taint: Cell::new(None), coherence_crate: None, impl_view: None, inner: RefCell::new(inner), rerun_overflow_at_twice_the_limit: true, lexical_region_resolutions: RefCell::new(None), universe: Cell::new(UniverseIndex::ROOT), canonicalizer_state: RefCell::new(canonicalizer) }
    }
    pub fn for_item(tcx: &'a Tcx, prog: &crate::program::Program, typing_mode: TypingMode, def: crate::program::DefId) -> Self {
        let mut infcx = Self::new(tcx, typing_mode, crate::tcx::RecursionLimit::for_item(prog, def));
        if def != crate::program::NO_DEF {
            let d = prog.def(def);
            infcx.cause = crate::next_solver::fulfill::ObligationCause { span: prog.files[d.file as usize].ast.item(d.item).lo, body_id: def };
            infcx.impl_view = Some(d.krate);
        }
        infcx
    }
    pub fn recursion_limit(&self, prog: &crate::program::Program) -> usize {
        // The crate root's attributes: that crate's declaration input (lead decision 52 R1), read
        // and checked once per body (rustc's `limits` query reads them once; every root goal asks)
        if self.cause.body_id != crate::program::NO_DEF && self.recursion_read.replace(self.cause.body_id) != self.cause.body_id {
            self.tcx.queries.read_def_declarations(prog, self.cause.body_id).expect("collected program");
            let krate = prog.def(self.cause.body_id).krate;
            let root = &prog.mods[prog.crates[krate as usize].root_mod as usize];
            let file = &prog.files[root.file as usize];
            for attr in &file.ast.root_attrs {
                if attr.toks.hi > attr.toks.lo && file.tok_text(attr.toks.lo) == "recursion_limit" {
                    if attr.toks.hi == attr.toks.lo + 3 && file.tok_text(attr.toks.lo + 1) == "="
                        && file.tok_text(attr.toks.lo + 2).trim_matches('"').parse::<usize>().is_ok() { break; }
                    self.errors.report(self.cause, "invalid recursion_limit attribute".into());
                }
            }
        }
        self.recursion_limit.0
    }
    pub fn universe(&self) -> UniverseIndex { self.universe.get() }
    pub fn create_next_universe(&self) -> UniverseIndex {
        let universe = UniverseIndex(self.universe.get().0.checked_add(1).expect("universe overflow"));
        self.universe.set(universe);
        universe
    }
    pub fn next_ty_var(&self) -> TyId { self.next_ty_var_in_universe(self.universe()) }
    pub fn next_ty_var_in_universe(&self, universe: UniverseIndex) -> TyId {
        let vid = self.inner.borrow_mut().type_variables().new_var(universe);
        self.tcx.tys.intern(TyKind::Infer(vid))
    }
    pub fn next_const_var(&self) -> crate::consts::Const { self.next_const_var_in_universe(self.universe()) }
    pub fn next_const_var_in_universe(&self, universe: UniverseIndex) -> crate::consts::Const {
        use crate::consts::{ConstKind, ConstVid, InferConst};
        let vid = self.inner.borrow_mut().const_unification_table().new_key(unify_key::ConstVariableValue::Unknown { universe });
        self.tcx.tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(vid))))
    }
    pub fn next_int_var(&self) -> TyId {
        let vid = self.inner.borrow_mut().int_unification_table().new_key(unify_key::IntVarValue::Unknown);
        self.tcx.tys.intern(TyKind::IntVar(vid))
    }
    pub fn next_float_var(&self) -> TyId {
        let vid = self.inner.borrow_mut().float_unification_table().new_key(unify_key::FloatVarValue::Unknown);
        self.tcx.tys.intern(TyKind::FloatVar(vid))
    }
    /// `ty`, or what it stands for when it is an inference variable itself. Every variable kind
    /// sets the flag `has_infer` reads, so a type without it is returned without reading its kind.
    #[inline]
    pub fn shallow_resolve(&self, ty: TyId) -> TyId {
        if !self.tcx.tys.has_infer(ty) { return ty; }
        self.shallow_resolve_var(ty)
    }
    #[cold]
    fn shallow_resolve_var(&self, mut ty: TyId) -> TyId {
        let mut kind = *self.tcx.tys.kind(ty);
        if !matches!(kind, TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_)) {
            return ty;
        }
        let mut inner = self.inner.borrow_mut();
        loop {
            match kind {
                TyKind::Infer(vid) => {
                    let (root, value) = inner.type_variables().probe_root(vid);
                    match value.known() {
                        Some(next) => {
                            ty = next;
                            kind = *self.tcx.tys.kind(ty);
                        }
                        None if root == vid => return ty,
                        None => {
                            drop(inner);
                            return self.tcx.tys.intern(TyKind::Infer(root));
                        }
                    }
                }
                TyKind::IntVar(vid) => {
                    use unify_key::IntVarValue::*;
                    let mut table = inner.int_unification_table();
                    let root = table.find(vid);
                    let value = table.probe_value(root);
                    drop(inner);
                    return match value {
                        Unknown if root == vid => ty,
                        Unknown => self.tcx.tys.intern(TyKind::IntVar(root)),
                        IntType(p) | UintType(p) => self.tcx.tys.prim(p),
                    };
                }
                TyKind::FloatVar(vid) => {
                    use unify_key::FloatVarValue::*;
                    let mut table = inner.float_unification_table();
                    let root = table.find(vid);
                    let value = table.probe_value(root);
                    drop(inner);
                    return match value {
                        Unknown if root == vid => ty,
                        Unknown => self.tcx.tys.intern(TyKind::FloatVar(root)),
                        Known(p) => self.tcx.tys.prim(p),
                    };
                }
                _ => return ty,
            }
        }
    }
    pub fn shallow_resolve_const(&self, ct: crate::consts::Const) -> crate::consts::Const {
        use crate::consts::{ConstKind, InferConst};
        if let ConstKind::Infer(InferConst::Var(vid)) = self.tcx.tys.const_kind(ct) {
            {
                let mut inner = self.inner.borrow_mut();
                let mut table = inner.const_unification_table();
                let root = table.find(vid.0);
                table.probe_value(root).known().unwrap_or_else(|| self.tcx.tys.intern_const(ConstKind::Infer(InferConst::Var(crate::consts::ConstVid(root)))))
            }
        } else { ct }
    }
    pub fn next_region_var(&self) -> RegionId { self.next_region_var_in_universe(self.universe()) }
    /// mod.rs:1023-1035.
    pub fn next_nll_region_var(&self, origin: crate::borrowck::region_infer::NllRegionVariableOrigin) -> RegionId {
        self.next_nll_region_var_in_universe(origin, self.universe())
    }
    pub fn next_nll_region_var_in_universe(&self, origin: crate::borrowck::region_infer::NllRegionVariableOrigin, universe: UniverseIndex) -> RegionId {
        self.inner.borrow_mut().unwrap_region_constraints().new_region_var_with_origin(&self.tcx.tys, universe, region_constraints::RegionVariableOrigin::Nll(origin), self.origin_span.get())
    }
    pub fn num_region_vars(&self) -> usize { self.inner.borrow_mut().unwrap_region_constraints().num_region_vars() }
    pub fn region_var_origin(&self, vid: u32) -> region_constraints::RegionVariableOrigin { self.inner.borrow_mut().unwrap_region_constraints().var_origin(vid) }
    /// outlives/obligations.rs:201.
    pub fn take_registered_region_obligations(&self) -> Vec<(TyId, RegionId)> {
        assert!(!self.in_snapshot(), "cannot take registered region obligations in a snapshot");
        std::mem::take(&mut self.inner.borrow_mut().region_obligations).into_iter().map(|(t, r, _)| (t, r)).collect()
    }
    /// mod.rs take_and_reset_region_constraints.
    pub fn take_and_reset_region_constraints(&self) -> region_constraints::RegionConstraintData {
        assert!(self.inner.borrow().region_obligations.is_empty(), "region_obligations not empty");
        self.inner.borrow_mut().unwrap_region_constraints().take_and_reset_data()
    }
    pub fn next_region_var_in_universe(&self, universe: UniverseIndex) -> RegionId {
        self.inner.borrow_mut().unwrap_region_constraints().new_region_var(&self.tcx.tys, universe, self.origin_span.get())
    }
}

impl Drop for InferCtxt<'_> {
    fn drop(&mut self) {
        if self.pooled {
            PooledInferStorage {
                inner: std::mem::take(self.inner.get_mut()),
                canonicalizer: std::mem::take(self.canonicalizer_state.get_mut()),
            }.recycle();
        }
    }
}

#[cfg(test)]
mod tests;

impl InferCtxt<'_> {
    pub fn require_lang_item(&self, item: crate::lang_items::LangItem) -> Option<crate::program::DefId> {
        match self.tcx.lang_items.require(item) {
            Ok(def) => Some(def),
            Err(error) => { self.errors.report(self.cause, error.to_string()); None }
        }
    }
}

#[cfg(test)]
mod shallow_resolve_tests {
    use super::*;
    use crate::program::Prim;

    #[test]
    fn shallow_resolve_skips_borrow_mut_on_concrete_and_compound_and_resolves_var_chains() {
        let tcx = Tcx::new();
        let infcx = InferCtxt::new(&tcx, TypingMode::PostAnalysis, Default::default());
        let a = infcx.next_ty_var();
        let b = infcx.next_ty_var();
        let int = infcx.next_int_var();
        let tuple = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[a, tcx.tys.u8_])));
        {
            let _guard = infcx.inner.borrow();
            assert_eq!(infcx.shallow_resolve(tcx.tys.i32_), tcx.tys.i32_);
            assert_eq!(infcx.shallow_resolve(tuple), tuple);
        }
        // the fast path's flag: on each variable kind, in a scratch frame too
        let check_flags = || {
            for var in [infcx.next_ty_var(), infcx.next_int_var(), infcx.next_float_var()] {
                assert!(tcx.tys.has_infer(var));
                assert_eq!(infcx.shallow_resolve(var), var);
            }
            assert!(!tcx.tys.has_infer(tcx.tys.i32_));
        };
        check_flags();
        {
            let _scope = tcx.tys.enter_scratch();
            check_flags();
            let wrapped = tcx.tys.intern(TyKind::Slice(infcx.next_int_var()));
            assert!(wrapped.is_scratch() && tcx.tys.has_infer(wrapped));
            assert_eq!(infcx.shallow_resolve(wrapped), wrapped);
        }
        let TyKind::Infer(av) = *tcx.tys.kind(a) else { unreachable!() };
        let TyKind::Infer(bv) = *tcx.tys.kind(b) else { unreachable!() };
        let TyKind::IntVar(iv) = *tcx.tys.kind(int) else { unreachable!() };
        assert_eq!(infcx.shallow_resolve(a), a);
        infcx.probe(|_| {
            infcx.inner.borrow_mut().type_variables().equate(av, bv);
            assert_eq!(infcx.shallow_resolve(b), a);
            assert_eq!(infcx.deeply_resolve_ignoring_regions(b), a);
        });
        assert_eq!(infcx.deeply_resolve_ignoring_regions(b), b);
        {
            let mut inner = infcx.inner.borrow_mut();
            inner.type_variables().instantiate(av, b);
            inner.type_variables().instantiate(bv, int);
        }
        assert_eq!(infcx.shallow_resolve(a), int);
        infcx.inner.borrow_mut().int_unification_table().union_value(iv, unify_key::IntVarValue::UintType(Prim::U32));
        for ty in [a, b, int] { assert_eq!(infcx.shallow_resolve(ty), tcx.tys.u32_); }

        let root = infcx.next_float_var();
        let child = infcx.next_float_var();
        let TyKind::FloatVar(rv) = *tcx.tys.kind(root) else { unreachable!() };
        let TyKind::FloatVar(cv) = *tcx.tys.kind(child) else { unreachable!() };
        infcx.inner.borrow_mut().float_unification_table().union(rv, cv);
        assert_eq!(infcx.shallow_resolve(child), root);
        infcx.inner.borrow_mut().float_unification_table().union_value(rv, unify_key::FloatVarValue::Known(Prim::F32));
        assert_eq!(infcx.shallow_resolve(child), tcx.tys.f32_);
        assert!(!infcx.tainted_by_errors());
        assert_eq!(infcx.deeply_resolve_ignoring_regions(tcx.tys.error), tcx.tys.error);
        assert!(infcx.tainted_by_errors());
    }
}
