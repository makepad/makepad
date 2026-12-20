#![forbid(unsafe_code)]

use makepad_msh_core::{
    parse, needs_continuation, FsProvider, MockFsProvider, MshValue, Session,
    Span, SplashEvalCtx, SplashFrontEnd,
};
use makepad_msh_splash::SplashEngine;
use makepad_script::{AdmissionLimits, EvalLimits};
use std::{path::Path, sync::{Arc, atomic::AtomicBool}};

fn program(engine: &SplashEngine, submission: &str) -> MshValue {
    let checked = parse(submission, Some(engine)).unwrap().program.unwrap();
    engine.eval_program(checked, &SplashEvalCtx::default(), &AtomicBool::new(false)).unwrap()
}

#[test]
fn island_matches_tokens_with_unicode_raw_strings_and_nested_comments() {
    let engine = SplashEngine::new();
    for expr in [
        r##"r#"héllo ) | /*"#"##,
        r#""a \" ) | // \" b""#,
        "/* outer /* nested ) ] */ ) ( */ ([1, 2][0] + 1)",
        "1 + // ) /* text */\n2",
        "{a: [1, (2 + 3)], b: 'ü)'}",
        "/* /* */ */ 3 /* a /* /* */ */ ) */",
    ] {
        let src = format!("echo 🐚 @({expr}) | head");
        let open = src.find('(').unwrap();
        let end = engine.scan_island(&src, open).unwrap();
        assert_eq!(&src[end..], " | head");
        let ast = parse(&src, Some(&engine)).unwrap();
        assert_eq!(ast.pretty(), src);
    }
    assert!(engine.scan_island("é()", 1).is_err());
    assert!(engine.scan_island("([)]", 0).is_err());
    assert!(needs_continuation("echo @(1 /* nested /* */ )", Some(&engine)));
    assert!(needs_continuation("= fn() {", Some(&engine)));
    assert!(needs_continuation("= 1 +", Some(&engine)));
    assert!(needs_continuation("= \"unfinished", Some(&engine)));
    assert_eq!(program(&engine, "= 1 /* outer /* inner */ ) */ + 2"), MshValue::F64(3.));
}

#[test]
fn admit_one_expression_and_no_statements() {
    let engine = SplashEngine::new();
    for text in ["1; 2", "1\n2", "1, 2", "let x = 1", "x = 2", "1 +", "", "2;", "(2]"] {
        let bad = format!("mkdir should_not_exist; echo @({text})");
        assert!(parse(&bad, Some(&engine)).is_err(), "{bad}");
    }
    let text = "ls | where @(size > 1mb)";
    let error = parse(text, Some(&engine)).unwrap_err();
    assert!(error.message.contains("1MiB") && error.message.contains("1MB"));
    assert_eq!(&text[error.span.start..error.span.end], "mb");
    for bad in ["= let if", "= \"é\"; let if", "echo 🐚 @(|x| { \"é\"; let if = 1 })"] {
        let error = parse(bad, Some(&engine)).unwrap_err();
        assert_eq!(error.span.start, bad.rfind("if").unwrap(), "{bad}: {error}");
    }
    let limited = SplashEngine::with_limits(EvalLimits {
        admission: AdmissionLimits { tokens: 4, ..AdmissionLimits::UNLIMITED },
        ..EvalLimits::DOC_FRAME
    });
    let too_large = limited.check_program("1 + 2 + 3").unwrap_err();
    assert!(too_large.message.contains("token"));
}

#[test]
fn literals_and_row_predicates_share_the_same_unit_table() {
    let engine = SplashEngine::new();
    for (unit, bytes) in [
        ("KiB", 1u64 << 10), ("MiB", 1 << 20), ("GiB", 1 << 30), ("TiB", 1 << 40),
        ("kB", 1000), ("MB", 1_000_000), ("GB", 1_000_000_000), ("TB", 1_000_000_000_000),
    ] {
        assert_eq!(program(&engine, &format!("= 1{unit}")), MshValue::F64(bytes as f64));
        let src = format!("ls | where @(size > 1{unit})");
        parse(&src, Some(&engine)).unwrap();
        let span = Span::new(src.find('(').unwrap() + 1, src.len() - 1);
        let expr = engine.check_expression(&src, span).unwrap();
        for n in [bytes, bytes + 1] {
            let row = MshValue::Record(vec![("size".into(), MshValue::U64(n))].into());
            let found = engine.eval_predicate(expr.clone(), &row, &SplashEvalCtx::default(), &AtomicBool::new(false)).unwrap();
            assert_eq!(found, n > bytes, "{src}");
        }
    }
}

