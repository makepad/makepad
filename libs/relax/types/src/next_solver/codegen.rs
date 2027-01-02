// ported from N:rustc_traits/src/codegen.rs @8d1a764
// ported from N:rustc_ty_utils/src/instance.rs @8d1a764
use super::*;
use super::select::ImplSource;
use super::fulfill::ObligationCtxt;
use crate::infer::InferCtxt;
use crate::program::Program;
use crate::tcx::{Tcx, TypingEnv, TypingMode};
use crate::types::{List, RegionId, TyKind};
use crate::instance::{Instance, InstanceKind, ShimKind};
use crate::program::DefKind;
use crate::lang_items::LangItem;
use crate::infer::relate::{relate_args_for_constraints, solver_relating::SolverRelating};
use crate::types::variance::V;
use crate::program::DefId;
use super::typing_mode::NoSolutionOrRerunNonErased;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CodegenObligationError { Ambiguity, Unimplemented, UnconstrainedParam }
impl Tcx {
    /// rustc_ty_utils/src/instance.rs:17-438 (the resolve_instance_raw query's provider; the
    /// query: Tcx::resolve_instance_raw, type_queries.rs). All callers retain the instance kind.
    pub(crate) fn resolve_instance_raw_uncached(&self, prog: &Program, typing_env: TypingEnv, def: crate::program::DefId, compact: &[TyId]) -> Result<Instance, CodegenObligationError> {
        let indices = self.generic_indices_of(prog, def);
        let mut args = indices.args_with_erased_regions(&self.tys, compact);
        for arg in &mut args {
            *arg = match *arg {
                GenericArg::Type(t) => GenericArg::Type(self.try_normalize_after_erasing_regions(prog, typing_env, t).map_err(|_| CodegenObligationError::Unimplemented)?),
                GenericArg::Const(c) => GenericArg::Const(self.tys.expect_const(self.try_normalize_after_erasing_regions(prog, typing_env, self.tys.intern(TyKind::Const(c))).map_err(|_| CodegenObligationError::Unimplemented)?)),
                GenericArg::Lifetime(_) => GenericArg::Lifetime(RegionId::ERASED),
            };
        }
        self.resolve_instance_with_normalized_args(prog, typing_env, def, self.tys.mk_list(&args))
    }

    pub(crate) fn resolve_instance_with_normalized_args(&self, prog: &Program, typing_env: TypingEnv, def: DefId, args: List<GenericArg>) -> Result<Instance, CodegenObligationError> {
        let parent = prog.def(def).parent;
        if parent != crate::program::NO_DEF && prog.def(parent).kind == DefKind::Trait {
            return self.resolve_associated_item(prog, typing_env, def, parent, args);
        }
        let kind = if self.fn_item_sig(prog, def).is_some_and(|s| s.header.abi == crate::types::Abi::RelaxIntrinsic) {
            InstanceKind::Intrinsic(def)
        } else if self.lang_items.get(LangItem::DropGlue) == Some(def) {
            let GenericArg::Type(ty) = self.tys.list(args)[0] else { unreachable!() };
            let ty = if self.needs_drop(prog, typing_env, ty) {
                match self.tys.kind(ty) {
                    TyKind::Shape(_) | TyKind::Closure(..) | TyKind::Tuple(..) | TyKind::Adt(..) | TyKind::Dyn(..) | TyKind::Array(..) | TyKind::Slice(..) => Some(ty),
                    // rustc instance.rs:61 "Drop shims can only be built from ADTs": `return Ok(None)`,
                    // too generic to resolve (a type parameter or projection that may need drop) --
                    // not an unmet obligation (a generic body's `drop_in_place::<T>` was a delayed bug)
                    _ => return Err(CodegenObligationError::Ambiguity),
                }
            } else { None };
            InstanceKind::Shim(ShimKind::DropGlue(def, ty))
        } else { InstanceKind::Item(def) };
        // DEBLOAT: async drop and LLVM-only intrinsics are not Relax language features.
        Ok(Instance { def: kind, args })
    }

