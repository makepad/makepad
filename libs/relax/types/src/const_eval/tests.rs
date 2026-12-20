use super::*;
use crate::consts::ValTree;

fn program(source: &[u8]) -> (Program, Tcx) {
    let dir = std::env::temp_dir().join(format!("relax-const-query-{}-{}", std::process::id(), crate::unique_test_suffix()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, source).unwrap();
    let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
    prog.load_crate("const_query", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&prog.session, &[]), Vec::new()).unwrap();
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    (prog, tcx)
}
fn named(prog: &Program, name: &str) -> DefId {
    for i in 0..prog.defs.len() { let d = DefId(i as u32); if prog.name(d) == name { return d; } }
    panic!("missing {name}")
}
fn leaf(result: Result<ValTree, ErrorHandled>, size: u8) -> Result<u128, ErrorHandled> {
    result.map(|value| value.try_to_leaf().expect("expected scalar valtree").to_bits(size))
}

#[test]
fn aliased_scalar_folds_and_unnormalized_aliases_do_not_report_e0080() {
    let (prog, tcx) = program(br#"#![no_std]
        trait Tr { type A; }
        impl Tr for () { type A = bool; }
        const OK_ALIAS: <() as Tr>::A = true;

        trait Unimpl { type A; }
        const BAD_ALIAS: <() as Unimpl>::A = true;

        trait Unsized { type Out; }
        impl Unsized for str {}
        const RIGID_ALIAS: <str as Unsized>::Out = loop {};

        trait Id { type Out; }
        struct S<T>(T);
        impl<T> Id for S<T> { type Out = T; }
        impl<T> S<T> { const GENERIC_ALIAS: <S<T> as Id>::Out = loop {}; }
    "#);
    let env = TypingEnv::fully_monomorphized(&prog);
    let ok = named(&prog, "OK_ALIAS");
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, ok, &[]), 1), Ok(1), "OK_ALIAS");
    assert!(fold_without_execution(&tcx, &prog, env, ok).is_none(), "fold-only evaluation resolved the projection");
    for name in ["BAD_ALIAS", "RIGID_ALIAS"] {
        let result = tcx.const_eval_resolve(&prog, env, named(&prog, name), &[]);
        assert!(matches!(result, Err(ErrorHandled::Reported(ValTreeCreationError::NonSupportedType(_)))), "{name}: {result:?}");
    }
    let args = [GenericArg::Type(tcx.tys.intern(TyKind::Param(0)))];
    let result = tcx.const_eval_resolve(&prog, env, named(&prog, "GENERIC_ALIAS"), &args);
    assert_eq!(result, Err(ErrorHandled::TooGeneric), "GENERIC_ALIAS");
    assert_eq!(tcx.dcx.err_count(), 0, "unexpected constant evaluation diagnostic");
}

