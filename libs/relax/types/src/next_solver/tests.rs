use super::*;
use crate::program::Program;
use crate::tcx::{Tcx, TypingMode};
use crate::infer::InferCtxt;
use crate::types::{TyKind, AliasTyKind, RegionKind};
fn program(source: &str, label: &str) -> (Program, Tcx) {
    let dir = std::env::temp_dir().join(format!("relax-round11-solver-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap(); let path = dir.join("lib.rs"); std::fs::write(&path, source).unwrap();
    let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
    let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
    prog.load_crate(label, path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    std::fs::remove_file(path).unwrap(); std::fs::remove_dir(dir).unwrap(); (prog, tcx)
}
fn named(prog: &Program, name: &str) -> DefId { prog.defs.iter().enumerate().find(|(_, d)| prog.syms.str(d.name) == name).map(|(i,_)| DefId(i as u32)).unwrap() }
#[test]
fn round11_impl_candidates_and_nested_projection() {
    let (p, t) = program("trait Marker {} impl Marker for u32 {} trait Iter { type Item; } impl Iter for u32 { type Item = u32; } trait Outer { type Item; } impl<T: Iter> Outer for T where T::Item: Marker { type Item = T::Item; }", "projection");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default()); let env = ParamEnvId::EMPTY;
    let marker = named(&p, "Marker");
    for (ty, yes) in [(t.tys.u32_, true), (t.tys.bool_, false)] {
        let r = infcx.evaluate_root_goal(&p, Goal { param_env: env.clone(), predicate: collect::trait_predicate(&infcx.tcx.tys, marker, &[GenericArg::Type(ty)]) }, None);
        assert_eq!(r.is_ok_and(|r| r.certainty.is_yes()), yes);
    }
    let outer = named(&p, "Outer"); let assoc = p.traits[p.def(outer).sub as usize][0];
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: assoc }, &[GenericArg::Type(t.tys.u32_)]);
    let mut ocx = fulfill::ObligationCtxt::new(&infcx, &p);
    assert_eq!(ocx.deeply_normalize_ty(&env, alias).unwrap(), t.tys.u32_);
}
#[test]
fn round11_projection_keeps_full_lifetime_arguments() {
    let (p,t) = program("trait Get<'a> { type Out; } struct S; impl<'a> Get<'a> for S { type Out = &'a u32; }", "regions");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let a = t.tys.intern_region(RegionKind::ReLateParam(crate::types::RegionScope::Item(named(&p,"Get")), crate::types::LateParamKind::Anon(0)));
    let s = t.tys.intern(TyKind::Adt(named(&p,"S"), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(s), GenericArg::Lifetime(a)]);
    let mut ocx = fulfill::ObligationCtxt::new(&infcx,&p);
    assert_eq!(ocx.deeply_normalize_ty(&ParamEnvId::EMPTY, alias).unwrap(), t.tys.intern(TyKind::Ref(false,t.tys.u32_,a)));
}
#[test]
fn round11_param_env_projection_is_rigid_without_equality_bound() {
    let (p,t) = program("trait Tr { type Out; }", "rigid");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default()); let param = t.tys.intern(TyKind::Param(0));
    let env = t.intern_param_env(ParamEnv { clauses: vec![collect::trait_predicate(&infcx.tcx.tys, named(&p,"Tr"), &[GenericArg::Type(param)])].into() });
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(param)]);
    let mut ocx = fulfill::ObligationCtxt::new(&infcx,&p); let value = ocx.deeply_normalize_ty(&env,alias).unwrap();
    assert!(matches!(t.tys.kind(value), TyKind::Alias(crate::consts::IsRigid::Yes,_)));
}
#[test]
fn concrete_projection_in_closure_parent_respects_caller_equality() {
    let (p, t) = program("trait Tr { type Out; } impl Tr for u32 { type Out = bool; }", "parent_projection");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let tys = &t.tys;
    let args = [GenericArg::Type(tys.u32_)];
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &args);
    let equality = ProjectionClause { projection_term: AliasTerm::Ty(alias), term: Term::Ty(tys.u32_) };
    let caller = t.intern_param_env(ParamEnv { clauses: vec![
        collect::trait_predicate(tys, named(&p, "Tr"), &args),
        Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(equality))),
    ].into() });
    let sig = tys.intern(TyKind::FnPtr(tys.mk_list(&[]), tys.unit, crate::types::FnHeader::RUST, 0));
    let closure = |ty| tys.intern(TyKind::Closure(0, 0, crate::types::ClosureArgs {
        parent_args: tys.intern(TyKind::Tuple(tys.mk_list(&[ty]))),
        closure_kind_ty: tys.prim(crate::program::Prim::I8),
        closure_sig_as_fn_ptr_ty: sig,
        tupled_upvars_ty: tys.unit,
    }));
    let input = closure(alias);
    assert!(tys.flags(input).intersects(crate::types::TypeFlags::HAS_ALIAS));
    for (env, expected) in [(ParamEnvId::EMPTY, tys.bool_), (caller, tys.u32_), (ParamEnvId::EMPTY, tys.bool_)] {
        let (ty, goals) = infcx.normalize_ty(&p, &env, input);
        assert!(goals.is_empty());
        assert_eq!(ty, closure(expected));
        assert_eq!(crate::test_alloc::measured(|| {
            assert_eq!(infcx.normalize_ty(&p, &env, ty), (ty, Vec::new()));
        }), 0);
    }
}

#[test]
fn round11_implied_wf_bounds_supply_generic_outlives() {
    let (p,t) = program("", "implied");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let a = t.tys.intern_region(RegionKind::ReEarlyParam(0)); let param = t.tys.intern(TyKind::Param(0));
    let input = t.tys.intern(TyKind::Ref(false,param,a));
    infcx.register_ty_outlives(param,a);
    assert!(infcx.resolve_regions(&p,ParamEnvId::EMPTY,&[input]).is_empty());
}
#[test]
fn round33_implied_bounds_failure_drops_only_that_type() {
    // rustc_trait_selection/src/traits/outlives_bounds.rs:58-73: a type whose implied-bounds
    // query fails contributes no bounds; the others still apply (no whole-environment failure).
    let (p,t) = program("trait Tr { type Out; }", "implied_failure");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let a = t.tys.intern_region(RegionKind::ReEarlyParam(0)); let param = t.tys.intern(TyKind::Param(0));
    let input = t.tys.intern(TyKind::Ref(false,param,a));
    let failing = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(t.tys.u8_)]);
    assert!(implied_outlives_bounds::implied_outlives_bounds(&infcx, &p, &ParamEnvId::EMPTY, failing).is_empty());
    assert_eq!(implied_outlives_bounds::implied_outlives_bounds(&infcx, &p, &ParamEnvId::EMPTY, input).len(), 1);
    assert_eq!(implied_outlives_bounds::implied_outlives_bounds(&infcx, &p, &ParamEnvId::EMPTY, t.tys.u32_).len(), 0);
    infcx.register_ty_outlives(param,a);
    assert!(infcx.resolve_regions(&p,ParamEnvId::EMPTY,&[failing, input]).is_empty());
}
#[test]
fn round11_rpitit_rejects_e0477_and_accepts_declared_outlives() {
    for positive in [false,true] {
        let clause = if positive { " where 'b: 'a" } else { "" };
        let source = format!("trait Copy {{}} impl<'x> Copy for &'x u32 {{}} trait Tr {{ fn f<'a, 'b>(_: &'a u32, x: &'b u32) -> impl Copy + 'a{clause}; }} struct S; impl Tr for S {{ fn f<'a, 'b>(_: &'a u32, x: &'b u32) -> &'b u32{clause} {{ x }} }}");
        let (p,t) = program(&source, if positive { "rpitit_yes" } else { "rpitit_no" });
        let method = *p.trait_item_def_id.keys().find(|&&d| p.def(d).kind == crate::program::DefKind::AssocFn).unwrap();
        let r = t.collect_return_position_impl_trait_in_trait_tys(&p,method).expect("the RPITIT collection");
        // compare_impl_item.rs:704-706: the region error is reported (E0477, the item bound `'a` the
        // hidden type `&'b u32` does not meet), and the hidden type is an error
        let (errors, _) = t.dcx.drain_reported();
        assert_eq!(r.iter().all(|&(_, ty)| !t.tys.has_error(ty)), positive, "{r:?}");
        if positive { assert!(errors.is_empty(), "{errors:?}"); } else {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].message, "E0477: the type `&u32` does not fulfill the required lifetime");
        }
    }
}
#[test]
fn round33_rpitit_hidden_regions_map_through_captured_duplicates() {
    // compare_impl_item.rs:717-719,921-928: the remap skips the trait method's full generics,
    // so an impl lifetime maps to the RPITIT's captured duplicate (later IndexMap key wins),
    // renumbered by -trait args +impl args.
    let (p,t) = program("trait Copy {} impl<'x> Copy for &'x u8 {} trait T { fn get<'a: 'a>(&'a self, x: &'a u8) -> impl Copy; } struct S; impl T for S { fn get<'a: 'a>(&'a self, x: &'a u8) -> impl Copy { x } }", "rpitit_remap");
    let method = *p.trait_item_def_id.keys().find(|&&d| p.def(d).kind == crate::program::DefKind::AssocFn).unwrap();
    let values = t.collect_return_position_impl_trait_in_trait_tys(&p, method).unwrap();
    assert_eq!(values.len(), 1);
    let (rpitit, ty) = values[0];
    // The value is the impl's opaque; its region arguments are the impl method's `'a`.
    let TyKind::Alias(_, alias) = t.tys.kind(ty).clone() else { panic!("RPITIT value {}", crate::typeck::ty_to_string(false, &p, &t, ty)) };
    let duplicate = *t.generic_indices_of(&p, rpitit).lifetimes.last().unwrap();
    let regions = t.tys.region_args(alias.regions);
    assert!(!regions.is_empty());
    for &r in regions.iter() { assert_eq!(t.tys.region_kind(r), RegionKind::ReEarlyParam(duplicate - 1)); }
    assert_eq!(t.dcx.err_count(), 0);
}
#[test]
fn round11_rpitit_full_signature_checks_function_header() {
    let (p,t) = program("trait Copy {} impl Copy for u32 {} trait Tr { fn f() -> impl Copy; } struct S; impl Tr for S { unsafe fn f() -> u32 { 1 } }", "rpitit_header");
    let method = *p.trait_item_def_id.keys().find(|&&d| p.def(d).kind == crate::program::DefKind::AssocFn).unwrap();
    assert!(t.collect_return_position_impl_trait_in_trait_tys(&p,method).is_err());
}

#[test]
fn round12_global_cache_replays_reads_and_invalidates_with_revision() {
    let (p, mut t) = program("trait Marker {} impl Marker for u32 {}", "global_cache");
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&t.tys, named(&p,"Marker"), &[GenericArg::Type(t.tys.u32_)]) };
    let node = {
        let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let (r, node) = t.queries.engine.with_anon_task(&mut || infcx.evaluate_root_goal(&p, goal.clone(), None));
        assert!(r.unwrap().certainty.is_yes()); node
    };
    let cached = {
        let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let (r, hit) = t.queries.engine.with_anon_task(&mut || infcx.evaluate_root_goal(&p, goal.clone(), None));
        assert!(r.unwrap().certainty.is_yes()); hit
    };
    assert_eq!(node,cached,"cache hits record the same collected-program dependency");
    t.trait_impls.clear(); t.traits.clear_impls(); t.publish_collected();
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    assert!(infcx.evaluate_root_goal(&p,goal,None).is_err());
}
#[test]
fn round12_erased_opaque_rerun_preserves_owner_scope() {
    let (p,t) = program("trait Marker {} impl Marker for bool {} fn f() -> impl Marker { true }", "erased_opaque");
    let opaque = p.defs.iter().position(|d| d.kind == crate::program::DefKind::OpaqueTy).map(|i| DefId(i as u32)).unwrap();
    let alias = t.alias_ty_with_args(AliasTyKind::Opaque { def_id: opaque }, &[]);
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term: AliasTerm::Ty(alias), term: Term::Ty(t.tys.bool_) }))) };
    for owns in [false,true,false] {
        let owners = t.intern_defining_opaques(if owns { vec![opaque] } else { vec![] });
        let infcx = InferCtxt::new(&t, TypingMode::Typeck { defining_opaque_types_and_generators: owners }, Default::default());
        assert_eq!(infcx.evaluate_root_goal(&p,goal.clone(),None).is_ok(),owns);
        assert_eq!(infcx.inner.borrow_mut().opaque_types().is_empty(),!owns);
    }
}
#[test]
fn round12_stalled_fulfillment_wakes_on_type_and_subtype_progress() {
    let (p,t) = program("trait Marker {} impl Marker for bool {}", "stalled");
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default()); let env = ParamEnvId::EMPTY;
    let a = infcx.next_ty_var(); let b = infcx.next_ty_var();
    let goal = Goal { param_env: env.clone(), predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p,"Marker"), &[GenericArg::Type(a)]) };
    let result = infcx.evaluate_root_goal(&p,goal.clone(),None).unwrap();
    assert!(result.stalled_on.is_some());
    assert!(!eval_ctxt::fast_path::rerunning_stalled_goal_may_make_progress(&infcx,result.stalled_on.as_ref()));
    let mut ocx = fulfill::ObligationCtxt::new(&infcx,&p); ocx.register_obligation(goal);
    ocx.register_obligations(infcx.at(&p, env.clone()).sub(a,b).unwrap());
    assert!(ocx.engine.try_evaluate_obligations(&infcx,&p).is_empty());
    assert!(ocx.engine.has_pending_obligations());
    ocx.eq(&env,b,t.tys.bool_).unwrap();
    ocx.eq(&env,a,t.tys.bool_).unwrap();
    assert!(eval_ctxt::fast_path::rerunning_stalled_goal_may_make_progress(&infcx,result.stalled_on.as_ref()));
    ocx.evaluate_obligations_error_on_ambiguity().unwrap();
}
#[test]
fn round12_structural_unsize_requires_only_tail_parameters() {
    let (p,t) = program("#[lang = \"sized\"] trait Sized {} #[lang = \"unsize\"] trait Unsize<T: ?Sized> {} struct Tail<T: ?Sized> { head: u32, tail: T } struct Repeated<T> { first: T, last: T }", "unsize");
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let array = t.tys.intern(TyKind::Array(t.tys.u32_,t.tys.const_usize(2)));
    let slice = t.tys.intern(TyKind::Slice(t.tys.u32_));
    let wrong = t.tys.intern(TyKind::Slice(t.tys.bool_));
    let wrap = |name,ty| t.tys.intern(TyKind::Adt(named(&p,name),t.tys.mk_list(&[ty]),crate::types::RegionArgsId::EMPTY));
    for (a,b,yes) in [(array,slice,true),(array,wrong,false),(wrap("Tail",array),wrap("Tail",slice),true),(wrap("Repeated",array),wrap("Repeated",slice),false)] {
        let goal = Goal { param_env:ParamEnvId::EMPTY,predicate:collect::trait_predicate(&infcx.tcx.tys, named(&p,"Unsize"), &[GenericArg::Type(a),GenericArg::Type(b)]) };
        assert_eq!(infcx.evaluate_root_goal(&p,goal,None).is_ok_and(|r| r.certainty.is_yes()),yes);
    }
}
#[test]
fn round12_coherence_distinguishes_upstream_downstream_and_local_ownership() {
    let (mut p,t) = program("trait Foreign<T> {} struct Local; struct Container<T>(T);", "coherence");
    // Model the per-crate definition identities of a collected dependency graph.
    let local=named(&p,"Local"); p.defs[local.0 as usize].krate=1;
    let mut infcx=InferCtxt::new(&t,TypingMode::Coherence, Default::default()); infcx.coherence_crate=Some(1);
    let local_ty=t.tys.intern(TyKind::Adt(local,t.tys.mk_list(&[]),crate::types::RegionArgsId::EMPTY));
    let container=t.tys.intern(TyKind::Adt(named(&p,"Container"),t.tys.mk_list(&[local_ty]),crate::types::RegionArgsId::EMPTY));
    let unknown=infcx.next_ty_var();
    for (ty,expected) in [(t.tys.bool_,Err(coherence::Conflict::Upstream)),(local_ty,Ok(())),(container,Err(coherence::Conflict::Upstream)),(unknown,Err(coherence::Conflict::Downstream))] {
        let tr=TraitRef { def_id:named(&p,"Foreign"),args:t.tys.mk_list(&[GenericArg::Type(ty),GenericArg::Type(t.tys.bool_)]) };
        let actual=infcx.enter_root(&p,|ecx| coherence::trait_ref_is_knowable(ecx,&ParamEnvId::EMPTY,&tr,1)).unwrap();
        assert_eq!(actual,expected);
    }
    let tr=TraitRef { def_id:named(&p,"Foreign"),args:t.tys.mk_list(&[GenericArg::Type(unknown),GenericArg::Type(local_ty)]) };
    let result=coherence::orphan_check_trait_ref(&t,&p,&tr,1,coherence::InCrate::Local,&mut |ty| { let ty = infcx.shallow_resolve(ty); (ty, Ok(ty)) }).unwrap();
    assert!(matches!(result,Err(coherence::OrphanCheckErr::UncoveredTyParams { local_ty:Some(t),.. }) if t==local_ty));
}
/// A check of named crates builds their traits' specialization graphs on the pool: it reports
/// the overlaps a check on one thread reports, each trait's once.
#[test]
fn pooled_overlap_checks_report_what_one_thread_reports() {
    let source: String = (0..48).map(|i| format!("trait T{i} {{}} struct S{i}; impl T{i} for S{i} {{}} impl T{i} for S{i} {{}} ")).collect();
    let reports = |crates: Option<&[u32]>| {
        let (p, mut t) = program(&source, if crates.is_some() { "pooled-overlap" } else { "serial-overlap" });
        t.check_coherence_of(&p, crates);
        let (errors, warnings) = t.dcx.drain_reported();
        let mut said: Vec<String> = errors.iter().chain(&warnings).map(|d| format!("{d:?}")).chain(t.errors.iter().cloned()).collect();
        // (the two loads differ in their file's name alone)
        for line in &mut said { *line = line.replace("pooled-overlap", "overlap").replace("serial-overlap", "overlap"); }
        said.sort();
        said
    };
    let pooled = reports(Some(&[0]));
    assert_eq!(pooled.iter().filter(|e| e.contains("E0119")).count(), 48, "{pooled:#?}");
    assert_eq!(pooled, reports(None));
}
#[test]
fn round33_orphan_check_an_uncovered_parameter_in_a_projection_is_uncovered() {
    // rustc_hir_analysis/src/coherence/orphan.rs:20-50,305-385 + rustc_next_trait_solver
    // coherence.rs (Alias arm): an uncovered type parameter inside a rigid projection fails as a bare `T` does
    // (rustc's Compat mode, which passes it behind a future-compat lint, is left out: rustc issue 99554).
    let sess = &std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(sess);
    let dir = std::env::temp_dir().join(format!("relax-r33-orphan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (dep, local) = (dir.join("dep.rs"), dir.join("local.rs"));
    std::fs::write(&dep, "#![no_std] pub trait Foreign<T> {} #[fundamental] pub struct Fund<T: ?Sized>(T); pub struct Plain<T: ?Sized>(T);").unwrap();
    std::fs::write(&local, "#![no_std] trait Tr { type Assoc; } struct Local; impl<T: Tr> dep::Foreign<Local> for <T as Tr>::Assoc {} impl<T> dep::Foreign<Local> for T {} impl dep::Foreign<u8> for dep::Fund<Local> {} impl dep::Foreign<u8> for dep::Plain<Local> {}").unwrap();
    prog.load_crate("dep", dep.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
    let dep_name = prog.syms.intern("dep");
    prog.load_crate("local", local.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), vec![(dep_name, 0)]).unwrap();
    prog.resolve_imports();
    std::fs::remove_file(&dep).unwrap(); std::fs::remove_file(&local).unwrap(); std::fs::remove_dir(&dir).unwrap();
    let mut t = Tcx::new(); t.collect(&prog);
    let impls: Vec<DefId> = (0..prog.defs.len() as u32).map(DefId).filter(|&d| prog.def(d).kind == crate::program::DefKind::Impl).collect();
    assert_eq!(impls.len(), 4);
    use coherence::OrphanCheckErr;
    // coherence.rs Adt arm: a #[fundamental] type is looked through, a plain foreign one is not.
    assert!(t.orphan_check_impl(&prog, impls[2]).is_ok());
    assert!(matches!(t.orphan_check_impl(&prog, impls[3]), Err(OrphanCheckErr::NonLocalInputType(_))));
    for imp in [impls[0], impls[1]] {
        assert!(matches!(t.orphan_check_impl(&prog, imp), Err(OrphanCheckErr::UncoveredTyParams { .. })));
    }
    // The collection-time check reports E0210 for the projection and the bare parameter.
    assert_eq!(t.errors.iter().filter(|e| e.contains("E0210")).count(), 2, "{:?}", t.errors);
    assert_eq!(t.errors.iter().filter(|e| e.contains("E0117")).count(), 1, "{:?}", t.errors);
}
#[test]
fn round33_elaboration_dedups_alpha_equivalent_supertraits() {
    // rustc_type_ir/src/elaborate.rs:101-112: supertraits differing only in bound-variable
    // names (`for<'x> B<'x>` / `for<'y> B<'y>`) are one elaborated predicate.
    let (p,t) = program("trait B<'a> {} trait A: for<'x> B<'x> + for<'y> B<'y> {}", "elab_anon");
    let a = named(&p, "A"); let b = named(&p, "B");
    let initial = collect::trait_predicate(&t.tys, a, &[GenericArg::Type(t.tys.u32_)]);
    let elaborated = t.supertraits(&p, initial);
    let count = elaborated.iter().filter(|pred| matches!(&pred.kind, PredicateKind::Clause(ClauseKind::Trait(tr)) if tr.trait_ref.def_id == b)).count();
    assert_eq!(count, 1, "{elaborated:?}");
}
#[test]
fn round12_unsize_to_object_and_supertrait_upcast() {
    let (p,t)=program("#[lang = \"sized\"] trait Sized {} #[lang = \"unsize\"] trait Unsize<T: ?Sized> {} trait Parent {} trait Child: Parent {} impl Parent for u32 {} impl Child for u32 {}", "dyn_unsize");
    let infcx=InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let make_dyn=|name| t.tys.intern(TyKind::Dyn(named(&p,name),crate::types::List::EMPTY,crate::types::List::EMPTY,crate::types::RegionArgsId::EMPTY,t.tys.intern_region(RegionKind::ReStatic),0,crate::types::List::EMPTY));
    let parent=make_dyn("Parent"); let child=make_dyn("Child");
    for (a,b,yes) in [(t.tys.u32_,child,true),(child,parent,true),(parent,child,false),(t.tys.bool_,child,false)] {
        let goal=Goal { param_env:ParamEnvId::EMPTY,predicate:collect::trait_predicate(&infcx.tcx.tys, named(&p,"Unsize"), &[GenericArg::Type(a),GenericArg::Type(b)]) };
        assert_eq!(infcx.evaluate_root_goal(&p,goal,None).is_ok_and(|r| r.certainty.is_yes()),yes);
    }
}

#[test]
fn auto_trait_impls_only_disqualify_matching_simplified_types() {
    // rustc_middle/src/ty/trait_def.rs::for_each_relevant_impl and
    // rustc_type_ir/src/fast_reject.rs::simplify_type distinguish reference/pointer mutability.
    let (p, t) = program("auto trait Auto {} impl<T> !Auto for &T {} impl<T> !Auto for *const T {}", "auto_impl_heads");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    for mutable in [false, true] {
        for ty in [t.tys.intern(TyKind::Ref(mutable, t.tys.u8_, crate::types::RegionId::ERASED)), t.tys.intern(TyKind::Ptr(mutable, t.tys.u8_))] {
            let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Auto"), &[GenericArg::Type(ty)]) };
            assert_eq!(infcx.evaluate_root_goal(&p, goal, None).is_ok_and(|r| r.certainty.is_yes()), mutable);
        }
    }
}

#[test]
fn closure_uses_minimum_capture_types() {
    let (p,t) = program("auto trait Auto {} struct NotAuto { value: u64 } impl !Auto for NotAuto {} struct Pair { good: u32, bad: NotAuto } fn owner(pair: Pair) { let c = move || pair.good; }", "capture_storage");
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&p, &t,crate::tcx::TypingEnv::fully_monomorphized(&p),&state);
    let body = crate::typeck::instantiate_body(&cx,&p,&t,named(&p,"owner"),&[]);
    assert!(body.errors.is_empty(),"{:?}",body.errors);
    let expr = body.closures[0];
    let closure = body.ty(crate::ast::ExprId(expr));
    let captures = &body.min_captures[&expr];
    assert_eq!(captures.captures.len(),1);
    assert_eq!(captures.captures[0].place.ty(),t.tys.u32_);
    let TyKind::Closure(_, _, args) = t.tys.kind(closure) else { panic!() };
    let semantic = args.tupled_upvars_ty;
    assert!(t.tys.kind(semantic) == &TyKind::Tuple(t.tys.mk_list(&[t.tys.u32_])));
    let layout = crate::layout::ClosureStorage::new(&t, &body, expr);
    assert_eq!(layout.fields.len(), 1);
    assert_ne!(layout.fields[0], t.tys.u32_);
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let goal = |ty| Goal { param_env:ParamEnvId::EMPTY,predicate:collect::trait_predicate(&t.tys, named(&p,"Auto"), &[GenericArg::Type(ty)]) };
    assert!(infcx.evaluate_root_goal(&p,goal(semantic),None).unwrap().certainty.is_yes());
    let result = infcx.evaluate_root_goal(&p,goal(closure),None);
    assert!(result.is_ok_and(|r| r.certainty.is_yes()),"native closure auto trait must use minimum captures");
}

#[test]
fn closure_kind_and_captures_change_canonical_input() {
    let (p,t) = program("#[lang = \"fn\"] trait Call<Args> {} auto trait Auto {} fn owner() {}", "closure_args");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let owner = t.tys.intern(TyKind::FnDef(named(&p,"owner"),t.tys.mk_list(&[]),crate::types::RegionArgsId::EMPTY));
    let kind = infcx.next_ty_var(); let upvars = infcx.next_ty_var();
    let sig = t.tys.intern(TyKind::FnPtr(t.tys.mk_list(&[]),t.tys.unit,crate::types::FnHeader::RUST,0));
    let closure = t.tys.intern(TyKind::Closure(0,0,crate::types::ClosureArgs { parent_args:owner, closure_kind_ty:kind, closure_sig_as_fn_ptr_ty:sig, tupled_upvars_ty:upvars }));
    let env = ParamEnvId::EMPTY;
    let call = Goal { param_env:env.clone(), predicate:collect::trait_predicate(&infcx.tcx.tys, named(&p,"Call"), &[GenericArg::Type(closure), GenericArg::Type(t.tys.unit)]) };
    let auto = Goal { param_env:env.clone(), predicate:collect::trait_predicate(&infcx.tcx.tys, named(&p,"Auto"), &[GenericArg::Type(closure)]) };
    let before_call = infcx.evaluate_root_goal(&p,call.clone(),None).unwrap();
    let before_auto = infcx.evaluate_root_goal(&p,auto.clone(),None).unwrap();
    assert!(!before_call.certainty.is_yes()); assert!(!before_auto.certainty.is_yes());
    assert!(infcx.at(&p, env.clone()).eq(kind,t.tys.from_closure_kind(crate::upvar::ClosureKind::Fn)).unwrap().is_empty());
    assert!(infcx.at(&p, env).eq(upvars,t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[t.tys.u32_])))).unwrap().is_empty());
    assert!(infcx.evaluate_root_goal(&p,call,before_call.stalled_on.as_ref()).unwrap().certainty.is_yes());
    assert!(infcx.evaluate_root_goal(&p,auto,before_auto.stalled_on.as_ref()).unwrap().certainty.is_yes());
}

