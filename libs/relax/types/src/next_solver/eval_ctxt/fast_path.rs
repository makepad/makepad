// ported from N:rustc_next_trait_solver/src/solve/eval_ctxt/fast_path.rs @8d1a764
// ported from N:rustc_trait_selection/src/solve/delegate.rs @8d1a764
// ported from N:rustc_middle/src/ty/sty.rs @8d1a764
use super::*;
use crate::types::{Types, TyKind, TypeFlags};
use crate::types::fold::{SmallMap, TypeFolder, super_fold_ty, super_fold_const};
use crate::consts::ConstKind;
use crate::lang_items::LangItem;

pub fn rerunning_stalled_goal_may_make_progress(infcx: &InferCtxt<'_>, stalled: Option<&GoalStalledOn>) -> bool {
    let Some(stalled) = stalled else { return true; };
    for &arg in &stalled.stalled_vars {
        let changed = match arg {
            GenericArg::Type(t) => infcx.shallow_resolve(t) != t,
            GenericArg::Const(c) => infcx.shallow_resolve_const(c) != c,
            GenericArg::Lifetime(_) => unreachable!(),
        };
        if changed { return true; }
    }
    for &root in &stalled.sub_roots { if infcx.inner.borrow_mut().type_variables().sub_unification_table_root_var(root) != root { return true; } }
    if let GoalStalledOnOpaques::Yes { num_opaques_in_storage, previously_succeeded_in_erased } = &stalled.opaques {
        let mut inner = infcx.inner.borrow_mut();
        let storage = inner.opaque_types();
        if storage.num_entries().needs_reevaluation(*num_opaques_in_storage) {
            let mut opaques = Vec::new(); for (key, ty) in storage.iter_lookup_table() { opaques.push((key.clone(), ty.ty)); }
            drop(inner);
            if let SucceededInErased::Yes { accessed_opaques } = previously_succeeded_in_erased {
                if typing_mode::should_rerun_after_erased_canonicalization(infcx.tcx, &accessed_opaques.rerun, infcx.typing_mode.get(), &opaques) == typing_mode::RerunDecision::No { return false; }
            }
            return true;
        }
    }
    false
}

pub(super) fn build_stalled_on(infcx: &InferCtxt<'_>, originals: &[GenericArg], maybe: MaybeInfo, opaques: GoalStalledOnOpaques) -> GoalStalledOn {
    let mut result = GoalStalledOn { stalled_vars: Vec::new(), sub_roots: Vec::new(), stalled_maybe_info: maybe, opaques };
    for &arg in originals {
        match arg {
            GenericArg::Type(t) => match infcx.tcx.tys.kind(t) {
                TyKind::Infer(v) => { result.sub_roots.push(infcx.inner.borrow_mut().type_variables().sub_unification_table_root_var(*v)); result.stalled_vars.push(arg); }
                TyKind::IntVar(_) | TyKind::FloatVar(_) => result.stalled_vars.push(arg),
                _ => {},
            },
            GenericArg::Const(c) if matches!(infcx.tcx.tys.const_kind(c), ConstKind::Infer(_)) => result.stalled_vars.push(arg),
            _ => {},
        }
    }
    result
}

pub fn compute_goal_fast_path(infcx: &InferCtxt<'_>, prog: &crate::program::Program, goal: &Goal) -> Option<GoalEvaluation> {
    compute_goal_fast_path_with_depth(infcx, prog, goal, Some(infcx.recursion_limit(prog))).map(|(r, _)| r)
}