#[test]
fn aliased_const_normalization_respects_typing_mode() {
    use crate::consts::{AliasConst, ConstKind, IsRigid, ScalarInt};
    use crate::infer::InferCtxt;
    use crate::next_solver::{AliasTerm, Certainty, ClauseKind, Goal, ParamEnvId, Predicate, PredicateKind, ProjectionClause, Term};
    use crate::tcx::TypingMode;
    use crate::types::TyId;
    use relax_front::def_collector::NodeId;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SRC: &[u8] = br#"#![no_std]
        trait Tr { type A; }
        impl Tr for () { type A = bool; }
        const OK_ALIAS: <() as Tr>::A = true;
        trait Unimpl { type A; }
        const BAD_ALIAS: <() as Unimpl>::A = true;
        trait Unsized { type Out; }
        impl Unsized for str {}
        const RIGID_ALIAS: <str as Unsized>::Out = loop {};
        trait Marker {}
        impl Marker for bool {}
        struct S<const N: bool>;
        fn def_opaque() -> impl Marker { true }
        fn owner() { let _: S<{ true }>; }
    "#;

    fn opaque_ty(prog: &Program, tcx: &Tcx) -> TyId {
        tcx.lower_opaque_ty(prog, prog.opaque_types_defined_by[&named(prog, "def_opaque")][0])
    }

    fn feed_anon(prog: &Program, tcx: &Tcx, ty: TyId) -> AliasConst {
        let owner = named(prog, "owner");
        let (file, expr) = prog.def_nodes().find_map(|(def, (file, node))| match node {
            NodeId::AnonConst(expr) if crate::borrowck::body::root_owner(prog, def) == owner => Some((file, expr)),
            _ => None,
        }).expect("owner's anonymous constant");
        let ct = tcx.lower_const_arg(prog, file, &tcx.item_env(prog, owner), expr, ty);
        let ConstKind::Alias(IsRigid::No, alias) = tcx.tys.const_kind(ct) else { panic!("expected an unevaluated constant") };
        alias
    }

    fn project(prog: &Program, tcx: &Tcx, mode: TypingMode, alias: AliasConst) -> (Certainty, ConstKind) {
        let mut infcx = InferCtxt::new(tcx, mode, Default::default());
        if mode.is_coherence() { infcx.coherence_crate = Some(0); }
        let result = infcx.next_const_var();
        let projection = ProjectionClause { projection_term: AliasTerm::from_const(alias), term: Term::Const(result) };
        let goal = Goal { param_env: ParamEnvId::EMPTY, predicate: Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(projection))) };
        let evaluation = infcx.evaluate_root_goal(prog, goal, None).expect("evaluate the constant projection");
        (evaluation.certainty, tcx.tys.const_kind(infcx.shallow_resolve_const(result)))
    }

    let (prog, tcx) = program(SRC);
    let env = TypingEnv { mode: TypingMode::Coherence, ..TypingEnv::fully_monomorphized(&prog) };
    for &name in &["OK_ALIAS", "BAD_ALIAS", "RIGID_ALIAS"] {
        let result = tcx.const_eval_resolve(&prog, env, named(&prog, name), &[]);
        assert_eq!(result, Err(ErrorHandled::TooGeneric), "Coherence direct: {name}");
    }

    for &name in &["RIGID_ALIAS", "def_opaque"] {
        let (prog, tcx) = program(SRC);
        let ty = if name == "def_opaque" { opaque_ty(&prog, &tcx) } else { tcx.type_of(&prog, named(&prog, name)).unwrap() };
        let alias = feed_anon(&prog, &tcx, ty);
        let (certainty, kind) = project(&prog, &tcx, TypingMode::Coherence, alias);
        assert_eq!(certainty, Certainty::AMBIGUOUS, "Coherence solver: {name} resolved to {kind:?}");
        assert!(!matches!(kind, ConstKind::Error), "Coherence solver: {name} resolved to an error");
    }

    struct Provider { value: ValTree, hits: AtomicUsize }
    fn evaluate(context: usize, _: TypingEnv, _: DefId, _: &[GenericArg]) -> EvalToValTreeResult {
        // The shared provider outlives the Tcx that calls it.
        let provider = unsafe { &*(context as *const Provider) };
        provider.hits.fetch_add(1, Ordering::Relaxed);
        Ok(provider.value.clone())
    }
    let (prog, tcx) = program(SRC);
    let scalar = ScalarInt::try_from_uint(1, 1).unwrap();
    let provider = Provider { value: ValTree::from_scalar_int(&tcx.tys, scalar), hits: AtomicUsize::new(0) };
    let mut tcx = tcx;
    tcx.const_eval_provider = Some(ConstEvalProvider { context: (&provider as *const Provider) as usize, evaluate });
    let alias = feed_anon(&prog, &tcx, opaque_ty(&prog, &tcx));
    let defining = tcx.opaque_types_defined_by(&prog, named(&prog, "def_opaque"));
    let typeck = TypingMode::Typeck { defining_opaque_types_and_generators: defining };
    let post_typeck = TypingMode::PostTypeckUntilBorrowck { defining_opaque_types: Default::default() };
    for (mode, def) in [(typeck, alias.kind.def_id()), (post_typeck, named(&prog, "BAD_ALIAS"))] {
        let before = provider.hits.load(Ordering::Relaxed);
        let env = TypingEnv { mode, ..TypingEnv::fully_monomorphized(&prog) };
        let result = leaf(tcx.const_eval_resolve(&prog, env, def, &[]), 1);
        let calls = provider.hits.load(Ordering::Relaxed) - before;
        assert_eq!((result, calls), (Ok(1), 1), "{mode:?} fall-through");
    }
    for mode in [TypingMode::PostAnalysis, TypingMode::Codegen] {
        for name in ["BAD_ALIAS", "RIGID_ALIAS"] {
            let before = provider.hits.load(Ordering::Relaxed);
            let env = TypingEnv { mode, ..TypingEnv::fully_monomorphized(&prog) };
            let result = tcx.const_eval_resolve(&prog, env, named(&prog, name), &[]);
            let calls = provider.hits.load(Ordering::Relaxed) - before;
            assert!(matches!(result, Err(ErrorHandled::Reported(ValTreeCreationError::NonSupportedType(_)))),
                "{mode:?}: {name} returned {result:?} with {calls} provider calls");
            assert_eq!(calls, 0, "{mode:?}: {name} reached the provider");
        }
    }
    assert_eq!(tcx.dcx.err_count(), 0, "PostAnalysis/Codegen: unexpected constant evaluation diagnostic");

    let (prog, tcx) = program(SRC);
    let body = tcx.typeck(&prog, named(&prog, "def_opaque"));
    assert!(body.errors.is_empty(), "ErasedNotCoherence rerun: defining body: {:?}", body.errors);
    let ty = opaque_ty(&prog, &tcx);
    let alias = feed_anon(&prog, &tcx, ty);
    assert!(alias.args.is_empty(), "ErasedNotCoherence rerun: only the fed type carries the opaque");
    let (certainty, kind) = project(&prog, &tcx, TypingMode::PostAnalysis, alias);
    assert!(certainty.is_yes(), "ErasedNotCoherence rerun: {certainty:?}");
    let ConstKind::Value(value) = kind else { panic!("ErasedNotCoherence rerun: expected a value, got {kind:?}") };
    assert_eq!(value.ty, ty, "ErasedNotCoherence rerun: preserve the fed type");
    assert_eq!(value.valtree.try_to_leaf().expect("ErasedNotCoherence rerun: scalar").to_bits(1), 1,
        "ErasedNotCoherence rerun: fold the revealed bool");
}