    fn resolve_associated_item(&self, prog: &Program, typing_env: TypingEnv, def: DefId, parent: DefId, rcvr_list: List<GenericArg>) -> Result<Instance, CodegenObligationError> {
        use super::assembly::BuiltinImplSource;
        let indices = self.generic_indices_of(prog, parent);
        let parent_count = indices.types_consts.len() + indices.lifetimes.len();
        let rcvr_args = self.tys.list(rcvr_list);
        let tr = TraitRef::new(&self.tys, parent, &rcvr_args[..parent_count]);
        let selected = self.codegen_select_candidate(prog, typing_env, tr.clone())?;
        let GenericArg::Type(self_ty) = self.tys.list(tr.args)[0] else { unreachable!() };
        match selected {
            ImplSource::UserDefined { impl_def_id, args: impl_args, .. } => {
                // DEBLOAT(round9): specialization is rejected at collection. Every
                // impl is a final leaf, including its inherited trait defaults.
                let leaf = self.fetch_eligible_assoc_item(prog, def, impl_def_id);
                let rigid = !matches!(self.tys.kind(self_ty), TyKind::Param(_) | TyKind::Alias(..) | TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_) | TyKind::Error | TyKind::Bound(..) | TyKind::Placeholder(_));
                if !rigid {
                    let mut sized = false;
                    for p in self.clauses_of(prog, impl_def_id) {
                        let p = self.instantiate_predicate(prog, impl_def_id, self.tys.list(impl_args), &p);
                        if let PredicateKind::Clause(ClauseKind::Trait(t)) = p.kind {
                            sized |= self.lang_items.get(LangItem::Sized) == Some(t.trait_ref.def_id) && self.tys.list(t.trait_ref.args)[0] == GenericArg::Type(self_ty);
                        }
                    }
                    if !sized { return Err(CodegenObligationError::Ambiguity); }
                }
                if !self.associated_item_has_value(prog, leaf) { return Err(CodegenObligationError::Unimplemented); }
                // specialize/mod.rs:109-159, translate_args: a trait default
                // uses the selected impl's trait args; method args are rebased
                // unchanged. With specialization cut, there is no other impl node.
                let parent_args = if leaf == def { self.impl_trait_ref(prog, impl_def_id, self.tys.list(impl_args)).args } else { impl_args };
                let own = &rcvr_args[parent_count..];
                let args = if own.is_empty() { parent_args } else {
                    let parent = self.tys.list(parent_args);
                    super::delegate::intern_args(&self.tys, parent.len() + own.len(), |args| {
                        args[..parent.len()].copy_from_slice(parent);
                        args[parent.len()..].copy_from_slice(own);
                    })
                };
                if !self.generic_indices_of(prog, leaf).matches_args(self.tys.list(args)) { return Err(CodegenObligationError::UnconstrainedParam); }
                if leaf != def { self.compare_impl_item(prog, leaf).map_err(|_| CodegenObligationError::Unimplemented)?; }
                Ok(Instance::new_raw(leaf, args))
            }
            ImplSource::Builtin(BuiltinImplSource::Object(_), _) => {
                // Final trait methods are a cut feature, not default trait bodies.
                if !self.tys.is_concrete(self_ty) || rcvr_args.iter().any(|a| match *a { GenericArg::Type(t) => !self.tys.is_concrete(t), GenericArg::Const(c) => !self.tys.is_concrete(self.tys.intern(TyKind::Const(c))), _ => false }) { return Err(CodegenObligationError::Ambiguity); }
                let base = self.first_method_vtable_slot(prog, &tr);
                let entries = self.own_existential_vtable_entries(prog, parent);
                let offset = entries.iter().position(|&d| d == def).ok_or(CodegenObligationError::Unimplemented)?;
                Ok(Instance { def: InstanceKind::Virtual(def, u32::try_from(base + offset).expect("vtable word")), args: rcvr_list })
            }
            ImplSource::Builtin(BuiltinImplSource::Misc | BuiltinImplSource::Trivial, _) => {
                let lang = self.lang_items.by_def.get(&parent).copied();
                let kind = match lang {
                    Some(LangItem::Clone) => {
                        if prog.name(def) == "clone" {
                            if !matches!(self.tys.kind(self_ty), TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Closure(..) | TyKind::Tuple(..)) { return Err(CodegenObligationError::Unimplemented); }
                            InstanceKind::Shim(ShimKind::Clone(def, self_ty))
                        } else { assert_eq!(prog.name(def), "clone_from"); InstanceKind::Item(def) }
                    }
                    Some(LangItem::FnPtrTrait) => {
                        if !matches!(self.tys.kind(self_ty), TyKind::FnPtr(..)) { return Err(CodegenObligationError::Unimplemented); }
                        match self.lang_items.by_def.get(&def) {
                            Some(LangItem::FnPtrAsPtr) => InstanceKind::Shim(ShimKind::FnPtrAsPtr(def, self_ty)),
                            Some(LangItem::FnPtrFromPtr) => InstanceKind::Shim(ShimKind::FnPtrFromPtr(def, self_ty)),
                            _ => InstanceKind::Item(def),
                        }
                    }
                    Some(LangItem::Fn | LangItem::FnMut | LangItem::FnOnce | LangItem::AsyncFn | LangItem::AsyncFnMut | LangItem::AsyncFnOnce) => {
                        if matches!(lang, Some(LangItem::Fn | LangItem::FnMut | LangItem::FnOnce)) {
                            debug_assert!(matches!(prog.name(def), "call" | "call_mut" | "call_once"), "builtin call trait item requires a shim");
                        }
                        let requested = match lang.unwrap() { LangItem::Fn | LangItem::AsyncFn => crate::upvar::ClosureKind::Fn, LangItem::FnMut | LangItem::AsyncFnMut => crate::upvar::ClosureKind::FnMut, _ => crate::upvar::ClosureKind::FnOnce };
                        match self.tys.kind(self_ty) {
                            TyKind::Closure(..) => return Ok(Instance::resolve_closure(self, prog, self_ty, requested)),
                            TyKind::FnDef(..) | TyKind::FnPtr(..) => InstanceKind::Shim(ShimKind::FnPtr(def, self_ty)),
                            _ => panic!("builtin callable instance for a non-callable type"),
                        }
                    }
                    Some(LangItem::Future) if self.is_coroutine(self_ty) => {
                        // EXCEPTION(M7): coroutine bodies use closure slots until MIR coroutines.
                        if self.lang_items.get(LangItem::FuturePoll) == Some(def) {
                            return Ok(Instance::resolve_closure(self, prog, self_ty, crate::upvar::ClosureKind::Fn));
                        }
                        assert!(self.associated_item_has_value(prog, def));
                        InstanceKind::Item(def)
                    }
                    // DEBLOAT: coroutine/gen/async-gen, transmutability, reflection
                    // and async-drop mechanisms are feature-gated and not represented.
                    _ => return Err(CodegenObligationError::Unimplemented),
                };
                Ok(Instance { def: kind, args: rcvr_list })
            }
            ImplSource::Param(_) | ImplSource::Builtin(BuiltinImplSource::TraitUpcasting(_), _) => Err(CodegenObligationError::Ambiguity),
        }
    }

    pub(crate) fn associated_item_has_value(&self, prog: &Program, def: DefId) -> bool {
        let d = prog.def(def);
        match &prog.files[d.file as usize].ast.item(d.item).kind {
            // (a lazily parsed body is not opened to answer)
            crate::ast::ItemKind::Fn(..) => prog.fn_has_body(d.file, d.item),
            crate::ast::ItemKind::Const(_, value) => value.is_some(),
            crate::ast::ItemKind::TypeAlias(r) => prog.files[d.file as usize].ast.row(*r).ty.is_some(),
            _ => false,
        }
    }

    /// codegen.rs:26-105 (the codegen_select_candidate query's provider; the query:
    /// Tcx::codegen_select_candidate, type_queries.rs): selection and fulfillment share one
    /// inference owner; regions are erased only after its impl arguments are fully resolved.
    pub(crate) fn codegen_select_candidate_uncached(&self, prog: &Program, typing_env: TypingEnv, trait_ref: TraitRef) -> Result<ImplSource, CodegenObligationError> {
        let _scratch = self.tys.enter_scratch_if_none();
        if let Some(fast) = self.try_codegen_select_fast(prog, typing_env, trait_ref) {
            // `RELAX_SOLVER_VERIFY=1`: the direct selection is the proof-tree selection's answer
            if self.queries.solver.verify && !super::adt_summary::in_verifier() {
                super::adt_summary::with_verifier(|| {
                    let slow = self.codegen_select_candidate_slow(prog, typing_env, trait_ref);
                    assert_eq!(fast, slow, "codegen_select fast path diverged for {trait_ref:?} in {typing_env:?}");
                });
            }
            return fast;
        }
        self.codegen_select_candidate_slow(prog, typing_env, trait_ref)
    }

    /// The selection of a monomorphic goal with no candidate but user impls, made without a
    /// proof tree: no inference context when no impl's head may unify, no search graph for an
    /// impl without where-clauses, and a root evaluation context without inspection for the
    /// where-clauses of any other. `None`: the proof-tree selection decides (an ambiguity, an
    /// overflow, an opaque type, several applicable impls, or a goal another candidate may prove).
    pub(super) fn try_codegen_select_fast(&self, prog: &Program, typing_env: TypingEnv, trait_ref: TraitRef) -> Option<Result<ImplSource, CodegenObligationError>> {
        use crate::types::{RegionKind, TypeFlags};
        if typing_env.param_env != ParamEnvId::EMPTY || !matches!(typing_env.mode, TypingMode::PostAnalysis | TypingMode::Codegen)
            || typing_env.limit.0 == 0 { return None; }
        let tys = &self.tys;
        let tr_args = tys.list(trait_ref.args);
        if tr_args.is_empty() { return None; }
        // no parameter, placeholder, inference variable, free region, alias, opaque, bound variable
        // or error: rules out caller bounds, alias bounds and unresolved goals
        let disqualifying = TypeFlags::HAS_PARAM | TypeFlags::HAS_PLACEHOLDER | TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_FREE_REGIONS
            | TypeFlags::HAS_ALIAS | TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_BOUND_VARS | TypeFlags::HAS_ERROR;
        let mut erased = false;
        for &arg in tr_args {
            let ok = match arg {
                GenericArg::Type(t) => { erased |= tys.flags(t).intersects(TypeFlags::HAS_RE_ERASED); !tys.flags(t).intersects(disqualifying) }
                GenericArg::Const(c) => { let bits = tys.const_flags(c).0; erased |= bits & TypeFlags::HAS_RE_ERASED.bits() != 0; bits & disqualifying.bits() == 0 }
                GenericArg::Lifetime(r) => match tys.region_kind(r) { RegionKind::ReErased => { erased = true; true } RegionKind::ReStatic => true, _ => false },
            };
            if !ok { return None; }
        }
        let self_ty = trait_ref.self_ty(tys);
        // object candidates and builtin impls stay with the solver
        if matches!(tys.kind(self_ty), TyKind::Dyn(..)) || may_have_builtin_impl(self, prog, trait_ref.def_id, self_ty) { return None; }
        let mut candidates: Vec<DefId> = Vec::new();
        let reject = super::fast_reject::DeepRejectCtxt::relate_rigid_infer(tys);
        let _ = self.trait_dispatch.for_each_relevant_impl(self, prog, &trait_ref, false, None, |e| {
            if reject.args_may_unify(tr_args, tys.list(self.identity_impl_trait_ref(prog, e.def).args)) { candidates.push(e.def); }
            Ok::<(), ()>(())
        });
        if candidates.is_empty() { return Some(Err(CodegenObligationError::Unimplemented)); }
        let infcx = InferCtxt::new(self, typing_env.mode, typing_env.limit);
        let mut winner: Option<(DefId, Vec<GenericArg>, bool)> = None;
        for imp in candidates {
            // Some(Some(..)): the impl applies; Some(None): it does not; None: the solver decides
            let applied = infcx.probe(|snapshot| -> Option<Option<(Vec<GenericArg>, bool)>> {
                let outer_universe = infcx.universe();
                // (the canonical goal's erased regions are region variables)
                let goal_args = if erased { fold::fold_generic_args(tys, trait_ref.args, &mut FreshErasedRegions(&infcx), 0) } else { trait_ref.args };
                let args = infcx.fresh_args_for_item(prog, imp);
                let impl_ref = self.impl_trait_ref(prog, imp, &args);
                let mut relate = SolverRelating::new(&infcx, prog, V::Inv, ParamEnvId::EMPTY);
                if relate_args_for_constraints(&mut relate, tys.list(goal_args), tys.list(impl_ref.args)).is_err() { return Some(None); }
                let clauses = self.own_clauses_of(prog, imp);
                let super_outlives = self.impl_super_outlives(prog, imp);
                if !(relate.goals.is_empty() && clauses.is_empty() && super_outlives.is_empty()) {
                    let goals = std::mem::take(&mut relate.goals);
                    let evaluated = infcx.enter_root_with_depth(prog, typing_env.limit.0 - 1, |ecx| {
                        let result = (|| {
                            ecx.add_relate_goals(goals)?;
                            ecx.add_item_clauses(&ParamEnvId::EMPTY, imp, &args, GoalSource::UserImplWhereBound, true)?;
                            for p in super_outlives {
                                ecx.add_goal(GoalSource::Misc, Goal { param_env: ParamEnvId::EMPTY, predicate: self.instantiate_predicate(prog, imp, &args, p) })?;
                            }
                            let certainty = ecx.try_evaluate_added_goals()?;
                            Ok::<_, NoSolutionOrRerunNonErased>((certainty, ecx.nested_goals.is_empty()))
                        })();
                        ecx.nested_goals.clear();
                        result
                    });
                    match evaluated {
                        Err(NoSolutionOrRerunNonErased::NoSolution) => return Some(None),
                        Err(NoSolutionOrRerunNonErased::RerunNonErased) => return None,
                        Ok((certainty, settled)) => if !certainty.is_yes() || !settled || infcx.opaque_types_added_in_snapshot(snapshot) { return None; },
                    }
                }
                if infcx.leak_check(outer_universe, Some(snapshot)).is_err() { return Some(None); }
                Some(Some(self.resolved_impl_args(&infcx, args)))
            })?;
            if let Some((args, unconstrained)) = applied {
                if winner.is_some() { return None; }
                winner = Some((imp, args, unconstrained));
            }
        }
        Some(match winner {
            None => Err(CodegenObligationError::Unimplemented),
            Some((_, _, true)) => Err(CodegenObligationError::UnconstrainedParam),
            Some((impl_def_id, args, false)) => Ok(ImplSource::UserDefined { impl_def_id, args: self.tys.mk_list(&args), nested: Vec::new() }),
        })
    }

    /// A selected impl's arguments with regions erased once fully resolved, and whether any is
    /// still unresolved (an unconstrained parameter).
    fn resolved_impl_args(&self, infcx: &InferCtxt<'_>, mut args: Vec<GenericArg>) -> (Vec<GenericArg>, bool) {
        let mut unconstrained = false;
        for arg in &mut args {
            *arg = match *arg {
                GenericArg::Lifetime(_) => GenericArg::Lifetime(RegionId::ERASED),
                GenericArg::Type(t) => GenericArg::Type(self.tys.erase_regions(infcx.deeply_resolve_ignoring_regions(t))),
                GenericArg::Const(c) => {
                    let t = self.tys.intern(TyKind::Const(c));
                    let t = self.tys.erase_regions(infcx.deeply_resolve_ignoring_regions(t));
                    GenericArg::Const(self.tys.expect_const(t))
                }
            };
            unconstrained |= match *arg { GenericArg::Type(t) => self.tys.flags(t).intersects(crate::types::TypeFlags::HAS_NON_REGION_INFER), GenericArg::Const(c) => c.has_non_region_infer(&self.tys), GenericArg::Lifetime(_) => false };
        }
        (args, unconstrained)
    }

    /// The proof-tree selection: the whole solver, then the selected candidate's nested goals.
    pub(super) fn codegen_select_candidate_slow(&self, prog: &Program, typing_env: TypingEnv, trait_ref: TraitRef) -> Result<ImplSource, CodegenObligationError> {
        let infcx = InferCtxt::new(self, typing_env.mode, typing_env.limit);

        let param_env = typing_env.param_env;
        let goal = Goal { param_env, predicate: trait_ref.to_predicate() };
        let mut selected = match infcx.select_in_new_trait_solver(prog, goal) {
            Ok(Some(selected)) => selected,
            Ok(None) => return Err(CodegenObligationError::Ambiguity),
            Err(_) => return Err(CodegenObligationError::Unimplemented),
        };
        let nested = match &mut selected {
            ImplSource::UserDefined { nested, .. } | ImplSource::Builtin(_, nested) | ImplSource::Param(nested) => std::mem::take(nested),
        };
        let mut ocx = ObligationCtxt::new(&infcx, prog);
        ocx.register_obligations(nested);
        ocx.evaluate_obligations_error_on_ambiguity().map_err(|_| CodegenObligationError::Unimplemented)?;
        if let ImplSource::UserDefined { args, .. } = &mut selected {
            let (resolved, unconstrained) = self.resolved_impl_args(&infcx, self.tys.list(*args).to_vec());
            if unconstrained { return Err(CodegenObligationError::UnconstrainedParam); }
            *args = self.tys.mk_list(&resolved);
        }
        Ok(selected)
    }
}