pub(super) fn compute_goal_fast_path_with_depth(infcx: &InferCtxt<'_>, prog: &crate::program::Program,
    goal: &Goal, adt_depth_budget: Option<usize>) -> Option<(GoalEvaluation, Option<usize>)> {
    let mut adt_depth = None;
    let tys = &infcx.tcx.tys;
    let mut stalled = None;
    let bound = !goal.predicate.bound_vars.is_empty();
    match &goal.predicate.kind {
        PredicateKind::Clause(ClauseKind::Trait(p)) => {
            let GenericArg::Type(ty) = tys.list(p.trait_ref.args)[0] else { unreachable!() };
            let ty = infcx.shallow_resolve(ty);
            if matches!(tys.kind(ty), TyKind::Infer(_)) && !matches!(infcx.typing_mode.get(), crate::tcx::TypingMode::ErasedNotCoherence) && infcx.inner.borrow_mut().opaque_types().is_empty() {
                stalled = Some(build_stalled_on(infcx, &[GenericArg::Type(ty)], MaybeInfo::AMBIGUOUS, GoalStalledOnOpaques::Yes { num_opaques_in_storage: 0, previously_succeeded_in_erased: SucceededInErased::No }));
            } else if p.polarity == ClausePolarity::Positive {
                let lang = infcx.tcx.lang_items.by_def.get(&p.trait_ref.def_id).copied();
                let ty = infcx.deeply_resolve_ignoring_regions(ty);
                match lang {
                    Some(LangItem::Sized | LangItem::MetaSized) => {
                        if !sizedness_fast_path(infcx, prog, goal.param_env, p, ty) { return None; }
                    }
                    Some(LangItem::Copy | LangItem::Clone) if copy_fast_path(tys, ty) => {},
                    _ => {
                        adt_depth = Some(summary_depth(infcx, prog, goal, p, ty, adt_depth_budget?, true)?);
                    }
                }
            } else { return None; }
        }
        PredicateKind::DynCompatible(d) if infcx.tcx.dyn_compatibility_violations(prog, *d).is_empty() => {},
        PredicateKind::Clause(ClauseKind::RegionOutlives(a,b)) if !bound => { infcx.inner.borrow_mut().unwrap_region_constraints().make_subregion(tys, crate::infer::region_constraints::SubregionOrigin::RelateRegionParamBound(infcx.origin_span.get()), *b, *a, false); }
        PredicateKind::Clause(ClauseKind::TypeOutlives(ty,r)) if !bound => {
            let ty = infcx.deeply_resolve_ignoring_regions(*ty);
            if normalize::has_non_rigid_aliases(tys, ty) { return None; }
            let mut collector = CollectNonRegionInfer { vars: Vec::new(), visited: SmallMap::new() };
            collector.fold_ty(tys, ty, 0);
            if collector.vars.is_empty() { infcx.register_ty_outlives(ty, *r); }
            else { stalled = Some(build_stalled_on(infcx, &collector.vars, MaybeInfo::AMBIGUOUS, GoalStalledOnOpaques::No)); }
        }
        PredicateKind::Subtype(SubtypePredicate { a,b,.. }) | PredicateKind::Coerce(CoercePredicate { a,b }) if !bound => {
            let a = infcx.shallow_resolve(*a); let b = infcx.shallow_resolve(*b);
            let (TyKind::Infer(av), TyKind::Infer(bv)) = (tys.kind(a),tys.kind(b)) else { return None; };
            infcx.inner.borrow_mut().type_variables().sub_unify(*av,*bv);
            stalled = Some(build_stalled_on(infcx, &[GenericArg::Type(a),GenericArg::Type(b)], MaybeInfo::AMBIGUOUS, GoalStalledOnOpaques::No));
        }
        PredicateKind::Clause(ClauseKind::ConstArgHasType(c,_)) if !bound => {
            let c = infcx.shallow_resolve_const(*c); if !matches!(tys.const_kind(c),ConstKind::Infer(_)) { return None; }
            stalled = Some(build_stalled_on(infcx, &[GenericArg::Const(c)], MaybeInfo::AMBIGUOUS, GoalStalledOnOpaques::No));
        }
        PredicateKind::Clause(ClauseKind::WellFormed(term)) if !bound => {
            let arg = match term { Term::Ty(t) => GenericArg::Type(infcx.shallow_resolve(*t)), Term::Const(c) => GenericArg::Const(infcx.shallow_resolve_const(*c)) };
            let mut vars = Vec::new();
            match arg {
                GenericArg::Type(t) if trivially_wf(infcx, prog, t) => {},
                GenericArg::Type(t) if matches!(tys.kind(t),TyKind::Infer(_)) => vars.push(arg),
                GenericArg::Const(c) if matches!(tys.const_kind(c),ConstKind::Infer(_)) => vars.push(arg),
                _ => return None,
            }
            if !vars.is_empty() { stalled = Some(build_stalled_on(infcx,&vars,MaybeInfo::AMBIGUOUS,GoalStalledOnOpaques::No)); }
        }
        _ => return None,
    }
    Some((GoalEvaluation { goal: goal.clone(), certainty: if stalled.is_some() { Certainty::AMBIGUOUS } else { Certainty::Yes }, has_changed: false, stalled_on: stalled }, adt_depth))
}
fn summary_depth(infcx: &InferCtxt<'_>, prog: &crate::program::Program, goal: &Goal,
    p: &TraitClause, ty: TyId, budget: usize, record: bool) -> Option<usize> {
    let tcx = infcx.tcx;
    if !goal.predicate.bound_vars.is_empty() || tcx.tys.list(p.trait_ref.args).len() != 1
        || !adt_summary::eligible_env(tcx, infcx.typing_mode.get(), goal.param_env)
        || !infcx.inner.borrow_mut().opaque_types().is_empty() { return None; }
    let d = adt_summary::adt_trait_fast_eval(tcx, prog, p.trait_ref.def_id, ty, budget, record)?;
    if record && tcx.queries.solver.verify { infcx.verify_summary(prog, goal, d); }
    Some(d)
}
struct CollectNonRegionInfer { vars: Vec<GenericArg>, visited: SmallMap<TyId, ()> }
impl TypeFolder for CollectNonRegionInfer {
    fn fold_ty(&mut self, tys: &Types, t: TyId, d: u32) -> TyId {
        if !tys.flags(t).intersects(TypeFlags::HAS_NON_REGION_INFER) { return t; }
        if !self.visited.insert(t, ()) { return t; }
        if matches!(tys.kind(t),TyKind::Infer(_) | TyKind::IntVar(_) | TyKind::FloatVar(_)) { self.vars.push(GenericArg::Type(t)); t }
        else { super_fold_ty(tys,t,self,d) }
    }
    fn fold_const(&mut self, tys: &Types, c: Const, d: u32) -> Const {
        if matches!(tys.const_kind(c),ConstKind::Infer(_)) { self.vars.push(GenericArg::Const(c)); c }
        else { super_fold_const(tys,c,self,d) }
    }
}
/// rustc_trait_selection/src/traits/util.rs:220 `sizedness_fast_path`: prove positive
/// Sized/MetaSized clauses from trivial types or caller bounds without solver work.
/// The caller supplies the self type so fulfillment keeps its resolution while type ops
/// inspect the predicate as given, without cloning its arguments to replace the self type.
pub(crate) fn sizedness_fast_path(infcx: &InferCtxt<'_>, prog: &crate::program::Program, param_env: ParamEnvId, p: &TraitClause, ty: TyId) -> bool {
    if p.polarity != ClausePolarity::Positive { return false; }
    let meta = match infcx.tcx.lang_items.by_def.get(&p.trait_ref.def_id) {
        Some(LangItem::Sized) => false,
        Some(LangItem::MetaSized) => true,
        _ => return false,
    };
    sizedness_holds(infcx, prog, param_env, p.trait_ref.def_id, meta, ty)
}
/// The rule of `sizedness_fast_path` for a positive clause of the Sized (`meta` false) or
/// MetaSized (`meta` true) trait `trait_def` on `ty`: trivial sizedness, or a parameter or
/// placeholder with a matching positive caller bound (MetaSized also takes a Sized bound).
/// Callers that already know the trait (the MIR type check's `prove_trait_ref`) ask it directly.
pub(crate) fn sizedness_holds(infcx: &InferCtxt<'_>, prog: &crate::program::Program, param_env: ParamEnvId, trait_def: crate::program::DefId, meta: bool, ty: TyId) -> bool {
    let mut holds = has_trivial_sizedness(infcx, prog, ty, meta);
    if !holds && matches!(infcx.tcx.tys.kind(ty), TyKind::Param(_) | TyKind::Placeholder(_)) {
        for clause in &*infcx.tcx.param_env_by_id(param_env).clauses {
            if let PredicateKind::Clause(ClauseKind::Trait(c)) = &clause.kind {
                holds |= c.polarity == ClausePolarity::Positive && infcx.tcx.tys.list(c.trait_ref.args).first() == Some(&GenericArg::Type(ty)) &&
                    (c.trait_ref.def_id == trait_def || (meta && infcx.tcx.lang_items.get(LangItem::Sized) == Some(c.trait_ref.def_id)));
            }
        }
    }
    holds
}
/// Structural sizedness shared by fulfillment and type ops to prove trivial types
/// without registering obligations or resolving inference variables.
pub(crate) fn has_trivial_sizedness(infcx: &InferCtxt<'_>, prog: &crate::program::Program, ty: TyId, meta: bool) -> bool {
    trivial_sizedness(infcx.tcx, prog, ty, meta)
}