// Folding keeps the declared integer width and signedness.
#[test]
fn arch_n01_evaluator_wide_literal_control() {
    let (prog, tcx) = program(br#"#![no_std]
        const WIDE: u128 = 170141183460469231731687303715884105728u128;
    "#);
    let value = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), named(&prog, "WIDE"), &[]);
    assert_eq!(leaf(value, 16), Ok(1u128 << 127));
}

#[test]
fn arch_n01_evaluator_unsigned_division_preserves_value() {
    let (prog, tcx) = program(br#"#![no_std]
        const HALF: u128 = 170141183460469231731687303715884105728u128 / 2u128;
    "#);
    let value = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), named(&prog, "HALF"), &[]);
    assert_eq!(leaf(value, 16), Ok(1u128 << 126), "constant folding must preserve unsigned arithmetic");
}

#[test]
fn round34_mcg_anon_const_has_no_parent_generics() {
    use crate::consts::ConstKind;
    use crate::types::TyKind;
    let (mut prog, tcx) = program(br#"#![no_std]
        struct Buffer<'a, T, const N: usize> { value: &'a T, bytes: [u8; N + 1] }
    "#);
    prog.resolve_imports();
    assert!(prog.errors.iter().any(|e| e.contains("generic parameters may not be used in const operations")), "{:?}", prog.errors);
    let adt = &tcx.adts[&named(&prog, "Buffer")];
    let TyKind::Array(_, len) = tcx.tys.kind(adt.variants[0].fields[1].ty) else { panic!() };
    let ConstKind::Alias(_, alias) = tcx.tys.const_kind(*len) else { panic!() };
    assert!(alias.args.is_empty());
    let def = alias.kind.def_id();
    assert!(tcx.generic_indices_of(&prog, def).types_consts.is_empty());
    assert!(tcx.generic_indices_of(&prog, def).lifetimes.is_empty());
    assert!(tcx.clauses_of(&prog, def).is_empty());
}

#[test]
fn round34_unused_const_default_is_checked() {
    let (mut prog, tcx) = program(br#"#![no_std]
        struct BadDefault<const N: u8 = "bad">;
    "#);
    prog.resolve_imports();
    tcx.check_signature_errors(&prog, 0);
    let roots = crate::borrowck::body::signature_anon_consts(&prog, &tcx, 0);
    assert_eq!(roots.len(), 1, "default's body was not lowered");
    assert!(!tcx.typeck(&prog, roots[0]).errors.is_empty());
}

#[test]
fn round8_provider_reports_errors_and_evaluates_assoc_const() {
    let (prog, tcx) = program(br#"#![no_std]
        struct S;
        impl S { const COUNT: usize = 40; }
        const BAD: usize = 1 / 0;
        const BOOLEAN: bool = true;
        const CHAR: char = 'a';
    "#);
    let env = TypingEnv::fully_monomorphized(&prog);
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "COUNT"), &[]), 8), Ok(40));
    assert!(matches!(tcx.const_eval_resolve(&prog, env, named(&prog, "BAD"), &[]), Err(ErrorHandled::Reported(_))));
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "BOOLEAN"), &[]), 1), Ok(1));
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "CHAR"), &[]), 4), Ok(97));
}