/// Whether a builtin candidate (an auto trait, or the lang-item traits of trait_goals.rs's
/// `assemble_builtin_impl_candidates`) may prove `self_ty: td`: such goals take the solver.
fn may_have_builtin_impl(tcx: &Tcx, prog: &Program, td: DefId, self_ty: TyId) -> bool {
    if tcx.trait_is_auto(prog, td) { return true; }
    let Some(lang) = tcx.lang_items.by_def.get(&td).copied() else { return false };
    match lang {
        LangItem::Copy | LangItem::Clone | LangItem::TrivialClone => {
            matches!(tcx.tys.kind(self_ty), TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Tuple(..) | TyKind::Closure(..) | TyKind::Error)
        }
        LangItem::Fn | LangItem::FnMut | LangItem::FnOnce
        | LangItem::AsyncFn | LangItem::AsyncFnMut | LangItem::AsyncFnOnce => {
            matches!(tcx.tys.kind(self_ty), TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Closure(..) | TyKind::Error)
        }
        LangItem::Future => tcx.is_coroutine(self_ty),
        LangItem::FnPtrTrait => matches!(tcx.tys.kind(self_ty), TyKind::FnPtr(..)),
        LangItem::Tuple => matches!(tcx.tys.kind(self_ty), TyKind::Tuple(..)),
        LangItem::Unsize | LangItem::Sized | LangItem::MetaSized | LangItem::PointeeSized
        | LangItem::PointeeTrait | LangItem::DiscriminantKind | LangItem::Destruct
        | LangItem::AsyncFnKindHelper => true,
        // Drop, Deref, Index, Add, PartialEq, Iterator, From, Try, ...: no builtin impl
        _ => false,
    }
}