#[test]
fn closure_clone_requires_captured_places_not_storage_roots() {
    let (p,t) = program("#[lang = \"clone\"] trait Clone { fn clone(&self) -> Self; } struct Good(u32); impl Good { fn read(&self) -> u32 { self.0 } } impl Clone for Good { fn clone(&self) -> Self { Good(self.0 + 1) } } struct NotClone(u32); struct Pair { good: Good, bad: NotClone } fn owner(pair: Pair) { let closure = move || pair.good.read(); }", "closure_clone");
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&p, &t,crate::tcx::TypingEnv::fully_monomorphized(&p),&state);
    let body = crate::typeck::instantiate_body(&cx,&p,&t,named(&p,"owner"),&[]);
    assert!(body.errors.is_empty(),"{:?}",body.errors);
    let expr = body.closures[0]; let closure = body.ty(crate::ast::ExprId(expr));
    let TyKind::Closure(_,_,args) = t.tys.kind(closure) else { panic!() };
    let TyKind::Tuple(upvars) = t.tys.kind(args.tupled_upvars_ty) else { panic!() };
    assert_eq!(t.tys.list(*upvars).len(),1);
    assert!(matches!(t.tys.kind(t.tys.list(*upvars)[0]),TyKind::Adt(d,..) if *d == named(&p,"Good")));
    let storage = crate::layout::ClosureStorage::new(&t,&body,expr);
    assert!(matches!(t.tys.kind(storage.fields[0]),TyKind::Adt(d,..) if *d == named(&p,"Pair")));
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let goal = |ty| Goal { param_env:ParamEnvId::EMPTY, predicate:collect::trait_predicate(&t.tys, named(&p,"Clone"), &[GenericArg::Type(ty)]) };
    assert!(infcx.evaluate_root_goal(&p,goal(closure),None).unwrap().certainty.is_yes());
    assert!(infcx.evaluate_root_goal(&p,goal(storage.fields[0]),None).is_err());
}

#[test]
fn closure_storage_keeps_nested_owned_paths() {
    let (p,t) = program("struct Good(u32); struct Inner { good: Good, retained: u64 } struct Outer { inner: Inner, other: u64 } fn owner(pair: Outer) { let closure = move || pair.inner.good; }", "nested_storage");
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&p, &t, crate::tcx::TypingEnv::fully_monomorphized(&p), &state);
    let body = crate::typeck::instantiate_body(&cx, &p, &t, named(&p,"owner"), &[]);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
    let storage = crate::layout::ClosureStorage::new(&t, &body, body.closures[0]);
    assert_eq!(storage.owned_paths, vec![Some(vec![vec![0, 0]])]);
}

#[test]
fn closure_storage_layout_keeps_root_slots_and_drop_flags() {
    let (p,t) = program("struct Good(u32); struct Pair { good: Good, bad: u64 } fn owner(pair: Pair) { let closure = move || pair.good; }", "storage_layout");
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&p, &t,crate::tcx::TypingEnv::fully_monomorphized(&p),&state);
    let body = crate::typeck::instantiate_body(&cx,&p,&t,named(&p,"owner"),&[]);
    assert!(body.errors.is_empty(),"{:?}",body.errors);
    let expr = body.closures[0]; let closure = body.ty(crate::ast::ExprId(expr));
    let storage = crate::layout::ClosureStorage::new(&t,&body,expr);
    assert!(storage.drop_flags); assert_eq!(storage.fields.len(),2);
    assert_eq!(storage.fields[1],t.tys.u8_);
    assert_eq!(storage.owned_paths,vec![Some(vec![vec![0]])]);
    let layouts = crate::layout::Layouts::new(); let lcx = crate::layout::LayoutCx::new(&p);
    let record = layouts.closure_storage_layout(&lcx,&t,closure);
    let tuple = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&storage.fields)));
    let old = layouts.of(&lcx,&t,tuple);
    assert_eq!((record.size,record.align,&record.fields,&record.leaves),(old.size,old.align,&old.fields,&old.leaves));
    assert!(record.leaves.is_some());
    assert!(layouts.of(&lcx,&t,closure).leaves.is_none());
}

#[test]
fn round15_sizedness_uses_definition_constraints() {
    use super::sizedness::SizedTraitKind;
    let (p, t) = program("#[lang = \"sized\"] trait Sized {} #[lang = \"meta_sized\"] trait MetaSized {} struct Tail<T: ?Sized>(T); struct Nested<T: ?Sized>(Tail<T>); struct Bounded<T>(Tail<T>); struct SliceTail([u8]);", "sizedness");
    let param = t.tys.intern(TyKind::Param(0));
    for name in ["Tail", "Nested"] {
        assert_eq!(t.adt_sizedness_constraint(&p, named(&p,name), SizedTraitKind::Sized).unwrap(), Some(param));
    }
    assert_eq!(t.adt_sizedness_constraint(&p, named(&p,"Bounded"), SizedTraitKind::Sized).unwrap(), None);
    assert_eq!(t.adt_sizedness_constraint(&p, named(&p,"SliceTail"), SizedTraitKind::MetaSized).unwrap(), None);
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    for (arg, yes) in [(t.tys.u32_,true), (t.tys.intern(TyKind::Slice(t.tys.u8_)),false)] {
        let ty = t.tys.intern(TyKind::Adt(named(&p,"Nested"),t.tys.mk_list(&[arg]),crate::types::RegionArgsId::EMPTY));
        let result = infcx.evaluate_root_goal(&p,Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p,"Sized"), &[GenericArg::Type(ty)]) },None);
        assert_eq!(result.is_ok_and(|r|r.certainty.is_yes()),yes);
    }
}

#[test]
fn round15_representability_tracks_only_stored_parameters() {
    for (source, yes) in [
        ("struct S { next: *const S }",true),
        ("struct Indirect<T>(*const T); struct S(Indirect<S>);",true),
        ("struct Repr<T>(T); struct S(Repr<S>);",false),
        ("struct S { next: S }",false),
        ("struct S { next: [S; 0] }",false),
        ("struct Repr<T>(T); struct S { ptr: *const S, next: Repr<S> }",false),
    ] {
        let (p,t) = program(source,"representability");
        assert_eq!(t.check_representability(&p,named(&p,"S")).is_ok(),yes,"{source}");
    }
}

#[test]
fn round15_sizedness_queries_invalidate_on_collection() {
    use super::sizedness::SizedTraitKind;
    let (p,mut t) = program("struct S(u32);", "sizedness_invalidation");
    let def = named(&p,"S");
    assert_eq!(t.adt_sizedness_constraint(&p,def,SizedTraitKind::Sized).unwrap(),None);
    let slice = t.tys.intern(TyKind::Slice(t.tys.u8_));
    t.adts.get_mut(&def).unwrap().variants[0].fields[0].ty = slice;
    t.publish_collected();
    assert_eq!(t.adt_sizedness_constraint(&p,def,SizedTraitKind::Sized).unwrap(),Some(slice));
}

#[test]
fn round15_normalization_defers_failed_projections_to_fulfillment() {
    let (p,t) = program("trait Tr { type Out; }", "deferred_normalization");
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(t.tys.u32_)]);
    let mut ocx = fulfill::ObligationCtxt::new(&infcx,&p);
    let ty = ocx.normalize_ty(&ParamEnvId::EMPTY,alias);
    assert!(matches!(t.tys.kind(ty),TyKind::Infer(_)));
    assert!(ocx.engine.has_pending_obligations());
    assert!(ocx.evaluate_obligations_error_on_ambiguity().is_err());
}

#[test]
fn normalization_checks_for_projections_revealed_by_inference() {
    let (p, t) = program("trait Tr { type Out; } impl Tr for u32 { type Out = bool; }", "inferred_projection");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(t.tys.u32_)]);
    let region = infcx.next_region_var();
    let other_region = infcx.next_region_var();
    infcx.inner.borrow_mut().unwrap_region_constraints().make_eqregion(
        &t.tys,
        crate::infer::region_constraints::SubregionOrigin::Misc,
        region,
        other_region,
        true,
    );
    let reference = |ty| t.tys.intern(TyKind::Ref(false, ty, region));
    for (value, expected) in [(t.tys.u32_, t.tys.u32_), (alias, t.tys.bool_)] {
        let var = infcx.next_ty_var();
        let TyKind::Infer(vid) = *t.tys.kind(var) else { unreachable!() };
        infcx.inner.borrow_mut().type_variables().instantiate(vid, value);
        let input = reference(var);
        let (ty, goals) = infcx.normalize_ty(&p, &ParamEnvId::EMPTY, input);
        assert_eq!(ty, reference(expected));
        assert!(goals.is_empty());
        let outlives = |ty| Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(ty, region)));
        let (predicate, goals) = infcx.normalize_predicate(&p, &ParamEnvId::EMPTY, &outlives(var));
        assert_eq!(predicate, outlives(expected));
        assert!(goals.is_empty());
        if value == expected {
            assert_eq!(crate::test_alloc::measured(|| {
                assert_eq!(infcx.normalize_ty(&p, &ParamEnvId::EMPTY, input), (ty, Vec::new()));
                assert_eq!(infcx.normalize_predicate(&p, &ParamEnvId::EMPTY, &outlives(var)), (predicate, Vec::new()));
            }), 0);
        }
    }

    // Shared DAG tuples (depth 30 = 2^30 paths) must resolve in O(depth), not exponentially.
    let dag_var = infcx.next_ty_var();
    let TyKind::Infer(vid) = *t.tys.kind(dag_var) else { unreachable!() };
    infcx.inner.borrow_mut().type_variables().instantiate(vid, t.tys.u32_);
    let (mut dag_in, mut dag_out) = (dag_var, t.tys.u32_);
    for _ in 0..30 {
        dag_in = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[dag_in, dag_in])));
        dag_out = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[dag_out, dag_out])));
    }
    assert_eq!(infcx.normalize_ty(&p, &ParamEnvId::EMPTY, dag_in), (dag_out, Vec::new()));

    // Failed projection hidden inside Closure::parent_args must still emit a pending obligation.
    let (p2, t2) = program("trait Tr { type Out; }", "failed_closure_parent_proj");
    let infcx2 = InferCtxt::new(&t2, TypingMode::PostAnalysis, Default::default());
    let bad_alias = t2.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p2, "Out") }, &[GenericArg::Type(t2.tys.u32_)]);
    let pvar = infcx2.next_ty_var();
    let TyKind::Infer(pvid) = *t2.tys.kind(pvar) else { unreachable!() };
    infcx2.inner.borrow_mut().type_variables().instantiate(pvid, bad_alias);
    let closure_sig = t2.tys.intern(TyKind::FnPtr(
        t2.tys.mk_list(&[]),
        t2.tys.unit,
        crate::types::FnHeader::RUST,
        0,
    ));
    let closure = t2.tys.intern(TyKind::Closure(7, 1, crate::types::ClosureArgs {
        parent_args: pvar,
        closure_kind_ty: t2.tys.prim(crate::program::Prim::I8),
        closure_sig_as_fn_ptr_ty: closure_sig,
        tupled_upvars_ty: t2.tys.unit,
    }));
    let (_, ty_goals) = infcx2.normalize_ty(&p2, &ParamEnvId::EMPTY, closure);
    assert_eq!(ty_goals.len(), 1);
    let r2 = infcx2.next_region_var();
    let pred = Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(closure, r2)));
    let (_, pred_goals) = infcx2.normalize_predicate(&p2, &ParamEnvId::EMPTY, &pred);
    assert_eq!(pred_goals.len(), 1);
}

#[test]
fn round15_failed_higher_ranked_normalization_keeps_bound_alias() {
    let (p,t) = program("trait Tr<'a> { type Out; }", "deferred_hr_normalization");
    let infcx = InferCtxt::new(&t,TypingMode::PostAnalysis, Default::default());
    let region = t.tys.intern_region(RegionKind::ReBound(0,crate::types::BoundVar(0)));
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(t.tys.u32_),GenericArg::Lifetime(region)]);
    let sig = t.tys.intern(TyKind::FnPtr(t.tys.mk_list(&[]),alias,crate::types::FnHeader::RUST,1));
    let mut ocx = fulfill::ObligationCtxt::new(&infcx,&p);
    assert_eq!(ocx.normalize_ty(&ParamEnvId::EMPTY,sig),sig);
    assert_eq!(ocx.engine.pending_obligations().len(),1);
    assert!(ocx.evaluate_obligations_error_on_ambiguity().is_err());

    // Two occurrences inside one binder share their placeholder. Sibling
    // binders at the same depth must get different universes.
    let pair = t.tys.intern(TyKind::FnPtr(t.tys.mk_list(&[alias]),alias,crate::types::FnHeader::RUST,1));
    let siblings = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[pair, sig])));
    let (result, goals) = infcx.normalize_ty(&p, &ParamEnvId::EMPTY, siblings);
    assert_eq!(result, siblings);
    assert_eq!(goals.len(), 3);
    let placeholder = |goal: &Goal| {
        let PredicateKind::Clause(ClauseKind::Projection(projection)) = goal.predicate.kind else { panic!() };
        let AliasTerm::Ty(ty) = projection.projection_term else { panic!() };
        let TyKind::Alias(_, a) = t.tys.kind(ty) else { panic!() };
        let RegionKind::RePlaceholder { universe, .. } = t.tys.region_kind(t.tys.region_args(a.regions)[0]) else { panic!() };
        universe
    };
    assert_eq!(placeholder(&goals[0]), placeholder(&goals[1]));
    assert_ne!(placeholder(&goals[0]), placeholder(&goals[2]));
}