#[test]
fn round8_unused_generic_argument_does_not_make_value_ambiguous() {
    use crate::consts::ConstKind;
    let (prog, tcx) = program(br#"#![no_std]
        const N: usize = 7;
        const VALUE: usize = N + 1;
        struct S<const N: usize> { field: [u8; VALUE] }
    "#);
    let TyKind::Array(_, len) = tcx.tys.kind(tcx.adts[&named(&prog, "S")].variants[0].fields[0].ty) else { panic!() };
    let ConstKind::Alias(_, alias) = tcx.tys.const_kind(*len) else { panic!() };
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), alias.kind.def_id(), tcx.tys.list(alias.args)), 8), Ok(8));
}

#[test]
fn round31_array_length_uses_const_query() {
    use crate::consts::ConstKind;
    let (prog, tcx) = program(br#"#![no_std]
        const LIMBS: usize = 40;
        struct Big { base: [u32; LIMBS] }
    "#);
    let TyKind::Array(_, len) = tcx.tys.kind(tcx.adts[&named(&prog, "Big")].variants[0].fields[0].ty) else { panic!() };
    let ConstKind::Alias(_, alias) = tcx.tys.const_kind(*len) else { panic!() };
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), alias.kind.def_id(), tcx.tys.list(alias.args)), 8), Ok(40));
}

#[test]
fn round15_anon_const_expected_type_reaches_evaluation_and_solver() {
    use relax_front::def_collector::NodeId;
    use crate::consts::{ConstKind, IsRigid};
    use crate::next_solver::{AliasTerm, Goal, ParamEnvId, Predicate, PredicateKind, ClauseKind, ProjectionClause, Term};
    let (prog,tcx) = program(b"struct S<const B: bool>; fn owner() { let _: S<{true}>; }");
    let def = named(&prog,"owner");
    let (file,expr) = prog.def_nodes().find_map(|(_, (file,node))| match node { NodeId::AnonConst(e) => Some((file,e)), _ => None }).unwrap();
    let env = tcx.item_env(&prog,def);
    let ct = tcx.lower_const_arg(&prog,file,&env,expr,tcx.tys.bool_);
    let ConstKind::Alias(IsRigid::No,alias) = tcx.tys.const_kind(ct) else { panic!("anonymous body must remain unevaluated") };
    assert_eq!(tcx.type_of(&prog,alias.kind.def_id()).unwrap(),tcx.tys.bool_);
    assert_eq!(leaf(tcx.const_eval_resolve(&prog,TypingEnv::fully_monomorphized(&prog),alias.kind.def_id(),tcx.tys.list(alias.args)),1),Ok(1));
    let infcx = crate::infer::InferCtxt::new(&tcx,crate::tcx::TypingMode::PostAnalysis, Default::default());
    let result = infcx.next_const_var();
    assert!(infcx.evaluate_root_goal(&prog,Goal { param_env: ParamEnvId::EMPTY, predicate: Predicate::dummy(PredicateKind::Clause(ClauseKind::Projection(ProjectionClause { projection_term: AliasTerm::from_const(alias),term: Term::Const(result) }))) },None).unwrap().certainty.is_yes());
    let ConstKind::Value(value) = tcx.tys.const_kind(infcx.shallow_resolve_const(result)) else { panic!() };
    assert_eq!(value.ty,tcx.tys.bool_);
}

#[test]
fn round30_fold_checked_scalar_operations() {
    let (prog, tcx) = program(br#"#![no_std]
        const ADD: u8 = 255u8 + 1u8;
        const SUB: u8 = 0u8 - 1u8;
        const MUL: i8 = 64i8 * 2i8;
        const SHIFT: u8 = 1u8 << 8u8;
        const REM: i8 = -128i8 % -1i8;
        const GOOD: i8 = -128i8;
        const BOOL: bool = !true;
        const WIDE: u128 = 170141183460469231731687303715884105728u128 / 2u128;
        const BAD_WIDE: u128 = 170141183460469231731687303715884105728u128 * 2u128;
    "#);
    let env = TypingEnv::fully_monomorphized(&prog);
    for name in ["ADD", "SUB", "MUL", "SHIFT", "REM", "BAD_WIDE"] {
        assert!(matches!(tcx.const_eval_resolve(&prog, env, named(&prog, name), &[]), Err(ErrorHandled::Reported(_))), "{name}");
    }
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "GOOD"), &[]), 1), Ok(128));
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "BOOL"), &[]), 1), Ok(0));
    assert_eq!(leaf(tcx.const_eval_resolve(&prog, env, named(&prog, "WIDE"), &[]), 16), Ok(1u128 << 126));
}