/// The canonical goal's erased regions: fresh region variables of the inference context.
struct FreshErasedRegions<'a, 'tcx>(&'a InferCtxt<'tcx>);
impl crate::types::fold::TypeFolder for FreshErasedRegions<'_, '_> {
    fn fold_region(&mut self, tys: &crate::types::Types, r: RegionId, _: u32) -> RegionId {
        if tys.region_kind(r) == crate::types::RegionKind::ReErased { self.0.next_region_var() } else { r }
    }
}

impl Tcx {
    /// rustc_traits/src/normalize_erasing_regions.rs:20-66; type_ir/fold.rs:594.
    /// A typing-environment change invalidates the previous rigidness proof.
    pub fn try_normalize_after_erasing_regions(&self, prog: &Program, typing_env: TypingEnv, ty: TyId) -> Result<TyId, NoSolution> {
        crate::solver_work::count(crate::solver_work::NORMALIZE);
        // rustc_middle::ty::normalize_erasing_regions: alias-free values need only erasure.
        if !self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_ALIAS) {
            crate::solver_work::count(crate::solver_work::NORMALIZE_SKIPPED);
            return if self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_NON_REGION_INFER) { Err(NoSolution) } else { Ok(self.tys.erase_regions(ty)) };
        }
        let ty = self.tys.erase_regions(self.tys.set_aliases_to_non_rigid(ty));
        let _scratch = self.tys.enter_scratch_if_none();
        let infcx = InferCtxt::new(self, typing_env.mode, typing_env.limit);

        let mut ocx = ObligationCtxt::new(&infcx, prog);
        let ty = ocx.deeply_normalize_ty(&typing_env.param_env, ty)?;
        if self.tys.flags(ty).intersects(crate::types::TypeFlags::HAS_NON_REGION_INFER) { return Err(NoSolution); }
        Ok(self.tys.erase_regions(ty))
    }
}