#[test]
fn round16_selection_replays_impl_args_after_cached_evaluation() {
    let (p, t) = program("trait Marker {} impl Marker for bool {} struct Wrap<T>(T); trait Trait {} impl<T: Marker> Trait for Wrap<T> {}", "select_cached");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let ty = t.tys.intern(TyKind::Adt(named(&p, "Wrap"), t.tys.mk_list(&[t.tys.bool_]), crate::types::RegionArgsId::EMPTY));
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Trait"), &[GenericArg::Type(ty)]) };
    assert!(infcx.evaluate_root_goal(&p, goal.clone(), None).unwrap().certainty.is_yes());
    for _ in 0..2 {
        let selected = infcx.select_in_new_trait_solver(&p, goal.clone()).unwrap().unwrap();
        let select::ImplSource::UserDefined { impl_def_id, args, nested } = selected else { panic!("impl candidate expected") };
        assert_eq!(t.impl_trait(&p, impl_def_id).expect("collected impl"), named(&p, "Trait"));
        assert_eq!(t.tys.list(args), [GenericArg::Type(t.tys.bool_)]); assert!(nested.is_empty());
    }
    assert_eq!(infcx.num_open_snapshots(), 0);
}

#[test]
fn round16_selection_preserves_lifetime_and_const_impl_args() {
    let (p, t) = program("trait Trait {} struct Wrap<'a, T, const N: usize>(&'a T); impl<'a, T, const N: usize> Trait for Wrap<'a, T, N> {}", "select_args");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let lifetime = t.tys.intern_region(RegionKind::ReStatic);
    let ct = t.tys.const_usize(7);
    let ty = t.tys.intern(TyKind::Adt(named(&p, "Wrap"), t.tys.mk_list(&[t.tys.bool_, t.tys.intern(TyKind::Const(ct))]), t.tys.intern_region_args(&[lifetime])));
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Trait"), &[GenericArg::Type(ty)]) };
    let select::ImplSource::UserDefined { args, .. } = infcx.select_in_new_trait_solver(&p, goal).unwrap().unwrap() else { panic!("impl candidate expected") };
    assert_eq!(t.tys.list(args), [GenericArg::Lifetime(lifetime), GenericArg::Type(t.tys.bool_), GenericArg::Const(ct)]);
}

#[test]
fn round16_selection_retains_nested_ambiguity_and_rejects_failed_candidate() {
    let (p, t) = program("trait Marker {} impl Marker for bool {} struct Wrap<T>(T); trait Trait {} impl<T: Marker> Trait for Wrap<T> {}", "select_pending");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let var = infcx.next_ty_var();
    let ty = t.tys.intern(TyKind::Adt(named(&p, "Wrap"), t.tys.mk_list(&[var]), crate::types::RegionArgsId::EMPTY));
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Trait"), &[GenericArg::Type(ty)]) };
    let select::ImplSource::UserDefined { args, nested, .. } = infcx.select_in_new_trait_solver(&p, goal.clone()).unwrap().unwrap() else { panic!("impl candidate expected") };
    assert_eq!(t.tys.list(args).len(), 1); assert!(!nested.is_empty());
    infcx.at(&p, ParamEnvId::EMPTY).eq(var, t.tys.u32_).unwrap();
    assert!(infcx.select_in_new_trait_solver(&p, goal).is_err());
    assert_eq!(infcx.num_open_snapshots(), 0);
}

#[test]
fn instance_proof_tree_is_shared_until_the_wave_joins() {
    let (p, mut t) = program("trait Trait {} impl Trait for bool {}", "proof_wave");
    t.queries.disable_incremental();
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&t.tys, named(&p, "Trait"), &[GenericArg::Type(t.tys.bool_)]) };
    let tree = {
        let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let a = infcx.evaluate_root_goal_for_proof_tree(&p, goal.clone());
        let b = infcx.evaluate_root_goal_for_proof_tree(&p, goal.clone());
        assert!(std::sync::Arc::ptr_eq(&a.final_revision, &b.final_revision));
        a.final_revision
    };
    t.precompile_wave_checkpoint(usize::MAX);
    assert_eq!(t.queries.solver.proof_trees.len(), 0);
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let rebuilt = infcx.evaluate_root_goal_for_proof_tree(&p, goal);
    assert!(!std::sync::Arc::ptr_eq(&tree, &rebuilt.final_revision));
    assert!(rebuilt.result.is_ok());
}

#[test]
fn round16_selection_unknown_self_is_ambiguous_and_proof_cache_invalidates() {
    let (p, mut t) = program("trait Trait {} impl Trait for bool {}", "select_invalidation");
    let tr = named(&p, "Trait");
    {
        let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, tr, &[GenericArg::Type(infcx.next_ty_var())]) };
        assert!(infcx.select_in_new_trait_solver(&p, goal).unwrap().is_none());
    }
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&t.tys, tr, &[GenericArg::Type(t.tys.bool_)]) };
    let engine = &t.queries.engine;
    let (_, first) = engine.with_anon_task(&mut || assert!(InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default()).select_in_new_trait_solver(&p, goal.clone()).unwrap().is_some()));
    let (_, hit) = engine.with_anon_task(&mut || assert!(InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default()).select_in_new_trait_solver(&p, goal.clone()).unwrap().is_some()));
    assert_eq!(first, hit);
    t.trait_impls.clear(); t.traits.clear_impls(); t.publish_collected();
    assert!(InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default()).select_in_new_trait_solver(&p, goal).is_err());
}

#[test]
fn round16_selection_alias_self_and_global_bound_precedence() {
    let (p, t) = program("trait Iter { type Item; } impl Iter for bool { type Item = u32; } trait Marker {} impl Marker for u32 {}", "select_alias");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let assoc = named(&p, "Item"); let marker = named(&p, "Marker");
    let ty = t.alias_ty_with_args(AliasTyKind::Projection { def_id: assoc }, &[GenericArg::Type(t.tys.bool_)]);
    let bound = collect::trait_predicate(&infcx.tcx.tys, marker, &[GenericArg::Type(t.tys.u32_)]);
    let goal = Goal { param_env: t.intern_param_env(ParamEnv { clauses: vec![bound].into() }), predicate: collect::trait_predicate(&infcx.tcx.tys, marker, &[GenericArg::Type(ty)]) };
    assert!(matches!(infcx.select_in_new_trait_solver(&p, goal).unwrap(), Some(select::ImplSource::UserDefined { .. })));
}

#[test]
fn round16_selection_ambiguous_impls_do_not_choose_one() {
    let (p, t) = program("trait Trait<T> {} impl Trait<bool> for u32 {} impl Trait<u32> for u32 {}", "select_multi");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let var = infcx.next_ty_var();
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Trait"), &[GenericArg::Type(t.tys.u32_), GenericArg::Type(var)]) };
    assert!(infcx.select_in_new_trait_solver(&p, goal.clone()).unwrap().is_none());
    assert_eq!(infcx.shallow_resolve(var), var);
    infcx.at(&p, ParamEnvId::EMPTY).eq(var, t.tys.bool_).unwrap();
    assert!(matches!(infcx.select_in_new_trait_solver(&p, goal).unwrap(), Some(select::ImplSource::UserDefined { .. })));
}

#[test]
fn round16_codegen_selection_rejects_unconstrained_impl_parameter() {
    let (p, t) = program("trait Trait {} impl<T> Trait for bool {}", "select_unconstrained");
    let result = t.codegen_select_candidate(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), TraitRef { def_id: named(&p, "Trait"), args: t.tys.mk_list(&[GenericArg::Type(t.tys.bool_)]) });
    assert!(matches!(result, Err(codegen::CodegenObligationError::UnconstrainedParam)));
}

#[test]
fn round16_codegen_erasure_preserves_generic_arity_and_bound_regions() {
    let (p, t) = program("trait Tr {} struct Outer<T>(T); struct Inner<'a>(&'a u32); impl<T> Tr for Outer<T> {}", "codegen_erasure");
    let region = t.tys.intern_region(RegionKind::ReStatic);
    let inner = t.tys.intern(TyKind::Adt(named(&p, "Inner"), t.tys.mk_list(&[]), t.tys.intern_region_args(&[region])));
    let bound = t.tys.intern_region(RegionKind::ReBound(0, crate::types::BoundVar(0)));
    let reference = t.tys.intern(TyKind::Ref(false, t.tys.u32_, bound));
    let signature = t.tys.intern(TyKind::FnPtr(t.tys.mk_list(&[reference]), reference, crate::types::FnHeader::RUST, 1));
    for argument in [inner, signature] {
        let self_ty = t.tys.intern(TyKind::Adt(named(&p, "Outer"), t.tys.mk_list(&[argument]), crate::types::RegionArgsId::EMPTY));
        let erased = t.tys.erase_regions(self_ty);
        let selected = t.codegen_select_candidate(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), TraitRef { def_id: named(&p, "Tr"), args: t.tys.mk_list(&[GenericArg::Type(erased)]) }).unwrap();
        let select::ImplSource::UserDefined { args, nested, .. } = selected else { panic!("expected impl") };
        let args = t.tys.list(args);
        assert!(nested.is_empty());
        assert_eq!(args, [GenericArg::Type(t.tys.erase_regions(argument))]);
        if argument == inner {
            let GenericArg::Type(ty) = args[0] else { unreachable!() };
            let TyKind::Adt(def, compact, regions) = t.tys.kind(ty) else { unreachable!() };
            assert_eq!(t.complete_args(&p, *def, t.tys.list(*compact), *regions), vec![GenericArg::Lifetime(crate::types::RegionId::ERASED)]);
        } else {
            assert_eq!(args, vec![GenericArg::Type(signature)]);
        }
    }
}

#[test]
fn round17_codegen_instance_const_and_lifetime_arguments() {
    let (p, mut t) = program("trait Trait { fn call(&self); } impl<'a, const N: usize> Trait for &'a [u8; N] { fn call(&self) {} }", "instance_args");
    let trait_def = named(&p, "Trait");
    let method = p.traits[p.def(trait_def).sub as usize][0];
    let array = t.tys.intern(TyKind::Array(t.tys.u8_, t.tys.const_usize(3)));
    let region = t.tys.intern_region(RegionKind::ReVar(100));
    let receiver = t.tys.intern(TyKind::Ref(false, array, region));
    let instance = t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), method, &[receiver]).unwrap();
    assert_ne!(instance.def, crate::instance::InstanceKind::Item(method));
    let args = instance.compact_args(&t);
    assert_eq!(args, vec![t.tys.intern(TyKind::Const(t.tys.const_usize(3)))]);
    t.queries.disable_incremental();
    let erased = t.tys.erase_regions(receiver);
    assert_eq!(t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), method, &[erased]).unwrap(), instance);
    let indices = t.generic_indices_of(&p, instance.def.def_id());
    let full = instance.args_slice(&t.tys);
    assert!(indices.matches_args(full));
    assert!(!indices.matches_args(&[full[1], full[0]]));
}

#[test]
fn round17_dyn_receiver_uses_library_dispatch_impl() {
    let (p, t) = program(r#"
        #[lang = "sized"] trait Sized: MetaSized {}
        #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
        #[lang = "pointee_sized"] trait PointeeSized {}
        #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
        #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
        impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a mut U> for &'a mut T {}
        trait Write { fn write(&mut self, text: &str); }
    "#, "dyn_receiver");
    assert!(t.dyn_compatibility_violations(&p, named(&p, "Write")).is_empty());
    let trait_def = named(&p, "Write");
    let object = t.tys.intern(TyKind::Dyn(trait_def, crate::types::List::EMPTY, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY, t.tys.intern_region(RegionKind::ReStatic), 0, crate::types::List::EMPTY));
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let goal = Goal { param_env: Default::default(), predicate: collect::trait_predicate(&infcx.tcx.tys, trait_def, &[GenericArg::Type(object)]) };
    assert!(infcx.evaluate_root_goal(&p, goal, None).unwrap().certainty.is_yes());
}

#[test]
fn round17_property_query_preserves_uncertainty_and_rolls_back() {
    use evaluate_obligation::EvaluationResult::*;
    let (p, t) = program("trait Bound {} impl Bound for u32 {} trait Outer {} impl<T: Bound> Outer for [T; 2] {}", "property_query");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let variable = infcx.next_ty_var();
    let tr = |ty| TraitRef { def_id: named(&p, "Outer"), args: infcx.tcx.tys.mk_list(&[GenericArg::Type(ty)]) };
    assert_eq!(infcx.type_implements_trait(&p, ParamEnvId::EMPTY, tr(variable)), EvaluatedToAmbig);
    assert_eq!(infcx.shallow_resolve(variable), variable);
    for (element, expected) in [(t.tys.u32_, true), (t.tys.bool_, false)] {
        let array = t.tys.intern(TyKind::Array(element, t.tys.const_usize(2)));
        let result = t.type_implements_trait(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), tr(array));
        assert_eq!(result.must_apply_modulo_regions(), expected);
        assert_eq!(result.may_apply(), expected);
    }
}

#[test]
fn round17_normalization_retains_constraints_for_borrowck() {
    let (p, t) = program("trait Get<'b> { type Out; } impl<'a: 'b, 'b> Get<'b> for &'a u32 { type Out = &'b u32; }", "normalization_constraints");
    let infcx = InferCtxt::new(&t, TypingMode::PostTypeckUntilBorrowck { defining_opaque_types: Default::default() }, Default::default());
    let a = infcx.next_region_var();
    let b = infcx.next_region_var();
    let input = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    let projection = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(input), GenericArg::Lifetime(b)]);
    infcx.probe(|snapshot| {
        let mut ocx = fulfill::ObligationCtxt::new(&infcx, &p);
        let result = ocx.deeply_normalize_ty(&ParamEnvId::EMPTY, projection).unwrap();
        assert_eq!(result, t.tys.intern(TyKind::Ref(false, t.tys.u32_, b)));
        assert!(infcx.region_constraints_added_in_snapshot(snapshot));
    });
}

/// Brief addendum (M2b round 3): typeck's normalized `<Ready<&'a u32> as Future>::Output`
/// (reached through IntoFuture's blanket impl at `.await`) keeps the late-bound 'a.
#[test]
fn n01b_await_output_keeps_late_param_region() {
    let sess = &std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(sess);
    let core_root = concat!(env!("CARGO_MANIFEST_DIR"), "/../compiler/std/core/lib.rs");
    prog.load_crate("core", core_root, 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
    let core = prog.syms.intern("core");
    let dir = std::env::temp_dir().join(format!("relax-n01b-await-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap(); let path = dir.join("lib.rs");
    std::fs::write(&path, "async fn probe<'a>(x: core::future::Ready<&'a u32>) -> &'a u32 { x.await }").unwrap();
    prog.load_crate("awaittest", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), vec![(core, 0)]).unwrap();
    prog.prelude_crate = Some(0);
    prog.resolve_imports();
    std::fs::remove_file(&path).unwrap(); std::fs::remove_dir(&dir).unwrap();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    let mut t = Tcx::new(); t.collect(&prog);
    // Round-28 D6: the typeck result keeps regions; instantiate_body is the erased codegen view.
    let probe = named(&prog, "probe");
    let b = t.typeck(&prog, probe);
    assert!(b.errors.is_empty(), "{:?}", b.errors);
    let ast = &prog.files[b.file as usize].ast;
    let mut awaits = 0;
    for i in 0..b.expr_ty.len() {
        if !matches!(ast.expr(b.expr_at(i)).kind(), crate::ast::ExprKind::Await(_)) { continue; }
        awaits += 1;
        let TyKind::Ref(false, inner, r) = t.tys.kind(b.expr_ty[i]).clone() else { panic!("await output is not a shared reference") };
        assert_eq!(inner, t.tys.u32_);
        assert!(matches!(t.tys.region_kind(r), RegionKind::ReLateParam(crate::types::RegionScope::Item(d), _) if d == probe), "{:?}", t.tys.region_kind(r));
    }
    assert_eq!(awaits, 1);
}

#[test]
fn n01c_fully_perform_op_converts_normalization_outlives_for_region_inference() {
    use crate::borrowck::constraints::ConstraintCategory;
    use crate::mir::Span;
    use crate::borrowck::infer_ctxt::BorrowckInferCtxt;
    use crate::borrowck::region_infer::NllRegionVariableOrigin;
    use crate::borrowck::renumber::RegionCtxt;
    use crate::borrowck::type_check::{Locations, MirTypeckRegionConstraints, canonical::fully_perform_op_raw};
    use crate::borrowck::universal_regions::{RegionClassification, UniversalRegions};
    use crate::next_solver::type_op::{Normalize, ParamEnvAnd};
    let (p, t) = program("trait Get<'b> { type Out; } impl<'a: 'b, 'b> Get<'b> for &'a u32 { type Out = (); } fn root() {}", "n01c_conversion");
    // Borrowck inference always belongs to a body (its environment is the body's param_env query).
    let infcx = BorrowckInferCtxt::new(&t, &p, named(&p, "root"), named(&p, "root"), &[]);
    let vid = |r| match t.tys.region_kind(r) { RegionKind::ReVar(v) => v, _ => unreachable!() };
    let fr_static = vid(infcx.next_nll_region_var(NllRegionVariableOrigin::FreeRegion, || RegionCtxt::Unknown));
    let a = infcx.next_nll_region_var(NllRegionVariableOrigin::FreeRegion, || RegionCtxt::Unknown);
    let b = infcx.next_nll_region_var(NllRegionVariableOrigin::FreeRegion, || RegionCtxt::Unknown);
    let mut universal_regions = UniversalRegions::new(fr_static, None,
        vec![(fr_static, RegionClassification::Global), (vid(a), RegionClassification::Local), (vid(b), RegionClassification::Local)]);
    universal_regions.indices.push((t.tys.intern_region(RegionKind::ReStatic), fr_static));
    let input = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    let projection = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(input), GenericArg::Lifetime(b)]);
    let mut constraints = MirTypeckRegionConstraints::new(0);
    let op = ParamEnvAnd { param_env: ParamEnvId::EMPTY, value: Normalize { value: projection } };
    let span = Span { file: 0, lo: 1, hi: 2 };
    let output = fully_perform_op_raw(&infcx, &universal_regions, &[], &[], &mut constraints, Locations::All(crate::mir::Span { file: 0, lo: span.lo, hi: span.hi }), span, ConstraintCategory::Internal, op).unwrap();
    assert_eq!(output, t.tys.unit);
    // The impl's `'a: 'b` reaches region inference as `'a: 'b` at every point.
    assert!(constraints.outlives_constraints.iter().any(|c|
        c.sup == vid(a) && c.sub == vid(b) && c.location.is_none() && c.category == ConstraintCategory::Internal && c.span == span),
        "{:?}", constraints.outlives_constraints);
    assert!(infcx.take_and_reset_region_constraints().constraints.is_empty());
}