pub(in crate::next_solver) fn trivial_sizedness(tcx: &crate::tcx::Tcx, prog: &crate::program::Program, ty: TyId, meta: bool) -> bool {
    match tcx.tys.kind(ty) {
        TyKind::Foreign(_) | TyKind::Alias(..) | TyKind::Param(_) | TyKind::Placeholder(_) | TyKind::Bound(..) | TyKind::Infer(_) => false,
        TyKind::Str | TyKind::Slice(_) | TyKind::Dyn(..) => meta,
        TyKind::Tuple(ts) => tcx.tys.list(*ts).last().is_none_or(|t| trivial_sizedness(tcx,prog,*t,meta)),
        TyKind::Adt(def,args,rs) => {
            let adt = &tcx.adts[def];
            if adt.is_enum || adt.is_union { return true; }
            let kind = if meta { super::super::sizedness::SizedTraitKind::MetaSized } else { super::super::sizedness::SizedTraitKind::Sized };
            match tcx.adt_sizedness_constraint(prog, *def, kind) {
                Ok(None) => true,
                Ok(Some(tail)) => {
                    let full = tcx.complete_args(prog, *def, tcx.tys.list(*args), *rs);
                    trivial_sizedness(tcx, prog, tcx.instantiate_ty(prog, *def, &full, tail), meta)
                }
                Err(_) => false,
            }
        }
        _ => true,
    }
}
/// The Copy / Clone rule of `compute_goal_fast_path` on the resolved self type: a structurally
/// Copy type that names no free region. A shared reference and a fn pointer are Copy and Clone
/// whatever their regions are (`impl<T: ?Sized> Copy for &T`, the builtin fn-pointer impls), so
/// they hold with free regions too.
fn copy_fast_path(tys: &Types, ty: TyId) -> bool {
    if tys.has_infer(ty) { return false; }
    let region_independent = matches!(tys.kind(ty), TyKind::Ref(false, ..) | TyKind::FnPtr(..));
    (region_independent || !tys.flags(ty).intersects(crate::types::TypeFlags::HAS_FREE_REGIONS)) && trivially_copy(tys, ty)
}
/// What `compute_goal_fast_path` answers `Certainty::Yes` for, without changing the inference
/// context: no snapshot, no region constraint, no sub-unification (variable resolution reads the
/// tables as every other reader does). Fulfillment asks it whether a goal it proved depends on
/// the identity of its regions; the outlives goals the fast path would record a constraint for
/// are answered `true` here and record nothing. Each arm mirrors the arm of
/// `compute_goal_fast_path` above it stands for; a stalled (ambiguous) or unhandled goal is `false`.
pub(crate) fn goal_proven_by_fast_path_readonly(infcx: &InferCtxt<'_>, prog: &crate::program::Program, goal: &Goal) -> bool {
    let tys = &infcx.tcx.tys;
    let bound = !goal.predicate.bound_vars.is_empty();
    match &goal.predicate.kind {
        PredicateKind::Clause(ClauseKind::Trait(p)) => {
            let GenericArg::Type(ty) = tys.list(p.trait_ref.args)[0] else { unreachable!() };
            let ty = infcx.shallow_resolve(ty);
            if matches!(tys.kind(ty), TyKind::Infer(_)) && !matches!(infcx.typing_mode.get(), crate::tcx::TypingMode::ErasedNotCoherence) && infcx.inner.borrow_mut().opaque_types().is_empty() { return false; }
            if p.polarity != ClausePolarity::Positive { return false; }
            let ty = infcx.deeply_resolve_ignoring_regions(ty);
            match infcx.tcx.lang_items.by_def.get(&p.trait_ref.def_id).copied() {
                Some(LangItem::Sized | LangItem::MetaSized) => sizedness_fast_path(infcx, prog, goal.param_env, p, ty),
                Some(LangItem::Copy | LangItem::Clone) if copy_fast_path(tys, ty) => true,
                _ => summary_depth(infcx, prog, goal, p, ty, infcx.recursion_limit.0, false).is_some(),
            }
        }
        PredicateKind::DynCompatible(d) => infcx.tcx.dyn_compatibility_violations(prog, *d).is_empty(),
        PredicateKind::Clause(ClauseKind::RegionOutlives(..)) => !bound,
        PredicateKind::Clause(ClauseKind::TypeOutlives(ty, _)) if !bound => {
            let ty = infcx.deeply_resolve_ignoring_regions(*ty);
            if normalize::has_non_rigid_aliases(tys, ty) { return false; }
            let mut collector = CollectNonRegionInfer { vars: Vec::new(), visited: SmallMap::new() };
            collector.fold_ty(tys, ty, 0);
            collector.vars.is_empty()
        }
        PredicateKind::Clause(ClauseKind::WellFormed(Term::Ty(t))) if !bound => trivially_wf(infcx, prog, infcx.shallow_resolve(*t)),
        // (Subtype, Coerce, ConstArgHasType and a WellFormed constant are stalled or unhandled there)
        _ => false,
    }
}
fn trivially_copy(tys: &Types, t: TyId) -> bool {
    match tys.kind(t) {
        TyKind::Shape(id) => tys.shape_flags(*id) & crate::types::shape::SHAPE_IS_COPY != 0,
        TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Int(_) | TyKind::Float(_) | TyKind::FnDef(..) | TyKind::FnPtr(..) | TyKind::Ptr(..) | TyKind::Ref(false,..) => true,
        TyKind::Array(t,_) => trivially_copy(tys,*t),
        TyKind::Tuple(ts) if tys.list(*ts).len() <= 3 => { for &t in tys.list(*ts) { if !trivially_copy(tys,t) { return false; } } true }
        _ => false,
    }
}
/// Structural well-formedness shared by fulfillment and type ops to skip goals that
/// need no obligations, using the supplied type without resolving inference variables.
pub(crate) fn trivially_wf(infcx: &InferCtxt<'_>, prog: &crate::program::Program, t: TyId) -> bool {
    let tys = &infcx.tcx.tys;
    match tys.kind(t) {
        TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Str | TyKind::Never | TyKind::Param(_) | TyKind::Placeholder(_) | TyKind::Bound(..) | TyKind::IntVar(_) | TyKind::FloatVar(_) => true,
        TyKind::Slice(t) => trivially_wf(infcx,prog,*t) && has_trivial_sizedness(infcx,prog,*t,false),
        TyKind::Ptr(_,t) => trivially_wf(infcx,prog,*t),
        TyKind::FnPtr(ts,r,..) => { for &t in tys.list(*ts) { if !trivially_wf(infcx,prog,t) { return false; } } trivially_wf(infcx,prog,*r) }
        TyKind::Ref(_,t,_) if !tys.has_infer(*t) && !tys.flags(*t).intersects(TypeFlags::HAS_FREE_REGIONS | TypeFlags::HAS_RE_PARAM | TypeFlags::HAS_RE_BOUND | TypeFlags::HAS_PARAM | TypeFlags::HAS_PLACEHOLDER | TypeFlags::HAS_ANY_INFER | TypeFlags::HAS_TY_OPAQUE | TypeFlags::HAS_ALIAS) => trivially_wf(infcx,prog,*t),
        // wf.rs: every element but the last is Sized (`()` has none)
        TyKind::Tuple(ts) => {
            let ts = tys.list(*ts);
            ts.iter().enumerate().all(|(i, &t)| trivially_wf(infcx,prog,t) && (i + 1 == ts.len() || has_trivial_sizedness(infcx,prog,t,false)))
        }
        // wf.rs: the element is Sized and the length a `usize`
        TyKind::Array(t,n) => matches!(tys.const_kind(*n), ConstKind::Value(v) if v.ty == tys.usize_) && trivially_wf(infcx,prog,*t) && has_trivial_sizedness(infcx,prog,*t,false),
        // wf.rs nominal_obligations: a type without parameters and without predicates has none
        TyKind::Adt(def,args,rs) => {
            if !tys.list(*args).is_empty() || !tys.region_args(*rs).is_empty() { return false; }
            let indices = infcx.tcx.generic_indices_of(prog, *def);
            indices.types_consts.is_empty() && indices.lifetimes.is_empty() && infcx.tcx.own_clauses_of(prog, *def).is_empty()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::{DefId, Program};
    use crate::tcx::{Tcx, TypingMode};
    use crate::types::{LateParamKind, RegionKind, RegionScope};

    /// Fulfillment asked the fast path inside a probe whether it proves a goal; the read-only
    /// form answers the same for every kind of goal the fast path knows, and the goals it must
    /// prove (and must not) are named here so the two cannot agree by both being wrong.
    #[test]
    fn chk3_fulfill_readonly_fast_path_matches_compute_goal() {
        let text = "#![no_std]\n#[lang = \"sized\"] pub trait Sized {}\n#[lang = \"copy\"] pub trait Copy {}\npub trait Marker {}\nimpl<'a> Marker for &'a u8 {}\npub struct Plain { a: u8 }\npub struct Bounded<T: Marker>(T);\npub struct Guarded where u8: Marker;\npub fn bad(x: &[str; 1], y: [u8; 2]) { loop {} }\npub fn generic<T>(x: T) { loop {} }\n";
        let path = std::env::temp_dir().join(format!("relax-chk3-fastpath-{}-{}.rs", std::process::id(), crate::conc::thread_id()));
        std::fs::write(&path, text).unwrap();
        let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
        prog.load_crate("probe", path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        let mut tcx = Tcx::new(); tcx.collect(&prog); tcx.publish_collected();
        std::fs::remove_file(path).unwrap();
        let named = |name: &str| (0..prog.defs.len()).map(|i| DefId(i as u32)).find(|d| prog.name(*d) == name).unwrap();
        let tys = &tcx.tys;
        let infcx = InferCtxt::new(&tcx, TypingMode::PostAnalysis, Default::default());
        let env = ParamEnvId::EMPTY;
        let adt = |name: &str| tys.intern(TyKind::Adt(named(name), tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
        let free = tys.intern_region(RegionKind::ReLateParam(RegionScope::Item(named("bad")), LateParamKind::Anon(0)));
        let reference = |t: TyId| tys.intern(TyKind::Ref(false, t, free));
        let plain = adt("Plain");
        let sig = tcx.fn_sig(&prog, named("bad")).unwrap();
        let TyKind::Ref(_, str_array, _) = *tys.kind(sig.params(&tcx.tys)[0]) else { panic!("a reference") };
        let u8_array = sig.params(&tcx.tys)[1];
        let param = tcx.fn_sig(&prog, named("generic")).unwrap().params(&tcx.tys)[0];
        let fn_ptr = tys.intern(TyKind::FnPtr(tys.mk_list(&[reference(tys.u8_)]), tys.unit, crate::types::FnHeader::RUST, 0));
        let var = infcx.next_ty_var();
        let (sized, copy, marker) = (named("Sized"), named("Copy"), named("Marker"));
        let holds = |def: DefId, t: TyId| Goal { param_env: env, predicate: collect::trait_predicate(tys, def, &[GenericArg::Type(t)]) };
        let clause = |c: ClauseKind| Goal { param_env: env, predicate: Predicate::dummy(PredicateKind::Clause(c)) };
        let wf = |t: TyId| clause(ClauseKind::WellFormed(Term::Ty(t)));
        let unit_pair = tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u8_, tys.str_])));
        let unsized_first = tys.intern(TyKind::Tuple(tys.mk_list(&[tys.str_, tys.u8_])));
        // (goal, what both must answer; None: only their agreement is checked)
        let cases: Vec<(&str, Goal, Option<bool>)> = vec![
            ("u32: Sized", holds(sized, tys.u32_), Some(true)),
            ("str: Sized", holds(sized, tys.str_), Some(false)),
            ("Plain: Sized", holds(sized, plain), Some(true)),
            ("T: Sized without a bound", holds(sized, param), Some(false)),
            ("?x: Sized", holds(sized, var), Some(false)),
            ("u8: Copy", holds(copy, tys.u8_), Some(true)),
            ("&'a u8: Copy", holds(copy, reference(tys.u8_)), Some(true)),
            ("&'a Plain: Copy", holds(copy, reference(plain)), Some(true)),
            ("fn(&'a u8): Copy", holds(copy, fn_ptr), Some(true)),
            ("(&'a u8, u8): Copy", holds(copy, tys.intern(TyKind::Tuple(tys.mk_list(&[reference(tys.u8_), tys.u8_])))), Some(false)),
            ("Plain: Copy", holds(copy, plain), Some(false)),
            ("&'a u8: Marker", holds(marker, reference(tys.u8_)), Some(false)),
            ("WF(())", wf(tys.unit), Some(true)),
            ("WF(Plain)", wf(plain), Some(true)),
            ("WF(&'a Plain)", wf(reference(plain)), Some(true)),
            ("WF((u8, str))", wf(unit_pair), Some(true)),
            ("WF((str, u8))", wf(unsized_first), Some(false)),
            ("WF([u8; 2])", wf(u8_array), Some(true)),
            ("WF([str; 1])", wf(str_array), Some(false)),
            ("WF(Guarded)", wf(adt("Guarded")), Some(false)),
            ("WF(&'a T)", wf(reference(param)), Some(false)),
            ("WF(?x)", wf(var), Some(false)),
            ("'a: 'a", clause(ClauseKind::RegionOutlives(free, free)), Some(true)),
            ("Plain: 'a", clause(ClauseKind::TypeOutlives(plain, free)), Some(true)),
            ("?x: 'a", clause(ClauseKind::TypeOutlives(var, free)), Some(false)),
            ("Marker is dyn compatible", Goal { param_env: env, predicate: Predicate::dummy(PredicateKind::DynCompatible(marker)) }, None),
        ];
        for (what, goal, expected) in &cases {
            let read_only = goal_proven_by_fast_path_readonly(&infcx, &prog, goal);
            let probed = infcx.probe(|_| compute_goal_fast_path(&infcx, &prog, goal).is_some_and(|r| r.certainty.is_yes()));
            assert_eq!(read_only, probed, "{what}: the read-only answer is the probed fast path's");
            if let Some(expected) = expected { assert_eq!(read_only, *expected, "{what}"); }
        }
        // the read-only form left the context as it found it
        assert!(infcx.inner.borrow().region_obligations().is_empty(), "no region obligation was registered");
        assert!(infcx.inner.borrow_mut().unwrap_region_constraints().constraints().is_empty(), "no region constraint was recorded");
    }
}