#[test]
fn round31_discriminants_query_explicit_relative_signed_and_wide() {
    use crate::tcx::VariantDiscr;
    let (prog, tcx) = program(br#"#![no_std]
        #[repr(i8)] enum Signed { A = -2, B, C = 126, D }
        #[repr(u128)] enum Wide { A = 340282366920938463463374607431768211454u128, B }
        #[repr(i128)] enum SignedWide { A = -170141183460469231731687303715884105728i128, B }
    "#);
    let signed = &tcx.adts[&named(&prog, "Signed")];
    assert!(matches!(signed.variants[0].discr, VariantDiscr::Explicit(_)));
    assert_eq!(signed.variants[1].discr, VariantDiscr::Relative(1));
    assert_eq!(signed.variants[3].discr, VariantDiscr::Relative(1));
    assert_eq!(signed.discriminants(&tcx, &prog).iter().map(|(_,d)| d.signed_value()).collect::<Vec<_>>(), vec![-2, -1, 126, 127]);
    for (i, d) in signed.discriminants(&tcx, &prog) { assert_eq!(signed.discriminant_for_variant(&tcx, &prog, i), Some(d)); }
    assert!(signed.check_discriminants(&tcx, &prog).is_empty());
    let wide = &tcx.adts[&named(&prog, "Wide")];
    assert_eq!(wide.discriminant_for_variant(&tcx, &prog, 1).unwrap().val, u128::MAX);
    assert!(wide.check_discriminants(&tcx, &prog).is_empty());
    let signed_wide = &tcx.adts[&named(&prog, "SignedWide")];
    assert_eq!(signed_wide.discriminant_for_variant(&tcx, &prog, 1).unwrap().signed_value(), i128::MIN + 1);
}

#[test]
fn round31_discriminant_errors_preserve_recovery_and_diagnostics() {
    let (prog, tcx) = program(br#"#![no_std]
        #[repr(u8)] enum Overflow { A = 255, B }
        #[repr(i8)] enum Signed { A = 127, B }
        #[repr(u8)] enum Duplicate { A = 2, B = 2, C = 2 }
        #[repr(u8)] enum Eval { A = 255u8 + 1u8, B }
        #[repr(u8)] enum Reset { A = 255, B = 4, C }
    "#);
    for name in ["Overflow", "Signed"] {
        let errors = tcx.adts[&named(&prog, name)].check_discriminants(&tcx, &prog);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("E0370"));
    }
    let errors = tcx.adts[&named(&prog, "Duplicate")].check_discriminants(&tcx, &prog);
    assert_eq!(errors.len(), 1); assert!(errors[0].contains("E0081"));
    let adt = &tcx.adts[&named(&prog, "Eval")];
    assert!(adt.check_discriminants(&tcx, &prog)[0].contains("E0080"));
    assert_eq!(adt.discriminant_for_variant(&tcx, &prog, 1).unwrap().val, 1);
    assert!(tcx.adts[&named(&prog, "Reset")].check_discriminants(&tcx, &prog).is_empty());
}

// rustc's load_mir: a constant whose body has type errors is not evaluated. Its body's errors are
// the report: no E0080 joins them (which thread ran the evaluation used to decide that).
#[test]
fn tainted_body_is_not_evaluated() {
    let dir = std::env::temp_dir().join(format!("relax-const-tainted-{}-{}", std::process::id(), crate::unique_test_suffix()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, br#"#![no_std]
        const fn one() -> u8 { 1 }
        const BAD: usize = one();
    "#).unwrap();
    let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
    prog.load_crate("const_tainted", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&prog.session, &[]), Vec::new()).unwrap();
    // a checked crate: the check reports its bodies' errors
    for c in prog.crates.iter_mut() { c.validate = true; }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert!(tcx.typeck(&prog, named(&prog, "BAD")).errors.iter().any(|e| e.contains("E0308")));
    let reported = tcx.dcx.err_count();
    let value = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), named(&prog, "BAD"), &[]);
    assert_eq!(value, Err(ErrorHandled::Reported(crate::const_eval::ValTreeCreationError::Tainted)));
    assert_eq!(tcx.dcx.err_count(), reported, "the evaluation reports nothing of its own");
}