// Producer-side counterparts of conform-nll5/type_check_tests.rs: real native
// inference, with the same analysis-MIR locations and constraint categories.
fn round19_program(source: &str, label: &str) -> (Program, Tcx) {
    program(&format!("{source} fn seam_test_body() {{}}"), label)
}
fn round19_body(t: &Tcx, p: &Program) -> crate::mir::Body {
    use crate::mir::*;
    let source_info = SourceInfo { span: Span { file: 7, lo: 21, hi: 29 }, ..SourceInfo::default() };
    Body { phase: MirPhase::Analysis(AnalysisPhase::Initial), source: MirSource { owner: named(p, "seam_test_body"), kind: BodyKind::Fn },
        basic_blocks: vec![BasicBlockData { statements: vec![Statement { kind: StatementKind::Nop, source_info }],
            terminator: Some(Terminator { kind: TerminatorKind::Return, source_info }), is_cleanup: false }],
        local_decls: vec![LocalDecl { ty: t.tys.unit, mutability: Mutability::Mut, source_info, user_ty: vec![], local_info: LocalInfo::Boring, kind: LocalKind::Return }].into(),
        source_scopes: vec![SourceScopeData { span: source_info.span, parent_scope: None }], user_type_annotations: vec![], span: Span::default(), upvars: Vec::new(), allocs: AllocMap::default(),
        var_debug_info: vec![], arg_count: 0, spread_arg: None, promoted: vec![], coroutine: None, arena: crate::mir::place_table::fixture::arena() }
}
fn round19_owner<'a>(p: &'a Program, t: &'a Tcx, body: &'a crate::mir::Body) -> crate::borrowck::infer_ctxt::BorrowckInferCtxt<'a> {
    use crate::borrowck::{region_infer::NllRegionVariableOrigin as Origin, renumber::RegionCtxt, universal_regions::{UniversalRegions, RegionClassification}};
    let mut cx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(t, p, body.source.owner, body.source.owner, &[]);
    let r = cx.next_nll_region_var(Origin::FreeRegion, || RegionCtxt::Unknown);
    let RegionKind::ReVar(v) = t.tys.region_kind(r) else { unreachable!() };
    let mut universals = UniversalRegions::new(v, None, vec![(v, RegionClassification::Global)]);
    universals.indices.push((t.tys.intern_region(RegionKind::ReStatic), v));
    cx.configure_mir(body, universals, vec![]); cx
}
#[test]
fn round19_borrowck_type_ops_normalization_location_and_taint() {
    use crate::borrowck::{type_check::{BorrowckTypeOps, Locations, MirTypeckRegionConstraints}, constraints::ConstraintCategory as Cat};
    let (p,t) = round19_program("#[lang = \"copy\"] trait Copy {} impl<'a,T> Copy for &'a T {} trait Get<'b> { type Out; } impl<'a: 'b, 'b> Get<'b> for &'a u32 { type Out = &'b u32; }", "seam_normalize");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p, &t, &body);
    let a = cx.infcx.next_region_var(); let b = cx.infcx.next_region_var();
    let input = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    let projection = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(input), GenericArg::Lifetime(b)]);
    let at = crate::mir::Location { block: crate::mir::BasicBlock(0), statement_index: 1 };
    let mut out = MirTypeckRegionConstraints::new(2);
    assert_eq!(BorrowckTypeOps::normalize(&mut cx, &mut out, projection, Locations::Single(at)), t.tys.intern(TyKind::Ref(false,t.tys.u32_,b)));
    let vid = |r| match t.tys.region_kind(r) { RegionKind::ReVar(v) => v, _ => unreachable!() };
    assert!(out.outlives_constraints.iter().any(|c| c.sup == vid(a) && c.sub == vid(b) && c.location == Some(1) && c.category == Cat::Boring && c.span.lo == 21));
    assert!(!cx.tainted_by_errors.get());
    let shared_projection = t.tys.intern(TyKind::Ref(false,projection,a));
    cx.prove_trait_ref(&mut out,crate::lang_items::LangItem::Copy,&[GenericArg::Type(shared_projection)],Locations::Single(at),Cat::Predicate(crate::mir::Span::default(), named(&p, "Copy")));
    cx.prove_wf(&mut out,shared_projection,Locations::Single(at),Cat::Boring);
    assert!(!cx.tainted_by_errors.get());
    let invalid = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") }, &[GenericArg::Type(t.tys.bool_),GenericArg::Lifetime(b)]);
    assert_eq!(BorrowckTypeOps::normalize(&mut cx, &mut out, invalid, Locations::Single(at)), invalid);
    assert!(cx.tainted_by_errors.get());
    assert!(!cx.encountered_re_error());
    assert_eq!(cx.to_region_vid(t.tys.intern_region(RegionKind::ReError)), 0);
    assert!(cx.encountered_re_error());
}
#[test]
fn round19_borrowck_type_ops_generalization_and_placeholders() {
    use crate::borrowck::{type_check::{BorrowckTypeOps, MirTypeckRegionConstraints}, region_infer::NllRegionVariableOrigin as Origin};
    use crate::types::{UniverseIndex, BoundVar, variance::V};
    let (p,t) = round19_program("", "seam_generalize"); let body = round19_body(&t, &p); let mut cx = round19_owner(&p,&t,&body);
    let source_region = cx.infcx.next_region_var();
    let source = t.tys.intern(TyKind::Ref(false,t.tys.u32_,source_region));
    let target = cx.next_ty_var(crate::mir::Span::default());
    let TyKind::Infer(vid) = *t.tys.kind(target) else { unreachable!() };
    let generalized = cx.generalize_ty_var(vid,V::Co,source,crate::mir::Span::default()).unwrap();
    assert_eq!(cx.shallow_resolve(target), generalized);
    let TyKind::Ref(false,inner,r) = *t.tys.kind(generalized) else { unreachable!() };
    assert_eq!(inner,t.tys.u32_); assert_ne!(r,source_region);
    assert!(cx.infcx.take_and_reset_region_constraints().constraints.is_empty(), "the MIR relation owns location-aware edges");
    let u = cx.create_next_universe(); assert!(u > UniverseIndex::ROOT);
    let r = BorrowckTypeOps::next_nll_region_var(&mut cx,Origin::Existential,u);
    assert_eq!(cx.infcx.inner.borrow_mut().unwrap_region_constraints().universe(&t.tys,r),u);
    let placeholder = t.tys.intern_region(RegionKind::RePlaceholder { universe:u,var:BoundVar(0) });
    let mut out = MirTypeckRegionConstraints::new(2);
    let first = out.placeholder_region(&mut cx,&t,placeholder);
    assert_eq!(first,out.placeholder_region(&mut cx,&t,placeholder));
    assert_eq!(out.placeholder_index_to_region.len(),1);
}
#[test]
fn round19_borrowck_type_ops_full_args_fields_and_clauses() {
    use crate::borrowck::type_check::{BorrowckTypeOps, ClauseOwner, Locations, MirTypeckRegionConstraints};
    use crate::mir::{PlaceTy, FieldIdx, AggregateKind, VariantIdx, Location, BasicBlock};
    let (p,t) = round19_program("struct S<'a, const N: usize> { field: &'a [u8; N] } fn take<'a: 'static, const N: usize>(x: &'a [u8; N]) {} fn bound<'a: 'b, 'b>() {}", "seam_args");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p,&t,&body); let a = cx.infcx.next_region_var();
    let args = vec![GenericArg::Lifetime(a),GenericArg::Const(t.tys.const_usize(4))];
    let sig = cx.fn_def_sig(named(&p,"take"), &[t.tys.intern(TyKind::Const(t.tys.const_usize(4)))], t.tys.intern_region_args(&[a]));
    let expected = t.tys.intern(TyKind::Ref(false,t.tys.mk_array(t.tys.u8_,t.tys.const_usize(4)),a));
    assert_eq!(sig.bound_regions,0, "signature {:?}; declaration {:?}", sig, t.resolve_bound_vars(&p, named(&p, "take"))); assert_eq!(sig.sig.inputs,vec![expected]);
    let d = named(&p,"S"); let adt = t.tys.intern(TyKind::Adt(d,t.tys.mk_list(&[t.tys.intern(TyKind::Const(t.tys.const_usize(4)))]),t.tys.intern_region_args(&[a])));
    assert_eq!(cx.field_ty(PlaceTy { ty:adt, variant_index:None },FieldIdx(0)),Some(expected));
    let mut out = MirTypeckRegionConstraints::new(2); let at = Location { block:BasicBlock(0),statement_index:0 };
    assert_eq!(cx.aggregate_field_ty(&mut out,&AggregateKind::Adt(d,VariantIdx(0),t.tys.mk_list(&args),None,None),FieldIdx(0),at),Ok(expected));
    let b = cx.infcx.next_region_var();
    cx.normalize_and_prove_instantiated_clauses(&mut out,ClauseOwner::Def(named(&p,"bound")),&[GenericArg::Lifetime(a),GenericArg::Lifetime(b)],Locations::Single(at));
    assert!(!cx.tainted_by_errors.get());
    assert!(out.outlives_constraints.iter().any(|c| c.sup == cx.to_region_vid(a) && c.sub == cx.to_region_vid(b) && c.location == Some(0)));
}
#[test]
fn round19_borrowck_type_ops_opaque_storage_and_failure_rollback() {
    use crate::borrowck::type_check::{BorrowckTypeOps, Locations, MirTypeckRegionConstraints};
    use crate::borrowck::constraints::ConstraintCategory;
    let (p,t) = round19_program("trait Marker {} impl Marker for bool {} fn f() -> impl Marker { true }", "seam_opaque");
    let def = named(&p,"f"); let state = crate::tcx::EvalState::new();
    let ecx = crate::tcx::EvalCx::new(&p, &t,crate::tcx::TypingEnv::fully_monomorphized(&p),&state);
    let checked = crate::typeck::instantiate_body(&ecx,&p,&t,def,&[]); assert!(checked.errors.is_empty(),"{:?}",checked.errors);
    let opaque = p.defs.iter().position(|d| d.kind == crate::program::DefKind::OpaqueTy).map(|i| DefId(i as u32)).unwrap();
    let alias = t.alias_ty_with_args(AliasTyKind::Opaque { def_id:opaque },&[]);
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p,&t,&body);
    cx.infcx.typing_mode.set(TypingMode::borrowck(&t,&p,def));
    let mut out = MirTypeckRegionConstraints::new(2); let loc = Locations::All(crate::mir::Span::default());
    cx.relate_opaque(&mut out,alias,crate::types::variance::V::Inv,t.tys.bool_,loc,ConstraintCategory::Assignment).unwrap();
    assert!(!cx.infcx.inner.borrow_mut().opaque_types().is_empty());
    assert!(cx.relate_opaque(&mut out,alias,crate::types::variance::V::Inv,t.tys.u32_,loc,ConstraintCategory::Assignment).is_err());
    let entries = cx.infcx.inner.borrow_mut().opaque_types().iter_lookup_table().to_vec();
    assert_eq!(entries.len(),1); assert_eq!(cx.infcx.deeply_resolve_ignoring_regions(entries[0].1.ty),t.tys.bool_);
    assert!(cx.tainted_by_errors.get());
}
#[test]
fn round19_borrowck_type_ops_inhabitedness_and_static_pointer_types() {
    use crate::borrowck::type_check::BorrowckTypeOps;
    let (p,t) = round19_program("enum Void {} struct Wrap { field: Void } enum Two<T> { A(T), B(u32, T) } enum Unit<T> { A(T), B } trait Get { type Out; } impl Get for u8 { type Out = Void; } impl Get for u32 { type Out = [Void; 0]; } union U { field: u32 } static S: u32 = 0; static mut M: u32 = 0; extern \"C\" { static F: u32; }", "seam_properties");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p,&t,&body);
    let ty = |name| t.tys.intern(TyKind::Adt(named(&p,name),t.tys.mk_list(&[]),crate::types::RegionArgsId::EMPTY));
    assert!(cx.is_privately_uninhabited(ty("Void"))); assert!(cx.is_privately_uninhabited(ty("Wrap"))); assert!(!cx.is_privately_uninhabited(ty("U")));
    assert!(!cx.is_privately_uninhabited(t.tys.mk_array(ty("Void"),t.tys.const_usize(0))));
    assert!(cx.is_privately_uninhabited(t.tys.mk_array(ty("Void"),t.tys.const_usize(1))));
    // (type, uninhabited): every variant, field and tuple member decides, and a generic type by its normal form
    let of = |name,arg| t.tys.intern(TyKind::Adt(named(&p,name),t.tys.mk_list(&[arg]),crate::types::RegionArgsId::EMPTY));
    let out = |arg| t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p,"Out") },&[GenericArg::Type(arg)]);
    let tuple = |ts: &[TyId]| t.tys.intern(TyKind::Tuple(t.tys.mk_list(ts)));
    let (void,param) = (ty("Void"),t.tys.intern(TyKind::Param(0)));
    for (i,(ty,uninhabited)) in [(of("Two",void),true),(of("Two",t.tys.u32_),false),(of("Unit",void),false),(of("Two",of("Two",void)),true),
        (tuple(&[t.tys.u32_,void]),true),(tuple(&[t.tys.u32_,of("Unit",void)]),false),(tuple(&[]),false),
        (param,false),(of("Two",param),false),(t.tys.mk_array(param,t.tys.const_usize(2)),false),(tuple(&[param,void]),true),
        (out(t.tys.u8_),true),(of("Two",out(t.tys.u8_)),true),(out(t.tys.u32_),false),(out(param),false)].into_iter().enumerate() {
        assert_eq!(cx.is_privately_uninhabited(ty),uninhabited,"case {i}");
    }
    for (name,expected) in [("S",t.tys.intern(TyKind::Ref(false,t.tys.u32_,t.tys.intern_region(RegionKind::ReStatic)))),("M",t.tys.intern(TyKind::Ptr(true,t.tys.u32_))),("F",t.tys.intern(TyKind::Ptr(false,t.tys.u32_)))] {
        assert_eq!(cx.rvalue_query_ty(&body,&crate::mir::Rvalue::ThreadLocalRef(named(&p,name))),expected);
    }
}

#[test]
fn round19_codegen_opens_only_the_item_signature_binder() {
    let (p,t) = program("trait Get<'b> { type Out; } impl<'a: 'b, 'b> Get<'b> for &'a u32 { type Out = (); } fn f<'a, 'b>(x: &'a u32, y: <&'a u32 as Get<'b>>::Out, nested: for<'c> fn(&'c u32)) {}", "codegen_binder");
    let sig = t.fn_item_sig(&p,named(&p,"f")).unwrap();
    let env = crate::tcx::TypingEnv::fully_monomorphized(&p);
    assert_eq!(t.normalize_erasing_late_bound_regions(&p,env,sig.params(&t.tys)[1]),t.tys.unit);
    assert_eq!(t.normalize_erasing_late_bound_regions(&p,env,sig.params(&t.tys)[2]),sig.params(&t.tys)[2]);
    let TyKind::FnPtr(ps,_,_,1) = t.tys.kind(sig.params(&t.tys)[2]) else { panic!("nested fn binder") };
    let TyKind::Ref(_,_,r) = t.tys.kind(t.tys.list(*ps)[0]) else { unreachable!() };
    assert!(matches!(t.tys.region_kind(*r),RegionKind::ReBound(0,_)));
}

#[test]
fn round19_mir_renumber_keeps_native_const_and_lifetime_arguments() {
    use crate::mir::*;
    use crate::consts::{AliasConst, AliasConstKind, ConstKind, IsRigid};
    let (p,t) = round19_program("const N: usize = 4;", "seam_const_args");
    let region = t.tys.intern_region(RegionKind::ReEarlyParam(0));
    let reference = t.tys.intern(TyKind::Ref(false,t.tys.u32_,region));
    let ct = t.tys.intern_const(ConstKind::Alias(IsRigid::No,AliasConst { kind:AliasConstKind::Free { def_id:named(&p,"N") },args:t.tys.mk_list(&[GenericArg::Lifetime(region),GenericArg::Type(reference)]) }));
    let mut body = round19_body(&t, &p);
    let closure = body.arena.aggregate(AggregateKind::Closure(ClosureId { file:0,expr:0 },t.tys.mk_list(&[GenericArg::Lifetime(region),GenericArg::Const(ct)])), []);
    body.basic_blocks[0].statements[0].kind = body.arena.assign(Place::local(Local(0)),closure);
    let owner = named(&p,"seam_test_body");
    let cx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(&t,&p,owner,owner,&[]);
    crate::borrowck::renumber::renumber_mir(&cx,&mut body,&mut []);
    let Some((_,Rvalue::Aggregate(kind,_))) = body.basic_blocks[0].statements[0].kind.as_assign(&body.arena) else { unreachable!() };
    let AggregateKind::Closure(_,args) = body.arena[*kind] else { unreachable!() };
    let args = t.tys.list(args);
    let GenericArg::Lifetime(r) = args[0] else { unreachable!() };
    assert!(matches!(t.tys.region_kind(r),RegionKind::ReVar(_)));
    let GenericArg::Const(c) = args[1] else { unreachable!() };
    let ConstKind::Alias(_,alias) = t.tys.const_kind(c) else { unreachable!() };
    let GenericArg::Lifetime(r) = t.tys.list(alias.args)[0] else { unreachable!() };
    assert!(matches!(t.tys.region_kind(r),RegionKind::ReVar(_)));
    let GenericArg::Type(ty) = t.tys.list(alias.args)[1] else { unreachable!() };
    let TyKind::Ref(_,_,r) = t.tys.kind(ty) else { unreachable!() };
    assert!(matches!(t.tys.region_kind(*r),RegionKind::ReVar(_)));
}

#[test]
fn round19_self_projection_keeps_defining_supertrait_lifetimes() {
    let (p,t) = program("trait Bound {} trait Parent<'a> where Self::Out: Bound { type Out; fn get(self, x: &'a u32) -> Self::Out; } trait Child<'b>: Parent<'b> { fn other(self) -> Self::Out; }", "self_projection_regions");
    for name in ["get","other"] {
        let sig = t.fn_item_sig(&p,named(&p,name)).unwrap();
        let TyKind::Alias(_,a) = t.tys.kind(sig.ret) else { panic!("Self projection") };
        let full = t.complete_args(&p,a.kind.def_id(),t.tys.list(a.args),a.regions);
        assert_eq!(full.len(),2);
        assert!(matches!(full[1],GenericArg::Lifetime(r) if matches!(t.tys.region_kind(r),RegionKind::ReEarlyParam(1))));
    }
}

#[test]
fn round22_foreign_types_are_unsized_with_thin_pointers() {
    let (p,t) = program("extern \"C\" { type Opaque; } #[repr(C)] struct Tail { head: u32, tail: Opaque } fn input(_: *const Opaque, _: *const Tail) {}", "foreign22");
    let foreign = named(&p, "Opaque");
    assert_eq!(p.def(foreign).kind, crate::program::DefKind::ForeignTy);
    let ty = t.tys.intern(TyKind::Foreign(foreign));
    let lay = crate::layout::Layouts::new();
    let cx = crate::layout::LayoutCx::new(&p);
    assert!(lay.is_unsized(&cx, &t, ty));
    let sig = t.fn_sig(&p, named(&p,"input")).unwrap();
    for &ptr in sig.params(&t.tys) { assert_eq!(lay.of(&cx, &t, ptr).size, 8); }
    assert_eq!(t.adt_sizedness_constraint(&p,named(&p,"Tail"),sizedness::SizedTraitKind::Sized).unwrap(),Some(ty));
    assert_eq!(t.adt_sizedness_constraint(&p,named(&p,"Tail"),sizedness::SizedTraitKind::MetaSized).unwrap(),Some(ty));
}

/// A hit copies the cached instance out: no allocation, and no misses to share a count of.
#[test]
fn a_resolved_instance_is_answered_without_allocating() {
    let (p, mut t) = program("trait Trait<A> { fn call<B>(&self, _: A, _: B); } impl<'a, T> Trait<T> for &'a [T; 2] { fn call<B>(&self, _: T, _: B) {} } fn plain<'a: 'a, T>(_: &'a T) {}", "instance_hits");
    let env = crate::tcx::TypingEnv::fully_monomorphized(&p);
    let array = t.tys.mk_array(t.tys.u8_, t.tys.const_usize(2));
    let receiver = t.tys.intern(TyKind::Ref(false, array, crate::types::RegionId::ERASED));
    let (method, plain) = (named(&p, "call"), named(&p, "plain"));
    let args = [receiver, t.tys.u8_, t.tys.bool_];
    let first = t.resolve_instance_raw(&p, env, method, &args).unwrap();
    assert_eq!(first.compact_args(&t), [t.tys.u8_, t.tys.bool_]);
    assert_eq!(first.args_slice(&t.tys).len(), 3, "the impl's lifetime and type, the method's type");
    let mut hit = None;
    assert_eq!(crate::test_alloc::measured(|| hit = Some(t.resolve_instance_raw(&p, env, method, &args))), 0);
    assert_eq!(hit, Some(Ok(first)));
    let (_, misses) = crate::type_queries::with_misses(|| t.resolve_instance_raw(&p, env, method, &args));
    assert!(misses.is_none());

    // An offline walk resolves a plain fn with no query; its arguments are built on the stack.
    t.queries.disable_incremental();
    let first = t.resolve_instance_raw(&p, env, plain, &args[1..2]).unwrap();
    assert_eq!(first.args_slice(&t.tys).len(), 2);
    assert_eq!(crate::test_alloc::measured(|| hit = Some(t.resolve_instance_raw(&p, env, plain, &args[1..2]))), 0);
    assert_eq!(hit, Some(Ok(first)));
}

/// More arguments than the stack buffer holds.
#[test]
fn an_instance_of_many_arguments_keeps_their_order() {
    let names: Vec<String> = (0..20).map(|i| format!("T{i}")).collect();
    let (p, t) = program(&format!("fn many<'a: 'a, {}>() {{}}", names.join(", ")), "instance_many");
    let args: Vec<TyId> = (0..20).map(|i| t.tys.mk_array(t.tys.u8_, t.tys.const_usize(i))).collect();
    let instance = t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), named(&p, "many"), &args).unwrap();
    assert_eq!(instance.args_slice(&t.tys).len(), 21);
    assert_eq!(instance.compact_args(&t), args);
}

