use super::*;
use crate::consts::ValTree;

fn program(source: &[u8]) -> (Program, Tcx) { program_over(source, false) }
fn program_over(source: &[u8], core: bool) -> (Program, Tcx) {
    let dir = std::env::temp_dir().join(format!("relax-const-query-{}-{}", std::process::id(), crate::unique_test_suffix()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("lib.rs");
    std::fs::write(&path, source).unwrap();
    let mut prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
    let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
    let deps = if core { let c = prog.load_crate("core", concat!(env!("CARGO_MANIFEST_DIR"), "/../compiler/std/core/lib.rs"), 2021, cfg.clone(), Vec::new()).unwrap(); vec![(prog.syms.intern("core"), c)] } else { Vec::new() };
    prog.load_crate("const_query", path.to_str().unwrap(), 2021, cfg, deps).unwrap();
    if core { prog.prelude_crate = Some(0); prog.resolve_imports(); assert!(prog.errors.is_empty(), "{:?}", prog.errors); }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    (prog, tcx)
}
fn named(prog: &Program, name: &str) -> DefId {
    // (the source's crate, loaded after core)
    let krate = prog.crates.len() as u32 - 1;
    for i in 0..prog.defs.len() { let d = DefId(i as u32); if prog.def(d).krate == krate && prog.name(d) == name { return d; } }
    panic!("missing {name}")
}
fn leaf(tcx: &Tcx, result: Result<ValTree, ErrorHandled>, size: u8) -> Result<u128, ErrorHandled> {
    result.map(|value| value.try_to_leaf(&tcx.tys).expect("expected scalar valtree").to_bits(size))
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, ok, &[]), 1), Ok(1), "OK_ALIAS");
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
        let result = leaf(&tcx, tcx.const_eval_resolve(&prog, env, def, &[]), 1);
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
    assert_eq!(value.valtree.try_to_leaf(&tcx.tys).expect("ErasedNotCoherence rerun: scalar").to_bits(1), 1,
        "ErasedNotCoherence rerun: fold the revealed bool");
}

// Folding keeps the declared integer width and signedness.
#[test]
fn arch_n01_evaluator_wide_literal_control() {
    let (prog, tcx) = program(br#"#![no_std]
        const WIDE: u128 = 170141183460469231731687303715884105728u128;
    "#);
    let value = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), named(&prog, "WIDE"), &[]);
    assert_eq!(leaf(&tcx, value, 16), Ok(1u128 << 127));
}

#[test]
fn arch_n01_evaluator_unsigned_division_preserves_value() {
    let (prog, tcx) = program(br#"#![no_std]
        const HALF: u128 = 170141183460469231731687303715884105728u128 / 2u128;
    "#);
    let value = tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), named(&prog, "HALF"), &[]);
    assert_eq!(leaf(&tcx, value, 16), Ok(1u128 << 126), "constant folding must preserve unsigned arithmetic");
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "COUNT"), &[]), 8), Ok(40));
    assert!(matches!(tcx.const_eval_resolve(&prog, env, named(&prog, "BAD"), &[]), Err(ErrorHandled::Reported(_))));
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "BOOLEAN"), &[]), 1), Ok(1));
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "CHAR"), &[]), 4), Ok(97));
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), alias.kind.def_id(), tcx.tys.list(alias.args)), 8), Ok(8));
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, TypingEnv::fully_monomorphized(&prog), alias.kind.def_id(), tcx.tys.list(alias.args)), 8), Ok(40));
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog,TypingEnv::fully_monomorphized(&prog),alias.kind.def_id(),tcx.tys.list(alias.args)),1),Ok(1));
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
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "GOOD"), &[]), 1), Ok(128));
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "BOOL"), &[]), 1), Ok(0));
    assert_eq!(leaf(&tcx, tcx.const_eval_resolve(&prog, env, named(&prog, "WIDE"), &[]), 16), Ok(1u128 << 126));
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
    use crate::const_eval::interp::{check_item, Outcome};
    let (prog, tcx) = program(br#"#![no_std]
        pub const SUM: u32 = { let mut s = 0; let mut i = 0; while i < 50 { let t = i * 2; let u = t + 1; s += u; i += 1; } s };
        pub const REFS: u32 = { let mut s = 0; let mut i = 0; while i < 50 { let t = i; let r = &t; s += *r; i += 1; } s };
        pub const DEAD: u32 = { let first = 0u32; let mut p: *const u32 = &first; let mut i = 0; while i < 2 { let t = 7 + i; if i == 0 { p = &t; } i += 1; } unsafe { *p } };
    "#);
    assert_eq!(exported(&prog, &tcx, "SUM").unwrap().allocs[0].bytes, 2500u32.to_le_bytes());
    assert_eq!(exported(&prog, &tcx, "REFS").unwrap().allocs[0].bytes, 1225u32.to_le_bytes());
    let checked = check_item(&prog, &tcx, named(&prog, "DEAD"));
    assert!(matches!(&checked.outcome, Outcome::Error(_, m) if m.contains("E0080") && m.contains("dangling")), "{:?}", checked.outcome);
}