/// An anonymous constant typed before anything lowered its holder: a warm `makepad run` takes the
/// holder's code and the constant's from the disk cache, and then the checker types the constant
/// (gandalf after a relaunch: once a panic, "anonymous const type of `..` (its holder never fed
/// it)", a static's array length). The holder is lowered then: a static's declared type, a fn's
/// signature, the body whose path holds a const argument.
#[test]
fn an_anonymous_constant_typed_before_its_holder_is_lowered() {
    use crate::def_collector::NodeId;
    use crate::program::DefKind;
    let src = br#"#![no_std]
        pub const fn len(n: usize) -> usize { n + 1 }
        pub fn take<const N: usize>() -> usize { N }
        pub static S: [u8; len(3)] = [7; 4];
        pub fn sig() -> [u8; len(2)] { [1; 3] }
        pub fn body() -> usize { take::<{ len(5) }>() }
    "#;
    for holder in ["S", "sig", "body"] {
        let (prog, tcx) = program(src);
        let owner = named(&prog, holder);
        // its constant that calls `len` (the repeat counts are literals of the bodies)
        let consts: Vec<DefId> = prog.def_nodes()
            .filter(|(d, (_, n))| matches!(n, NodeId::AnonConst(_)) && prog.def(*d).kind == DefKind::AnonConst
                && !prog.is_repeat_expr_count(*d) && crate::borrowck::body::root_owner(&prog, *d) == owner)
            .map(|(d, _)| d).collect();
        assert_eq!(consts.len(), 1, "{holder}: {consts:?}");
        let body = tcx.typeck(&prog, consts[0]);
        assert!(body.errors.is_empty(), "{holder}: {:?}", body.errors);
        assert_eq!(tcx.const_ty(&prog, consts[0]), Some(tcx.tys.usize_), "{holder}: the type its holder gives it");
    }
}

// A constant whose paths carry user types (`W::K`, `P::<u32> { .. }`, `id::<u32>`) keeps their
// indices in its MIR after borrowck's cleanup clears the annotations, as rustc's does: the shape
// the interpreter evaluates (ctfe_shape) still takes the body.
#[test]
fn a_constant_whose_paths_carry_user_types_is_evaluated() {
    use crate::const_eval::interp::{check_item, Outcome};
    let (prog, tcx) = program(br#"#![no_std]
        pub struct W;
        impl W { pub const K: u32 = 5; }
        pub struct P<T> { pub x: T }
        pub const fn id<T>(t: T) -> T { t }
        pub const A: u32 = W::K + <W>::K;
        pub const B: u32 = P::<u32> { x: 7 }.x;
        pub const C: u32 = id::<u32>(3);
    "#);
    for name in ["A", "B", "C"] {
        let checked = check_item(&prog, &tcx, named(&prog, name));
        assert!(matches!(checked.outcome, Outcome::Ok), "{name}: {:?}", checked.outcome);
    }
}

// A loop's locals reuse the allocations of their ended iterations when no pointer reached them;
// one a pointer reached stays ended, so reading it through that pointer is still UB.
#[test]
fn loop_locals_reuse_storage_and_a_dead_one_stays_dangling() {
    use crate::const_eval::interp::{check_item, integer_bytes, Outcome};
    let (prog, tcx) = program(br#"#![no_std]
        pub const SUM: u32 = { let mut s = 0; let mut i = 0; while i < 50 { let t = i * 2; let u = t + 1; s += u; i += 1; } s };
        pub const REFS: u32 = { let mut s = 0; let mut i = 0; while i < 50 { let t = i; let r = &t; s += *r; i += 1; } s };
        pub const DEAD: u32 = { let first = 0u32; let mut p: *const u32 = &first; let mut i = 0; while i < 2 { let t = 7 + i; if i == 0 { p = &t; } i += 1; } unsafe { *p } };
    "#);
    assert_eq!(integer_bytes(&prog, &tcx, named(&prog, "SUM")), Some(2500u32.to_le_bytes().to_vec()));
    assert_eq!(integer_bytes(&prog, &tcx, named(&prog, "REFS")), Some(1225u32.to_le_bytes().to_vec()));
    let checked = check_item(&prog, &tcx, named(&prog, "DEAD"));
    assert!(matches!(&checked.outcome, Outcome::Error(_, m) if m.contains("E0080") && m.contains("dangling")), "{:?}", checked.outcome);
}