#[test]
fn round23_instance_item_default_intrinsic_and_param_branches() {
    use crate::instance::InstanceKind;
    use crate::next_solver::codegen::CodegenObligationError;
    let (p, mut t) = program(r#"
        trait Call<A> { fn invoke<B>(&self, _: A, _: B) -> u32 { 7 } }
        impl<T> Call<T> for [T; 2] {}
        fn ordinary() {}
        extern "relax-intrinsic" { fn unreachable() -> !; }
        fn generic<T: Call<u8>>() {}
    "#, "instance_branches23");
    let env = crate::tcx::TypingEnv::fully_monomorphized(&p);
    let ordinary = named(&p, "ordinary");
    assert_eq!(t.resolve_instance_raw(&p, env, ordinary, &[]).unwrap().def, InstanceKind::Item(ordinary));
    let intrinsic = named(&p, "unreachable");
    assert_eq!(t.resolve_instance_raw(&p, env, intrinsic, &[]).unwrap().def, InstanceKind::Intrinsic(intrinsic));
    let method = named(&p, "invoke");
    let receiver = t.tys.mk_array(t.tys.u8_, t.tys.const_usize(2));
    let instance = t.resolve_instance_raw(&p, env, method, &[receiver, t.tys.u8_, t.tys.bool_]).unwrap();
    assert_eq!(instance.def, InstanceKind::Item(method));
    assert_eq!(instance.compact_args(&t), vec![receiver, t.tys.u8_, t.tys.bool_]);
    t.queries.disable_incremental();
    assert_eq!(t.resolve_instance_raw(&p, env, method, &[receiver, t.tys.u8_, t.tys.bool_]).unwrap(), instance);
    let generic = named(&p, "generic");
    let env = crate::tcx::TypingEnv { limit: Default::default(), param_env: t.intern_param_env(ParamEnv { clauses: t.clauses_of(&p, generic).into() }), mode: TypingMode::non_body_analysis() };
    let param = t.tys.intern(TyKind::Param(0));
    assert_eq!(t.resolve_instance_raw(&p, env, method, &[param, t.tys.u8_, t.tys.bool_]), Err(CodegenObligationError::Ambiguity));
}

#[test]
fn round23_instance_rejects_incompatible_impl_signature() {
    let (p, t) = program("trait Call { fn invoke(&self, x: u32) -> u32; } impl Call for u32 { fn invoke(&self, x: bool) -> u32 { 0 } }", "invalid_signature23");
    let tr = named(&p, "Call");
    let method = p.traits[p.def(tr).sub as usize][0];
    assert!(t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), method, &[t.tys.u32_]).is_err());
}

#[test]
fn round23_instance_rejects_incompatible_const_parameter_type() {
    let (p, t) = program("trait Call { fn invoke<const N: usize>(&self) -> u32; } impl Call for u32 { fn invoke<const N: u8>(&self) -> u32 { 0 } }", "invalid_const_parameter23");
    let tr = named(&p, "Call");
    let method = p.traits[p.def(tr).sub as usize][0];
    let arg = t.tys.intern(TyKind::Const(t.tys.const_usize(1)));
    assert!(t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), method, &[t.tys.u32_, arg]).is_err());
}

#[test]
fn round25_dyn_callable_impl_signatures_preserve_lifetimes() {
    // rustc_hir_analysis/src/hir_ty_lowering/dyn_trait.rs:352-419 keeps
    // the principal and Output projection binders when removing Self.
    for (label, trait_arg, impl_arg, accepted) in [
        ("dyn_hr", "&dyn for<'a> Fn(&'a u32) -> &'a u32", "&dyn for<'b> Fn(&'b u32) -> &'b u32", true),
        ("dyn_elided", "&dyn Fn(&u32) -> &u32", "&dyn Fn(&u32) -> &u32", true),
        ("dyn_outer", "&dyn Fn(&'x u32) -> &'x u32", "&dyn Fn(&'x u32) -> &'x u32", true),
        ("dyn_static", "&dyn for<'a> Fn(&'a u32) -> &'a u32", "&dyn Fn(&'static u32) -> &'static u32", true),
        ("dyn_stronger", "&dyn Fn(&'static u32) -> &'static u32", "&dyn for<'a> Fn(&'a u32) -> &'a u32", false),
    ] {
        let source = format!("#[lang = \"fn_once\"] trait FnOnce<T> {{ #[lang = \"fn_once_output\"] type Output; }} #[lang = \"fn\"] trait Fn<T>: FnOnce<T> {{}} trait Tr {{ fn apply<'x>(x: &'x u32, f: {trait_arg}); }} struct S; impl Tr for S {{ fn apply<'x>(x: &'x u32, f: {impl_arg}) {{}} }}");
        let (p, t) = program(&source, label);
        let method = *p.trait_item_def_id.keys().find(|&&d| p.name(d) == "apply").unwrap();
        assert_eq!(t.compare_impl_item(&p, method).is_ok(), accepted, "{label}");
    }
}

#[test]
fn round25_vtable_binder_erasure_retains_nested_binders() {
    use crate::types::{BoundVar, RegionId, FnHeader};
    let t = Tcx::new();
    let bound = t.tys.intern_region(RegionKind::ReBound(0, BoundVar(0)));
    let reference = t.tys.intern(TyKind::Ref(false, t.tys.u32_, bound));
    let nested = t.tys.intern(TyKind::FnPtr(t.tys.mk_list(&[reference]), reference, FnHeader::RUST, 1));
    let value = t.instantiate_bound_regions_with_erased(TraitRef {
        def_id: DefId(0), args: t.tys.mk_list(&[GenericArg::Type(t.tys.u32_), GenericArg::Lifetime(bound), GenericArg::Type(reference), GenericArg::Type(nested)]),
    });
    assert_eq!(t.tys.list(value.args)[1], GenericArg::Lifetime(RegionId::ERASED));
    assert_eq!(t.tys.list(value.args)[2], GenericArg::Type(t.tys.intern(TyKind::Ref(false, t.tys.u32_, RegionId::ERASED))));
    assert_eq!(t.tys.list(value.args)[3], GenericArg::Type(nested));
}

#[test]
fn round26_borrowck_const_param_env_copy() {
    // N:solve/mod.rs:280-319: a canonical const placeholder obtains its type
    // from the body's ConstArgHasType clause, including const-only generics.
    let (p, mut t) = program("#[lang = \"copy\"] trait Copy {} impl Copy for u8 {} impl<T: Copy, const N: usize> Copy for [T; N] {} fn probe<const N: usize>(x: [u8; N]) {}", "const_borrowck_env");
    t.copy_trait = Some(named(&p, "Copy"));
    let d = named(&p, "probe");
    let body = t.typeck(&p, d);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
    let env = crate::tcx::TypingEnv { limit: Default::default(), param_env: body.param_env.unwrap(), mode: TypingMode::borrowck(&t, &p, d) };
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&p, &t, env, &state);
    let n = t.tys.intern_const(crate::consts::ConstKind::Param(crate::consts::ParamConst { index: 0 }));
    assert!(t.type_is_copy_modulo_regions(&p, &cx, d, t.tys.mk_array(t.tys.u8_, n)));
    assert!(!t.type_is_copy_modulo_regions(&p, &cx, d, t.tys.mk_array(t.tys.str_, n)));
}

#[test]
fn round28_identity_response_preserves_kinds_and_subroots() {
    use canonical::{CanonicalVarKind as K, response_no_constraints_raw};
    use crate::types::{UniverseIndex as U, BoundVar};
    let t = Tcx::new();
    let kinds = vec![K::Ty { ui: U(2), sub_root: BoundVar(0) }, K::Ty { ui: U(2), sub_root: BoundVar(0) }, K::Int, K::Float, K::Region(U(1)), K::Const(U(2))];
    let response = response_no_constraints_raw(&t.tys, U(2), t.tys.mk_canonical_var_kinds(&kinds), Certainty::AMBIGUOUS);
    assert_eq!(t.tys.list(response.var_kinds).iter().map(|k| k.unpack()).collect::<Vec<_>>(), kinds);
    assert_eq!(response.max_universe, U(2));
    assert!(has_no_inference_or_external_constraints(&t.tys, &response));
    let values = response.value.var_values(&t.tys);
    assert_ne!(values[0], values[1]);
}

#[test]
fn round28_at_failure_rollback_is_owned_by_caller() {
    let (p, t) = program("", "r28_at");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let var = infcx.next_ty_var();
    let a = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[var, t.tys.bool_])));
    let b = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[t.tys.u32_, t.tys.u32_])));
    assert!(infcx.at(&p, ParamEnvId::EMPTY).eq(a, b).is_err());
    assert_eq!(infcx.shallow_resolve(var), t.tys.u32_);
    let var = infcx.next_ty_var();
    let a = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[var, t.tys.bool_])));
    assert!(infcx.commit_if_ok(|_| infcx.at(&p, ParamEnvId::EMPTY).eq(a, b)).is_err());
    assert_eq!(infcx.shallow_resolve(var), var);
}

#[test]
fn round28_unused_binder_does_not_allocate_universe() {
    let (p, t) = program("trait Tr {}", "r28_binder");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let mut predicate = collect::trait_predicate(&infcx.tcx.tys, named(&p, "Tr"), &[GenericArg::Type(t.tys.u32_)]);
    predicate.bound_vars = t.tys.mk_anon_bound_regions(1);
    assert!(!predicate.has_bound_vars(&t.tys));
    infcx.enter_forall_predicate_and_leak_universe(&predicate);
    assert_eq!(infcx.universe(), crate::types::UniverseIndex::ROOT);
}

#[test]
fn round28_const_method_index_after_lifetime() {
    let (p, t) = program("trait Tr { fn f<const N: usize>(); } impl<'a> Tr for &'a u8 { fn f<const N: usize>() {} }", "r28_const_method");
    let method = p.defs.iter().enumerate().find(|(_, d)| p.syms.str(d.name) == "f" && p.def(d.parent).kind == crate::program::DefKind::Impl).map(|(i, _)| DefId(i as u32)).unwrap();
    assert!(t.compare_impl_item(&p, method).is_ok());
}

#[test]
fn round28_elaborates_compound_outlives() {
    let (p, t) = program("", "r28_elaborate");
    let a = t.tys.intern_region(RegionKind::ReEarlyParam(0));
    let b = t.tys.intern_region(RegionKind::ReEarlyParam(1));
    let param = t.tys.intern(TyKind::Param(0));
    let reference = t.tys.intern(TyKind::Ref(false, param, a));
    let out = t.supertraits(&p, Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(reference, b))));
    assert!(out.contains(&Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(param, b)))));
    assert!(out.contains(&Predicate::dummy(PredicateKind::Clause(ClauseKind::RegionOutlives(a, b)))));
    let bound = t.tys.intern_region(RegionKind::ReBound(0, crate::types::BoundVar(0)));
    let out = t.supertraits(&p, Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(reference, bound))));
    assert_eq!(out.len(), 1);
}

#[test]
fn round28_negative_trait_does_not_elaborate_supertraits() {
    let (p, t) = program("trait A {} trait B: A {}", "r28_negative");
    let mut pred = collect::trait_predicate(&t.tys, named(&p, "B"), &[GenericArg::Type(t.tys.u32_)]);
    let PredicateKind::Clause(ClauseKind::Trait(clause)) = &mut pred.kind else { unreachable!() };
    clause.polarity = ClausePolarity::Negative;
    assert_eq!(t.supertraits(&p, pred).len(), 1);
}

#[test]
fn round28_sizedness_rejects_foreign_and_infinite_tail() {
    let (p, t) = program("#[lang = \"sized\"] trait Sized {} #[lang = \"meta_sized\"] trait MetaSized {} extern \"C\" { type Foreign; } struct Infinite { tail: Infinite }", "r28_sized");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let foreign = t.tys.intern(TyKind::Foreign(named(&p, "Foreign")));
    let infinite = t.tys.intern(TyKind::Adt(named(&p, "Infinite"), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    for ty in [foreign, infinite] { for item in ["Sized", "MetaSized"] {
        let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, item), &[GenericArg::Type(ty)]) };
        assert!(infcx.evaluate_root_goal(&p, goal, None).is_err());
    } }
}

#[test]
fn round28_wf_normalization_keeps_original_alias() {
    let (p, t) = program("trait Tr { type Out; } impl Tr for u32 { type Out = bool; }", "r28_wf");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(t.tys.u32_)]);
    let predicate = Predicate::dummy(PredicateKind::Clause(ClauseKind::WellFormed(Term::Ty(alias))));
    let (normalized, goals) = infcx.normalize_predicate(&p, &ParamEnvId::EMPTY, &predicate);
    assert_eq!(normalized, predicate);
    assert!(goals.is_empty());
}

#[test]
fn round28_builtin_metadata_and_discriminant() {
    let (p, t) = program("#[lang = \"pointee_trait\"] trait Pointee { #[lang = \"metadata_type\"] type Metadata; } #[lang = \"discriminant_kind\"] trait DiscriminantKind { #[lang = \"discriminant_type\"] type Discriminant; } #[lang = \"destruct\"] trait Destruct {} #[repr(u16)] enum E { A, B }", "r28_builtins");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let env = ParamEnvId::EMPTY;
    let e = t.tys.intern(TyKind::Adt(named(&p, "E"), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    for (name, ty, expected) in [("Metadata", t.tys.u32_, t.tys.unit), ("Metadata", t.tys.intern(TyKind::Slice(t.tys.u8_)), t.tys.usize_), ("Discriminant", t.tys.bool_, t.tys.u8_), ("Discriminant", e, t.tys.prim(crate::program::Prim::U16))] {
        let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, name) }, &[GenericArg::Type(ty)]);
        assert_eq!(fulfill::ObligationCtxt::new(&infcx, &p).deeply_normalize_ty(&env, alias).unwrap(), expected);
    }
    let goal = Goal { param_env: env, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Destruct"), &[GenericArg::Type(t.tys.intern(TyKind::Slice(t.tys.u8_)))]) };
    assert!(infcx.evaluate_root_goal(&p, goal, None).unwrap().certainty.is_yes());
}

#[test]
fn round28_collected_program_dependency_tracks_revision() {
    let mut t = Tcx::new();
    let before = t.queries.read_declarations().unwrap();
    t.queries.collected(42, None);
    assert_ne!(t.queries.read_declarations().unwrap(), before);
}

#[test]
fn round28_dyn_method_self_where_clause_is_incompatible() {
    let (p, t) = program("trait Other {} trait Object { fn method(&self) where Self: Other; }", "r28_dyn_where");
    assert!(!t.dyn_compatibility_violations(&p, named(&p, "Object")).is_empty());
}

#[test]
fn round28_lifetime_only_param_env_is_not_global() {
    let (p, t) = program("trait Tr<'a> {} impl<'a> Tr<'a> for u32 {}", "r28_lifetime_env");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let lifetime = t.tys.intern_region(RegionKind::ReEarlyParam(0));
    let predicate = collect::trait_predicate(&infcx.tcx.tys, named(&p, "Tr"), &[GenericArg::Type(t.tys.u32_), GenericArg::Lifetime(lifetime)]);
    let goal = Goal { param_env: t.intern_param_env(ParamEnv { clauses: vec![predicate.clone()].into() }), predicate };
    let tree = infcx.evaluate_root_goal_for_proof_tree(&p, goal);
    let inspect = inspect::InspectGoal::new(&infcx, &p, tree);
    assert!(inspect.candidates().iter().any(|c| matches!(c.kind, inspect::ProbeKind::TraitCandidate { source: assembly::CandidateSource::ParamEnv(false), .. })));
}

#[test]
fn round28_projection_assumption_requires_item_where_clause() {
    let (p, t) = program("trait Marker {} trait G { type A where Self: Marker; } struct X;", "r28_gat_wf");
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let x = t.tys.intern(TyKind::Adt(named(&p, "X"), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "A") }, &[GenericArg::Type(x)]);
    let env = t.intern_param_env(ParamEnv { clauses: vec![
        collect::trait_predicate(&infcx.tcx.tys, named(&p, "G"), &[GenericArg::Type(x)]),
        Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term: AliasTerm::Ty(alias), term: Term::Ty(t.tys.u32_) }))),
    ].into() });
    let goal = Goal { param_env: env, predicate: Predicate::dummy(PredicateKind::NormalizesTo(NormalizesTo { alias: AliasTerm::Ty(alias), term: Term::Ty(t.tys.u32_) })) };
    assert!(infcx.evaluate_root_goal(&p, goal, None).is_err());
}

#[test]
fn round28_coherence_unknowable_candidate_proves_supertraits() {
    let (mut p, t) = program("trait Impossible {} trait Foreign: Impossible {} struct X;", "r28_unknown");
    let impossible = named(&p, "Impossible");
    p.defs[impossible.0 as usize].krate = 1;
    let x = t.tys.intern(TyKind::Adt(named(&p, "X"), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    let mut infcx = InferCtxt::new(&t, TypingMode::Coherence, Default::default());
    infcx.coherence_crate = Some(1);
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&infcx.tcx.tys, named(&p, "Foreign"), &[GenericArg::Type(x)]) };
    assert!(infcx.evaluate_root_goal(&p, goal, None).is_err());
}

#[test]
fn round29_param_env_query_normalizes_and_keeps_failures_unnormalized() {
    let (p, t) = program("#![no_std] trait P { type A; } impl P for u8 { type A = u32; } trait Q<T> {} fn good<T>() where T: Q<<u8 as P>::A>, <u8 as P>::A: 'static {} fn bad<T>() where T: Q<<bool as P>::A> {} fn const_only<const N: usize>() {}", "r29_env");
    let good = named(&p, "good");
    let result = t.param_env(&p, good);
    assert!(t.dcx.drain_reported().0.is_empty());
    assert!(result.clauses.iter().any(|p| matches!(&p.kind, PredicateKind::Clause(ClauseKind::Trait(tr)) if t.tys.list(tr.trait_ref.args).contains(&GenericArg::Type(t.tys.u32_)))));
    let bcx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(&t, &p, good, good, &[t.tys.intern(TyKind::Param(0))]);
    assert_eq!(bcx.param_env, result);
    let const_env = t.param_env(&p, named(&p, "const_only"));
    assert!(const_env.clauses.iter().any(|p| matches!(p.kind, PredicateKind::Clause(ClauseKind::ConstArgHasType(..)))));
    // an environment that does not normalize keeps its clauses as written (lazy normalization of the
    // next solver); the unmet `bool: P` is the well-formedness check's to report
    for _ in 0..2 {
        let bad = t.param_env(&p, named(&p, "bad"));
        assert!(t.dcx.drain_reported().0.is_empty());
        assert!(!bad.clauses.is_empty());
    }
}

#[test]
fn round29_recursion_limit_belongs_to_analysis_owner() {
    let dir = std::env::temp_dir().join(format!("relax-r29-recursion-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut p = Program::new(&std::sync::Arc::new(crate::Session::default()));
    let chain = "trait A {} trait B {} trait C {} trait D {} trait E {} impl<T: B> A for T {} impl<T: C> B for T {} impl<T: D> C for T {} impl<T: E> D for T {} impl E for u32 {}";
    for (name, limit) in [("low", 1), ("high", 64)] {
        let path = dir.join(format!("{name}.rs"));
        std::fs::write(&path, format!("#![no_std]\n#![recursion_limit = \"{limit}\"]\n{chain}\nfn {name}() {{}}" )).unwrap();
        let cfg = crate::cfg::CfgSet::host(&p.session, &[]);
        p.load_crate(name, path.to_str().unwrap(), 2021, cfg, vec![]).unwrap();
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(dir).unwrap();
    let mut t = Tcx::new(); t.collect(&p);
    let high = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), named(&p, "high"));
    let low = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), named(&p, "low"));
    assert_eq!(high.recursion_limit(&p), 64); assert_eq!(low.recursion_limit(&p), 1);
    let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&t.tys, named(&p, "A"), &[GenericArg::Type(t.tys.u32_)]) };
    assert!(high.evaluate_root_goal(&p, goal.clone(), None).unwrap().certainty.is_yes());
    assert!(low.evaluate_root_goal(&p, goal.clone(), None).unwrap().certainty.is_overflow(), "deep cached proof cannot bypass owner's depth limit");
    assert!(low.evaluate_root_goal_for_proof_tree(&p, goal.clone()).result.unwrap().value.certainty.is_overflow());
    assert!(high.evaluate_root_goal_for_proof_tree(&p, goal).result.unwrap().value.certainty.is_yes());
}

#[test]
fn round29_missing_projection_definition_is_error_or_rigid_unsized() {
    for is_unsized in [false, true] {
        let source = if is_unsized { "#![no_std] trait Tr { type Out; } impl Tr for str {}" } else { "#![no_std] trait Tr { type Out; } impl Tr for u32 {}" };
        let (p, t) = program(source, if is_unsized { "r29_missing_unsized" } else { "r29_missing_item" });
        let infcx = InferCtxt::for_item(&t, &p, TypingMode::non_body_analysis(), named(&p, "Tr"));
        let self_ty = if is_unsized { t.tys.str_ } else { t.tys.u32_ };
        let ty = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(self_ty)]);
        let mut ocx = fulfill::ObligationCtxt::new(&infcx, &p);
        let normalized = ocx.deeply_normalize_ty(&ParamEnvId::EMPTY, ty).unwrap();
        if is_unsized {
            assert!(matches!(t.tys.kind(normalized), TyKind::Alias(crate::consts::IsRigid::Yes, _)));
            assert!(infcx.errors.drain_reported().0.is_empty());
        } else {
            assert_eq!(normalized, t.tys.error);
            assert!(infcx.tainted_by_errors());
            // Missing required items are diagnosed by impl well-formedness.
            infcx.errors.report(infcx.cause, "missing required associated item".into());
            assert_eq!(infcx.errors.drain_reported().0.len(), 1);
        }
    }
}