fn exported(prog: &Program, tcx: &Tcx, name: &str) -> Result<interp::ExportedValue, String> {
    interp::export_item(prog, tcx, &crate::layout::Layouts::new(), named(prog, name), &[])
}

// An initializer that borrows a local mutably or by raw pointer: its final bytes, and each pointer
// in them by what it points to.
#[test]
fn a_value_is_exported_with_its_pointers() {
    use interp::ExportTarget::{Alloc, Function, Static};
    let (prog, tcx) = program_over(br#"#![no_std]
        use core::mem::{ManuallyDrop, MaybeUninit};
        pub struct Sum(u32, u32);
        impl Sum { const fn add(&mut self, x: u32) { self.0 += x; let n = &raw mut self.1; unsafe { *n += 1; } } }
        pub const METHOD: Sum = { let mut s = Sum(0, 0); s.add(40); s.add(2); s };
        pub const ZEROED: MaybeUninit<[u16; 2]> = MaybeUninit::zeroed();
        pub const INNER: u32 = ManuallyDrop::into_inner(ManuallyDrop::new(7));
        pub const RADIX: u64 = match u64::from_str_radix("fedcba9876543210", 16) { Ok(n) => n, Err(_) => panic!("not a number") };

        const fn inline<T, const N: usize>() -> usize { const { core::mem::size_of::<T>() * 10 + N } }
        pub const INLINE: usize = inline::<u16, 3>();

        pub fn id<T>(t: T) -> T { t }
        pub static N: u32 = 7;
        #[repr(C)] pub struct Row { text: &'static str, run: fn(u8) -> u8, to: &'static u32, last: *const u8, next: Option<&'static Row> }
        const fn row(next: Option<&'static Row>) -> Row {
            let mut r = Row { text: "ab", run: id::<u8>, to: &N, last: core::ptr::null(), next: None };
            let at = &mut r;
            at.last = unsafe { at.text.as_ptr().add(1) };
            at.next = next;
            r
        }
        pub static ROW: Row = row(Some({ const END: Row = row(None); &END }));
        pub struct Link(&'static Link);
        pub static A: Link = Link(&B);
        pub static B: Link = Link(&A);
        pub static mut BUFFER: &mut [u8] = &mut [1, 2, 3];
        pub const DEAD: *const u32 = { let p; { let x = 3; p = &raw const x; } p };
    "#, true);
    for (name, bytes) in [("METHOD", vec![42, 0, 0, 0, 2, 0, 0, 0]), ("ZEROED", vec![0; 4]), ("INNER", vec![7, 0, 0, 0]), ("RADIX", 0xfedc_ba98_7654_3210u64.to_le_bytes().to_vec()), ("INLINE", 23u64.to_le_bytes().to_vec())] {
        let value = exported(&prog, &tcx, name).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((value.allocs.len(), &value.allocs[0].bytes, value.allocs[0].relocs.len()), (1, &bytes, 0), "{name}");
    }
    let value = exported(&prog, &tcx, "ROW").unwrap();
    let relocs = |i: u32| value.allocs[i as usize].relocs.iter().map(|r| (r.offset, r.addend, r.target)).collect::<Vec<_>>();
    let [(0, 0, Alloc(text)), (16, 0, Function(run)), (24, 0, Static(n)), (32, 1, Alloc(last)), (40, 0, Alloc(end))] = relocs(0)[..] else { panic!("{:?}", relocs(0)) };
    assert_eq!((prog.name(n), last, &value.allocs[text as usize].bytes[..], value.allocs[0].bytes[8]), ("N", text, &b"ab"[..], 2));
    assert!(matches!(*tcx.tys.kind(run), TyKind::FnDef(d, args, _) if prog.name(d) == "id" && tcx.tys.list(args) == [tcx.tys.u8_]));
    assert_eq!((relocs(end).len(), value.allocs[end as usize].mutable), (4, false));
    for name in ["row", "END", "ROW"] { assert!(value.bodies.iter().any(|(d, _)| prog.name(*d) == name), "{name}"); }

    assert_eq!(exported(&prog, &tcx, "A").unwrap().allocs[0].relocs[0].target, Static(named(&prog, "B")));
    let buffer = exported(&prog, &tcx, "BUFFER").unwrap();
    assert_eq!((&buffer.allocs[1].bytes[..], buffer.allocs[1].mutable), (&[1, 2, 3][..], true));
    assert!(exported(&prog, &tcx, "DEAD").unwrap_err().contains("dangling pointer"));
}

// A reference to a static whose declared array length is an expression: the static is as large as
// that length says, and a slice past its end is still dangling.
#[test]
fn a_static_with_a_computed_length_is_borrowed_whole() {
    use interp::{check_item, Outcome};
    // evaluates the length, as the compiler's provider does
    fn evaluate(context: usize, _: TypingEnv, def: DefId, _: &[GenericArg]) -> EvalToValTreeResult {
        // SAFETY: the test's locals, which outlive every query on the Tcx.
        let (prog, tcx) = unsafe { let (prog, tcx) = *(context as *const (*const Program, *const Tcx)); (&*prog, &*tcx) };
        let value = interp::export_item(prog, tcx, &crate::layout::Layouts::new(), def, &[]).map_err(|_| evaluation_error())?;
        let len = u64::from_le_bytes(value.allocs[0].bytes[..].try_into().unwrap());
        Ok(ValTree::from_scalar_int(&tcx.tys, crate::consts::ScalarInt::try_from_uint(len.into(), 8).unwrap()))
    }
    let (prog, mut tcx) = program_over(br#"#![no_std]
        #[repr(C)] pub struct Meta { name: &'static str, hash: u64 }
        const NAMES: [&str; 2] = ["one", "two"];
        pub static PROVIDED: [Meta; NAMES.len()] = [Meta { name: NAMES[0], hash: 1 }, Meta { name: NAMES[1], hash: 2 }];
        #[repr(C)] pub struct Identity { version: u32, crates: &'static [Meta] }
        pub static IDENTITY: Identity = Identity { version: 1, crates: &PROVIDED };
        pub static HASH: u64 = PROVIDED[1].hash;
        pub static PAST: &[Meta] = unsafe { core::slice::from_raw_parts(&raw const PROVIDED as *const Meta, 3) };
        const fn tens<const N: usize>() -> usize { const { N * 10 } }
        pub const ALIAS: usize = tens::<{ 1 + 2 }>();
    "#, true);
    let context: (*const Program, *const Tcx) = (&prog, &raw const tcx);
    tcx.const_eval_provider = Some(ConstEvalProvider { context: &raw const context as usize, evaluate });
    for name in ["PROVIDED", "IDENTITY", "HASH"] {
        let checked = check_item(&prog, &tcx, named(&prog, name));
        assert!(matches!(checked.outcome, Outcome::Ok), "{name}: {:?}", checked.outcome);
    }
    let value = exported(&prog, &tcx, "IDENTITY").unwrap();
    assert_eq!(value.allocs.len(), 1);
    assert_eq!(value.allocs[0].bytes, [1u64.to_le_bytes(), [0; 8], 2u64.to_le_bytes()].concat());
    assert_eq!(value.allocs[0].relocs, [interp::ExportedReloc { offset: 8, addend: 0, target: interp::ExportTarget::Static(named(&prog, "PROVIDED")) }]);
    assert_eq!(exported(&prog, &tcx, "HASH").unwrap().allocs[0].bytes, 2u64.to_le_bytes());
    assert_eq!(exported(&prog, &tcx, "ALIAS").unwrap().allocs[0].bytes, 30u64.to_le_bytes());
    let checked = check_item(&prog, &tcx, named(&prog, "PAST"));
    assert!(matches!(&checked.outcome, Outcome::Error(_, m) if m.contains("going beyond the bounds of its allocation")), "{:?}", checked.outcome);
    assert!(exported(&prog, &tcx, "PAST").unwrap_err().contains("going beyond the bounds of its allocation"));
}

// A value with a part the checks reject has no export, whatever stands before that part.
#[test]
fn every_part_of_an_exported_value_is_checked() {
    use interp::{check_item, Outcome};
    let (prog, tcx) = program_over(br#"#![no_std] #![feature(never_type)]
        use core::mem::{transmute, zeroed, MaybeUninit};
        use core::num::NonZeroU8;
        use core::ptr::NonNull;
        #[repr(C)] pub struct Pair { n: NonZeroU8, ok: bool }
        pub const PAIR: Pair = unsafe { transmute([1u8, 1u8]) };
        pub const ZERO: Pair = unsafe { transmute([0u8, 1u8]) };
        pub const SIBLING: Pair = unsafe { transmute([1u8, 2u8]) };
        pub const NONNULL: (NonNull<u8>, NonNull<[u8]>, bool) = (NonNull::dangling(), NonNull::slice_from_raw_parts(NonNull::dangling(), 2), true);
        pub const POINTED: NonNull<u8> = unsafe { NonNull::new_unchecked(&raw const *&7u8 as *mut u8) };
        pub const NULL: NonNull<u8> = unsafe { transmute(0usize) };
        pub const MAYBE_NULL: NonNull<u8> = unsafe { transmute((&raw const *&7u8).wrapping_add(2)) };

        // (a box is a part the interpreter has no check for)
        #[repr(C)] pub struct Boxed { b: core::boxed::Box<u8>, ok: bool }
        pub const BOXED: Boxed = unsafe { transmute([8usize, 1]) };
        pub const AFTER_BOX: Boxed = unsafe { transmute([8usize, 2]) };

        pub const HUGE: &[u16] = unsafe { transmute([&raw const *&7u16 as *const u8 as *const (), usize::MAX as *const ()]) };

        pub static mut OWNER: &mut [u8] = &mut [1, 2, 3];
        pub static SHARED: &[u8] = unsafe { &*(*&raw const OWNER) };
        pub static mut STOLEN: &mut [u8] = unsafe { &mut *(*&raw mut OWNER) };

        pub enum Void {}
        pub const VOID: u8 = { let v: MaybeUninit<Void> = MaybeUninit::new(unsafe { zeroed::<Void>() }); let _ = &v; 0 };
        pub const NEVER: u8 = { unsafe { zeroed::<!>() }; 0 };
        pub const MAYBE: MaybeUninit<!> = MaybeUninit::zeroed();
        pub const WORDS: [u16; 2] = unsafe { zeroed() };

        #[repr(C)] pub struct Tail { n: u8, ok: [bool; 2] }
        pub enum Part { Whole { tail: &'static Tail }, Nothing }
        pub const DEEP: (u8, Part) = (0, Part::Whole { tail: unsafe { &*(&raw const *&[1u8, 1, 2] as *const Tail) } });
        pub const FILLED: &[u16] = &[1, 2, 3];
        const EMPTY: MaybeUninit<[u8; 2]> = MaybeUninit::uninit();
        pub const HOLE: &[u8] = unsafe { transmute::<&'static MaybeUninit<[u8; 2]>, &'static [u8; 2]>(&EMPTY) };
    "#, true);
    for name in ["PAIR", "NONNULL", "POINTED", "BOXED", "MAYBE", "WORDS", "FILLED"] {
        exported(&prog, &tcx, name).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    for name in ["PAIR", "NONNULL", "POINTED", "MAYBE", "WORDS", "FILLED"] {
        let checked = check_item(&prog, &tcx, named(&prog, name));
        assert!(matches!(checked.outcome, Outcome::Ok), "{name}: {:?}", checked.outcome);
    }
    for (name, why) in [
        ("ZERO", "at .n, encountered 0, but expected something greater or equal to 1"),
        ("SIBLING", "at .ok, encountered 0x02, but expected a boolean"),
        ("NULL", "encountered 0, but expected something greater or equal to 1"),
        ("MAYBE_NULL", "encountered a maybe-null pointer"),
        ("AFTER_BOX", "at .ok, encountered 0x02, but expected a boolean"),
        ("HUGE", "going beyond the bounds of its allocation"),
        ("VOID", "a value of uninhabited type `"),
        ("NEVER", "a value of the never type `!`"),
        ("DEEP", "at .1.<enum-variant(Whole)>.tail.<deref>.ok[1], encountered 0x02, but expected a boolean"),
        ("HOLE", "at .<deref>[0], encountered uninitialized memory, but expected an integer"),
    ] {
        let error = exported(&prog, &tcx, name).unwrap_err();
        assert!(error.contains("E0080: constructing invalid value") && error.contains(why), "{name}: {error}");
        if name == "AFTER_BOX" { continue; }
        let checked = check_item(&prog, &tcx, named(&prog, name));
        assert!(matches!(&checked.outcome, Outcome::Error(_, m) if m.contains(why)), "{name}: {:?}", checked.outcome);
    }
    // the memory stays OWNER's: a copy of it would be another object
    for name in ["SHARED", "STOLEN"] {
        let error = exported(&prog, &tcx, name).unwrap_err();
        assert!(error.contains("another static's mutable memory"), "{name}: {error}");
    }
}