#[test]
fn limits_and_cancellation_leave_the_next_program_clean() {
    let engine = SplashEngine::with_limits(EvalLimits::DOC_FRAME.with_instructions(4096));
    let code = parse("= while true {}", Some(&engine)).unwrap().program.unwrap();
    let env = SplashEvalCtx::default();
    let cancel = AtomicBool::new(false);
    for _ in 0..3 {
        let error = engine.eval_program(code.clone(), &env, &cancel).unwrap_err();
        assert!(error.0.contains("instruction"), "{error}");
    }
    let error = engine.eval_program(code, &env, &AtomicBool::new(true)).unwrap_err();
    assert_eq!(error.0, "cancelled");
    assert_eq!(program(&engine, "= let f = |x| x * 2; f(21)"), MshValue::F64(42.));
    assert_eq!(program(&engine, "= 1 | 2"), MshValue::F64(3.));
}

#[test]
fn host_data_is_typed_and_cannot_turn_into_source_or_a_cyclic_result() {
    let engine = SplashEngine::new();
    let input = MshValue::List(vec![
        MshValue::I64(i64::MIN), MshValue::U64(u64::MAX), MshValue::Bool(true), MshValue::Null,
        MshValue::text("\"); while true {}"), MshValue::Bytes(vec![0, 255, 0].into()),
    ].into());
    let mut env = SplashEvalCtx::default();
    env.vars.insert("input".to_owned(), input.clone());
    let code = engine.check_program("{copy: input, calculated: 4 / 2}").unwrap();
    let cancel = AtomicBool::new(false);
    let out = engine.eval_program(code, &env, &cancel).unwrap();
    assert_eq!(out.field("copy").unwrap(), input);
    assert_eq!(out.field("calculated").unwrap(), MshValue::F64(2.));
    let cycle = engine.check_program("let a = []; a.push(a); a").unwrap();
    assert!(engine.eval_program(cycle, &env, &cancel).unwrap_err().0.contains("cyclic"));
}

#[test]
fn where_keeps_entry_identity_through_replay() {
    let fs = Arc::new(MockFsProvider::new());
    fs.add_file("/equal", vec![0; 1 << 20]);
    fs.add_file("/larger", vec![0; (1 << 20) + 1]);
    let expected = fs.path_ref(Path::new("/larger")).unwrap();
    let mut session = Session::new(fs, "/").with_splash(Arc::new(SplashEngine::new()));
    let listing = session.run("ls -l").unwrap();
    assert!(listing.succeeded(), "{}", listing.err);
    let MshValue::Table(entries) = listing.value().unwrap() else { panic!("expected entries") };
    assert_eq!(entries.rows.len(), 2);
    for command in ["$1 | where @(size > 1MiB)", "$last | where @(|r| r.size > 1MiB)"] {
        let block = session.run(command).unwrap();
        assert!(block.succeeded(), "{}", block.err);
        let MshValue::Table(filtered) = block.value().unwrap() else { panic!("expected filtered entries") };
        assert_eq!(filtered.rows, entries.rows[1..]);
        let path = filtered.record(&filtered.rows[0]).field("path").unwrap();
        assert_eq!(path, MshValue::Path(expected.clone()));
    }
    let direct = session.run(r##"@(r#"héllo ) |"#)"##).unwrap();
    assert_eq!(direct.value().unwrap(), MshValue::text("héllo ) |"));
}

#[test]
fn invalid_later_island_never_executes_an_earlier_mutation() {
    let fs = Arc::new(MockFsProvider::new());
    fs.add_file("/kept", b"original");
    let mut session = Session::new(fs.clone(), "/").with_splash(Arc::new(SplashEngine::new()));
    for invalid in ["size > 1mb", "1 +", "let x = 1", "1; 2"] {
        let command = format!("mkdir changed; rm kept; ls | where @({invalid})");
        assert!(session.run(&command).is_err(), "{command}");
        assert!(fs.stat(Path::new("/kept")).is_ok());
        assert!(fs.stat(Path::new("/changed")).is_err());
        assert!(fs.trash_list().unwrap().is_empty());
        assert!(session.history().is_empty());
    }
    let stopped = session.run("= while true {}").unwrap();
    assert!(stopped.sealed && !stopped.succeeded());
    assert!(stopped.err.contains("instruction"), "{}", stopped.err);
    let fresh = session.run("= 6 * 7").unwrap();
    assert_eq!(fresh.value().unwrap(), MshValue::F64(42.));
}