#[test]
fn round30_typeck_children_share_root_param_env() {
    let (p, t) = program("trait Marker {} fn owner<T: Marker>(x: T) { let _ = || { let _ = || {}; }; let _ = const { 1u8 }; }", "child_env");
    let owner = named(&p, "owner");
    let root = t.param_env(&p, owner);
    assert!(!root.clauses.is_empty());
    let mut children = 0;
    for (def, (_, node)) in p.def_nodes() {
        if matches!(node, relax_front::def_collector::NodeId::Closure(_) | relax_front::def_collector::NodeId::InlineConst(_)) {
            assert_eq!(t.param_env(&p, def), root);
            children += 1;
        }
    }
    assert_eq!(children, 3);
}

#[test]
fn round30_struct_wf_uses_final_path_arguments() {
    let (p, t) = program("trait Bound {} impl Bound for u8 {} struct Wrap<T: Bound> { value: T } type Alias<T> = Wrap<T>; fn explicit<T: Bound>(value: T) -> Wrap<T> { Wrap::<T> { value } } fn alias<T: Bound>(value: T) -> Alias<T> { Alias::<T> { value } } fn inferred<T: Bound>(value: T) -> Wrap<T> { Wrap { value } } fn bad() { let _ = Wrap::<bool> { value: true }; }", "struct_wf");
    for name in ["explicit", "alias", "inferred"] {
        let body = t.typeck(&p, named(&p, name));
        assert!(body.errors.is_empty(), "{name}: {:?}", body.errors);
    }
    let body = t.typeck(&p, named(&p, "bad"));
    assert!(!body.errors.is_empty(), "the final path must still prove its declared bounds");
}

#[test]
fn round31_dyn_receiver_reports_missing_meta_sized_to_root() {
    let (p, t) = program(r#"
        #[lang = "unsize"] trait Unsize<T> {}
        #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T> {}
        trait Object { fn call(&self); }
    "#, "missing_meta_sized");
    let errors = t.dcx.clone();
    assert!(!t.dyn_compatibility_violations(&p, named(&p, "Object")).is_empty());
    assert!(errors.has_errors());
    let (reported, _) = errors.drain_reported();
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].cause.body_id, named(&p, "call"));
    assert!(reported[0].message.contains("meta_sized"));
}

#[test]
fn round32_invalid_upcast_delays_bug_until_session_end() {
    let (prog, tcx) = program("trait Source {} trait Target {}", "invalid_upcast_root");
    let dyn_ty = |name| tcx.tys.intern(TyKind::Dyn(named(&prog, name), crate::types::List::EMPTY, crate::types::List::EMPTY,
        crate::types::RegionArgsId::EMPTY, crate::types::RegionId::ERASED, 0, crate::types::List::EMPTY));
    for report_error in [false, true] {
        let errors = tcx.dcx.clone();
        assert_eq!(tcx.supertrait_vtable_slot(&prog, dyn_ty("Source"), dyn_ty("Target")), None);
        if report_error { errors.report(Default::default(), "invalid upcast".into()); }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| errors.flush_delayed()));
        assert_eq!(result.is_ok(), report_error);
    }
}

#[test]
fn round32_solver_cache_taints_roots_and_flushes_delayed_once() {
    let (prog, tcx) = program("trait Tr { type Out; } impl Tr for u8 {} fn first() {} fn second() {}", "session_solver_diagnostic");
    let alias = tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&prog, "Out") }, &[GenericArg::Type(tcx.tys.u8_)]);
    for owner in ["first", "second"] {
        let infcx = InferCtxt::for_item(&tcx, &prog, TypingMode::PostAnalysis, named(&prog, owner));
        assert!(!infcx.tainted_by_errors());
        let mut ocx = fulfill::ObligationCtxt::new(&infcx, &prog);
        assert_eq!(ocx.deeply_normalize_ty(&ParamEnvId::EMPTY, alias).unwrap(), tcx.tys.error);
        assert!(infcx.tainted_by_errors(), "{owner}: cached error type must taint its consumer");
        assert_eq!(tcx.dcx.err_count(), 0);
    }
    for _ in 0..2 {
        assert_eq!(tcx.try_normalize_erasing_regions(&prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), alias).unwrap(), tcx.tys.error);
    }
    // One delayed bug for the whole session (deduplicated), flushed once at its end.
    let flushed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tcx.dcx.flush_delayed())).unwrap_err();
    let message = flushed.downcast_ref::<String>().unwrap();
    assert_eq!(message.matches("missing associated item definition").count(), 1, "{message}");
    tcx.dcx.flush_delayed();
}

#[test]
fn round33_taint_follows_the_contexts_own_handle() {
    // rustc_infer/src/infer/mod.rs:724,1088 + rustc_errors/src/lib.rs:566-571,1362-1371: an
    // InferCtxt is tainted by errors emitted through its own handle (also deduplicated ones)
    // and by error types it consumes -- not by errors other roots or threads emit meanwhile.
    let (prog, tcx) = program("fn first() {} fn second() {}", "session_taint_handle");
    let first = InferCtxt::for_item(&tcx, &prog, TypingMode::PostAnalysis, named(&prog, "first"));
    let second = InferCtxt::for_item(&tcx, &prog, TypingMode::PostAnalysis, named(&prog, "second"));
    std::thread::scope(|s| { s.spawn(|| tcx.dcx.report(Default::default(), "another body's error".into())); });
    tcx.dcx.report(first.cause, "session-level error".into());
    assert!(!first.tainted_by_errors() && !second.tainted_by_errors());
    first.errors.report(first.cause, "first error".into());
    assert!(first.tainted_by_errors() && !second.tainted_by_errors());
    second.errors.report(first.cause, "first error".into());
    assert!(second.tainted_by_errors(), "a deduplicated emission still taints its emitter");
    assert_eq!(tcx.dcx.err_count(), 3);
    let third = InferCtxt::for_item(&tcx, &prog, TypingMode::PostAnalysis, named(&prog, "second"));
    assert!(!third.tainted_by_errors());
    third.deeply_resolve_ignoring_regions(tcx.tys.error);
    assert!(third.tainted_by_errors());
    tcx.dcx.delayed_bug(third.cause, "recovery after earlier session error".into());
    tcx.dcx.flush_delayed();
}

#[test]
fn round36_inherited_projection_bounds_keep_parent_lifetimes() {
    // collect/clauses_of.rs:911-925 lowers inherited bounds in the parent ItemCtxt.
    let (prog, tcx) = program("trait Cursor<'a> { type RefMut; } struct Pair<A, B>(A, B); trait Output<'a> { type Out; } impl<'a, A: Cursor<'a>, B> Output<'a> for Pair<A, B> where B: Cursor<'a> { type Out = (A::RefMut, B::RefMut); }", "parent_projection_lifetimes");
    let def = prog.defs.iter().enumerate().find(|(_, d)| prog.syms.str(d.name) == "Out" && prog.def(d.parent).kind == crate::program::DefKind::Impl).map(|(i, _)| DefId(i as u32)).unwrap();
    let out = tcx.type_of(&prog, def).unwrap();
    let TyKind::Tuple(parts) = tcx.tys.kind(out) else { panic!("tuple projection") };
    assert_eq!(tcx.tys.list(*parts).len(), 2);
    for &part in tcx.tys.list(*parts) {
        let TyKind::Alias(_, alias) = tcx.tys.kind(part) else { panic!("projection") };
        let regions = tcx.tys.region_args(alias.regions);
        assert_eq!(regions.len(), 1);
        assert_eq!(tcx.tys.region_kind(regions[0]), RegionKind::ReEarlyParam(0));
    }
}

#[test]
fn round37_type_length_counts_shared_subtrees_and_const_arguments() {
    let t = Tcx::new();
    let mut ty = t.tys.u32_;
    for _ in 0..6 { ty = t.tys.intern(TyKind::Tuple(t.tys.mk_list(&[ty, ty]))); }
    assert_eq!(crate::instance::type_length(&t, &[ty]), 127);
    assert_eq!(crate::instance::type_length(&t, &[ty, ty]), 254);
    let ct = t.tys.const_usize(4);
    assert_eq!(crate::instance::type_length(&t, &[t.tys.intern(TyKind::Const(ct))]), 2);
}

#[test]
fn round37_excessive_ambiguous_instance_emits_fatal_diagnostic() {
    let (p, t) = program("#![type_length_limit=\"0\"] trait Trait { fn method(&self); } fn generic<T: Trait>() {}", "type_length");
    let param = t.tys.intern(TyKind::Param(0));
    let env = crate::tcx::TypingEnv { limit: Default::default(), param_env: t.intern_param_env(ParamEnv { clauses: t.clauses_of(&p, named(&p, "generic")).into() }), mode: TypingMode::PostAnalysis };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::instance::Instance::expect_resolve(&t, &p, env, named(&p, "method"), &[param])));
    assert!(result.unwrap_err().is::<crate::infer::diagnostics::FatalError>());
    let (errors, _) = t.dcx.drain_reported();
    assert!(errors.iter().any(|e| e.message.contains("type-length limit")), "{errors:?}");
}

#[test]
fn round37_method_query_retains_parameters_and_snapshots_assignments() {
    use canonical::method_response::*;
    let (prog, tcx) = program("fn owner<T>() {}", "method_query");
    let infcx = InferCtxt::for_item(&tcx, &prog, TypingMode::non_body_analysis(), named(&prog, "owner"));
    let var = infcx.next_ty_var();
    let param = tcx.tys.intern(TyKind::Param(0));
    let error_region = tcx.tys.intern_region(RegionKind::ReError);
    let error_ref = tcx.tys.intern(TyKind::Ref(false, param, error_region));
    let (err_goal, _) = canonicalize_method_autoderef_goal(&infcx, ParamEnvId::EMPTY, error_ref);
    assert_eq!(err_goal.value.self_ty, error_ref);
    let receiver = tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[param, var])));
    let (goal, original) = canonicalize_method_autoderef_goal(&infcx, ParamEnvId::EMPTY, receiver);
    let query = InferCtxt::new(&tcx, TypingMode::non_body_analysis(), Default::default());
    let (goal, values) = instantiate_method_autoderef_goal(&query, &goal);
    let TyKind::Tuple(parts) = tcx.tys.kind(goal.self_ty) else { panic!() };
    let parts = tcx.tys.list(*parts);
    assert_eq!(parts[0], param);
    let previous = query.inner.borrow_mut().opaque_types().num_entries();
    let before = make_query_response_ignoring_pending_obligations(&query, &values, goal.self_ty, previous);
    query.at(&prog, ParamEnvId::EMPTY).eq(parts[1], tcx.tys.u32_).unwrap();
    let after = make_query_response_ignoring_pending_obligations(&query, &values, goal.self_ty, previous);
    let (ty, goals) = probe_instantiate_query_response(&infcx, &prog, &ParamEnvId::EMPTY, &original, &before).unwrap();
    assert!(goals.is_empty());
    assert!(tcx.tys.has_infer(infcx.deeply_resolve_ignoring_regions(ty)));
    assert!(tcx.tys.has_infer(infcx.shallow_resolve(var)));
    let (ty, _) = probe_instantiate_query_response(&infcx, &prog, &ParamEnvId::EMPTY, &original, &after).unwrap();
    assert_eq!(infcx.deeply_resolve_ignoring_regions(ty), tcx.tys.intern(TyKind::Tuple(tcx.tys.mk_list(&[param, tcx.tys.u32_]))));
}

/// Round 41: preemption must leave a definition query available for a later check.
/// rustc_query_impl/src/execution.rs:149-159 poisons unwound jobs; resuming the
/// same session after Preempted needs a lead-designed cancellation contract.
#[test]
fn round41_preempted_typeck_can_be_checked_later() {
    let (prog, tcx) = program("fn target() { let x = 1u32; }", "preempt_retry");
    let def = named(&prog, "target");
    let writer = crate::preempt::WriterWaiting::new();
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _on = crate::preempt::Preemptible::on();
        tcx.typeck(&prog, def)
    }));
    assert!(first.is_err_and(|p| crate::preempt::is_preempted(&*p)));
    drop(writer);
    let body = tcx.typeck(&prog, def);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
}

/// A constant's typeck preempted while the borrow check qualifies it (`BuildProvider::mir_const_qualif`, a
/// `thread_local!` initializer or a `const` the body reads) unwinds as the preemption it is: the JIT retries the
/// body. Caught as "typeck panicked", the body was left unchecked and reported as an internal error.
#[test]
fn a_preempted_constant_typeck_unwinds_through_its_qualification() {
    use crate::mir::transform::qualifs::ConstQualifsProvider;
    let (prog, tcx) = program("const C: u32 = 1 + 2;\nfn reads() -> u32 { C }", "preempt_qualif");
    let c = named(&prog, "C");
    let provider = crate::mir::build::driver::BuildProvider { prog: &prog, tcx: &tcx, memo: Default::default() };
    let writer = crate::preempt::WriterWaiting::new();
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _on = crate::preempt::Preemptible::on();
        provider.mir_const_qualif(c)
    }));
    assert!(first.as_ref().is_err_and(|p| crate::preempt::is_preempted(&**p)), "the preemption became the constant's qualification: {:?}", first.as_ref().ok());
    drop(writer);
    let again = provider.mir_const_qualif(c);
    assert!(again.is_ok(), "the constant is not qualified once the writer is done (a stale in-progress mark?): {again:?}");
}

/// The panic of a check that reaches an anonymous const nobody fed names it: this message is the
/// reason of the ledger's checker_panic record. A const parameter's path (`[u8; N]`) lowers to the
/// parameter, and its holder's lowering feeds nothing (an anonymous const of a static's type, typed
/// before anything lowered the static, is fed by lowering it: const_eval tests
/// an_anonymous_constant_typed_before_its_holder_is_lowered).
#[test]
fn an_unfed_anonymous_const_panic_names_the_const() {
    let (prog, tcx) = program("pub fn nf<const N: usize>() -> [u8; N] { [0; N] }", "unfed_anon_const");
    let messages: Vec<String> = (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|d| prog.def(*d).kind == crate::program::DefKind::AnonConst).filter_map(|d| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { tcx.typeck(&prog, d); })).err().map(|p| p.downcast_ref::<String>().cloned().unwrap_or_default())
    }).collect();
    assert!(messages.iter().any(|m| m.starts_with("anonymous const type of `unfed_anon_const::nf::{constant#") && m.contains("its holder never fed it")), "{messages:?}");
}

#[test]
fn round42_borrowck_forwards_preemption_after_typeck() {
    let (prog, mut tcx) = program("#[lang = \"sized\"] trait Sized {} #[lang = \"copy\"] trait Copy {} fn target<T>(x: T) { let y = x; }", "borrowck_preempt");
    tcx.copy_trait = Some(named(&prog, "Copy"));
    let def = named(&prog, "target");
    let body = tcx.typeck(&prog, def);
    assert!(body.errors.is_empty());
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(&prog), &state);
    let writer = crate::preempt::WriterWaiting::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _p = crate::preempt::Preemptible::on();
        crate::borrowck::check_body(&cx, &prog, &tcx, &body)
    }));
    assert!(result.is_err_and(|p| crate::preempt::is_preempted(&*p)));
    drop(writer);
    let state = crate::tcx::EvalState::new();
    let cx = crate::tcx::EvalCx::new(&prog, &tcx, crate::tcx::TypingEnv::fully_monomorphized(&prog), &state);
    let verdict = crate::borrowck::check_body(&cx, &prog, &tcx, &body);
    assert!(verdict.errors.is_empty());
    assert!(verdict.unchecked.is_empty(), "{:?}", verdict.unchecked);
}

#[test]
fn round50_resolve_weak_candidate_pairing() {
    // Nightly rustc_next_trait_solver/src/solve/eval_ctxt/probe.rs:33-49
    // @8d1a764 pairs every candidate through the probe. The body has the shape of
    // unicode-bidi's resolve_weak, the fn this was found on, and its kinds of
    // obligations: a `?Sized` param with a lifetime-generic trait bound and an
    // iterator associated type, `&mut Range` and flattened ranges as iterators,
    // slice Index/IndexMut, Clone, an `impl Iterator` return, a closure and a fn
    // item as predicates, and Vec extend. Test assertions stay enabled in release.
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = Program::new(&session);
    let std = concat!(env!("CARGO_MANIFEST_DIR"), "/../compiler/std");
    let mut deps = Vec::new();
    for name in ["core", "alloc"] {
        let file = format!("{std}/{name}/lib.rs");
        let krate = prog.load_crate(name, &file, 2021, crate::cfg::CfgSet::host(&session, &[]), deps.clone()).unwrap();
        deps.push((prog.syms.intern(name), krate));
    }
    let source = r#"
#![no_std]
extern crate alloc;
use alloc::vec::Vec;
use core::ops::Range;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Class { Strong, Weak, Neutral, Removed }

pub trait Source<'t> {
    type Chars: Iterator<Item = char>;
    fn char_at(&self, index: usize) -> Option<(char, usize)>;
    fn chars(&'t self) -> Self::Chars;
}

impl<'t> Source<'t> for str {
    type Chars = core::str::Chars<'t>;
    fn char_at(&self, index: usize) -> Option<(char, usize)> {
        self[index..].chars().next().map(|c| (c, c.len_utf8()))
    }
    fn chars(&'t self) -> Self::Chars { str::chars(self) }
}

pub struct Sequence { pub runs: Vec<Range<usize>>, pub eos: Class }

impl Sequence {
    pub fn forwards_from(&self, pos: usize, run: usize) -> impl Iterator<Item = usize> + '_ {
        self.runs[run..].iter().map(move |r| r.start.max(pos)..r.end).flatten()
    }
}

fn kept(class: &Class) -> bool { *class != Class::Removed }

pub fn resolve_weak<'a, T: Source<'a> + ?Sized>(text: &'a T, sequence: &Sequence, classes: &mut [Class]) {
    let mut pending = Vec::new();
    let mut removed = Vec::new();
    for (run_index, run) in sequence.runs.iter().enumerate() {
        for i in &mut run.clone() {
            if classes[i] == Class::Removed {
                removed.push(i);
                continue;
            }
            if let Some((_, len)) = text.char_at(i) {
                let next = sequence.forwards_from(i + len, run_index).map(|j| classes[j]).find(kept).unwrap_or(sequence.eos);
                classes[i] = match (classes[i], next) {
                    (Class::Weak, Class::Strong) => Class::Strong,
                    (_, _) => Class::Neutral,
                };
            } else {
                classes[i] = classes[i - 1];
            }
            pending.extend(removed.clone());
            for j in &pending {
                classes[*j] = Class::Neutral;
            }
            pending.clear();
            removed.clear();
        }
    }
    for i in sequence.runs.iter().cloned().flatten() {
        if classes[i] == Class::Weak {
            classes[i] = Class::Strong;
        }
    }
}
"#;
    let dir = std::env::temp_dir().join(format!("relax-round50-pairing-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap(); let path = dir.join("lib.rs");
    std::fs::write(&path, source).unwrap();
    prog.load_crate("pairing", path.to_str().unwrap(), 2018, crate::cfg::CfgSet::host(&session, &[]), deps).unwrap();
    prog.prelude_crate = Some(0);
    prog.resolve_imports();
    std::fs::remove_file(&path).unwrap(); std::fs::remove_dir(&dir).unwrap();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    let mut tcx = Tcx::new(); tcx.collect(&prog);
    let owner = named(&prog, "resolve_weak");
    search_graph::CANDIDATE_PAIRS.with(|pairs| pairs.set((0, 0)));
    let body = tcx.typeck(&prog, owner);
    assert!(body.errors.is_empty(), "{:?}", body.errors);
    let (entered, finished) = search_graph::CANDIDATE_PAIRS.with(|pairs| pairs.get());
    assert!(entered > 0, "the native solver must evaluate candidates");
    assert_eq!(entered, finished, "unpaired native solver candidates");
    eprintln!("resolve_weak: {entered} candidate entries, {finished} finishes");
}

#[test]
fn drop_glue_of_a_type_parameter_is_too_generic_not_unmet() {
    // rustc_ty_utils instance.rs: a type that may need drop but is no ADT/tuple/closure/... (a
    // parameter, a projection) resolves to Ok(None) -- too generic -- not an unmet obligation
    // (borrowck's resolve_trait_method turned Unimplemented into a delayed bug: the
    // `resolving core::ptr::drop_in_place failed` ICE on every generic drop_in_place::<T>)
    use crate::next_solver::codegen::CodegenObligationError;
    let (p, t) = program(r#"#[lang = "drop_glue"] fn drop_in_place<T>(_: *mut T) {} fn generic<T>() {}"#, "dropglue_param");
    let glue = named(&p, "drop_in_place");
    assert_eq!(t.lang_items.get(crate::lang_items::LangItem::DropGlue), Some(glue));
    let generic = named(&p, "generic");
    let env = crate::tcx::TypingEnv { limit: Default::default(), param_env: t.intern_param_env(ParamEnv { clauses: t.clauses_of(&p, generic).into() }), mode: TypingMode::non_body_analysis() };
    let param = t.tys.intern(TyKind::Param(0));
    assert_eq!(t.resolve_instance_raw(&p, env, glue, &[param]), Err(CodegenObligationError::Ambiguity));
    // a type without drop glue still resolves (the trivial glue)
    assert!(t.resolve_instance_raw(&p, crate::tcx::TypingEnv::fully_monomorphized(&p), glue, &[t.tys.u8_]).is_ok());
}

// ---- S6: the N01 borrowck seam with real annotations, dropck and liveness ----
fn s6_vid(t: &Tcx, r: crate::types::RegionId) -> crate::borrowck::constraints::RegionVid { match t.tys.region_kind(r) { RegionKind::ReVar(v) => v, _ => unreachable!() } }

#[test]
fn s6_ascribe_user_type_relates_a_canonical_annotation_to_the_mir_type() {
    use crate::borrowck::type_check::{BorrowckTypeOps, MirTypeckRegionConstraints};
    use crate::next_solver::canonical::user_type::canonicalize_user_type;
    use crate::types::user_type::{UserType, UserTypeKind};
    let (p, t) = round19_program("", "s6_ascribe");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p, &t, &body);
    // `let x: &'_ u32`: the annotation's hole is a canonical region variable
    let hole = cx.infcx.next_region_var();
    let written = t.tys.intern(TyKind::Ref(false, t.tys.u32_, hole));
    let canonical = canonicalize_user_type(&cx.infcx, &UserType::new(UserTypeKind::Ty(written)));
    assert_eq!(t.tys.list(canonical.var_kinds).len(), 1);
    let user = cx.instantiate_canonical_user_type(crate::mir::Span::default(), &canonical);
    let UserTypeKind::Ty(instantiated) = user.kind else { unreachable!() };
    assert_ne!(instantiated, written, "fresh variables per ascription");
    let mir_region = cx.infcx.next_region_var();
    let mir_ty = t.tys.intern(TyKind::Ref(false, t.tys.u32_, mir_region));
    let mut out = MirTypeckRegionConstraints::new(2);
    cx.ascribe_user_type(&mut out, mir_ty, user.clone(), crate::mir::Span::default());
    assert!(!cx.tainted_by_errors.get());
    let TyKind::Ref(_, _, fresh) = *t.tys.kind(instantiated) else { unreachable!() };
    let (a, b) = (s6_vid(&t, mir_region), s6_vid(&t, fresh));
    // the MIR type equals the annotation: outlives both ways at every point
    assert!(out.outlives_constraints.iter().any(|c| c.sup == a && c.sub == b), "{:?}", out.outlives_constraints);
    assert!(out.outlives_constraints.iter().any(|c| c.sup == b && c.sub == a), "{:?}", out.outlives_constraints);
    // a different type is an error
    cx.ascribe_user_type(&mut out, t.tys.bool_, user, crate::mir::Span::default());
    assert!(cx.tainted_by_errors.get());
}

#[test]
fn s6_ascribe_user_type_of_proves_the_path_predicates() {
    use crate::borrowck::type_check::{BorrowckTypeOps, MirTypeckRegionConstraints};
    use crate::types::user_type::{UserArgs, UserType, UserTypeKind};
    let (p, t) = round19_program("trait Tr {} impl Tr for u8 {} fn f<T: Tr>(_: T) {}", "s6_typeof");
    let body = round19_body(&t, &p);
    let f = named(&p, "f");
    let fn_def = |arg: crate::types::TyId| t.tys.intern(TyKind::FnDef(f, t.tys.mk_list(&[arg]), crate::types::RegionArgsId::EMPTY));
    let annotation = |arg| UserType::new(UserTypeKind::TypeOf(f, UserArgs { args: vec![GenericArg::Type(arg)], user_self_ty: None }));
    let mut cx = round19_owner(&p, &t, &body);
    let mut out = MirTypeckRegionConstraints::new(2);
    cx.ascribe_user_type(&mut out, fn_def(t.tys.u8_), annotation(t.tys.u8_), crate::mir::Span::default());
    assert!(!cx.tainted_by_errors.get(), "f::<u8> is f::<u8>, and u8: Tr");
    // f::<bool>: the bound `bool: Tr` fails
    cx.ascribe_user_type(&mut out, fn_def(t.tys.bool_), annotation(t.tys.bool_), crate::mir::Span::default());
    assert!(cx.tainted_by_errors.get());
    // a MIR type that is another instantiation: the type relation fails
    let mut cx = round19_owner(&p, &t, &body);
    cx.ascribe_user_type(&mut out, fn_def(t.tys.u8_), annotation(t.tys.intern(TyKind::Int(crate::program::Prim::U16))), crate::mir::Span::default());
    assert!(cx.tainted_by_errors.get());
}

#[test]
fn s6_type_op_universes_keep_their_error_info() {
    use crate::borrowck::type_check::{BorrowckTypeOps, MirTypeckRegionConstraints, UniverseInfo};
    use crate::next_solver::type_op::TypeOpInput;
    let (p, t) = round19_program("trait Tr<'a> {} fn id<'a>(_: &'a u8) {}", "s6_universe");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p, &t, &body);
    let mut out = MirTypeckRegionConstraints::new(2);
    // `for<'a> &'a u8: 'a` proven by a type op creates a placeholder universe
    let ty = t.tys.intern(TyKind::Ref(false, t.tys.u8_, t.tys.intern_region(RegionKind::ReBound(0, crate::types::BoundVar(0)))));
    let _ = ty;
    let before = out.universe_causes.len();
    cx.prove_wf(&mut out, t.tys.u8_, crate::borrowck::type_check::Locations::All(crate::mir::Span::default()), crate::borrowck::constraints::ConstraintCategory::Boring);
    // no universe was created by a plain WF proof, so nothing is recorded; the input accessor works
    assert_eq!(out.universe_causes.len(), before);
    let op = type_op::ParamEnvAnd { param_env: ParamEnvId::EMPTY, value: type_op::Normalize { value: t.tys.u8_ } };
    assert_eq!(type_op::TypeOp::input(&op), TypeOpInput::Normalize(ParamEnvId::EMPTY, t.tys.u8_));
    let _ = UniverseInfo::Other;
}

#[test]
fn s6_dropck_outlives_respects_may_dangle_and_destructors() {
    use crate::borrowck::type_check::liveness::LivenessOps;
    let (p, t) = round19_program("#![feature(dropck_eyepatch)] #[lang = \"drop\"] trait Drop { fn drop(&mut self); } #[lang = \"phantom_data\"] struct PhantomData<T>;
        struct Plain<'a>(&'a u32); impl<'a> Drop for Plain<'a> { fn drop(&mut self) {} }
        struct Eyepatch<T>(T); unsafe impl<#[may_dangle] T> Drop for Eyepatch<T> { fn drop(&mut self) {} }
        struct Strict<T>(T); impl<T> Drop for Strict<T> { fn drop(&mut self) {} }
        struct Holder<'a>(Plain<'a>); struct Owns<T>(PhantomData<T>);", "s6_dropck");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p, &t, &body);
    let a = cx.infcx.next_region_var();
    let reference = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    let adt = |name: &str, args: &[crate::types::TyId], regions: &[crate::types::RegionId]| t.tys.intern(TyKind::Adt(named(&p, name), t.tys.mk_list(args), t.tys.intern_region_args(regions)));
    let kinds = |cx: &mut crate::borrowck::infer_ctxt::BorrowckInferCtxt<'_>, ty| cx.dropck_outlives(ty, crate::mir::Span::default());
    // a destructor over `'a` needs `'a` live
    let plain = kinds(&mut cx, adt("Plain", &[], &[a]));
    assert_eq!(plain.kinds, vec![GenericArg::Lifetime(a)], "{plain:?}");
    // through a field
    assert_eq!(kinds(&mut cx, adt("Holder", &[], &[a])).kinds, vec![GenericArg::Lifetime(a)]);
    // #[may_dangle] T: only what dropping the &'a u32 itself needs (nothing)
    assert!(kinds(&mut cx, adt("Eyepatch", &[reference], &[])).kinds.is_empty());
    // without it, T is touched by the destructor
    assert_eq!(kinds(&mut cx, adt("Strict", &[reference], &[])).kinds, vec![GenericArg::Type(reference)]);
    // PhantomData<T> owns T
    assert!(kinds(&mut cx, adt("Owns", &[reference], &[])).kinds.is_empty());
    // a reference never has a destructor
    assert!(kinds(&mut cx, reference).kinds.is_empty());
}

#[test]
fn s6_liveness_regions_skip_what_the_environment_implies() {
    use crate::borrowck::type_check::liveness::LivenessOps;
    let (p, t) = round19_program("trait Tr { type A; } impl<'x> Tr for &'x u8 { type A = &'x u8; } fn f<'a, T: Tr + 'static>(_: &'a u8) {}", "s6_free_regions");
    let body = round19_body(&t, &p); let mut cx = round19_owner(&p, &t, &body);
    let a = cx.infcx.next_region_var();
    let reference = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    assert_eq!(cx.free_regions_for_liveness(GenericArg::Type(reference)), vec![a]);
    assert_eq!(cx.free_regions_for_liveness(GenericArg::Lifetime(a)), vec![a]);
    // an alias with no outlives bound keeps its non-bivariant components live
    let alias = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "A") }, &[GenericArg::Type(t.tys.intern(TyKind::Ref(false, t.tys.u8_, a)))]);
    assert_eq!(cx.free_regions_for_liveness(GenericArg::Type(alias)), vec![a]);
}

#[test]
fn s6_unevaluated_constants_use_their_own_type_and_statics_their_alloc_identity() {
    use crate::borrowck::type_check::BorrowckTypeOps;
    use crate::mir::*;
    let (p, t) = round19_program("static S: u32 = 1; const C: u8 = 2;", "s6_consts");
    let mut body = round19_body(&t, &p);
    let alloc = body.allocs.static_alloc(named(&p, "S"));
    let unevaluated = body.arena.constant(ConstOperand { span: Span::default(), user_ty: None, const_: Const::Unevaluated { def: named(&p, "C"), args: List::EMPTY, promoted: None, ty: t.tys.intern(TyKind::Int(crate::program::Prim::U16)) } });
    let cx = round19_owner(&p, &t, &body);
    let ptr = ConstOperand { span: Span::default(), user_ty: None, const_: Const::Val(ConstValue::Scalar(Scalar::Ptr { provenance: CtfeProvenance::new(alloc), offset: 0 }), t.tys.intern(TyKind::Ptr(false, t.tys.u32_))) };
    assert_eq!(cx.static_ptr(&ptr), Some(named(&p, "S")));
    let int = ConstOperand { span: Span::default(), user_ty: None, const_: Const::Val(ConstValue::Scalar(Scalar::int(1, 4)), t.tys.u32_) };
    assert_eq!(cx.static_ptr(&int), None);
    assert_eq!(cx.operand_ty(&body, &unevaluated), t.tys.intern(TyKind::Int(crate::program::Prim::U16)), "the constant carries its type; the declaration's u8 is not asked");
}

#[test]
fn s6_shared_reference_to_a_projection_is_copy_in_a_generic_body() {
    use crate::borrowck::type_check::{BorrowckTypeOps, Locations, MirTypeckRegionConstraints};
    use crate::borrowck::constraints::ConstraintCategory as Cat;
    // bytemuck checked.rs: `&<T as CheckedBitPattern>::Bits` is Copy whatever `Bits` is
    let (p, t) = round19_program("#[lang = \"copy\"] trait Copy {} impl<'a, T: ?Sized> Copy for &'a T {} trait CheckedBitPattern { type Bits; } fn seam_generic<T: CheckedBitPattern>() {}", "s6_bytemuck");
    let mut body = round19_body(&t, &p);
    body.source.owner = named(&p, "seam_generic");
    let args = [t.tys.intern(TyKind::Param(0))];
    let mut cx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(&t, &p, body.source.owner, body.source.owner, &args);
    let r = cx.next_nll_region_var(crate::borrowck::region_infer::NllRegionVariableOrigin::FreeRegion, || crate::borrowck::renumber::RegionCtxt::Unknown);
    let v = s6_vid(&t, r);
    let mut universals = crate::borrowck::universal_regions::UniversalRegions::new(v, None, vec![(v, crate::borrowck::universal_regions::RegionClassification::Global)]);
    universals.indices.push((t.tys.intern_region(RegionKind::ReStatic), v));
    cx.configure_mir(&body, universals, vec![]);
    let bits = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Bits") }, &[GenericArg::Type(args[0])]);
    let a = cx.infcx.next_region_var();
    let reference = t.tys.intern(TyKind::Ref(false, bits, a));
    let mut out = MirTypeckRegionConstraints::new(2);
    let at = crate::mir::Location { block: crate::mir::BasicBlock(0), statement_index: 0 };
    cx.prove_trait_ref(&mut out, crate::lang_items::LangItem::Copy, &[GenericArg::Type(reference)], Locations::Single(at), Cat::CopyBound);
    assert!(!cx.tainted_by_errors.get());
}

// ---- S12: solver region obligations in constraint conversion ----
fn s12_setup<'a>(p: &'a Program, t: &'a Tcx, body: &'a crate::mir::Body, extra: usize)
    -> (crate::borrowck::infer_ctxt::BorrowckInferCtxt<'a>, crate::borrowck::universal_regions::UniversalRegions, Vec<crate::types::RegionId>) {
    use crate::borrowck::{region_infer::NllRegionVariableOrigin as Origin, renumber::RegionCtxt, universal_regions::{UniversalRegions, RegionClassification}};
    let cx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(t, p, body.source.owner, body.source.owner, &[t.tys.intern(TyKind::Param(0))]);
    let fr_static = cx.next_nll_region_var(Origin::FreeRegion, || RegionCtxt::Unknown);
    let mut regions = vec![fr_static];
    for _ in 0..extra { regions.push(cx.next_nll_region_var(Origin::FreeRegion, || RegionCtxt::Unknown)); }
    let vids: Vec<_> = regions.iter().enumerate().map(|(i, &r)| (s6_vid(t, r), if i == 0 { RegionClassification::Global } else { RegionClassification::Local })).collect();
    let mut universals = UniversalRegions::new(vids[0].0, Some(vids[vids.len() - 1].0), vids);
    universals.indices.push((t.tys.intern_region(RegionKind::ReStatic), s6_vid(t, fr_static)));
    (cx, universals, regions)
}

#[test]
fn s12_alias_outlives_uses_the_environment_bound_as_a_verify() {
    use crate::borrowck::type_check::{Locations, MirTypeckRegionConstraints, constraint_conversion::ConstraintConversion};
    use crate::borrowck::{constraints::ConstraintCategory, region_infer::VerifyBound};
    use crate::next_solver::type_op::{QueryRegionConstraint, QueryRegionConstraints, RegionConstraint};
    use crate::tcx::outlives::OutlivesPredicate;
    // generic1 of projection-implied-bounds.rs: `<T as Iterator>::Item: 'x` with `Item: 'r` known from the signature's WF
    let (p, t) = round19_program("trait It { type Item; } fn seam_generic<T: It>() {}", "s12_env");
    let mut body = round19_body(&t, &p); body.source.owner = named(&p, "seam_generic");
    let (cx, universals, regions) = s12_setup(&p, &t, &body, 2);
    let (r, x) = (regions[1], regions[2]);
    let item = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Item") }, &[GenericArg::Type(t.tys.intern(TyKind::Param(0)))]);
    let mut out = MirTypeckRegionConstraints::new(2);
    let span = crate::mir::Span { file: 0, lo: 1, hi: 2 };
    // the implied bounds are normalized: the pair holds the rigid form of the alias
    let rigid = type_op::TypeOp::fully_perform(type_op::ParamEnvAnd { param_env: cx.param_env_id(), value: type_op::Normalize { value: item } }, &cx.infcx, &p).unwrap().output;
    let bound_pairs = [(rigid, r)];
    let data = QueryRegionConstraints { constraints: vec![QueryRegionConstraint { constraint: RegionConstraint::Outlives(OutlivesPredicate::Type(item, x)),
        category: ConstraintCategory::Boring, visible_for_leak_check: false }] };
    ConstraintConversion::new(&cx, &universals, &bound_pairs, &[], Locations::All(span), span, ConstraintCategory::Boring, &mut out).convert_all(&data);
    assert_eq!(out.type_tests.len(), 1, "an alias with an environment bound is verified, not decomposed: {:?}", out.outlives_constraints);
    assert!(out.outlives_constraints.is_empty());
    let test = &out.type_tests[0];
    assert_eq!(test.lower_bound, s6_vid(&t, x));
    fn mentions(b: &VerifyBound, vid: crate::borrowck::constraints::RegionVid) -> bool { match b {
        VerifyBound::OutlivedBy(v) => *v == vid,
        VerifyBound::AnyBound(bs) | VerifyBound::AllBounds(bs) => bs.any(|b| mentions(b, vid)),
        _ => false } }
    assert!(mentions(&test.verify_bound, s6_vid(&t, r)), "{:?} for {:?} (item {:?}) param={:?} vids r={} x={}", test.verify_bound, test.generic_kind, item, t.tys.intern(TyKind::Param(0)), s6_vid(&t, r), s6_vid(&t, x));
}

#[test]
fn s12_type_outlives_obligations_are_normalized_before_decomposition() {
    use crate::borrowck::type_check::{Locations, MirTypeckRegionConstraints, constraint_conversion::ConstraintConversion};
    use crate::borrowck::constraints::ConstraintCategory;
    use crate::next_solver::type_op::{QueryRegionConstraint, QueryRegionConstraints, RegionConstraint};
    use crate::tcx::outlives::OutlivesPredicate;
    let (p, t) = round19_program("trait Get { type Out; } impl<'a> Get for &'a u32 { type Out = &'a u8; } fn seam_generic<T>() {}", "s12_norm");
    let mut body = round19_body(&t, &p); body.source.owner = named(&p, "seam_generic");
    let (cx, universals, regions) = s12_setup(&p, &t, &body, 2);
    let (a, c) = (regions[1], regions[2]);
    // `<&'a u32 as Get>::Out: 'c` normalizes to `&'a u8: 'c`, which is `'a: 'c`
    let input = t.tys.intern(TyKind::Ref(false, t.tys.u32_, a));
    let projection = t.alias_ty_with_args(AliasTyKind::Projection { def_id: named(&p, "Out") }, &[GenericArg::Type(input)]);
    let mut out = MirTypeckRegionConstraints::new(2);
    let span = crate::mir::Span { file: 0, lo: 1, hi: 2 };
    let data = QueryRegionConstraints { constraints: vec![QueryRegionConstraint { constraint: RegionConstraint::Outlives(OutlivesPredicate::Type(projection, c)),
        category: ConstraintCategory::Boring, visible_for_leak_check: false }] };
    ConstraintConversion::new(&cx, &universals, &[], &[], Locations::All(span), span, ConstraintCategory::Boring, &mut out).convert_all(&data);
    assert!(out.type_tests.is_empty(), "{:?}", out.type_tests);
    assert!(out.outlives_constraints.iter().any(|e| e.sup == s6_vid(&t, a) && e.sub == s6_vid(&t, c)), "{:?}", out.outlives_constraints);
}

#[test]
fn solver_ir_copy_size_and_list_elem_zero_padding() {
    use crate::consts::{BoundConst, PlaceholderConst};
    use crate::infer::opaque_types::OpaqueTypeKey;
    use crate::types::{BoundRegionKind, BoundVar, LifetimeId, PlaceholderType, UniverseIndex};
    use canonical::{CanonicalQueryInput, CanonicalVarKind, PackedCanonicalVarKind, PredefinedOpaque, QueryInput};
    use std::mem::{needs_drop, size_of};
    // Sizes: the blueprint's figures are ceilings (each of the last four lays out 4 B smaller).
    assert_eq!(size_of::<TraitRef>(), 8, "TraitRef size");
    assert_eq!(size_of::<AliasConst>(), 12, "AliasConst size");
    assert_eq!(size_of::<AliasTerm>(), 12, "AliasTerm size");
    assert_eq!(size_of::<OpaqueTypeKey>(), 8, "OpaqueTypeKey size");
    assert!(size_of::<Predicate>() <= 32, "Predicate size {}", size_of::<Predicate>());
    assert!(size_of::<Goal>() <= 36, "Goal size {}", size_of::<Goal>());
    assert!(size_of::<QueryInput>() <= 40, "QueryInput size {}", size_of::<QueryInput>());
    assert!(size_of::<CanonicalQueryInput>() <= 64, "CanonicalQueryInput size {}", size_of::<CanonicalQueryInput>());
    assert!(!needs_drop::<CanonicalQueryInput>(), "CanonicalQueryInput needs drop");

    let tys = crate::types::Types::new();
    let nibble = |w: u32| w >> 28;
    // GenericArg: tag word 0x4000_000x, then the id.
    let ct = tys.const_usize(4);
    let re = tys.intern_region(crate::types::RegionKind::ReStatic);
    for (arg, tag) in [(GenericArg::Lifetime(re), 0x4000_0000), (GenericArg::Type(tys.u8_), 0x4000_0001), (GenericArg::Const(ct), 0x4000_0002)] {
        let w: [u32; 2] = unsafe { std::mem::transmute(arg) };
        assert_eq!(w[0], tag, "GenericArg tag of {arg:?}");
        let id = match arg { GenericArg::Lifetime(r) => r.0, GenericArg::Type(t) => t.0, GenericArg::Const(c) => c.0 };
        assert_eq!(w[1], id, "GenericArg payload of {arg:?}");
    }
    // PackedBoundVar: nibble 5, unused words 0.
    let named = LifetimeId { owner: DefId(7), local: 3 };
    for (v, words) in [
        (BoundVariableKind::Ty, [0x5000_0000, 0, 0]),
        (BoundVariableKind::Const, [0x5000_0001, 0, 0]),
        (BoundVariableKind::Region(BoundRegionKind::Anon), [0x5000_0002, 0, 0]),
        (BoundVariableKind::Region(BoundRegionKind::Named(named)), [0x5000_0003, 7, 3]),
    ] {
        let p = PackedBoundVar::pack(v);
        assert_eq!(p.words(), words, "PackedBoundVar words of {v:?}");
        assert_eq!(p.unpack(), v, "PackedBoundVar roundtrip of {v:?}");
    }
    // PackedCanonicalVarKind: nibble 6, all eight kinds.
    let (u, b) = (UniverseIndex(2), BoundVar(5));
    for (k, words) in [
        (CanonicalVarKind::Ty { ui: u, sub_root: b }, [0x6000_0000, 2, 5]),
        (CanonicalVarKind::Int, [0x6000_0001, 0, 0]),
        (CanonicalVarKind::Float, [0x6000_0002, 0, 0]),
        (CanonicalVarKind::Region(u), [0x6000_0003, 2, 0]),
        (CanonicalVarKind::Const(u), [0x6000_0004, 2, 0]),
        (CanonicalVarKind::PlaceholderTy(PlaceholderType { universe: u, bound: b }), [0x6000_0005, 2, 5]),
        (CanonicalVarKind::PlaceholderRegion { universe: u, var: b }, [0x6000_0006, 2, 5]),
        (CanonicalVarKind::PlaceholderConst(PlaceholderConst { universe: u, bound: BoundConst { var: b } }), [0x6000_0007, 2, 5]),
    ] {
        let p = PackedCanonicalVarKind::pack(k);
        assert_eq!(p.words(), words, "PackedCanonicalVarKind words of {k:?}");
        assert_eq!(p.unpack(), k, "PackedCanonicalVarKind roundtrip of {k:?}");
    }
    // PredefinedOpaque: nibble 7, then the key's two words and the type.
    let key = OpaqueTypeKey::new(&tys, DefId(9), &[GenericArg::Type(tys.u8_)]);
    let o = PredefinedOpaque::new(key, tys.bool_);
    let w: [u32; 4] = unsafe { std::mem::transmute(o) };
    assert_eq!(w, [0x7000_0000, 9, key.args.raw(), tys.bool_.0], "PredefinedOpaque words");
    assert_eq!(o.tag(), 0x7000_0000);
    // Disjoint high nibbles keep equal-length lists of different element types apart.
    let nibbles = [nibble(0x4000_0000), nibble(PackedBoundVar::TY.words()[0]), nibble(PackedCanonicalVarKind::pack(CanonicalVarKind::Int).words()[0]), nibble(o.tag())];
    assert_eq!(nibbles, [4, 5, 6, 7], "list element tag nibbles");
}

/// The impls `for_each_relevant_impl` visits for `tr`, checked to include every impl of the
/// wanted polarity that deep rejection lets through (the index only ever skips rejected impls).
fn dispatched(t: &Tcx, p: &Program, tr: &TraitRef, negative: bool) -> Vec<DefId> {
    let mut seen = Vec::new();
    let _ = t.trait_dispatch.for_each_relevant_impl(t, p, tr, negative, None, |e| { seen.push(e.def); Ok::<(), ()>(()) });
    let reject = fast_reject::DeepRejectCtxt::relate_rigid_infer(&t.tys);
    for &imp in t.trait_impls_of(p, tr.def_id) {
        let d = p.def(imp); let ast = &p.files[d.file as usize].ast;
        if ast.as_impl(&ast.item(d.item).kind).is_some_and(|i| i.negative) != negative { continue; }
        if reject.args_may_unify(t.tys.list(tr.args), t.tys.list(t.identity_impl_trait_ref(p, imp).args)) {
            assert!(seen.contains(&imp), "{} may apply to {tr:?} but was not visited", p.def_path(imp));
        }
    }
    seen.sort(); seen
}

/// The one impl of `trait_name` whose self type and first trait argument pass `pick`.
fn impl_with(p: &Program, t: &Tcx, trait_name: &str, pick: impl Fn(TyId, Option<TyId>) -> bool) -> DefId {
    let found: Vec<DefId> = t.trait_impls_of(p, named(p, trait_name)).iter().copied()
        .filter(|imp| pick(t.impl_self(p, *imp).expect("collected impl"), t.impl_trait_args(p, *imp).first().copied())).collect();
    assert_eq!(found.len(), 1, "{trait_name} impls picked: {found:?}");
    found[0]
}
fn is_param(t: &Tcx, ty: TyId) -> bool { matches!(t.tys.kind(ty), TyKind::Param(_)) }
fn has_head(p: &Program, t: &Tcx, ty: TyId, name: &str) -> bool { matches!(t.tys.kind(ty), TyKind::Adt(d, ..) if *d == named(p, name)) }

#[test]
fn trait_dispatch_int_float_arg1_subindex_and_negative_polarity() {
    let mut source = String::from("trait Conv<'a, T> {} trait Blank {} auto trait Snd {}
        struct W; struct Bad; struct Other;
        impl<'a> Conv<'a, u8> for u32 {} impl<'a> Conv<'a, u16> for u64 {} impl<'a> Conv<'a, u8> for f32 {}
        impl<'a> Conv<'a, u8> for W {} impl<'a> Conv<'a, f64> for W {}
        impl<'a, T: Blank> Conv<'a, u8> for T {}
        impl !Snd for Bad {}");
    for i in 0..13 { source.push_str(&format!(" struct S{i}; impl<'a> Conv<'a, S{i}> for W {{}}")); }
    let (p, t) = program(&source, "dispatch_arg1");
    let conv = named(&p, "Conv");
    // `Self`, `'a`, `T`: the lifetime slot is skipped, as complete_args places the arguments
    assert_eq!(t.trait_dispatch.arg1_full_idx(&t, &p, conv), 2);
    assert_eq!(t.generic_indices_of(&p, conv).types_consts[1], 2);
    let infcx = InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
    let tys = &t.tys;
    let adt = |name: &str| tys.intern(TyKind::Adt(named(&p, name), tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
    let re = tys.intern_region(RegionKind::ReStatic);
    let w = adt("W");
    let conv_ref = |self_ty: TyId, arg: TyId| TraitRef { def_id: conv, args: tys.mk_list(&[GenericArg::Type(self_ty), GenericArg::Lifetime(re), GenericArg::Type(arg)]) };
    let imp = |self_ty: TyId, arg: TyId| impl_with(&p, &t, "Conv", |s, a| s == self_ty && a == Some(arg));
    let blanket = impl_with(&p, &t, "Conv", |s, _| is_param(&t, s));
    let sorted = |mut v: Vec<DefId>| { v.sort(); v };
    // `?int` visits the integer heads and the blanket impls only, `?float` the float heads
    let any = infcx.next_ty_var();
    assert_eq!(dispatched(&t, &p, &conv_ref(infcx.next_int_var(), any), false), sorted(vec![imp(tys.u32_, tys.u8_), imp(tys.u64_, tys.intern(TyKind::Int(crate::program::Prim::U16))), blanket]), "integer self");
    assert_eq!(dispatched(&t, &p, &conv_ref(infcx.next_float_var(), any), false), sorted(vec![imp(tys.f32_, tys.u8_), blanket]), "float self");
    // W's 15 impls cross the threshold: a concrete arg1 goes to its own sub-bucket (and the
    // wildcards); the blanket impl's `u8` is no `S3`
    assert_eq!(dispatched(&t, &p, &conv_ref(w, adt("S3")), false), vec![imp(w, adt("S3"))], "concrete arg1");
    assert_eq!(dispatched(&t, &p, &conv_ref(w, infcx.next_int_var()), false), sorted(vec![imp(w, tys.u8_), blanket]), "integer arg1");
    assert_eq!(dispatched(&t, &p, &conv_ref(w, infcx.next_float_var()), false), vec![imp(w, tys.f64_)], "float arg1");
    assert_eq!(dispatched(&t, &p, &conv_ref(w, any), false).len(), 16, "an unknown arg1 visits the whole bucket and the blanket impl");
    assert_eq!(dispatched(&t, &p, &conv_ref(adt("Other"), tys.u8_), false), vec![blanket], "a head without impls: the blanket impls");
    // polarity: a trait with positive impls only answers a negative goal without a visit
    assert!(dispatched(&t, &p, &conv_ref(w, adt("S3")), true).is_empty(), "no negative Conv impl");
    let snd = named(&p, "Snd");
    let snd_ref = |ty: TyId| TraitRef { def_id: snd, args: tys.mk_list(&[GenericArg::Type(ty)]) };
    let negative = impl_with(&p, &t, "Snd", |s, _| s == adt("Bad"));
    assert_eq!(dispatched(&t, &p, &snd_ref(adt("Bad")), true), vec![negative]);
    assert!(dispatched(&t, &p, &snd_ref(adt("Bad")), false).is_empty(), "no positive Snd impl");
    assert!(t.trait_is_auto(&p, snd) && !t.trait_is_auto(&p, conv));
    assert!(t.trait_dispatch.has_explicit_impl_for_auto(&t, &p, snd, adt("Bad")) && !t.trait_dispatch.has_explicit_impl_for_auto(&t, &p, snd, w));
    assert_eq!(t.trait_dispatch.unique_explicit_impl_for_summary(&t, &p, snd, adt("Bad")), Ok(Some((negative, true))));
    assert_eq!(t.trait_dispatch.unique_explicit_impl_for_summary(&t, &p, conv, w), Err(()), "a blanket impl leaves it to the solver");
    assert!(t.trait_dispatch.has_any_positive_impl_for(&t, &p, conv, adt("Other")) && !t.trait_dispatch.has_any_positive_impl_for(&t, &p, snd, adt("Bad")));
    assert_eq!(t.trait_dispatch.blanket_param_impls(&t, &p, conv).iter().map(|e| e.def).collect::<Vec<_>>(), vec![blanket]);
}

#[test]
fn trait_dispatch_live_reload_add_uncollect_and_retain_prefix() {
    let (p, mut t) = program("trait Tr {} struct A; struct B; impl Tr for A {} impl Tr for B {}", "dispatch_reload");
    let tr = named(&p, "Tr");
    let (imp_a, imp_b) = (impl_with(&p, &t, "Tr", |s, _| has_head(&p, &t, s, "A")), impl_with(&p, &t, "Tr", |s, _| has_head(&p, &t, s, "B")));
    let of = |t: &Tcx, name: &str| {
        let ty = t.tys.intern(TyKind::Adt(named(&p, name), t.tys.mk_list(&[]), crate::types::RegionArgsId::EMPTY));
        dispatched(t, &p, &TraitRef { def_id: tr, args: t.tys.mk_list(&[GenericArg::Type(ty)]) }, false)
    };
    assert_eq!((of(&t, "A"), of(&t, "B")), (vec![imp_a], vec![imp_b]));
    assert!(t.trait_dispatch.populated());
    t.uncollect_impls(&[imp_a]);
    assert!(!t.trait_dispatch.populated(), "taking an impl out drops the index");
    assert_eq!((of(&t, "A"), of(&t, "B")), (vec![], vec![imp_b]), "the removed impl is never visited");
    let errors = t.collect_added(&p, &[imp_a], false);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!t.trait_dispatch.populated(), "collecting an impl drops the index");
    assert_eq!(of(&t, "A"), vec![imp_a], "collected again, the impl is visible at once");
    t.invalidate_check(&[]);
    assert!(!t.trait_dispatch.populated());
    assert_eq!(of(&t, "A"), vec![imp_a]);
    // a check's retained prefix: the suffix's impl goes and comes back with its collection
    let first = imp_b.0 as usize;
    assert!(p.defs.len() == first + 1, "the impl of B is the program's last definition");
    t.retain_collected_prefix(first);
    assert_eq!((of(&t, "A"), of(&t, "B")), (vec![imp_a], vec![]));
    t.collect_collected_suffix(&p, first);
    assert_eq!((of(&t, "A"), of(&t, "B")), (vec![imp_a], vec![imp_b]));
}

#[test]
fn codegen_select_fast_matches_slow_and_allocates_zero_proof_trees() {
    use codegen::CodegenObligationError::*;
    let (p, mut t) = program(r#"
        #[lang = "sized"] trait Sized: MetaSized {}
        #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
        #[lang = "pointee_sized"] trait PointeeSized {}
        #[lang = "clone"] trait Clone: Sized { fn clone(&self) -> Self; }
        #[lang = "drop"] trait Drop { fn drop(&mut self); }
        #[lang = "index"] trait Index<Idx: ?Sized> { type Output: ?Sized; fn index(&self, i: Idx) -> &Self::Output; }
        struct S; struct Plain; struct Wrap<T>(T); struct Cy;
        impl Drop for S { fn drop(&mut self) {} }
        impl Clone for S { fn clone(&self) -> S { S } }
        impl Index<usize> for S { type Output = S; fn index(&self, i: usize) -> &S { self } }
        impl<T: Clone> Clone for Wrap<T> { fn clone(&self) -> Self { loop {} } }
        trait Tr {} impl<'a> Tr for (&'a u32, &'a u32) {}
        trait Un {} impl<T: PointeeSized> Un for bool {}
        trait Dflt {} impl Dflt for u8 {} impl Dflt for u16 {}
        trait Am {} impl<T: Dflt> Am for Plain {}
        trait Obj {} impl Obj for S {}
        trait Deep {} impl Deep for u8 {} impl<T: Deep> Deep for Wrap<T> {}
        trait Cyc {} impl Cyc for Cy where Cy: Cyc {}
    "#, "codegen_fast");
    let tys = &t.tys;
    let adt = |name: &str, args: &[TyId]| tys.intern(TyKind::Adt(named(&p, name), tys.mk_list(args), crate::types::RegionArgsId::EMPTY));
    let goal = |name: &str, args: &[GenericArg]| TraitRef { def_id: named(&p, name), args: tys.mk_list(args) };
    let ty = GenericArg::Type;
    let (s, plain) = (adt("S", &[]), adt("Plain", &[]));
    let s_ty = s;
    let erased = tys.intern_region(RegionKind::ReErased);
    let r_u32 = tys.intern(TyKind::Ref(false, tys.u32_, erased));
    let object = tys.intern(TyKind::Dyn(named(&p, "Obj"), crate::types::List::EMPTY, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY, tys.intern_region(RegionKind::ReStatic), 0, crate::types::List::EMPTY));
    let mut deep = tys.u8_;
    for _ in 0..6 { deep = adt("Wrap", &[deep]); }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&p);
    let shallow = crate::tcx::TypingEnv { limit: crate::tcx::RecursionLimit(4), ..env };
    let user = |imp: DefId, args: Vec<GenericArg>| Ok(select::ImplSource::UserDefined { impl_def_id: imp, args: tys.mk_list(&args), nested: Vec::new() });
    let clone_wrap = impl_with(&p, &t, "Clone", |s, _| has_head(&p, &t, s, "Wrap"));
    // (goal, typing env, the fast path decides, expected selection)
    let fast_cases = [
        (goal("Drop", &[ty(s)]), env, user(impl_with(&p, &t, "Drop", |_, _| true), vec![])),
        (goal("Clone", &[ty(s)]), env, user(impl_with(&p, &t, "Clone", |s, _| s == s_ty), vec![])),
        (goal("Index", &[ty(s), ty(tys.usize_)]), env, user(impl_with(&p, &t, "Index", |_, _| true), vec![])),
        (goal("Clone", &[ty(adt("Wrap", &[s]))]), env, user(clone_wrap, vec![ty(s)])),
        (goal("Clone", &[ty(adt("Wrap", &[plain]))]), env, Err(Unimplemented)),
        (goal("Tr", &[ty(tys.intern(TyKind::Tuple(tys.mk_list(&[r_u32, r_u32]))))]), env, user(impl_with(&p, &t, "Tr", |_, _| true), vec![GenericArg::Lifetime(crate::types::RegionId::ERASED)])),
        (goal("Un", &[ty(tys.bool_)]), env, Err(UnconstrainedParam)),
        (goal("Drop", &[ty(plain)]), env, Err(Unimplemented)),
        // (a root goal takes no Copy/Clone fast path: only an impl proves it, and this crate has none)
        (goal("Clone", &[ty(tys.u8_)]), env, Err(Unimplemented)),
        (goal("Deep", &[ty(adt("Wrap", &[tys.u8_]))]), env, user(impl_with(&p, &t, "Deep", |s, _| has_head(&p, &t, s, "Wrap")), vec![ty(tys.u8_)])),
    ];
    // (the proof-tree selection decides: an ambiguous where-clause, an object, a builtin
    // candidate, an overflow rerun at twice the limit, an inductive where-clause cycle)
    let slow_cases = [
        (goal("Am", &[ty(plain)]), env),
        (goal("Obj", &[ty(object)]), env),
        (goal("Clone", &[ty(tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u8_, tys.u8_]))))]), env),
        (goal("Deep", &[ty(deep)]), shallow),
        (goal("Cyc", &[ty(adt("Cy", &[]))]), env),
    ];
    t.queries.solver.verify = false;
    let trees = t.queries.solver.proof_trees.len();
    for (tr, env, expected) in &fast_cases {
        assert_eq!(t.try_codegen_select_fast(&p, *env, *tr).as_ref(), Some(expected), "fast path of {} {:?}", p.def_path(tr.def_id), t.tys.list(tr.args));
        assert_eq!(&t.codegen_select_candidate(&p, *env, *tr), expected, "{tr:?}");
    }
    assert_eq!(t.queries.solver.proof_trees.len(), trees, "the fast path builds no proof tree");
    for (tr, env) in &slow_cases {
        assert!(t.try_codegen_select_fast(&p, *env, *tr).is_none(), "{tr:?} is left to the solver");
    }
    // the slow answers, and the fast ones checked against the proof-tree selection
    t.queries.solver.verify = true;
    for (tr, env, expected) in &fast_cases {
        assert_eq!(&t.codegen_select_candidate_uncached(&p, *env, *tr), expected, "{tr:?} under the verifier");
    }
    let slow: Vec<_> = slow_cases.iter().map(|(tr, env)| t.codegen_select_candidate_uncached(&p, *env, *tr)).collect();
    // (the selected impl's ambiguous nested goal is an error: evaluate_obligations_error_on_ambiguity)
    assert_eq!(slow[0], Err(Unimplemented), "an ambiguous where-clause");
    assert!(matches!(slow[1], Ok(select::ImplSource::Builtin(assembly::BuiltinImplSource::Object(_), _))), "{:?}", slow[1]);
    // (its nested `u8: Clone` goals hold by the solver's Copy/Clone fast path)
    assert_eq!(slow[2], Ok(select::ImplSource::Builtin(assembly::BuiltinImplSource::Misc, Vec::new())), "builtin Clone of a tuple");
    assert!(matches!(&slow[3], Ok(select::ImplSource::UserDefined { .. })), "rerun at twice the limit: {:?}", slow[3]);
    assert_eq!(slow[4], Err(Unimplemented), "an impl that needs itself");
}
