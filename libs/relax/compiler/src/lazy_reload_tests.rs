use std::sync::Arc;
use crate::program::Program;

#[test]
fn deferred_reexport_signatures() {
    // Forced selection and signature-miss collection are process-global. Each
    // case gets a fresh process, as do the runtime fixtures below.
    const CHILD: &str = "RELAX_REEXPORT_SIGNATURE_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["plain", "partial"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::deferred_reexport_signatures", "--nocapture", "--test-threads=1"])
                .env(CHILD, case)
                .env("RELAX_LAZY_DEFER", "lazy_reexport/child.rs,lazy_reexport/other.rs"));
            assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        return;
    };
    let dir = std::env::temp_dir().join(format!("relax-reexport-signatures-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("lazy_reexport")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname=\"lazy_reexport\"\nversion=\"0.1.0\"\nedition=\"2021\"\n[lib]\npath=\"main.rs\"\n").unwrap();
    let source = include_str!("../tests/lazy_reexport.rs").to_string();
    let child = if case == "plain" { "pub(super) use crate::other::T;\n" }
        else { include_str!("../tests/lazy_reexport/child.rs") };
    std::fs::write(dir.join("lazy_reexport/child.rs"), child).unwrap();
    let other = "lazy_reexport/other.rs";
    std::fs::write(dir.join(other), include_str!("../tests/lazy_reexport/other.rs")).unwrap();
    let root = dir.join("main.rs").to_string_lossy().into_owned();
    std::fs::write(&root, source).unwrap();
    let session = Arc::new(crate::Session::default());
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let mut prog = Program::new(&session);
    prog.preload(vec![crate::preload::PreCrate {
        is_bin: false, harness: false,
        name: "lazy_reexport".into(), root: root.clone(), edition: 2021, cfg: cfg.clone(),
        deps: Vec::new(),  proc_macro: false,
        image_deps: Vec::new(), image_dep_names: Vec::new(),
    }]);
    let krate = prog.load_crate("lazy_reexport", &root, 2021, cfg, Vec::new()).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    assert_eq!(prog.skipped_files.len(), 2);
    // The first miss loads the re-exporting child. The next must still reach the
    // target after the parent's import has found T in the value namespace.
    for suffix in ["lazy_reexport/child.rs", other] {
        crate::program::collect_misses_begin();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let misses = crate::program::collect_misses_take();
        assert!(tcx.errors.iter().any(|e| e.contains("E0425: cannot find type")), "{:?}", tcx.errors);
        let modules = prog.misses_to_load(&misses);
        assert_eq!(modules.len(), 1, "{misses:?}");
        assert!(prog.skipped_files[&modules[0]].0.ends_with(suffix));
        prog.load_deferred_module(modules[0]).unwrap();
    }
    crate::program::collect_misses_begin();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(crate::program::collect_misses_take().is_empty());
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    assert!(prog.skipped_files.is_empty());
    let module = prog.crates[krate as usize].root_mod;
    let name = prog.syms.get("T").unwrap();
    let ty = prog.lookup_in_scope(module, name, true).unwrap();
    assert_eq!(prog.def_path(ty), "lazy_reexport::other::T");
    if case != "plain" {
        let value = prog.lookup_in_scope(module, name, false).unwrap();
        assert_eq!(prog.def_path(value), "lazy_reexport::fallback::T");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// RELAX_LIVE_LOG edit items (relax issue 226): a body that ran before the edit (on its own or
/// inlined into its caller) had code before it, one never called had none -- the edit's own
/// install of it does not count. In a process of its own: its unit tiers up as a session's does,
/// tier-up state is one per process, and the unit it leaves would refuse the next one there (a
/// rerun of this test in a warm test process failed with "a second unit with O3").
#[test]
fn live_edit_first_code_before_patch() {
    isolated_test!(live_edit_first_code_before_patch);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-first-code-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lib.rs").to_string_lossy().into_owned();
    let source = "pub fn called(out: &mut u32) { *out = helper(); }\nfn helper() -> u32 { 11 }\npub fn never(out: &mut u32) { *out = 5; }\n";
    std::fs::write(&path, source).unwrap();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &path, "first_code", false).unwrap();
    let named = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (called, helper, never) = (named("called"), named("helper"), named("never"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(called, vec![]));
        u.entry(id)
    });
    let run = |expected| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected);
    };
    run(11);
    let file = u.prog.def(called).file;
    let edited_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file, path, src: source.replace("11", "12").replace("5;", "6;").into_bytes(),
    }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    assert_eq!(outcome.first_code.len(), outcome.bodies.len(), "every changed body has a snapshot");
    let helper_code = outcome.first_code.iter().find(|(d, _)| *d == helper).expect("helper changed").1;
    let (time, _) = helper_code.expect("helper had code, directly or inlined into called");
    assert!(time > 0 && time <= edited_at, "helper's first code {time} must be in 1..={edited_at}");
    assert_eq!(outcome.first_code.iter().find(|(d, _)| *d == never).expect("never changed").1, None,
        "patch installs must not count as code before the edit");
    run(12);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn gandalf_live_edit_guard_and_reporting() {
    // Unit/runtime and diagnostic sinks are process-global; each guard setting gets a
    // fresh runtime, and the parent observes the actual console and JSON streams.
    const CHILD: &str = "RELAX_GANDALF_GATE_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["app", "framework", "all", "std", "std_all", "lazy"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::gandalf_live_edit_guard_and_reporting", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case).env("RELAX_GANDALF_ALL", if case.ends_with("all") { "1" } else { "0" }));
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case}: {stdout}\n{stderr}");
            if case == "lazy" {
                // D3: without --check-first the patch is installed and the verdict is reported as soon as the
                // background check has it (Gandalf's console line), never as a refusal
                assert!(stderr.lines().any(|l| l.contains("borrow check failed: ") && l.contains("::value at ") && !l.ends_with("(live edit refused)")), "{case}: {stderr}");
                continue;
            }
            let reported = stderr.lines().any(|l| l.starts_with("borrow check failed: ") && l.contains("::value at ") && l.ends_with("(live edit refused)"));
            assert_eq!(reported, !matches!(case, "framework" | "std"), "{case}: {stderr}");
            let diagnostics: Vec<_> = stdout.lines().filter_map(|l| crate::json::parse(l.as_bytes()).ok())
                .filter(|j| j.get("phase").is_some_and(|p| p.str() == "borrowck")).collect();
            assert_eq!(!diagnostics.is_empty(), reported, "{case}: {stdout}");
            for d in diagnostics {
                assert!(d.get("line").unwrap().num() > 0.0);
                assert!(d.get("col").unwrap().num() > 0.0);
                // the event's own diagnostic: its code, owner and the refusal note
                assert!(!d.get("code").unwrap().str().is_empty());
                assert!(d.get("item").unwrap().str().ends_with("::value"));
                assert!(d.get("notes").unwrap().arr().iter().any(|n| n.str().starts_with("live edit refused in ") && n.str().ends_with("::value")));
            }
        }
        return;
    };
    if case != "lazy" { crate::borrowck::lazy::disable_gandalf(); }
    // `makepad run --check-first` refuses a bad live edit synchronously; the default never blocks the patch
    crate::jit::CHECK_FIRST.store(case != "lazy", std::sync::atomic::Ordering::Relaxed);
    crate::diag::enable();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-gandalf-gate-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    let dependency = if case.starts_with("std") { "std" } else { "widgets" };
    std::fs::create_dir_all(dir.join(dependency).join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), format!("[workspace]\nmembers = [\"app\", \"{dependency}\"]\n")).unwrap();
    for name in ["app", dependency] {
        std::fs::write(dir.join(name).join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")).unwrap();
        std::fs::write(dir.join(name).join("src/lib.rs"), "pub fn value(out: &mut u32) { *out = 11; }\n").unwrap();
    }
    let log = dir.join("live.jsonl");
    std::env::set_var("RELAX_LIVE_LOG", &log);
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let framework = dir.join(dependency).join("src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (mut prog, core, app_crate) = crate::load_with_std(&session, &app, "gate_app", false).unwrap();
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let framework_crate = prog.load_crate(dependency, &framework, 2021, cfg, vec![]).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}},{{"pkg_id":"path+file://{}/{dependency}#{dependency}@0.1.0","target":{{"name":"{dependency}","src_path":{}}}}}]}}"#,
        dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app), dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&framework));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    assert_eq!(roots, vec![crate::vfs::normalize_path(&app)]);
    let target = if case == "app" || case == "lazy" { app_crate } else { framework_crate };
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == target && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let path = if case == "app" || case == "lazy" { app } else { framework };
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(def, vec![]));
        u.entry(id)
    });
    let run = |expected| {
        let mut result = 0u32;
        // call_jit returns a recovery status, so observe the function's output via its arg.
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected);
    };
    run(11);
    let old_file = u.prog.def(def).file;
    let bad = b"pub fn value(out: &mut u32) { let mut x = 1u32; let r = &x; x = 2; *out = *r; }\n";
    let console = (case == "lazy").then(|| crate::gandalf_out::Console::start(false, false));
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: old_file, path: path.clone(), src: bad.to_vec() }]) };
    if case == "lazy" {
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert!(!outcome.lines.iter().any(|l| l.starts_with("refused by the borrow checker")));
        // the worker acknowledges a settle request between checks: the second one is answered after the queued check ran
        crate::borrowck::settle().recv().unwrap();
        crate::borrowck::settle().recv().unwrap();
        assert!(console.unwrap().finish() >= 1, "the background check reported the borrow error");
    } else if matches!(case.as_str(), "framework" | "std") {
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert_ne!(u.prog.def(def).file, old_file);
        assert!(!log.exists(), "guarded-out bodies must not emit Gandalf events");
    } else {
        assert_eq!(outcome.rung, crate::reload::Rung::Refuse, "{:?}", outcome.lines);
        assert!(outcome.lines.iter().any(|l| l.starts_with("refused by the borrow checker")));
        assert_eq!(u.prog.def(def).file, old_file);
        run(11); // Refusal kept the installed code running.
        let events = std::fs::read_to_string(&log).unwrap();
        for line in events.lines() {
            let event = crate::json::parse(line.as_bytes()).unwrap();
            assert_eq!(event.get("event").unwrap().str(), "gandalf");
            assert_eq!(event.get("origin").unwrap().str(), "LiveEdit");
            let rendered = event.get("rendered").unwrap().str();
            assert!(outcome.lines.iter().any(|l| l == rendered), "the live log carries the outcome's exact rendering");
        }
    }
    let fixed = unsafe { crate::reload::apply(up, vec![crate::reload::Edit {
        file: u.prog.def(def).file, path, src: b"pub fn value(out: &mut u32) { *out = 23; }\n".to_vec(),
    }]) };
    assert_eq!(fixed.rung, crate::reload::Rung::Patch, "{:?}", fixed.lines);
    run(23);
    // Like settle_tests: process exit owns the runtime worker/executable-memory teardown.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A panic in the background checker stays in that check and is reported; the query it left
/// unfinished is not poisoned, so the app's compile of the same body runs that query itself. If
/// that panics too, it is this compile's own failure with its own message, and the app runs on.
/// (One Windows run: the check of a Drop body panicked, the app's first call of that body failed
/// with `typeck query: Poisoned`, parked, and the run's restart failed.)
#[test]
fn a_background_check_panic_leaves_the_query_to_the_apps_compile() {
    // The checker's worker and its panic counters are process-global: each case has its process.
    const CHILD: &str = "RELAX_CHECK_PANIC_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for (case, panics_in) in [("check", "typeck_panic_probe:gandalf"), ("both", "typeck_panic_probe")] {
            // (its own home: the injected panics are no record for this machine's ledger; the body's
            // name is the panic's only key, and the JIT running this test checks its own fns by it
            // too when its code cache is off: a name no fn of the compiler has, unlike `target`)
            let home = std::env::temp_dir().join(format!("relax-check-panic-home-{}-{case}", std::process::id()));
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::a_background_check_panic_leaves_the_query_to_the_apps_compile", "--nocapture", "--test-threads=1"])
                .env(CHILD, case).env("RELAX_TEST_TYPECK_PANIC", panics_in).env("RELAX_PANIC_PARK", "0").env("MAKEPAD_HOME", &home));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case}: {}\n{stderr}", String::from_utf8_lossy(&output.stdout));
            std::fs::remove_dir_all(&home).unwrap();
            // the check's panic is on the run's log when it happens
            assert!(stderr.contains("thread 'gandalf'") && stderr.contains("forced panic type-checking `typeck_panic_probe`"), "{case}: {stderr}");
        }
        return;
    };
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-check-panic-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"check_panic\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n").unwrap();
    let root = dir.join("lib.rs").to_string_lossy().into_owned();
    std::fs::write(&root, "pub fn typeck_panic_probe(out: &mut u32) { *out = 11; }\npub fn other(out: &mut u32) { *out = 3; }\n").unwrap();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &root, "check_panic", false).unwrap();
    let named = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (target, other) = (named("typeck_panic_probe"), named("other"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(vec![crate::vfs::normalize_path(&root)]);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    // The check gets there first, as discovery does for a body the app has not called yet.
    let (target_entry, other_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let (t, o) = (u.fn_id(crate::jit::FnKey::Inst(target, vec![])), u.fn_id(crate::jit::FnKey::Inst(other, vec![])));
        u.note_first_borrowck(t, None);
        (u.entry(t), u.entry(o))
    });
    let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
    // no wall-clock limit (as lazy_tests): a worker that never delivers hangs the test
    let why = loop {
        match crate::borrowck::lazy::verdict(u.front.checker_id, target, &[], epoch) {
            crate::borrowck::lazy::FnVerdict::Unchecked(why) if why.starts_with("checker failure") => break why,
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    };
    assert!(why.contains("forced panic type-checking `typeck_panic_probe`"), "{why}");
    assert_eq!(crate::borrowck::lazy::PANICS.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(crate::borrowck::lazy::PANIC_NOTES.lock().unwrap()[0].contains("typeck_panic_probe"));
    // devhub's ledger gets it, naming the body and what panicked, with no hot load counted
    let records: Vec<_> = std::fs::read_dir(makepad_remote::hot::outbox()).unwrap().map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap()).collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = makepad_remote::hot::Record::parse(&records[0]).unwrap();
    assert_eq!(record.outcome, makepad_remote::hot::Outcome::CheckerPanic);
    assert_eq!(record.reason, "checker panic in `check_panic::typeck_panic_probe`: RELAX_TEST_TYPECK_PANIC: forced panic type-checking `typeck_panic_probe`");
    assert!(!record.outcome.failure());
    // call_jit returns a recovery status, so the function's output comes back via its argument.
    let call = |entry| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.map(|_| result)
    };
    if case == "check" {
        let result = call(target_entry).unwrap_or_else(|p| panic!("the app's compile of the checked body failed: {}", p.message));
        assert_eq!(result, 11);
    } else {
        let failed = call(target_entry).expect_err("the provider panics on the app's thread as well");
        assert!(failed.message.contains("internal compiler error") && failed.message.contains("forced panic type-checking `typeck_panic_probe`"), "{}", failed.message);
    }
    assert_eq!(call(other_entry).unwrap_or_else(|p| panic!("another body after it: {}", p.message)), 3);
    // Like settle_tests: process exit owns the runtime worker/executable-memory teardown.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V: a patch runs before its verdict as baseline code with `noalias` dropped; a rejected one
/// is never promoted, is reported and reverts; a clean one is promoted with its `noalias` facts, its
/// check queued again when an epoch move drops it. A constant-evaluation twin's first code queues
/// its base's check. A group that waits for its verdict says what it waits on (`live`'s
/// unverified_why), and says nothing once it settles.
#[test]
fn specv_patch_before_verdict() {
    const CHILD: &str = "RELAX_SPECV_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["bad", "clean"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::specv_patch_before_verdict", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case).env("RELAX_GANDALF_ALL", "0"));
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case}: {stdout}\n{stderr}");
            if case == "bad" {
                assert!(stderr.lines().any(|l| l.contains("REVERTED") && l.contains("::value")), "{case}: {stderr}");
            }
        }
        return;
    };
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-specv-{}-{}", case, std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "pub fn value(out: &mut u32) { *out = 11; }\n").unwrap();
    let log = dir.join("live.jsonl");
    std::env::set_var("RELAX_LIVE_LOG", &log);
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "specv_app", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let def = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let (id, entry) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(def, vec![]));
        (id, u.entry(id))
    });
    // a constant-evaluation twin is checked with its base (verdict_owner): the twin's first code
    // queues the base's check, which may have no code of its own (a static's initializer)
    let (checker, first_epoch) = (u.front.checker_id, u.tcx.collect_epoch.load(Ordering::SeqCst));
    let asked = || !matches!(crate::borrowck::lazy::verdict(checker, def, &[], first_epoch), crate::borrowck::lazy::FnVerdict::Unchecked(ref why) if why == "not queued");
    assert!(!asked(), "nothing asked for the check before the twin");
    let twin = crate::owner::call(crate::owner::Class::Program, || u.fn_id(crate::jit::FnKey::Ctfe(id)));
    assert_eq!(u.verdict_owner(twin), Some(def));
    u.note_first_borrowck(twin, None);
    assert!(asked(), "the twin's first code queued its base's check");
    let run = |expected| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected);
    };
    run(11);
    let text: &[u8] = if case == "bad" {
        b"pub fn value(out: &mut u32) { let mut x = 1u32; let r = &x; x = 2; *out = *r; }\n"
    } else {
        b"pub fn value(out: &mut u32) { *out = 23; }\n"
    };
    let old_file = u.prog.def(def).file;
    // (a clean edit's check would end before its build: held, the patch goes in ahead of it)
    if case == "clean" { crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed); }
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file: old_file, path: app.clone(), src: text.to_vec() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    // the patch applied at once, before any verdict: baseline code, no noalias, flagged unverified
    {
        let f = &u.fns[id as usize];
        assert!(f.is_unverified(Ordering::Relaxed), "the patch ran without a clean verdict");
        assert_eq!(f.patch_gen(), outcome.group);
    }
    run(if case == "bad" { 2 } else { 23 });
    // the RIR of the patched body is built on demand (the first run built the code, not necessarily kept RIR)
    unsafe { crate::jit::build_rir(up, id) }.unwrap();
    {
        let r = u.fns[id as usize].meta().rir.as_ref().expect("RIR");
        assert!(r.baseline() && !r.any_marked(relax_backend::rir::NOALIAS) && r.has_withheld(), "unverified: baseline, noalias dropped (baseline {}, noalias {})", r.baseline(), r.noalias().count());
    }
    if case == "bad" {
        assert!(!unsafe { crate::jit::compile_tier1(up, id) }, "no O3 build of a body without a clean verdict");
    }
    let mut undos = vec![outcome.undo.unwrap()];
    let ids = vec![id];
    let mut pending = vec![crate::reload::PendingPatch { group: outcome.group, what: "lib.rs".into(), ids, event_seq: crate::inspect::events::last_seq(), installed: std::time::Instant::now(), asked: Vec::new(), held: Vec::new() }];
    crate::reload::UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
    assert!(!crate::reload::observations_verified());
    // its verdict held: the group waits, and says on what
    crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed);
    crate::reload::settle_verdicts(up, &mut pending, &mut undos);
    let why = crate::reload::unverified_why();
    assert!(pending.len() == 1 && why.starts_with(&format!("lib.rs: patch group {} has run unverified ", outcome.group)) && why.ends_with("its check: verdicts are held (SPEC-V hold)"), "the waiting group says what it waits on: {why}");
    crate::jit::specv_release();
    // the worker acknowledges a settle request between checks: the second one is answered after the queued check ran
    crate::borrowck::settle().recv().unwrap();
    crate::borrowck::settle().recv().unwrap();
    if case == "clean" {
        // the epoch moves on (as a commit or a deferred module's load moves it) after the patch's
        // check was queued or ran: the move drops it and the verdicts of the epoch before, and
        // queues the checks a waiting group wants again in the same step (else the group would
        // wait for a verdict nothing brings: no running code asks for it)
        let epoch = u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        crate::borrowck::lazy::set_ranks(u.front.checker_id, epoch, &[]);
        let v = crate::borrowck::lazy::verdict(u.front.checker_id, def, &[], epoch);
        assert!(!matches!(v, crate::borrowck::lazy::FnVerdict::Unchecked(ref why) if why == "not queued"), "the move queued the group's check again: {v:?}");
    }
    let t0 = std::time::Instant::now();
    while !pending.is_empty() && t0.elapsed().as_secs() < 20 {
        crate::reload::settle_verdicts(up, &mut pending, &mut undos);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(pending.is_empty(), "the verdict arrived");
    assert!(crate::reload::observations_verified());
    assert_eq!(crate::reload::unverified_why(), "", "no group waits: nothing said");
    if case == "bad" {
        assert!(undos.is_empty(), "the failed patch group was rolled back");
        run(11); // the previous code runs again
        assert_eq!(u.fns[id as usize].patch_gen(), 0);
        let events = std::fs::read_to_string(&log).unwrap();
        assert!(events.lines().any(|l| l.contains("patch_reverted") && l.contains("::value")), "{events}");
    } else {
        run(23);
        let flagged = u.fns[id as usize].is_unverified(Ordering::Relaxed);
        assert!(u.refresh_verified(id), "a clean verdict verifies the slot");
        // a clear outside sweep_verdicts goes to the next sweep (what waited for the verdict runs)
        assert!(!flagged || crate::jit::verified_since_sweep(&u, id), "cleared outside a sweep: handed to the next one");
        // promotion: the normal RIR O3 starts from keeps the `&mut` parameter's noalias
        unsafe { crate::jit::build_normal(up, id) }.unwrap();
        let r = u.fns[id as usize].meta().rir.as_ref().expect("RIR");
        assert!(!r.baseline() && r.any_marked(relax_backend::rir::NOALIAS), "verified: promoted with its noalias facts (baseline {}, noalias {})", r.baseline(), r.noalias().count());
    }
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V: an unverified body that breaks the borrow rules (`callee(&mut x, &mut x)`) calls a verified
/// callee compiled with `noalias`: the call goes to the callee's unverified-mode twin, so the result is the
/// machine's (2), not the one the `noalias` code computes (1, as the same call made from verified code
/// shows).
#[test]
fn specv_aliased_call_from_unverified_body() {
    const CHILD: &str = "RELAX_SPECV_ALIAS_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::specv_aliased_call_from_unverified_body", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    // `through_raw` must have its clean verdict before its first run: the checker's whole-app discovery
    // (`--ahead=aot-max`; the levels below aot check only the bodies that ran)
    crate::jit::set_ahead_level(crate::options::AheadLevel::AotMax);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-specv-alias-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let original = "pub fn callee(a: &mut u32, b: &mut u32) -> u32 { *a = 1; *b = 2; *a }\n\
        pub fn through_raw(out: &mut u32) { let mut x = 0u32; let p = &mut x as *mut u32; *out = callee(unsafe { &mut *p }, unsafe { &mut *p }); }\n\
        pub fn value(out: &mut u32) { *out = 11; }\n\
        pub fn early(out: &mut u32) { let mut x = 0u32; let p = &mut x as *mut u32; *out = callee(unsafe { &mut *p }, unsafe { &mut *p }); }\n\
        pub fn value_ptr(out: &mut u32) { *out = 11; }\n\
        pub trait Go { fn go(&self, a: &mut u32, b: &mut u32) -> u32; }\n\
        pub struct S;\n\
        impl Go for S { fn go(&self, a: &mut u32, b: &mut u32) -> u32 { *a = 1; *b = 2; *a } }\n\
        pub fn value_dyn(out: &mut u32) { *out = 11; }\n";
    std::fs::write(dir.join("app/src/lib.rs"), original).unwrap();
    std::env::set_var("RELAX_LIVE_LOG", dir.join("live.jsonl"));
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "specv_alias", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (callee_def, raw_def, value_def, early_def) = (find("callee"), find("through_raw"), find("value"), find("early"));
    let (ptr_def, dyn_def) = (find("value_ptr"), find("value_dyn"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    crate::syms::set_unit(up);
    let ids = crate::owner::call(crate::owner::Class::Program, || {
        let c = u.fn_id(crate::jit::FnKey::Inst(callee_def, vec![]));
        let r = u.fn_id(crate::jit::FnKey::Inst(raw_def, vec![]));
        let v = u.fn_id(crate::jit::FnKey::Inst(value_def, vec![]));
        let e = u.fn_id(crate::jit::FnKey::Inst(early_def, vec![]));
        (c, r, v, u.entry(r), u.entry(v), e, u.entry(e))
    });
    let (callee, raw, value, raw_entry, value_entry, early, early_entry) = ids;
    let (value_ptr, value_dyn) = crate::owner::call(crate::owner::Class::Program, || {
        (u.fn_id(crate::jit::FnKey::Inst(ptr_def, vec![])), u.fn_id(crate::jit::FnKey::Inst(dyn_def, vec![])))
    });
    let (ptr_entry, dyn_entry) = crate::owner::call(crate::owner::Class::Program, || (u.entry(value_ptr), u.entry(value_dyn)));
    let run = |label: &str, entry, expected| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected, "{label}");
    };
    // the checker queues the program at the first compile; wait until the originals are verified.
    // `early` runs before its verdict: unverified code, its aliasing call goes to the twin (2)
    run("value", value_entry, 11);
    run("early", early_entry, 2);
    assert!(u.fns[early as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls()), "the unverified lowering calls the twin");
    let t0 = std::time::Instant::now();
    loop {
        crate::borrowck::settle().recv().unwrap();
        if [callee, raw, value, early, value_ptr, value_dyn].iter().all(|&i| u.verdict_clean(i)) { break; }
        assert!(t0.elapsed().as_secs() < 20, "the originals never got a clean verdict");
    }
    // verified now: its promotion lowers it again, calling `callee` itself (no twin calls left)
    assert!(u.refresh_verified(early));
    unsafe { crate::jit::build_normal(up, early) }.unwrap();
    {
        let r = u.fns[early as usize].meta().rir.as_ref().expect("RIR");
        assert!(!r.plain_calls() && !r.baseline(), "verified: lowered again without twin calls");
        let twin = u.plain_twin_of(callee).expect("the twin of callee");
        assert!(!r.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(r.ops.as_call(i), Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Fn(t), .. }) if t == twin))));
    }
    // verified code: `callee` is compiled with noalias, and a call that aliases (through raw pointers, so
    // the checker accepts it) gets the answer the noalias code computes
    run("raw", raw_entry, 1);
    assert!(!u.fns[callee as usize].is_unverified(Ordering::Relaxed));
    // an unverified body that aliases the same way, safely written (a borrow error)
    let patched = "pub fn callee(a: &mut u32, b: &mut u32) -> u32 { *a = 1; *b = 2; *a }\n\
        pub fn through_raw(out: &mut u32) { let mut x = 0u32; let p = &mut x as *mut u32; *out = callee(unsafe { &mut *p }, unsafe { &mut *p }); }\n\
        pub fn value(out: &mut u32) { let mut x = 0u32; *out = callee(&mut x, &mut x); }\n\
        pub fn value_ptr(out: &mut u32) { let f: fn(&mut u32, &mut u32) -> u32 = std::hint::black_box(callee); let mut x = 0u32; *out = f(&mut x, &mut x); }\n\
        pub trait Go { fn go(&self, a: &mut u32, b: &mut u32) -> u32; }\n\
        pub struct S;\n\
        impl Go for S { fn go(&self, a: &mut u32, b: &mut u32) -> u32 { *a = 1; *b = 2; *a } }\n\
        pub fn value_dyn(out: &mut u32) { let s: &dyn Go = std::hint::black_box(&S); let mut x = 0u32; *out = s.go(&mut x, &mut x); }\n";
    let file = u.prog.def(value_def).file;
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path: app.clone(), src: patched.as_bytes().to_vec() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    assert!(u.fns[value as usize].is_unverified(Ordering::Relaxed));
    run("value", value_entry, 2);
    run("ptr", ptr_entry, 2);
    run("dyn", dyn_entry, 2);
    let twin = u.plain_twin_of(callee).expect("the aliasing call went to the callee's twin");
    assert!(u.fns[twin as usize].is_compiled());
    // the twin tiers up (O3, built without noalias): the aliasing call still gets the machine's answer
    assert!(unsafe { crate::jit::compile_tier1(up, twin) }, "the twin gets O3 code");
    assert!(u.fns[twin as usize].is_o3(Ordering::Relaxed) && u.fns[twin as usize].is_unverified(Ordering::Relaxed));
    run("value", value_entry, 2);
    // ... but the patched body itself, awaiting its verdict, does not
    assert!(!unsafe { crate::jit::compile_tier1(up, value) }, "no O3 build of a patch without its verdict");
    // the verdict rejects the patch: it reverts
    let mut undos = vec![outcome.undo.unwrap()];
    let mut pending = vec![crate::reload::PendingPatch { group: outcome.group, what: "lib.rs".into(), ids: vec![value, value_ptr, value_dyn], event_seq: crate::inspect::events::last_seq(), installed: std::time::Instant::now(), asked: Vec::new(), held: Vec::new() }];
    crate::reload::UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
    let t0 = std::time::Instant::now();
    while !pending.is_empty() && t0.elapsed().as_secs() < 20 {
        crate::reload::settle_verdicts(up, &mut pending, &mut undos);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(pending.is_empty() && undos.is_empty());
    run("value", value_entry, 11);
    run("ptr", ptr_entry, 11);
    run("dyn", dyn_entry, 11);
    // the twin is never promoted
    assert!(u.fns[twin as usize].is_unverified(Ordering::Relaxed));
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V (lane SPECHITCH): a caller that ran as unverified code (its aliasing-prone calls went to
/// the callees' twins) and is rebuilt as verified code once its verdict is clean calls the base
/// slots, which never had code. Before: its next call compiled them lazily on the calling thread
/// (a large app's frame path: ~550 lazy installs in one 70-560 ms frame). Now they run their twins'
/// code until their own builds (background) are installed: no lazy compile on the program thread.
/// The verdicts are held (SPECV_HOLD) so the first run is unverified whatever the checker's speed;
#[test]
fn specv_verified_rebuild_runs_twin_code_not_lazy_compiles() {
    const CHILD: &str = "RELAX_SPECV_BORROW_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["borrow"] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "lazy_reload_tests::specv_verified_rebuild_runs_twin_code_not_lazy_compiles", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case).env("RELAX_GANDALF_ALL", "0");
            let output = crate::test_child::output(&mut cmd);
            assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        return;
    };
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    crate::jit::set_ahead_level(crate::options::AheadLevel::AotMax);
    crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-specv-borrow-{}-{}", case, std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = "#[inline(never)] pub fn leaf(a: &mut u32, b: &u32) -> u32 { *a += *b; *a }\n\
        #[inline(never)] pub fn mid(a: &mut u32, b: &u32) -> u32 { leaf(a, b) + leaf(a, b) }\n\
        pub fn root(out: &mut u32) { let mut x = 1u32; let y = 2u32; *out = mid(&mut x, &y); }\n";
    std::fs::write(dir.join("app/src/lib.rs"), src).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "specv_borrow", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (leaf_def, mid_def, root_def) = (find("leaf"), find("mid"), find("root"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    crate::syms::set_unit(up);
    let (leaf, mid, root, root_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let l = u.fn_id(crate::jit::FnKey::Inst(leaf_def, vec![]));
        let m = u.fn_id(crate::jit::FnKey::Inst(mid_def, vec![]));
        let r = u.fn_id(crate::jit::FnKey::Inst(root_def, vec![]));
        (l, m, r, u.entry(r))
    });
    let run = |label: &str| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, root_entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, 8, "{label}");
    };
    // held verdicts: `root` runs as unverified code, its call goes to mid's twin (and that one's to leaf's)
    run("unverified");
    assert!(u.fns[root as usize].meta().rir.as_ref().is_some_and(|r| r.plain_calls()), "the unverified lowering calls the twin");
    let twin = u.plain_twin_of(mid).expect("mid's twin");
    assert!(u.fns[twin as usize].is_compiled() && !u.fns[mid as usize].is_compiled(), "the twin ran, the base never did");
    // the release: one verdict change for every body
    crate::jit::specv_release();
    let t0 = std::time::Instant::now();
    loop {
        crate::borrowck::settle().recv().unwrap();
        if [leaf, mid, root].iter().all(|&i| u.verdict_clean(i)) { break; }
        assert!(t0.elapsed().as_secs() < 20, "no clean verdicts");
    }
    assert!(u.refresh_verified(root));
    // the verified rebuild (what sweep_verdicts queues: retier at O3), installed: it calls the base slots
    assert!(unsafe { crate::jit::compile_tier1(up, root) }, "root gets verified O3 code");
    {
        let r = u.fns[root as usize].meta().rir.as_ref().expect("RIR");
        assert!(!r.plain_calls(), "verified: lowered again without twin calls");
        assert!(r.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(r.ops.as_call(i), Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Fn(t), .. }) if t == mid))), "it calls mid itself");
    }
    let lazy0 = crate::jit::LAZY_FRONTS.load(Ordering::Relaxed);
    run("verified");
    let lazy = crate::jit::LAZY_FRONTS.load(Ordering::Relaxed) - lazy0;
    assert_eq!(lazy, 0, "no lazy compile on the calling thread: mid runs its twin's code");
    assert!(u.fns[mid as usize].is_borrowed() || u.fns[mid as usize].is_compiled(), "mid borrows its twin's code (or got its own build)");
    // a patch-free rerun stays on code
    run("again");
    assert_eq!(crate::jit::LAZY_FRONTS.load(Ordering::Relaxed) - lazy0, 0);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V: a live patch group's verdict always arrives, and says what it waits on until then. `mid`
/// runs only as its unverified-mode twin (its caller ran before its verdict), and the twin folded
/// const `K`. An edit of `K` builds the twin again, unverified, and not `mid` (it never ran): the
/// group waits for `mid`'s verdict, which no install asked for -- the install of a twin queued
/// nothing (a closure or a constant-evaluation twin queues its owner's check; an unverified-mode
/// twin did not), and the watcher's settle only read verdicts. An app, 11-17: a patch that built
/// 183 fns again ran unverified for good while the checker sat idle with an empty queue.
#[test]
fn specv_a_patched_twin_s_verdict_arrives() {
    const CHILD: &str = "RELAX_SPECV_TWIN_PATCH_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::specv_a_patched_twin_s_verdict_arrives", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-specv-twin-patch-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = "pub const K: u32 = 1;\n\
        #[inline(never)] pub fn leaf(a: &mut u32, b: &u32) -> u32 { *a += *b; *a }\n\
        #[inline(never)] pub fn mid(a: &mut u32, b: &u32) -> u32 { leaf(a, b) + leaf(a, b) + K }\n\
        pub fn root(out: &mut u32) { let mut x = 1u32; let y = 2u32; *out = mid(&mut x, &y); }\n";
    std::fs::write(dir.join("app/src/lib.rs"), src).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "specv_twin_patch", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (mid_def, root_def) = (find("mid"), find("root"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    crate::syms::set_unit(up);
    let (mid, root_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let m = u.fn_id(crate::jit::FnKey::Inst(mid_def, vec![]));
        let r = u.fn_id(crate::jit::FnKey::Inst(root_def, vec![]));
        (m, u.entry(r))
    });
    let run = |label: &str, expected: u32| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, root_entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected, "{label}");
    };
    // held verdicts: root runs as unverified code and calls mid's twin; mid itself never gets code
    run("unverified", 9);
    let twin = u.plain_twin_of(mid).expect("mid's twin");
    assert!(u.fns[twin as usize].is_compiled() && !u.fns[mid as usize].is_compiled(), "mid runs only as its twin");
    // K is edited: its reader, mid's twin, is built again (unverified); mid is not (it never ran)
    let file = u.prog.def(mid_def).file;
    let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path: app.clone(), src: src.replace("K: u32 = 1", "K: u32 = 2").into_bytes() }]) };
    assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
    run("patched", 10);
    let group = outcome.group;
    let ids: Vec<u32> = (0..u.fns.len() as u32).filter(|&i| u.fns[i as usize].patch_gen() == group && u.fns[i as usize].is_unverified(Ordering::Relaxed)).collect();
    assert!(ids.contains(&twin) && !u.fns[mid as usize].is_compiled(), "the group runs mid's twin, and mid has no code: {ids:?}");
    let mut undos = vec![outcome.undo.unwrap()];
    let mut pending = vec![crate::reload::PendingPatch { group, what: "lib.rs".into(), ids, event_seq: crate::inspect::events::last_seq(), installed: std::time::Instant::now(), asked: Vec::new(), held: Vec::new() }];
    crate::reload::UNVERIFIED_PATCHES.fetch_add(1, Ordering::AcqRel);
    // the twin's install asked for mid's check (it is queued, running or done), and it runs while
    // the verdicts are held
    let (checker, epoch) = (u.front.checker_id, u.tcx.collect_epoch.load(Ordering::SeqCst));
    let verdict = || crate::borrowck::lazy::verdict(checker, mid_def, &[], epoch);
    assert!(!matches!(verdict(), crate::borrowck::lazy::FnVerdict::Unchecked(w) if w == "not queued"), "the install of mid's twin queues mid's check");
    let t0 = std::time::Instant::now();
    while verdict() != crate::borrowck::lazy::FnVerdict::Clean {
        assert!(t0.elapsed().as_secs() < 10, "mid is checked: {:?}", verdict());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // the epoch moves on and nothing tells the checker (a newer group's rollback moves it so): mid's
    // verdict is of the epoch before. The watcher's settle asks for the check again. (The move, the
    // release and the first settle are one owner call made while the checker waits for work: no
    // install publishes meanwhile, and no check runs to see the move. A check running then saw it
    // and queued mid's wanted check again itself; the first settle found its verdict in, with no
    // wait to name, the 17:00 full run of 11-19.)
    let t0 = std::time::Instant::now();
    let mut why = String::new();
    while !crate::owner::call(crate::owner::Class::Program, || {
        if !crate::borrowck::lazy::worker_parked() { return false; }
        u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
        crate::jit::specv_release();
        crate::reload::settle_verdicts(up, &mut pending, &mut undos);
        why = crate::reload::unverified_why();
        true
    }) {
        assert!(t0.elapsed().as_secs() < 10, "the checker goes idle: {:?} runs, {} queued", crate::borrowck::lazy::running(), crate::borrowck::lazy::queued());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!pending.is_empty(), "the group waits for mid's check at the new epoch");
    let t0 = std::time::Instant::now();
    while !pending.is_empty() && t0.elapsed().as_secs() < 10 {
        crate::reload::settle_verdicts(up, &mut pending, &mut undos);
        if !pending.is_empty() { why = crate::reload::unverified_why(); }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(pending.is_empty(), "the patched twin's group gets its verdict; it waited on: {why}");
    assert!(why.contains("::mid ("), "while it waits, the group names the check it waits for: {why}");
    assert!(crate::reload::observations_verified());
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// SPEC-V: code lowered before its verdict calls twins. Once the caller's verdict is clean, its
/// cached code may call the twins' bases (built with `noalias`) instead: when it is linked
/// (twin_link_target) and when the startup image is written (build_image), which the next warm
/// launch links as it is. Not when the verdict asks for a run-time disjoint-index check (Relaxed
/// Rust D3): that code has no check, and `pair_call` passes `bump` one element twice when its
/// indices meet. Not from a twin either: its callers may pass it aliased arguments, which it
/// passes on. A clean caller that needs no check (`pair_locals`) does call the base.
#[test]
fn specv_twin_calls_reach_bases_only_from_code_that_needs_no_check() {
    const CHILD: &str = "RELAX_SPECV_D3_LINK_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::specv_twin_calls_reach_bases_only_from_code_that_needs_no_check", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-specv-d3-link-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    // io = [i, j, result]
    let src = "#[inline(never)] pub fn bump(a: &mut usize, b: &mut usize) { *a += 10; *b += 100; }\n\
        #[inline(never)] pub fn mid(a: &mut usize, b: &mut usize) { bump(a, b) }\n\
        pub fn pair_call(io: &mut [usize; 3]) {\n    let (i, j) = (io[0], io[1]);\n    let mut v = [1usize, 2, 3];\n    let a = &mut v[i];\n    let b = &mut v[j];\n    bump(a, b);\n    io[2] = v[0] + v[1] + v[2];\n}\n\
        pub fn pair_locals(io: &mut [usize; 3]) { let (mut a, mut b) = (io[0], io[1]); mid(&mut a, &mut b); io[2] = a + b; }\n";
    std::fs::write(dir.join("app/src/lib.rs"), src).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let mut session = crate::Session::default();
    session.options.relaxed = Some("disjoint-index".to_string());
    let session = Arc::new(session);
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "specv_d3_link", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let defs = [find("bump"), find("mid"), find("pair_call"), find("pair_locals")];
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    crate::syms::set_unit(up);
    let ([bump, mid, pair_call, pair_locals], pair_entry, locals_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        let ids = defs.map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        // the bases run only as their twins until the image's compiles below: their checks queued now
        for b in &ids[..2] { u.note_first_borrowck(*b, None); }
        (ids, u.entry(ids[2]), u.entry(ids[3]))
    });
    let run = |entry: u64, i: usize, j: usize| -> usize {
        let mut io = [i, j, 0usize];
        unsafe { crate::jit::call_jit(up, entry, &mut io as *mut [usize; 3] as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        io[2]
    };
    // held verdicts: both callers run as unverified code, calling twins (twin mid calls twin bump)
    assert_eq!(run(pair_entry, 0, 1), 116);
    assert_eq!(run(locals_entry, 1, 2), 113);
    let (twin_bump, twin_mid) = (u.plain_twin_of(bump).expect("bump's twin"), u.plain_twin_of(mid).expect("mid's twin"));
    assert!(u.fns[twin_bump as usize].is_compiled() && u.fns[twin_mid as usize].is_compiled() && !u.fns[bump as usize].is_compiled() && !u.fns[mid as usize].is_compiled(),
        "the unverified callers ran the twins, never the bases");
    crate::jit::specv_release();
    let t0 = std::time::Instant::now();
    loop {
        crate::borrowck::settle().recv().unwrap();
        if [bump, mid, pair_call, pair_locals].iter().all(|&i| u.verdict_clean(i)) { break; }
        let state = |i: u32| match u.verdict_state(i) {
            crate::jit::Verdict::Clean => "clean".to_string(),
            crate::jit::Verdict::Failed(_) => "failed".to_string(),
            crate::jit::Verdict::Pending => "pending".to_string(),
            crate::jit::Verdict::Unverifiable(why) => format!("unverifiable ({why})"),
        };
        assert!(t0.elapsed().as_secs() < 20, "no clean verdicts: bump, mid, pair_call, pair_locals {:?}", [bump, mid, pair_call, pair_locals].map(state));
    }
    assert!(u.disjoint_checks(pair_call).is_some(), "pair_call is accepted with a run-time disjoint-index check");
    assert!(u.disjoint_checks(pair_locals).is_none());
    // the lazy link of the callers' cached code (the bases' entries stored)
    assert_eq!(u.twin_link_target(pair_call, twin_bump, |_| true), twin_bump, "code without its disjoint-index check keeps the twin");
    assert_eq!(u.twin_link_target(twin_mid, twin_bump, |_| true), twin_bump, "a twin's calls stay twin calls");
    assert_eq!(u.twin_link_target(pair_locals, twin_mid, |_| true), mid, "a clean caller that needs no check calls the base");
    // the kept calls say which clause kept them (inspect: the exit line, why-tier of the twin)
    use crate::jit::TwinKept;
    assert_eq!(u.twin_kept(pair_call, bump, |_| true), Some(TwinKept::CallerChecks), "kept: the caller needs a disjoint-index check");
    assert_eq!(u.twin_kept(twin_mid, bump, |_| true), Some(TwinKept::CallerTwin), "kept: the caller is a twin");
    assert_eq!(u.twin_kept(pair_locals, mid, |_| false), Some(TwinKept::BaseNoCode), "kept: the base (it never ran) has no code and no entry");
    // the image written now: the bases' own entries, then the startup slots (the callers' unverified
    // code); a twin call it sends to the base is one TWIN_RETARGETS
    let retargets = crate::owner::call(crate::owner::Class::Program, || {
        for b in [bump, mid] {
            let (code, pc_map, relocs, used_features) = unsafe { crate::jit::compile_fn_with_features(up, b) }.unwrap();
            let mut cache = u.cache.take().unwrap();
            cache.record(&u, b, &code, &relocs, &pc_map, used_features);
            u.cache = Some(cache);
        }
        u.flush_cache_records();
        let before = crate::jit::TWIN_RETARGETS.load(Ordering::Relaxed);
        let mut cache = u.cache.take().unwrap();
        assert!(cache.record_manifest(&u, app_crate, &[pair_call, pair_locals], 2, &|| false));
        u.cache = Some(cache);
        crate::jit::TWIN_RETARGETS.load(Ordering::Relaxed) - before
    });
    assert_eq!(retargets, 1, "the image sends pair_locals' call to mid; pair_call's and twin mid's calls stay twin calls");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Relaxed Rust D3: a pair of index borrows the checker accepts only with a run-time check
/// (`&mut v[i]`, `&mut v[j]`). Before the verdict the body runs as written (SPEC-V: unverified);
/// once it is clean, the verified code is lowered with the check: an overlap panics as
/// `get_disjoint_mut(..).unwrap()` does, distinct indices run as before. Without the relaxed feature
/// the verdict is an error and no check is lowered.
#[test]
fn d3_disjoint_check_lowered_from_the_verdict() {
    const CHILD: &str = "RELAX_D3_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["relaxed", "strict", "check-first"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::d3_disjoint_check_lowered_from_the_verdict", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case).env("RELAX_GANDALF_ALL", "0"));
            assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        return;
    };
    use std::sync::atomic::Ordering;
    // `makepad run --check-first`: the check runs before the first lowering, so the first code has the check
    crate::jit::CHECK_FIRST.store(case == "check-first", Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-d3-{}-{}", case, std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    // io = [i, j, result]
    // io = [i, j, result]; `pair` indexes an array (built-in), `pair_vec` a Vec (IndexMut)
    std::fs::write(dir.join("app/src/lib.rs"), "pub fn pair(io: &mut [usize; 3]) {\n    let (i, j) = (io[0], io[1]);\n    let mut v = [1usize, 2, 3];\n    let a = &mut v[i];\n    let b = &mut v[j];\n    *a += 10;\n    *b += 100;\n    io[2] = v[0] + v[1] + v[2];\n}\n\
        pub fn pair_vec(io: &mut [usize; 3]) {\n    let (i, j) = (io[0], io[1]);\n    let mut v = vec![1usize, 2, 3];\n    let a = &mut v[i];\n    let b = &mut v[j];\n    *a += 10;\n    *b += 100;\n    io[2] = v[0] + v[1] + v[2];\n}\n").unwrap();
    std::env::set_var("RELAX_LIVE_LOG", dir.join("live.jsonl"));
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let mut session = crate::Session::default();
    session.options.relaxed = Some(if case == "strict" { "none" } else { "disjoint-index" }.to_string());
    let session = Arc::new(session);
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "d3_app", false).unwrap();
    let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
    let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
    let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let defs = [find("pair"), find("pair_vec")];
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    crate::borrowck::event::set_app_scope(roots);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    for def in defs {
    let (id, entry) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(def, vec![]));
        (id, u.entry(id))
    });
    let run = |i: usize, j: usize| -> Result<usize, String> {
        let mut io = [i, j, 0usize];
        unsafe { crate::jit::call_jit(up, entry, &mut io as *mut [usize; 3] as u64) }.map(|_| io[2]).map_err(|p| p.message)
    };
    if case == "check-first" {
        assert_eq!(run(0, 1), Ok(116));
        assert!(u.fns[id as usize].is_d3_lowered(Ordering::Relaxed), "checked before the first lowering");
        assert!(run(1, 1).expect_err("the first code checks").contains("OverlappingIndices"));
        continue;
    }
    // unverified: the code runs as written (an overlap writes the one element twice). (The program's
    // other fns are checked in the background meanwhile: a later fn may have its verdict before
    // its first call, and then its first code is verified code.)
    assert_eq!(run(0, 1), Ok(116));
    if !u.fns[id as usize].is_d3_lowered(Ordering::Relaxed) {
        assert_eq!(run(1, 1), Ok(116));
    }
    let t0 = std::time::Instant::now();
    loop {
        crate::borrowck::settle().recv().unwrap();
        if !matches!(u.verdict_state(id), crate::jit::Verdict::Pending) { break; }
        assert!(t0.elapsed().as_secs() < 20, "no verdict");
    }
    if case == "strict" {
        assert!(matches!(u.verdict_state(id), crate::jit::Verdict::Failed(_)), "strict: NLL rejects the pair");
        assert!(u.disjoint_checks(id).is_none());
        // SAFE1 (JITSAFE 11/12): first-run code the checker rejected never reaches O3
        assert!(!u.o3_allowed(id), "a rejected body is not O3-eligible");
    } else {
        assert!(u.verdict_clean(id), "relaxed: accepted with a run-time check");
        let checks = u.disjoint_checks(id).expect("the verdict asks for the check");
        assert_eq!(checks.len(), 1);
        assert!(u.refresh_verified(id));
        // the verified code: lowered again with the check, and installed
        let _ = run(0, 1);
        assert!(unsafe { crate::jit::compile_tier1(up, id) }, "O3 build of the verified body");
        assert!(u.fns[id as usize].is_d3_lowered(Ordering::Relaxed), "the verified code was lowered with the verdict's checks");
        assert_eq!(run(0, 1), Ok(116));
        assert_eq!(run(2, 0), Ok(116));
        let overlap = run(1, 1).expect_err("an overlap panics");
        assert!(overlap.contains("OverlappingIndices"), "{overlap}");
    }
    }
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn gandalf_scope_uses_package_source_and_project_boundaries() {
    let tree = "/virtual/gandalf-project";
    let entries = [
        ("path+file://", "app", "apps/app/src/main.rs", true),
        ("path+file://", "helper", "shared/helper/src/lib.rs", true),
        ("registry+https://registry", "vendored", "vendor/vendored/src/lib.rs", false),
        ("git+https://host/repo", "gitdep", "vendor/gitdep/src/lib.rs", false),
        ("path+file://", "core", "toolchain/core/src/lib.rs", false),
        ("path+file://", "std", "toolchain/std/src/lib.rs", false),
        ("path+file://", "alloc", "toolchain/alloc/src/lib.rs", false),
        ("path+file://", "platform", "platform/src/lib.rs", false),
        ("path+file://", "draw", "draw/src/lib.rs", false),
        ("path+file://", "widgets", "widgets/core/src/lib.rs", false),
        ("path+file://", "math", "libs/math/src/lib.rs", false),
        ("path+file://", "relax_base", "libs/relax/base/src/lib.rs", false),
        ("path+file://", "engine", "apps/commercial/engine/track_engine/src/lib.rs", false),
        ("path+file://", "open_engine", "apps/apps/engine/motion/src/lib.rs", false),
        ("path+file://", "external", "../external/src/lib.rs", false),
        ("path+file://", "prefix", "../gandalf-project-extra/src/lib.rs", false),
        ("path+file://", "app_lib", "apps/app/libs/helper/src/lib.rs", true),
    ];
    let units: Vec<_> = entries.iter().map(|(source, name, path, _)| format!(
        r#"{{"pkg_id":"{source}#pkg@1.0","target":{{"name":"{name}","src_path":"{tree}/{path}"}}}}"#)).collect();
    let graph = format!(r#"{{"units":[{}]}}"#, units.join(","));
    let selected = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), tree);
    let expected: Vec<_> = entries.iter().filter(|e| e.3).map(|e| format!("{tree}/{}", e.2)).collect();
    assert_eq!(selected, expected);
}


#[test]
fn app_scope_live_layout_edits() {
    const CHILD: &str = "RELAX_APP_LAYOUT_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["app_lib", "path_crate", "framework", "embedded", "generic_embedded", "pointer", "bound_template", "bound_template_embedded", "enums"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::app_scope_live_layout_edits", "--nocapture", "--test-threads=1"])
                .env(CHILD, case));
            assert!(output.status.success(), "{case}: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        }
        return;
    };
    use crate::{jit::{self, FnKey}, program::DefId, reload::{self, Edit, Rung}, types::{TyKind, RegionArgsId}};
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-app-layout-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(if case == "path_crate" { "helper/lib.rs" } else { "lib.rs" });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let base = r#"
        pub struct State { pub value: u64 }
        pub struct Dormant { pub n: u32 }
        pub fn init(out: &mut State) { *out = State { value: 41 }; }
        pub fn value(out: &mut State) { out.value += 1; }
        pub fn name(out: &mut &str) { *out = std::any::type_name::<State>(); }
        pub const SIZE: u64 = std::mem::size_of::<State>() as u64;
        pub fn size(out: &mut [u64; 2]) { let s = &std::mem::size_of::<State>(); *out = [*s as u64, SIZE]; }
        pub struct Measured { pub n: u32 }
        static MEASURED: usize = std::mem::size_of::<Measured>();
        pub fn measured(out: &mut u64) { *out = MEASURED as u64; }
        pub fn adder(n: u64) -> impl Fn(u64) -> u64 { move |x| x + n }
        pub fn add_dyn(out: &mut u64) { let f = adder(2); let d: &dyn Fn(u64) -> u64 = &f; *out = d(*out); }
        pub struct Kept { pub n: u32 }
        static KEPT: std::sync::Mutex<Vec<Kept>> = std::sync::Mutex::new(Vec::new());
        pub fn keep(out: &mut u64) { let mut k = KEPT.lock().unwrap(); k.push(Kept { n: 5 }); *out = k.iter().map(|x| x.n as u64).sum(); }
        pub struct Mixed { pub a: u8, pub s: String, pub c: u16, pub d: u32 }
        pub fn mixed(out: &mut [u64; 7]) {
            let m = Mixed { a: 1, s: String::from("xy"), c: 3, d: 4 };
            *out = [std::mem::size_of::<Mixed>() as u64, std::mem::align_of::<Mixed>() as u64, std::mem::offset_of!(Mixed, a) as u64, std::mem::offset_of!(Mixed, s) as u64,
                std::mem::offset_of!(Mixed, c) as u64, std::mem::offset_of!(Mixed, d) as u64, m.a as u64 + m.s.len() as u64 + m.c as u64 + m.d as u64];
        }
        pub enum Ease { Linear, Pow(f64), Curve(f32, f32, f32, f32) }
        pub enum Yoyo { Invert, Ease(Ease) }
        pub enum Held { Nothing, Has(Yoyo) }
        pub struct Report { pub steps: u64, pub tol: f64 }
        pub fn report() -> Report { Report { steps: 3, tol: 0.5 } }
        pub fn tol_check(out: &mut u64) { let r = report(); let near = |x: f64| x <= 10.0 * r.tol; *out = near(4.0) as u64 * 10 + r.steps + (r.tol * 4.0) as u64 * 100; }
        pub fn checker(steps: u64) -> impl FnMut(f64) -> u64 { let mut calls = 0; move |x| { calls += 1; let r = report(); (x <= 10.0 * r.tol) as u64 * 10 + r.steps + steps + calls } }
        pub fn run_checker(out: &mut u64) { let mut c = checker(100); *out = c(4.0); }
    "#;
    // enums whose values the program holds, for in-place variant edits (M84): E's values in a
    // Vec, in Options and in Options of Options; F's in Option<F> and in W, which keeps its own
    // variants in F's spare tag values; a niche-filled enum (Yoyo), a single-variant one, one of
    // 256 variants (the tag's full width) and a repr(u8) one. `read` folds every value into a
    // decimal digit, and the sizes rustc gives E and its Options into the last. N's values live
    // only in `transient`'s locals
    let before = if case == "enums" {
        let g: String = (0..256).map(|i| format!("V{i}, ")).collect();
        base.to_string() + &format!(r#"
        use std::sync::Mutex;
        pub enum E {{ A, B(u32), C(u8) }}
        pub enum F {{ A, B(u32) }}
        pub enum W {{ A(F), B, C }}
        pub enum One {{ Only(u32) }}
        pub enum G {{ {g} }}
        #[repr(u8)] pub enum R {{ A, B(u16), Q }}
        pub enum N {{ A(u32), B }}
        static ES: Mutex<Vec<E>> = Mutex::new(Vec::new());
        static OS: Mutex<Vec<Option<E>>> = Mutex::new(Vec::new());
        static OOS: Mutex<Vec<Option<Option<E>>>> = Mutex::new(Vec::new());
        static FS: Mutex<Vec<(Option<F>, W)>> = Mutex::new(Vec::new());
        static YS: Mutex<Vec<(Held, One, G)>> = Mutex::new(Vec::new());
        static RS: Mutex<Vec<R>> = Mutex::new(Vec::new());
        const _: () = assert!(std::mem::size_of::<E>() == 8 && std::mem::size_of::<Option<E>>() == 8 && std::mem::size_of::<Option<Option<E>>>() == 8);
        pub fn make(_: &mut u64) {{
            ES.lock().unwrap().extend([E::A, E::B(7), E::C(3)]);
            OS.lock().unwrap().extend([Some(E::C(3)), None]);
            OOS.lock().unwrap().extend([Some(None), None, Some(Some(E::B(7)))]);
            FS.lock().unwrap().extend([(Some(F::B(7)), W::A(F::A)), (None, W::C)]);
            YS.lock().unwrap().push((Held::Has(Yoyo::Ease(Ease::Pow(2.0))), One::Only(5), G::V255));
            RS.lock().unwrap().extend([R::A, R::B(9)]);
        }}
        pub fn step(_: &mut u64) {{}}
        pub fn transient(out: &mut u64) {{
            let mut n = 0u64;
            for x in [N::A(7), N::B] {{ n = n * 10 + match x {{ N::A(k) => k as u64, N::B => 5 }}; }}
            *out = n * 100 + std::mem::size_of::<N>() as u64;
        }}
        fn e(x: &E) -> u64 {{ match x {{ E::A => 1, E::B(7) => 2, E::C(3) => 3, _ => 9 }} }}
        fn r(x: &R) -> u64 {{ match x {{ R::A => 1, R::B(9) => 2, _ => 9 }} }}
        pub fn read(out: &mut u64) {{
            let mut n = 0u64;
            for x in ES.lock().unwrap().iter() {{ n = n * 10 + e(x); }}
            for x in OS.lock().unwrap().iter() {{ n = n * 10 + x.as_ref().map_or(0, e); }}
            for x in OOS.lock().unwrap().iter() {{ n = n * 10 + match x {{ Some(Some(x)) => e(x), Some(None) => 8, None => 0 }}; }}
            for (a, b) in FS.lock().unwrap().iter() {{ n = n * 10 + match (a, b) {{ (Some(F::B(7)), W::A(F::A)) => 1, (None, W::C) => 2, _ => 9 }}; }}
            for (h, o, g) in YS.lock().unwrap().iter() {{ n = n * 10 + match (h, o, g) {{ (Held::Has(Yoyo::Ease(Ease::Pow(p))), One::Only(5), G::V255) if *p == 2.0 => 1, _ => 9 }}; }}
            for x in RS.lock().unwrap().iter() {{ n = n * 10 + r(x); }}
            let rustc = std::mem::size_of::<E>() == 8 && std::mem::size_of::<Option<E>>() == 8 && std::mem::size_of::<Option<Option<E>>>() == 8;
            *out = n * 10 + if rustc {{ 1 }} else {{ 9 }};
        }}
    "#)
    } else {
        base.to_string()
    };
    let before = before.as_str();
    std::fs::write(&path, before).unwrap();
    let session = Arc::new(crate::Session::default());
    let (mut prog, core, lib) = crate::load_with_std(&session, path.to_str().unwrap(), "app_lib", false).unwrap();
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let bin_path = dir.join("main.rs");
    std::fs::write(&bin_path, "fn main() {}\n").unwrap();
    let bin = prog.load_crate("app_bin", bin_path.to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
    let fw_path = dir.join("framework.rs");
    let wrapper = match case.as_str() {
        "generic_embedded" => "pub struct Holder<T> { pub value: ([T; 1], u64) }",
        "bound_template" | "bound_template_embedded" => "pub trait Project<'a> { type Out; } impl<'a> Project<'a> for u8 { type Out = u64; } pub struct Holder<T> { pub value: ([T; 1], u64) }",
        "pointer" => "pub struct Holder { pub value: *mut app_lib::State }",
        "embedded" => "pub struct Holder { pub value: app_lib::State }",
        _ => "pub struct Holder { pub value: u64 }",
    };
    std::fs::write(&fw_path, wrapper).unwrap();
    let lib_name = prog.syms.intern("app_lib");
    let framework = prog.load_crate("framework", fw_path.to_str().unwrap(), 2021, cfg, vec![(lib_name, lib)]).unwrap();
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    let def = |name: &str, krate| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && d.kind != crate::program::DefKind::Field && prog.name(id) == name).then_some(id)
    }).unwrap();
    let state = def("State", lib);
    let holder = def("Holder", framework);
    let init = def("init", lib);
    let value = def("value", lib);
    let name = def("name", lib);
    let keep = def("keep", lib);
    let mixed = def("mixed", lib);
    let size = def("size", lib);
    let measured = def("measured", lib);
    let add_dyn = def("add_dyn", lib);
    let tol_check = def("tol_check", lib);
    let run_checker = def("run_checker", lib);
    let mixed_def = def("Mixed", lib);
    let enums = [def("Ease", lib), def("Yoyo", lib), def("Held", lib)];
    let enum_fns = (case == "enums").then(|| [def("make", lib), def("step", lib), def("read", lib), def("transient", lib)]);
    let mut roots = vec![bin_path.to_string_lossy().into_owned()];
    // (the "framework" case: the edited crate is outside the app scope, which changes nothing of
    // its layouts or edits)
    if case != "framework" { roots.push(path.to_string_lossy().into_owned()); }
    crate::borrowck::event::set_app_scope(roots);
    crate::layout::set_root_crate(bin);
    crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let ty = tcx.tys.intern(TyKind::Adt(state, tcx.tys.mk_list(&[]), RegionArgsId::EMPTY));
    let mixed_ty = tcx.tys.intern(TyKind::Adt(mixed_def, tcx.tys.mk_list(&[]), RegionArgsId::EMPTY));
    let enums = enums.map(|e| tcx.tys.intern(TyKind::Adt(e, tcx.tys.mk_list(&[]), RegionArgsId::EMPTY)));
    if case.starts_with("bound_template") {
        use crate::consts::GenericArg;
        use crate::types::{AliasTyKind, BoundVar, RegionKind};
        let region = tcx.tys.intern_region(RegionKind::ReBound(0, BoundVar(0)));
        let projection = tcx.alias_ty_with_args(AliasTyKind::Projection { def_id: def("Out", framework) },
            &[GenericArg::Type(tcx.tys.u8_), GenericArg::Lifetime(region)]);
        let template = tcx.tys.intern(TyKind::Adt(holder, tcx.tys.mk_list(&[projection]), RegionArgsId::EMPTY));
        assert!(tcx.tys.is_concrete(template));
        assert!(tcx.tys.has_escaping_bound_vars(template));
    }
    if matches!(case.as_str(), "embedded" | "generic_embedded" | "pointer" | "bound_template_embedded") {
        let args = if matches!(case.as_str(), "generic_embedded" | "bound_template_embedded") { vec![ty] } else { vec![] };
        tcx.tys.intern(TyKind::Adt(holder, tcx.tys.mk_list(&args), RegionArgsId::EMPTY));
    }
    let mut u = jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut jit::Unit;
    let entry = |u: &mut jit::Unit, d| {
        crate::owner::call(crate::owner::Class::Program, || {
            let id = u.fn_id(FnKey::Inst(d, vec![]));
            u.entry(id)
        })
    };
    let init = entry(&mut u, init);
    let value = entry(&mut u, value);
    let name = entry(&mut u, name);
    let keep = entry(&mut u, keep);
    let mixed = entry(&mut u, mixed);
    let size = entry(&mut u, size);
    let measured = entry(&mut u, measured);
    let add_dyn = entry(&mut u, add_dyn);
    let tol_check = entry(&mut u, tol_check);
    let run_checker = entry(&mut u, run_checker);
    let layout = u.layout_of(ty).clone();
    assert_eq!((layout.size, &layout.fields[..]), (8, &[0][..]), "State");
    // an enum is laid out as rustc lays it in a live session too (M84: a tagged layout with no
    // niche to give made the program's own size assert fail): Yoyo and Held fill Ease's tag niche
    let sizes = enums.map(|t| u.layout_of(t).size);
    assert_eq!(sizes, [24, 24, 24], "Ease, Yoyo, Held");
    let mut old_value = vec![0u64; (layout.size as usize + 7) / 8];
    let call = |entry, arg| unsafe { jit::call_jit(up, entry, arg) }.unwrap_or_else(|p| panic!("JIT: {}", p.message));
    // R11 (M84): a struct of the program that is not Copy is laid out as rustc lays it in a live
    // session too: its layout, and size_of, align_of and offset_of! in its code, are this test
    // binary's own for the same definition
    struct Mixed { a: u8, s: String, c: u16, d: u32 }
    let m = Mixed { a: 1, s: String::from("xy"), c: 3, d: 4 };
    let rustc = [std::mem::size_of::<Mixed>(), std::mem::align_of::<Mixed>(), std::mem::offset_of!(Mixed, a), std::mem::offset_of!(Mixed, s),
        std::mem::offset_of!(Mixed, c), std::mem::offset_of!(Mixed, d)].map(|x| x as u64);
    let mut out = [0u64; 7];
    call(mixed, out.as_mut_ptr() as u64);
    assert_eq!((&out[..6], out[6]), (&rustc[..], m.a as u64 + m.s.len() as u64 + m.c as u64 + m.d as u64), "Mixed in the JIT's code");
    let ml = u.layout_of(mixed_ty);
    let laid: Vec<u64> = [ml.size, ml.align].into_iter().chain(ml.fields.iter().copied()).map(u64::from).collect();
    assert_eq!(laid, rustc, "Mixed's layout");
    if let Some(fns) = enum_fns {
        // M84: a variant added to an enum the program holds values of applies in place when
        // rustc's layout of the new text, or that layout with the running variants' tags kept,
        // reads every value made before as it was; otherwise the edit restarts, naming the type
        let [make, step, read, transient] = fns.map(|d| entry(&mut u, d));
        let file = u.prog.def(state).file;
        let lib_path = path.to_string_lossy().into_owned();
        let apply = |src: &str| unsafe { reload::apply(up, vec![Edit { file, path: lib_path.clone(), src: src.as_bytes().to_vec() }]) };
        let run = |f| {
            let mut n = 0u64;
            call(f, &mut n as *mut u64 as u64);
            n
        };
        run(make);
        assert_eq!(run(read), 12330802121121, "the values before any edit");
        // R3, R8: a variant appended: rustc's layout reads the running values as before (the
        // Options keep their None where it was), the new one constructs and matches, and the
        // const assert of rustc's sizes in the new text holds
        let v1 = before.replace("C(u8) }", "C(u8), D(u16) }").replace("E::C(3) => 3,", "E::C(3) => 3, E::D(4) => 4,")
            .replace("pub fn step(_: &mut u64) {}", "pub fn step(_: &mut u64) { ES.lock().unwrap().push(E::D(4)); }");
        let out = apply(&v1);
        assert_eq!(out.rung, Rung::Patch, "appended: {:?}", out.lines);
        run(step);
        assert_eq!(run(read), 123430802121121, "appended");
        // R3, R4: a variant inserted before running ones: rustc's tags would move theirs, so the
        // running tags stay (pinned) and the new one takes the next free value
        let v2 = v1.replace("pub enum E { A, B(u32)", "pub enum E { A, X, B(u32)").replace("E::D(4) => 4,", "E::D(4) => 4, E::X => 5,")
            .replace("ES.lock().unwrap().push(E::D(4));", "ES.lock().unwrap().push(E::X); OS.lock().unwrap().push(Some(E::X));");
        let out = apply(&v2);
        assert_eq!(out.rung, Rung::Patch, "inserted: {:?}", out.lines);
        run(step);
        assert_eq!(run(read), 12345305802121121, "inserted");
        // R9: a repr(u8) enum's tag is its discriminant: an append applies, an insert restarts
        let v3 = v2.replace("pub enum R { A, B(u16), Q }", "pub enum R { A, B(u16), Q, C }").replace("R::B(9) => 2,", "R::B(9) => 2, R::C => 3,")
            .replace("ES.lock().unwrap().push(E::X); OS.lock().unwrap().push(Some(E::X));", "RS.lock().unwrap().push(R::C);");
        let out = apply(&v3);
        assert_eq!(out.rung, Rung::Patch, "repr(u8) appended: {:?}", out.lines);
        run(step);
        let held = 123453058021211231;
        assert_eq!(run(read), held, "repr(u8) appended");
        // R10: N's values live only in a fn's locals: a variant that makes rustc fill a niche
        // (C's char) where it had a tag takes that new layout, and the code using N is rebuilt
        assert_eq!(run(transient), 7508, "N before its edit");
        let v4 = v3.replace("pub enum N { A(u32), B }", "pub enum N { A(u32), B, C(u32, char) }").replace("[N::A(7), N::B]", "[N::A(7), N::B, N::C(3, 'x')]")
            .replace("N::B => 5 }", "N::B => 5, N::C(k, c) => k as u64 + (c == 'x') as u64 }");
        let out = apply(&v4);
        assert_eq!(out.rung, Rung::Patch, "no running value: {:?}", out.lines);
        assert!(out.lines.iter().any(|l| l.contains("enum `app_lib::N` takes its new layout")), "{:?}", out.lines);
        assert_eq!(run(transient), 75408, "N in its new layout");
        assert_eq!(run(read), held, "the running values after N's edit");
        let restarts = |src: String, what: &str, says: &[&str]| {
            let out = apply(&src);
            assert_eq!(out.rung, Rung::Restart, "{what}: {:?}", out.lines);
            assert!(out.lines.iter().any(|l| says.iter().all(|s| l.contains(s)) && l.contains("restart the app")), "{what}: {:?}", out.lines);
            assert_eq!(run(read), held, "{what}: the running values after the restart is offered");
        };
        restarts(v4.replace("pub enum R { A,", "pub enum R { Z, A,"), "repr(u8) inserted", &["variant `Z` was added", "app_lib::R", "another tag"]);
        // R6, R7: a niche-filled enum, a single-variant one, a tag of full width, a payload that
        // grows the enum: restart, and the running sizes stay rustc's
        restarts(v4.replace("pub enum Yoyo { Invert, Ease(Ease) }", "pub enum Yoyo { Invert, Ease(Ease), Back }"), "niche-filled", &["variant `Back` was added", "Yoyo"]);
        restarts(v4.replace("pub enum One { Only(u32) }", "pub enum One { Only(u32), Two }"), "single variant", &["variant `Two` was added", "would change from"]);
        restarts(v4.replace("V255, ", "V255, V256, "), "257 variants", &["variant `V256` was added", "would change from"]);
        restarts(v4.replace("C(u8), D(u16) }", "C(u8), D(u16), Big([u64; 4]) }"), "grown payload", &["variant `Big` was added", "would change from"]);
        assert_eq!(enums.map(|t| u.layout_of(t).size), [24, 24, 24], "Ease, Yoyo, Held after the restarts");
        // R5: F's spare tag values hold Option<F>'s None and W's own variants. With two variants
        // rustc's layout of a third moves them (Option<F>'s None from 2 to the top value; with
        // tags kept, above or below, one of them moves too), so the running Options and Ws would
        // be read wrong: a restart naming a type holding F, F's own values being fine
        let out = apply(&v4.replace("pub enum F { A, B(u32) }", "pub enum F { A, B(u32), C(u32) }"));
        assert_eq!(out.rung, Rung::Restart, "two-variant append: {:?}", out.lines);
        assert!(out.lines.iter().any(|l| l.contains("variant `C` was added") && l.contains("made before the edit would be read wrong") && !l.contains("values of `app_lib::F` ")),
            "two-variant append names a type holding F: {:?}", out.lines);
        assert_eq!(run(read), held, "two-variant append: the running values after the restart is offered");
        std::mem::forget(u);
        std::fs::remove_dir_all(dir).unwrap();
        return;
    }
    call(init, old_value.as_mut_ptr() as u64);
    call(value, old_value.as_mut_ptr() as u64);
    assert_eq!(old_value[layout.fields[0] as usize / 8], 42);
    let (drop_id, drop_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let drop_id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, ty));
        (drop_id, u.entry(drop_id))
    });
    let mut empty = vec![0u64; old_value.len()];
    call(drop_entry, empty.as_mut_ptr() as u64);
    let mut actual_name = [0usize; 2];
    call(name, actual_name.as_mut_ptr() as u64);
    let actual_name = unsafe { std::slice::from_raw_parts(actual_name[0] as *const u8, actual_name[1]) };
    let actual_name = std::str::from_utf8(actual_name).unwrap();
    assert_eq!(actual_name, crate::typeck::type_name(&u.prog, &u.tcx, ty));
    // M84 step 5, R12: an edit applies in place when no field moves (a rename); one that moves
    // fields takes rustc's layout of the new text when no running value of the struct is left (the
    // test holds its values in its own memory, which no static shows), and restarts when one may be
    let file = u.prog.def(state).file;
    let lib_path = path.to_string_lossy().into_owned();
    let apply = |src: &str| unsafe { reload::apply(up, vec![Edit { file, path: lib_path.clone(), src: src.as_bytes().to_vec() }]) };
    // size_of in code whose text no edit changes (`size`): rebuilt for each new layout, and in a
    // const it reads (`SIZE`): evaluated again
    let size_now = || {
        let mut n = [0u64; 2];
        call(size, n.as_mut_ptr() as u64);
        (n[0], n[1])
    };
    assert_eq!(size_now(), (8, 8), "size_of::<State>() before the edits");
    // a trait object of a closure its fn returns (`-> impl Fn`): it holds no State, whatever the
    // closure's owner returns (that cycle once counted as a holder and restarted every struct edit)
    let mut n = 1u64;
    call(add_dyn, &mut n as *mut u64 as u64);
    assert_eq!(n, 3);
    let added = before.replace("pub value: u64 }", "pub value: u64, pub extra: u64 }")
        .replace("State { value: 41 }", "State { value: 41, extra: 0 }")
        .replace("out.value += 1;", "out.value += 1; out.extra += 7; obsolete_style();")
        // Generated child styles register their own function entry. Removing the child
        // removes this helper too; its old body must not be checked against the new names.
        + "\nfn obsolete_style() { let _entry = obsolete_style as fn(); }\n";
    let patch = apply(&added);
    assert_eq!(patch.rung, Rung::Patch, "field added: {:?}", patch.lines);
    assert!(patch.lines.iter().any(|l| l.contains("struct `app_lib::State` takes its new layout")), "{:?}", patch.lines);
    // the drop glue compiled before was rebuilt in the same transaction
    assert!(patch.names.contains(&u.fns[drop_id as usize].name().to_string()), "{:?}", patch.names);
    let grown = u.layout_of(ty).clone();
    assert_eq!((grown.size, size_now()), (16, (16, 16)), "State with its field added: its layout, and size_of in its code and its const (rebuilt: {:?})", patch.names);
    let mut fresh = vec![0u64; 2];
    call(init, fresh.as_mut_ptr() as u64);
    call(value, fresh.as_mut_ptr() as u64);
    let at = |l: &crate::layout::Layout, v: &[u64], i: usize| v[l.fields[i] as usize / 8];
    assert_eq!((at(&grown, &fresh, 0), at(&grown, &fresh, 1)), (42, 7), "a value made in the new layout");
    // a rename keeps every field in its place: the value made before reads on
    let renamed = added.replace("pub extra: u64", "pub more: u64").replace("extra: 0", "more: 0").replace("out.extra += 7", "out.more += 7");
    let patch = apply(&renamed);
    assert_eq!(patch.rung, Rung::Patch, "field renamed: {:?}", patch.lines);
    assert!(patch.lines.iter().any(|l| l.contains("field `extra` of `app_lib::State` renamed to `more` (value kept)")), "{:?}", patch.lines);
    call(value, fresh.as_mut_ptr() as u64);
    assert_eq!((at(&grown, &fresh, 0), at(&grown, &fresh, 1)), (43, 14), "the renamed field's value");
    // the field removed again: the first layout, which the value made before the edits has
    let removed = apply(before);
    assert_eq!(removed.rung, Rung::Patch, "field removed: {:?}", removed.lines);
    assert_eq!((u.layout_of(ty).size, size_now()), (8, (8, 8)), "State with its field removed: its layout, and size_of in its code and its const");
    call(value, old_value.as_mut_ptr() as u64);
    assert_eq!(old_value[layout.fields[0] as usize / 8], 43);
    call(drop_entry, old_value.as_mut_ptr() as u64);
    // a static holds values of Kept: a field added to it restarts, naming the static, and the
    // running code reads them on
    let mut sum = 0u64;
    call(keep, &mut sum as *mut u64 as u64);
    assert_eq!(sum, 5);
    let held = before.replace("pub struct Kept { pub n: u32 }", "pub struct Kept { pub n: u32, pub m: u32 }").replace("Kept { n: 5 }", "Kept { n: 5, m: 1 }");
    let restart = apply(&held);
    assert_eq!(restart.rung, Rung::Restart, "a held struct's field added: {:?}", restart.lines);
    assert!(restart.lines.iter().any(|l| l.contains("struct `Kept` changed its layout, and `app_lib::KEPT` may hold values of it in the old one") && l.contains("restart the app")),
        "{:?}", restart.lines);
    call(keep, &mut sum as *mut u64 as u64);
    assert_eq!(sum, 10, "Kept's values after the restart is offered");
    // a held field retyped to one of its size (the same bytes, read as another type) restarts too
    let retyped = before.replace("pub struct Kept { pub n: u32 }", "pub struct Kept { pub n: f32 }").replace("Kept { n: 5 }", "Kept { n: 5.0 }");
    let restart = apply(&retyped);
    assert_eq!(restart.rung, Rung::Restart, "a held struct's field retyped: {:?}", restart.lines);
    assert!(restart.lines.iter().any(|l| l.contains("struct `Kept` changed its layout, and `app_lib::KEPT` may hold values of it in the old one")), "{:?}", restart.lines);
    call(keep, &mut sum as *mut u64 as u64);
    assert_eq!(sum, 15, "Kept's values after the retype's restart is offered");
    // a static's value was computed from Measured's layout (an initializer runs once): a field
    // added to it restarts, naming the static, and the running code reads the old value on
    let mut n = 0u64;
    call(measured, &mut n as *mut u64 as u64);
    assert_eq!(n, 4);
    let restart = apply(&before.replace("pub struct Measured { pub n: u32 }", "pub struct Measured { pub n: u32, pub m: u32 }"));
    assert_eq!(restart.rung, Rung::Restart, "a struct a static's value measured: {:?}", restart.lines);
    assert!(restart.lines.iter().any(|l| l.contains("struct `Measured` changed its layout, and the value of `app_lib::MEASURED` was computed from the old one")), "{:?}", restart.lines);
    call(measured, &mut n as *mut u64 as u64);
    assert_eq!(n, 4, "MEASURED after the restart is offered");
    // no code uses Dormant: its new layout publishes with no fn rebuilt
    let dormant = before.replace("pub struct Dormant { pub n: u32 }", "pub struct Dormant { pub n: u32, pub added: bool }");
    let pure = apply(&dormant);
    assert_eq!(pure.rung, Rung::Patch, "{:?}", pure.lines);
    assert!(pure.lines.iter().any(|l| l.contains("struct `app_lib::Dormant` takes its new layout")), "{:?}", pure.lines);
    assert!(pure.names.is_empty(), "{:?}", pure.names);
    // fields inserted before another: Report's `tol` moves to a later index (an integer field
    // takes its old one) and offset. Code whose text no edit changes reads it at its new place,
    // in a closure and in its fn. (`checker` returns an opaque type, so rebuilt it is replaced;
    // its old closure, which inlined the changed `report`, was once built again from its frozen
    // old body in the new layout: `tol` read at its old index, an integer load fed a float
    // multiply, and the patch failed to verify.)
    let mut n = 0u64;
    call(tol_check, &mut n as *mut u64 as u64);
    assert_eq!(n, 213, "tol_check before the edit");
    call(run_checker, &mut n as *mut u64 as u64);
    assert_eq!(n, 114, "run_checker before the edit");
    let inserted = dormant.replace("pub struct Report { pub steps: u64, pub tol: f64 }", "pub struct Report { pub steps: u64, pub anchor_steps: usize, pub anchored: bool, pub tol: f64 }")
        .replace("Report { steps: 3, tol: 0.5 }", "Report { steps: 3, anchor_steps: 9, anchored: true, tol: 0.5 }");
    let moved = apply(&inserted);
    assert_eq!(moved.rung, Rung::Patch, "fields inserted before `tol`: {:?}", moved.lines);
    assert!(moved.lines.iter().any(|l| l.contains("struct `app_lib::Report` takes its new layout")), "{:?}", moved.lines);
    call(tol_check, &mut n as *mut u64 as u64);
    assert_eq!(n, 213, "tol_check reads `tol` at its new place (rebuilt: {:?})", moved.names);
    call(run_checker, &mut n as *mut u64 as u64);
    assert_eq!(n, 114, "run_checker after the fields inserted before `tol` (rebuilt: {:?})", moved.names);
    // a second field inserted before `tol`, with the texts of tol_check and of checker's closure
    // edited in the same patch: each build reads `tol` where the new layout has it
    let again = inserted.replace("pub anchored: bool, pub tol: f64 }", "pub anchored: bool, pub extra: usize, pub tol: f64 }")
        .replace("anchored: true, tol: 0.5 }", "anchored: true, extra: 5, tol: 0.5 }")
        .replace("(r.tol * 4.0) as u64 * 100; }", "(r.tol * 4.0) as u64 * 100 + 1000; }");
    let again = again.replace("+ r.steps + steps + calls } }", "+ r.steps + steps + calls + r.extra as u64 * 1000 } }");
    let moved = apply(&again);
    assert_eq!(moved.rung, Rung::Patch, "a second field inserted before `tol`: {:?}", moved.lines);
    call(tol_check, &mut n as *mut u64 as u64);
    assert_eq!(n, 1213, "tol_check after the second insertion (rebuilt: {:?})", moved.names);
    call(run_checker, &mut n as *mut u64 as u64);
    assert_eq!(n, 5114, "run_checker after the second insertion (rebuilt: {:?})", moved.names);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Gandalf's verdicts carry over a live edit only for owners whose crate cannot see the edited
/// files, and only when the edit keeps every field list and macro (a layout another crate sees
/// drops all verdicts, as before). Lead decision 52 (R1): an item or signature edit is scoped by
/// crate like a body edit -- a crate that cannot see it keeps everything.
#[test]
fn gandalf_carry_keeps_only_crates_that_cannot_see_the_edit() {
    use crate::reload::{classify, crates_seeing_edit, gandalf_carries, gandalf_keeps};
    let session = Arc::new(crate::Session::default());
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let dir = std::env::temp_dir().join(format!("relax-gandalf-carry-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a_src = "pub struct S { pub x: u32 }\npub fn f() -> u32 { 1 }\n";
    let write = |name: &str, src: &str| { let p = dir.join(name); std::fs::write(&p, src).unwrap(); p.to_str().unwrap().to_string() };
    let (a_path, b_path, c_path) = (write("a.rs", a_src), write("b.rs", "pub fn g() -> u32 { 2 }\n"), write("c.rs", "pub fn h() -> u32 { 3 }\n"));
    let mut p = Program::new(&session);
    let a = p.load_crate("carry_a", &a_path, 2021, cfg.clone(), vec![]).unwrap();
    let a_sym = p.syms.intern("carry_a");
    p.load_crate("carry_b", &b_path, 2021, cfg.clone(), vec![(a_sym, a)]).unwrap();
    p.load_crate("carry_c", &c_path, 2021, cfg, vec![]).unwrap();
    p.resolve_imports();
    let file = p.mods[p.crates[a as usize].root_mod as usize].file;
    let def = |name: &str| (0..p.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|d| p.name(*d) == name).unwrap();
    let visible = crates_seeing_edit(&p, [file].into_iter());
    assert!(!gandalf_keeps(&p, &visible, def("f")), "the edited crate's owners are checked again");
    assert!(!gandalf_keeps(&p, &visible, def("g")), "a crate that sees the edit is checked again");
    assert!(gandalf_keeps(&p, &visible, def("h")), "a crate that cannot see the edit keeps its verdicts");
    let plan_of = |src: &str| {
        let v = p.parse_snapshot(file, &a_path).parse(src.as_bytes().to_vec()).unwrap();
        classify(&p, file, &v.pf, &a_path, &Default::default())
    };
    let body = plan_of(&a_src.replace("{ 1 }", "{ 7 }")).unwrap();
    assert!(gandalf_carries(&body.changes, [&body].into_iter()), "a body edit carries");
    let signature = plan_of(&a_src.replace("-> u32 { 1 }", "-> u64 { 1 }")).unwrap();
    assert!(!signature.added.is_empty() && !signature.removed.is_empty());
    assert!(gandalf_carries(&signature.changes, [&signature].into_iter()), "a signature edit carries the verdicts of crates that cannot see it");
    if let Ok(layout) = plan_of(&a_src.replace("pub x: u32", "pub x: u32, pub y: u32")) {
        assert!(!gandalf_carries(&layout.changes, [&layout].into_iter()), "a layout edit drops every verdict");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A warm launch restores Program and Tcx from the collected image, whose tables are read in
/// place (ImageMap/ImageVec, mapped interner). Live edits then mutate them: a body patch, and
/// an edit that adds an item (collection of the new definitions makes the tables owned).
#[test]
fn restored_images_take_live_edits() {
    const CHILD: &str = "RELAX_RESTORED_EDIT_TEST";
    if std::env::var(CHILD).is_err() {
        // the unit and its runtime are process-global
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::restored_images_take_live_edits", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1"));
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-restored-edit-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"restored\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let path = dir.join("src/lib.rs").to_string_lossy().into_owned();
    // (a `global_asm!` block: a restore runs no collection, so the image must carry it -- a warm
    // run of a crate with one could not resolve the labels it defines)
    const ASM: &str = "std::arch::global_asm!(\".p2align 2\", \"restored_asm_label:\", \"  ret\");\n";
    const W0: &str = "pub struct W<T>(pub T);\nimpl<T> W<T> { pub fn gone(&self) -> usize { std::mem::size_of::<T>() } pub fn kept(&self) {} }\n";
    std::fs::write(&path, format!("pub struct S {{ pub a: u32 }}\nimpl S {{ pub fn get(&self) -> u32 {{ self.a }} }}\npub fn value(out: &mut u32) {{ *out = S {{ a: 11 }}.get(); }}\n{W0}{ASM}")).unwrap();
    let session = Arc::new(crate::Session::default());
    let (mut prog, core, app) = crate::load_with_std(&session, &path, "restored", false).unwrap();
    assert!(prog.global_asms.iter().any(|g| prog.file_crate[g.0 as usize] == app), "the app's global_asm! block is collected");
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    // the store hands out 8-byte aligned payloads
    let mapped = |bytes: Vec<u8>| -> &'static [u8] {
        let words: &'static mut [u64] = Box::leak(vec![0u64; bytes.len().div_ceil(8)].into_boxed_slice());
        let b: &'static mut [u8] = unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, bytes.len()) };
        b.copy_from_slice(&bytes);
        b
    };
    let program = mapped(prog.collected_image().expect("Program image"));
    let types = mapped(tcx.collected_image().expect("Tcx image"));
    let mut files: std::collections::HashMap<String, crate::parser::ParsedFile> = std::mem::take(&mut prog.files).into_iter()
        .zip(prog.file_paths.clone()).map(|(f, p)| (p, Arc::try_unwrap(f).ok().expect("unshared file"))).collect();
    let restored = Program::restore_collected(&session, program, &prog.load_recipe, |_, _, _, meta| files.remove(&meta.path)).expect("Program restore");
    let restored_tcx = crate::tcx::Tcx::restore_collected(types, restored.files.len(), restored.crates.len(), restored.ptr_bytes).expect("Tcx restore");
    assert_eq!(restored.defs.len(), prog.defs.len());
    assert!(restored.syms.names().eq(prog.syms.names()));
    assert_eq!(restored.global_asms, prog.global_asms);
    let def = restored.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app && restored.name(id) == "value").then_some(id)
    }).unwrap();
    drop(prog);
    let mut u = crate::jit::Unit::new(restored, restored_tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(def, vec![]));
        u.entry(id)
    });
    let run = |expected| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        assert_eq!(result, expected);
    };
    run(11);
    let edit = |src: &str| unsafe {
        crate::reload::apply(up, vec![crate::reload::Edit { file: (*up).prog.def(def).file, path: path.clone(), src: format!("{src}{ASM}").into_bytes() }])
    };
    // the restored image's first edit removes a method from a generic impl and adds items ahead of
    // it: the def of `gone` stays in the version before (no definition collection recorded its
    // calls since the restore, so the legacy-call pass walks it), its impl's moves on, and the pass
    // reads the impl's generics in `gone`'s own version -- not at the new version's item number,
    // outside that tree (an internal compiler error)
    let w1: String = (0..16).map(|i| format!("pub fn more{i}() {{}}\n")).collect::<String>() + "pub struct W<T>(pub T);\nimpl<T> W<T> { pub fn kept(&self) {} }\n";
    let removed = edit(&format!("pub struct S {{ pub a: u32 }}\nimpl S {{ pub fn get(&self) -> u32 {{ self.a }} }}\npub fn value(out: &mut u32) {{ *out = S {{ a: 11 }}.get(); }}\n{w1}"));
    assert!(removed.failure.is_none(), "{:?}", removed.lines);
    assert_eq!(removed.rung, crate::reload::Rung::Patch, "{:?}", removed.lines);
    run(11);
    let body = edit(&format!("pub struct S {{ pub a: u32 }}\nimpl S {{ pub fn get(&self) -> u32 {{ self.a + 1 }} }}\npub fn value(out: &mut u32) {{ *out = S {{ a: 22 }}.get(); }}\n{w1}"));
    assert_eq!(body.rung, crate::reload::Rung::Patch, "{:?}", body.lines);
    run(23);
    const S2: &str = "pub struct S { pub a: u32 }\nimpl S { pub fn get(&self) -> u32 { self.a + extra() } }\npub fn extra() -> u32 { 9 }\npub fn value(out: &mut u32) { *out = S { a: 22 }.get(); }\n";
    let added = edit(&format!("{S2}{w1}"));
    assert_eq!(added.rung, crate::reload::Rung::Patch, "{:?}", added.lines);
    run(31);
    // Like settle_tests: process exit owns the runtime worker/executable-memory teardown.
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// std::relax::realtime for arming a machine (an app's arms experiment): `compiled` is the strict ready
/// (the whole reach compiled, never "the wait ran out"), `lazy` counts what would still compile on a call,
/// and an armed root freezes live edits of real-time code (refused "frozen", applied at the disarm)
/// while edits of other code patch as usual.
#[test]
fn realtime_strict_ready_lazy_and_patch_freeze() {
    const CHILD: &str = "RELAX_RT_FREEZE_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_strict_ready_lazy_and_patch_freeze", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-freeze-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = |gain: u32, other: u32| format!("pub fn value(out: &mut u32) {{ *out = gain(); }}\n#[inline(never)]\npub fn gain() -> u32 {{ {gain} }}\npub fn other(out: &mut u32) {{ *out = {other}; }}\n");
    std::fs::write(dir.join("app/src/lib.rs"), src(11, 5)).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_freeze_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (value, other) = (def("value"), def("other"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let (root, value_entry, other_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let root = u.fn_id(crate::jit::FnKey::Inst(value, vec![]));
        let o = u.fn_id(crate::jit::FnKey::Inst(other, vec![]));
        (root, u.entry(root), u.entry(o))
    });
    let run = |entry| {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    // the strict ready: false (lazy > 0) until the reach is compiled, then true with nothing lazy
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    loop {
        // (in this order: the reach finishing between the two reads is no failure)
        let lazy = crate::jit::__relax_realtime_lazy(ticket);
        if crate::jit::__relax_realtime_compiled(ticket) {
            break;
        }
        assert!(lazy > 0, "not compiled, yet nothing lazy");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(crate::jit::__relax_realtime_lazy(ticket), 0, "compiled with lazy fns left");
    assert_eq!(run(value_entry), 11);
    let file = u.prog.def(value).file;
    let edit = |text: String| unsafe { apply(up, vec![Edit { file, path: app.clone(), src: text.into_bytes() }]) };
    // armed: an edit of real-time code (`gain`, which `value` calls) is held, nothing installs
    crate::jit::__relax_realtime_arm(true);
    let o = edit(src(12, 5));
    assert_eq!(o.rung, Rung::Refuse, "an armed root's code was patched: {:?}", o.lines);
    assert!(o.lines.iter().any(|l| l.starts_with("frozen:") && l.contains("gain")), "{:?}", o.lines);
    assert_eq!(run(value_entry), 11, "the frozen edit changed real-time code");
    // ... an edit of other code patches as usual
    let o = edit(src(11, 6));
    assert_eq!(o.rung, Rung::Patch, "an edit of non-real-time code was held: {:?}", o.lines);
    assert_eq!(run(other_entry), 6);
    // disarmed: the held edit applies
    crate::jit::__relax_realtime_arm(false);
    let o = edit(src(12, 6));
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert_eq!(run(value_entry), 12);
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The reach's builds run off the owner (`makepad run` pipelines): while a reached slot's build is
/// out, nothing real-time code can reach is "compiled" for an earlier mark's strict ready, and its
/// lazy count is not 0. (11-19: the pending count left out the builds that were out, and a late
/// crossing's compiled() said true while one was still building.)
#[test]
fn realtime_strict_ready_counts_the_reach_builds_off_the_owner() {
    const CHILD: &str = "RELAX_RT_OUT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_strict_ready_counts_the_reach_builds_off_the_owner", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-out-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "pub fn value(out: &mut u32) { *out = 11; }\npub fn later(out: &mut u32) { *out = 5; }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_out_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (value, later) = (def("value"), def("later"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    // as `makepad run` builds: a reached slot's build goes off the owner
    crate::jit::enable_pipelining(&u.prog.session.options);
    let (root, late, late_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let root = u.fn_id(crate::jit::FnKey::Inst(value, vec![]));
        let late = u.fn_id(crate::jit::FnKey::Inst(later, vec![]));
        (root, late, u.entry(late))
    });
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    while !crate::jit::__relax_realtime_compiled(ticket) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // nothing else builds now: the next back end is the new root's reach build, held at its start
    while !crate::jit::builds_idle() {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    crate::jit::hold_back_ends(true);
    let late_ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![late]) });
    crate::jit::wait_back_end_held();
    assert!(crate::jit::realtime_out(late), "the new root's build did not go off the owner");
    assert!(!crate::jit::__relax_realtime_compiled(ticket), "compiled() while a reached slot's build was out");
    assert!(crate::jit::__relax_realtime_lazy(ticket) > 0, "nothing lazy while a reached slot's build was out");
    crate::jit::hold_back_ends(false);
    while !crate::jit::__relax_realtime_compiled(late_ticket) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(crate::jit::__relax_realtime_compiled(ticket));
    let mut result = 0u32;
    unsafe { crate::jit::call_jit(up, late_entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(result, 5);
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A given-back reached slot's fronts are made on the owner and its back end goes off it again, to
/// its reach build (realtime_split); its inline candidates stay in its flight until that back end
/// ends. Nobody waits for such a back end while no reach build has taken it: whoever waits for that
/// flight runs it -- the owner's front that needs a candidate of it (another given-back slot's,
/// here). (11-19: the owner of a large app's run waited 2,300 s on a
/// candidate its own split had put in flight, the reach build that would end it held back by the
/// pool, main waiting on the owner.)
#[test]
fn realtime_split_back_end_runs_on_its_waiter() {
    const CHILD: &str = "RELAX_RT_SPLIT_WAIT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_split_back_end_runs_on_its_waiter", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-split-wait-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "#[inline]\npub fn gain(x: u32) -> u32 { x * 3 + 1 }\npub fn first(out: &mut u32) { *out = gain(*out); }\npub fn second(out: &mut u32) { *out = gain(*out) + 2; }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_split_wait_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (gain, first, second) = (def("gain"), def("first"), def("second"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    // as `makepad run` builds: back ends run off the owner
    crate::jit::enable_pipelining(&u.prog.session.options);
    let (cand, a, b, a_entry, b_entry) = crate::owner::call(crate::owner::Class::Program, || {
        let cand = u.fn_id(crate::jit::FnKey::Inst(gain, vec![]));
        let a = u.fn_id(crate::jit::FnKey::Inst(first, vec![]));
        let b = u.fn_id(crate::jit::FnKey::Inst(second, vec![]));
        (cand, a, b, u.entry(a), u.entry(b))
    });
    // the reach builds stay queued, as the pool's reserve held them
    crate::jit::hold_reach_builds(true);
    let upn = up as usize;
    assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_split_now(upn as *mut crate::jit::Unit, a) }), "first's fronts were not split from its back end");
    assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { (&*up).fns[cand as usize].is_inflight(std::sync::atomic::Ordering::Acquire) }), "the inline candidate is not in first's flight");
    // the owner's next split needs that candidate: it must not wait for the held back end
    let split = std::thread::spawn(move || crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_split_now(upn as *mut crate::jit::Unit, b) }));
    let owner = crate::owner::owner_tid();
    // (a failure leaves the owner or the job reading the unit: it is not dropped under them)
    while !split.is_finished() {
        if crate::waits::of(owner).is_some_and(|w| w.kind == crate::waits::Kind::Build && w.object == cand as u64) {
            std::mem::forget(u);
            panic!("the owner waits for the candidate's flight, whose back end only the held reach build runs: it waits for itself");
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(split.join().unwrap(), "second's fronts were not split from its back end");
    assert_eq!(crate::jit::realtime_split_counts(), [2, 0, 1], "split, back ends run by reach builds, run by a wait");
    // the reach builds run: the ones whose back end a waiter ran walk the installed code
    crate::jit::hold_reach_builds(false);
    while crate::jit::realtime_out(a) || crate::jit::realtime_out(b) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(crate::jit::realtime_split_counts(), [2, 1, 1]);
    let run = |entry| {
        let mut out = 5u32;
        unsafe { crate::jit::call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        out
    };
    assert_eq!((run(a_entry), run(b_entry)), (16, 18));
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// std::relax::realtime_thread marks the calling thread only, for good: is_realtime_thread
/// (what counts a lazy compile in realtime_misses) answers so there, not on other threads.
#[test]
fn realtime_thread_marks_the_calling_thread() {
    let marked = std::thread::spawn(|| {
        let before = crate::jit::is_realtime_thread();
        crate::jit::__relax_realtime_thread();
        (before, crate::jit::is_realtime_thread())
    }).join().unwrap();
    assert_eq!(marked, (false, true));
    assert!(!std::thread::spawn(crate::jit::is_realtime_thread).join().unwrap(), "another thread is not marked");
}

/// An app's arms run's hole: the marked root calls through `dyn Route` (its value holds no trait object),
/// and other code makes the first `Box<Ded> -> Box<dyn Route>` after the mark, and a second type's
/// after the reach is done. The root's lowering names the trait object it calls through, so the
/// reach follows its vtables: the strict ready is false the moment a new one is made (polled
/// right after the unsizing code ran), true once its methods are compiled, and the real-time
/// thread then meets no lazy compile.
#[test]
fn realtime_reach_follows_vtables_made_after_the_mark() {
    const CHILD: &str = "RELAX_RT_DYN_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_follows_vtables_made_after_the_mark", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-dyn-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "pub trait Route { fn next(&mut self) -> u32; }\n\
        pub struct Ded(pub u32);\n\
        impl Route for Ded { fn next(&mut self) -> u32 { self.0 += 3; self.0 } }\n\
        pub struct Arc2(pub u32);\n\
        impl Route for Arc2 { fn next(&mut self) -> u32 { self.0 * 7 } }\n\
        #[repr(C)]\n\
        pub struct Cell { pub route: Option<Box<dyn Route>>, pub out: u32 }\n\
        pub fn run(c: &mut Cell) { if let Some(r) = c.route.as_mut() { c.out = r.next(); } }\n\
        pub fn start(c: &mut Cell) { c.route = Some(Box::new(Ded(1))); }\n\
        pub fn switch(c: &mut Cell) { c.route = Some(Box::new(Arc2(6))); }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_dyn_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, start_d, switch_d) = (def("run"), def("start"), def("switch"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, [run_e, start_e, switch_e]) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = [run_d, start_d, switch_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (ids[0], ids.map(|id| u.entry(id)))
    });
    // the Cell (#[repr(C)]: the Option<Box<dyn Route>> as data and vtable words, then `out`), None
    let mut cell = [0u64; 3];
    let cp = cell.as_mut_ptr() as u64;
    let call = |entry: u64| unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, entry, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    // `run` on a real-time thread: its result and the lazy compiles it met
    let run_rt = move |cp: u64| std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *((cp + 16) as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    // the method `next` of the vtable the cell holds now (its second word): compiled?
    let next_built = || crate::owner::call(crate::owner::Class::Program, || {
        let vtable = unsafe { *((cp + 8) as *const u64) };
        let id = u.thunk_slot(unsafe { *((vtable + 24) as *const u64) });
        id.is_some_and(|id| u.fns[id as usize].is_compiled())
    });
    let compiled = |t| crate::jit::__relax_realtime_compiled(t);
    // the mark, then at once the first unsizing (an app's arms run's order), polled right after it ran
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    call(start_e);
    assert!(!compiled(ticket) || next_built(), "compiled right after the first `Box<Ded> -> Box<dyn Route>`, with `<Ded as Route>::next` lazy");
    wait_realtime_compiled(ticket);
    assert!(next_built(), "compiled, with `<Ded as Route>::next` lazy");
    assert_eq!(run_rt(cp), (4, 0), "the real-time thread met a lazy compile");
    // a second type's vtable, made after the reach is done: false at once, until it is compiled
    call(switch_e);
    assert!(!compiled(ticket) || next_built(), "compiled right after the first `Box<Arc2> -> Box<dyn Route>`, with `<Arc2 as Route>::next` lazy");
    wait_realtime_compiled(ticket);
    assert_eq!(run_rt(cp), (42, 0), "the real-time thread met a lazy compile");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The reach follows the trait objects its root is handed however deep they are held: the root's
/// `&mut Cell` holds a `Vec<Stage>`, each stage a `Box<dyn Route>` (in a struct, in a vector's
/// buffer behind its raw pointer). Other code makes the vtable after the mark; the real-time
/// thread meets no lazy compile.
#[test]
fn realtime_reach_follows_trait_objects_held_deep_in_the_roots_value() {
    const CHILD: &str = "RELAX_RT_DEEP_DYN_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_follows_trait_objects_held_deep_in_the_roots_value", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-deep-dyn-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "pub trait Route { fn next(&mut self) -> u32; }\n\
        pub struct Ded(pub u32);\n\
        impl Route for Ded { fn next(&mut self) -> u32 { self.0 += 3; self.0 } }\n\
        pub struct Stage { pub k: u32, pub route: Box<dyn Route> }\n\
        #[repr(C)]\n\
        pub struct Cell { pub out: u32, pub stages: Vec<Stage> }\n\
        pub fn run(c: &mut Cell) { let mut n = 0; for s in c.stages.iter_mut() { n += s.k * s.route.next(); } c.out = n; }\n\
        pub fn start(c: &mut Cell) { unsafe { std::ptr::write(&mut c.stages, vec![Stage { k: 2, route: Box::new(Ded(1)) }]) } }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_deep_dyn_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, start_d) = (def("run"), def("start"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, [run_e, start_e]) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = [run_d, start_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (ids[0], ids.map(|id| u.entry(id)))
    });
    // the Cell (#[repr(C)]: `out`, then the Vec's words)
    let mut cell = [0u64; 8];
    let cp = cell.as_mut_ptr() as u64;
    // the mark, then the first `Box<Ded> -> Box<dyn Route>` (made by other code, after it)
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    unsafe { crate::jit::call_jit(up, start_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    wait_realtime_compiled(ticket);
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *(cp as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (8, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An app's red present in the fast bucket (`<ScriptErrorRecord as Debug>` built ahead, not provided):
/// the reach followed every vtable of every trait-object type real-time code calls through, and
/// std's own are the whole program (a formatter's `dyn Write`, derived Debug's `dyn Debug`, a
/// `Once`'s `dyn FnMut`, a table's hasher, a thread's `dyn FnOnce`). A virtual call takes only its
/// own word of the vtables of its own trait-object type (its call-site note). Here the root passes
/// its own closure as `&mut dyn FnMut(u32)` and calls one method of a `&dyn Op` it makes; other code
/// made a `Box<dyn FnMut(u64)>` of another closure before the mark. Neither that closure (another
/// trait-object type) nor `Op::b` (a word no call names) is real-time code, so their callees stay
/// out of the reach, and the real-time thread still meets no lazy compile. (A closure other code
/// made as a `dyn FnMut(u32)` is taken: a call site cannot tell who made the object it is handed.)
#[test]
fn realtime_reach_skips_trait_objects_it_only_makes_itself() {
    const CHILD: &str = "RELAX_RT_OWN_DYN_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_skips_trait_objects_it_only_makes_itself", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-own-dyn-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "#[inline(never)]\n\
        pub fn each(f: &mut dyn FnMut(u32), n: u32) { for i in 0..n { f(i) } }\n\
        #[inline(never)]\n\
        pub fn helper(i: u32) -> u32 { i * 9 }\n\
        #[repr(C)]\n\
        pub struct Cell { pub out: u32 }\n\
        pub trait Op { fn a(&self) -> u32; fn b(&self) -> u32; }\n\
        pub struct Two(pub u32);\n\
        impl Op for Two {\n\
            #[inline(never)]\n\
            fn a(&self) -> u32 { self.0 + 1 }\n\
            #[inline(never)]\n\
            fn b(&self) -> u32 { helper2(self.0) }\n\
        }\n\
        #[inline(never)]\n\
        pub fn helper2(i: u32) -> u32 { i * 7 }\n\
        #[inline(never)]\n\
        pub fn first(o: &dyn Op) -> u32 { o.a() }\n\
        pub fn run(c: &mut Cell) { let mut s = 0; each(&mut |i| s += i, 4); c.out = s + first(&Two(1)); }\n\
        pub fn make(c: &mut Cell) { let f: Box<dyn FnMut(u64)> = Box::new(|i| { c_out(helper(i as u32)); }); c.out = 1; std::mem::forget(f); }\n\
        #[inline(never)]\n\
        pub fn c_out(_: u32) {}\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_own_dyn_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, make_d, helper_d, helper2_d) = (def("run"), def("make"), def("helper"), def("helper2"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, run_e, make_e, helper, helper2) = crate::owner::call(crate::owner::Class::Program, || {
        let [r, m, h, h2] = [run_d, make_d, helper_d, helper2_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (r, u.entry(r), u.entry(m), h, h2)
    });
    let mut cell = [0u32];
    let cp = cell.as_mut_ptr() as u64;
    // the other closure's `Box<dyn FnMut(u32)>`: its vtable exists before the mark
    unsafe { crate::jit::call_jit(up, make_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(cell[0], 1);
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    assert!(!crate::jit::realtime_reached(helper), "the reach took in `helper`, which only a closure other code made as a `dyn FnMut(u64)` calls (vtables of a trait-object type no call names followed)");
    assert!(!crate::jit::realtime_reached(helper2), "the reach took in `helper2`, which only `Op::b` calls (a vtable word no call names followed)");
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *(cp as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (8, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The type behind a vtable crosses only when the vtable joined through crossing, not when reached
/// code only names it. Here the root calls a closure it makes itself, as `&mut dyn FnMut(u32)`,
/// and the closure calls `show` on a `&dyn Show` of the root's own value; other code made a
/// `Box<dyn Show>` of another type before the mark. The closure's captures are values the root
/// held, so its type does not cross and `dyn Show` does not either: the other type's `show` and
/// its callee stay out of the reach (before rule 4 they joined, as every `dyn Debug` vtable of a
/// program joined behind a formatting closure), and the real-time thread meets no lazy compile.
#[test]
fn realtime_reach_does_not_cross_through_a_closure_it_makes_itself() {
    const CHILD: &str = "RELAX_RT_NAMED_CLOSURE_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_does_not_cross_through_a_closure_it_makes_itself", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-named-closure-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "pub trait Show { fn show(&self) -> u32; }\n\
        pub struct Mine(pub u32);\n\
        impl Show for Mine {\n\
            #[inline(never)]\n\
            fn show(&self) -> u32 { self.0 + 2 }\n\
        }\n\
        pub struct Other(pub u32);\n\
        impl Show for Other {\n\
            #[inline(never)]\n\
            fn show(&self) -> u32 { helper(self.0) }\n\
        }\n\
        #[inline(never)]\n\
        pub fn helper(i: u32) -> u32 { i * 9 }\n\
        #[inline(never)]\n\
        pub fn each(f: &mut dyn FnMut(u32), n: u32) { for i in 0..n { f(i) } }\n\
        #[repr(C)]\n\
        pub struct Cell { pub out: u32 }\n\
        pub fn run(c: &mut Cell) { let m = Mine(1); let d: &dyn Show = &m; let mut s = 0; each(&mut |i| s += i + d.show(), 3); c.out = s; }\n\
        pub fn make(c: &mut Cell) { let o: Box<dyn Show> = Box::new(Other(3)); c.out = 1; std::mem::forget(o); }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_named_closure_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, make_d, helper_d) = (def("run"), def("make"), def("helper"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, run_e, make_e, helper) = crate::owner::call(crate::owner::Class::Program, || {
        let [r, m, h] = [run_d, make_d, helper_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (r, u.entry(r), u.entry(m), h)
    });
    let mut cell = [0u32];
    let cp = cell.as_mut_ptr() as u64;
    // the other type's `Box<dyn Show>`: its vtable exists before the mark
    unsafe { crate::jit::call_jit(up, make_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(cell[0], 1);
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    assert!(!crate::jit::realtime_reached(helper), "the reach took in `helper`, which only `Other::show` calls: the closure the root made itself crossed its captured `&dyn Show`");
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *(cp as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (12, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An app run's misses on a node (24 lazy compiles on the real-time thread, drop glue of generic
/// containers and core::fmt's float path): code ran before the mark (the planner's simulation), so
/// the reach found slots compiled already whose RIR was dropped after their install. A drop glue's
/// references were never read again (only fns' RIR was rebuilt), and with a disk cache a lookup
/// that missed left the last entry's references in place. Here `warm` compiles `take` and the drop
/// glue of `Option<Item>` (dropping `None`: the glue of `Item`, its `Vec` and its `Weak` stay
/// lazy) and formats an integer; the marked `run` drops a `Some` and formats a float.
#[test]
fn realtime_reach_walks_code_that_ran_before_the_mark() {
    const CHILD: &str = "RELAX_RT_WARM_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_walks_code_that_ran_before_the_mark", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-warm-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "use std::rc::{Rc, Weak};\n\
        pub struct Item(pub Vec<u32>, pub Weak<u32>);\n\
        #[inline(never)]\n\
        pub fn take(o: Option<Item>) -> u32 { match &o { Some(i) => i.0.len() as u32, None => 0 } }\n\
        #[repr(C)]\n\
        pub struct Cell { pub x: u32, pub out: u32 }\n\
        pub fn warm(c: &mut Cell) { c.out = take(None) + format!(\"{}\", c.x).len() as u32; }\n\
        pub fn run(c: &mut Cell) {\n\
            let rc = Rc::new(c.x);\n\
            let n = take(Some(Item(vec![c.x, 2, 3], Rc::downgrade(&rc))));\n\
            let s = format!(\"{:.3}\", c.x as f64 * 1.5);\n\
            c.out = n + s.len() as u32;\n\
        }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_warm_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, warm_d) = (def("run"), def("warm"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, [run_e, warm_e]) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = [run_d, warm_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (ids[0], ids.map(|id| u.entry(id)))
    });
    let mut cell = [2u32, 0];
    let cp = cell.as_mut_ptr() as u64;
    // what ran before the mark
    unsafe { crate::jit::call_jit(up, warm_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    assert_eq!(cell[1], 1);
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *((cp + 4) as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (3 + 5, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Waits until the real-time reach of `ticket` is compiled, with no wall-clock limit (as lazy_tests):
/// a reach that never finishes hangs the test, and a loaded machine only makes it slower (a 10 s
/// cap failed three suite copies at once with the code cache off).
fn wait_realtime_compiled(ticket: u64) {
    while !crate::jit::__relax_realtime_compiled(ticket) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// What an app run's misses on a node were, on a cold store: the marked root formats floats
/// (core::fmt's float path is reached through the formatter fn pointer an `Argument` holds, data the
/// reach reads) and drops containers (`Vec`, `vec::IntoIter`, `array::IntoIter`, `Weak`: drop glue
/// of generic types). Nothing else ran before the mark: the reach alone compiles them, and the
/// real-time thread meets no lazy compile (the narrowed trait-object reach keeps this).
#[test]
fn realtime_reach_covers_float_formatting_and_container_drops() {
    const CHILD: &str = "RELAX_RT_FMT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_covers_float_formatting_and_container_drops", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-fmt-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "use std::rc::Rc;\n\
        #[repr(C)]\n\
        pub struct Cell { pub x: u32, pub out: u32 }\n\
        pub fn run(c: &mut Cell) {\n\
            let s = format!(\"{:.3} {}\", c.x as f64 * 1.5, c.x as f32 / 3.0);\n\
            let v: Vec<u32> = vec![c.x, 2, 3];\n\
            let mut n = 0;\n\
            for a in v.clone().into_iter() { n += a; }\n\
            for a in [c.x, 7] { n += a; }\n\
            let rc = Rc::new(c.x);\n\
            let w = Rc::downgrade(&rc);\n\
            drop(rc);\n\
            drop(w);\n\
            drop(v);\n\
            c.out = s.len() as u32 + n;\n\
        }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_fmt_app", false).unwrap();
    let run_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "run").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, run_e) = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(run_d, vec![]));
        (id, u.entry(id))
    });
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    let mut cell = [2u32, 0];
    let cp = cell.as_mut_ptr() as u64;
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *((cp + 4) as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    let want = format!("{:.3} {}", 2f64 * 1.5, 2f32 / 3.0).len() as u32 + (2 + 2 + 3) + (2 + 7);
    assert_eq!((out, misses), (want, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A tier-up of real-time code whose new code calls fns that never had code (an O3 build
/// calling a fn nothing called before, which calls another such fn): those are compiled
/// before the new code is installed, the old code running meanwhile, so the real-time
/// thread meets no lazy compile. An install whose references were not walked before it is a hole
/// the install says and counts (realtime_holes), so a pass never rests on the walk after it
/// winning the race against the real-time thread. (An app's arm lab met such compiles of thread-local
/// accessors in its armed loop.)
#[test]
fn realtime_tier_up_compiles_new_callees_before_its_install() {
    const CHILD: &str = "RELAX_RT_TIER_UP_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_tier_up_compiles_new_callees_before_its_install", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use relax_backend::rir::{Callee, Func};
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-tier-up-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "#[inline(never)] pub fn three_hundred() -> u32 { 300 }\n\
        #[inline(never)] pub fn first(out: &mut u32) { *out += 1; }\n\
        #[inline(never)] pub fn third(out: &mut u32) { *out += three_hundred(); }\n\
        pub fn value(out: &mut u32) { *out = 0; first(out); }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_tier_up_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let defs: Vec<_> = ["value", "first", "third", "three_hundred"].iter().map(|n| def(n)).collect();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (slots, root_e) = crate::owner::call(crate::owner::Class::Program, || {
        let s: Vec<u32> = defs.iter().map(|&d| u.fn_id(crate::jit::FnKey::Inst(d, vec![]))).collect();
        let e = u.entry(s[0]);
        (s, e)
    });
    let [root, first, third, three_hundred] = slots[..] else { unreachable!() };
    // (the O3 build below is the root's first: the reach queues none of its own)
    let tier1 = u.tier1.take();
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    let mut cell = [0u32];
    let cp = cell.as_mut_ptr() as u64;
    // (value, lazy compiles) of a call on a real-time thread
    let rt_call = || std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, root_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *(cp as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!(rt_call(), (1, 0), "the marked code met lazy compiles");
    for (s, name) in [(third, "third"), (three_hundred, "three_hundred")] {
        assert!(!u.fns[s as usize].is_compiled(), "`{name}` has code before any code calls it");
    }
    // the new code's call goes to `to` where the code it replaces called `from`
    let redirect = |f: &mut Func, from: u32, to: u32| {
        let mut n = 0;
        for bi in 0..f.blocks.len() {
            let mut b = f.blocks.at_mut(bi);
            for i in &mut *b.insts_mut() {
                if matches!(f.ops.as_call(i), Some(relax_backend::rir::CallRef { callee: Callee::Fn(t), .. }) if t == from) {
                    f.ops.set_callee(i, Callee::Fn(to));
                    n += 1;
                }
            }
        }
        n
    };
    // O3 (inspect's edit hook), as after the first present: its code calls `third`
    u.tier1 = tier1;
    crate::jit::FIRST_PRESENT.store(true, Ordering::Release);
    let mut n = 0;
    let mut edit = |f: &mut Func, _: &crate::jit::Unit| n += redirect(f, first, third);
    assert!(unsafe { crate::jit::compile_tier1_inspect(up, root, Some(&mut edit)) }, "the O3 build was not installed");
    assert_eq!(n, 1, "the root's RIR calls `first` once");
    assert_eq!(rt_call(), (300, 0), "O3: the new code (it calls `third`, which calls `three_hundred`) runs without lazy compiles");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "O3: the new code was installed before its references were walked");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The reach reads the references of the code a real-time slot runs, not those of another version
/// of it. An earlier run stored `run`'s O3 code (the generic `twice` inlined, `more` called); this
/// run installs baseline code for it, which calls `twice` (code built before its key's entry was
/// there, or placed from a startup image older than the entry). The walk must follow the installed
/// code's calls: an app's arm lab's loop met lazy compiles of closures that only the code it ran
/// called (11-11).
#[test]
fn realtime_reach_reads_the_installed_code() {
    const CHILD: &str = "RELAX_RT_INSTALLED_TEST";
    const DIR: &str = "RELAX_RT_INSTALLED_TEST_DIR";
    let Ok(phase) = std::env::var(CHILD) else {
        let dir = std::env::temp_dir().join(format!("relax-rt-installed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("app/src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(dir.join("app/src/lib.rs"), "#[repr(C)]\n\
            pub struct Cell { pub x: u32, pub out: u32 }\n\
            fn twice<F: Fn(u32) -> u32>(f: F, x: u32) -> u32 { f(f(x)) }\n\
            #[inline(never)] pub fn more(x: u32) -> u32 { x + 1 }\n\
            pub fn run(c: &mut Cell) { let k = c.x; c.out = more(twice(|v| v * 3 + k, c.x)); }\n").unwrap();
        for phase in ["earlier", "now"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lazy_reload_tests::realtime_reach_reads_the_installed_code", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, phase).env(DIR, &dir).env("RELAX_GANDALF_ALL", "0").env("RELAX_SPEC", "0"));
            let out = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && out.contains("1 passed"), "{phase}: {out}\n{}", String::from_utf8_lossy(&output.stderr));
        }
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    use std::sync::atomic::Ordering;
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    crate::borrowck::lazy::disable_gandalf();
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
    std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_installed_app", false).unwrap();
    let run_d = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "run").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let run = crate::owner::call(crate::owner::Class::Program, || {
        let mut cache = crate::cache::Cache::open(&u, crate::cache::Mode::ReadOnly).unwrap();
        cache.mode = crate::cache::Mode::On;
        u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
        u.fn_id(crate::jit::FnKey::Inst(run_d, vec![]))
    });
    let names = |u: &crate::jit::Unit, ids: &[u32]| ids.iter().map(|&s| u.fns[s as usize].name().to_string()).collect::<Vec<_>>();
    if phase == "earlier" {
        // the earlier run: `run`'s O3 code, `twice` and the closure inlined, is its stored entry
        crate::owner::call(crate::owner::Class::Program, || {
            let (code, map, relocs) = unsafe { crate::jit::compile_fn(up, run) }.unwrap();
            u.install(run, &code, &relocs, map, 0).unwrap();
        });
        crate::jit::FIRST_PRESENT.store(true, Ordering::Release);
        assert!(unsafe { crate::jit::compile_tier1(up, run) }, "the O3 build was not installed");
        let spill = crate::owner::call(crate::owner::Class::Program, || {
            let inlined = names(&u, u.body_deps.get(&run).map_or(&[][..], |v| &v[..]));
            assert!(inlined.iter().any(|n| n.contains("twice")), "the O3 build inlines `twice` (else this fixture proves nothing): it took in {inlined:?}");
            u.flush_cache_records();
            u.cache.as_mut().unwrap().spill_take().unwrap()
        });
        assert!(spill.write().unwrap() > 0, "the O3 entry was not written");
        std::mem::forget(u);
        return;
    }
    // this run: baseline code for `run` (no inlining), built without the stored entry; its RIR
    // dropped at the install, as drop_completed_body drops it
    let (run_e, callees) = crate::owner::call(crate::owner::Class::Program, || {
        let cache = u.cache.take();
        u.fns[run as usize].set_baseline_hint(true, Ordering::Relaxed);
        let (code, map, relocs) = unsafe { crate::jit::compile_fn(up, run) }.unwrap();
        u.cache = cache;
        u.install(run, &code, &relocs, map, 0).unwrap();
        let f = &mut u.fns[run as usize];
        f.meta_mut().rir = None;
        f.meta_mut().normal_rir = None;
        f.meta_mut().lowering = None;
        let mut callees: Vec<u32> = relocs.iter().filter_map(|r| match r.target {
            relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) | relax_backend::rir::Reloc::Thunk(c) | relax_backend::rir::Reloc::Slot(c) if c != run => Some(c),
            _ => None,
        }).collect();
        callees.sort_unstable();
        callees.dedup();
        (u.entry(run), callees)
    });
    let called = names(&u, &callees);
    assert!(called.iter().any(|n| n.contains("twice")), "the installed code calls `twice` (else this fixture proves nothing): it calls {called:?}");
    // the earlier run's entry is what a lookup of `run` links now, and it does not call `twice`
    let stored = crate::owner::call(crate::owner::Class::Program, || {
        let linked = unsafe { crate::jit::cache_lookup(up, run) };
        let called: Vec<u32> = linked.iter().flat_map(|(_, _, relocs)| relocs).filter_map(|r| match r.target {
            relax_backend::rir::Reloc::Call(c) | relax_backend::rir::Reloc::Body(c) | relax_backend::rir::Reloc::Slot(c) => Some(c),
            _ => None,
        }).collect();
        (linked.is_some(), names(&u, &called))
    });
    assert!(stored.0 && stored.1.iter().any(|n| n.contains("more")) && !stored.1.iter().any(|n| n.contains("twice")), "the disk cache holds `run`'s O3 entry, which calls `more` and not `twice` (else this fixture proves nothing): linked {}, it calls {:?}", stored.0, stored.1);
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![run]) });
    wait_realtime_compiled(ticket);
    let missed: Vec<String> = callees.iter().filter(|&&c| !crate::jit::realtime_reached(c)).map(|&c| u.fns[c as usize].name().to_string()).collect();
    assert!(missed.is_empty(), "the reach did not take in what the installed code calls: {missed:?} (it read another version's references)");
    let mut cell = [2u32, 0];
    let cp = cell.as_mut_ptr() as u64;
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *((cp + 4) as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (27, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
}

/// The root calls a method on the object in a static, the fn pointer in its argument, and
/// the fn pointer in a static table. All three callees must be ready before the first call. No
/// static is a crossing source (its type names neither the direction nor the value), so the trait
/// object handed over through the static is marked where it is installed (std::relax::realtime).
#[test]
fn realtime_reach_follows_calls_through_statics_and_fn_pointers() {
    const CHILD: &str = "RELAX_RT_DATA_CALLS_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_follows_calls_through_statics_and_fn_pointers", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-data-calls-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "use std::sync::Mutex;\n\
        pub trait Route { fn next(&mut self) -> u32; }\n\
        pub struct Ded(pub u32);\n\
        impl Route for Ded { fn next(&mut self) -> u32 { self.0 += 3; self.0 } }\n\
        pub static ROUTE: Mutex<Option<Box<dyn Route + Send>>> = Mutex::new(None);\n\
        #[inline(never)] pub fn more(x: u32) -> u32 { x * 5 + 1 }\n\
        #[inline(never)] pub fn triple(x: u32) -> u32 { x * 3 }\n\
        pub static TABLE: [fn(u32) -> u32; 1] = [triple];\n\
        #[repr(C)]\n\
        pub struct Cell { pub x: u32, pub out: u32, pub f: Option<fn(u32) -> u32> }\n\
        pub fn run(c: &mut Cell) {\n\
            let n = match ROUTE.lock() { Ok(mut r) => r.as_mut().map_or(0, |r| r.next()), Err(_) => 0 };\n\
            let m = match c.f { Some(f) => f(c.x), None => 0 };\n\
            c.out = n * 100 + m + TABLE[0](c.x);\n\
        }\n\
        pub fn start(c: &mut Cell) { c.f = Some(more); }\n\
        pub fn later() {\n            let r: Box<dyn Route + Send> = Box::new(Ded(1));\n            let _ = std::relax::realtime(&*r, None);\n            if let Ok(mut slot) = ROUTE.lock() { *slot = Some(r); }\n        }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_data_calls_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let [run_d, start_d, later_d, more_d, triple_d] = ["run", "start", "later", "more", "triple"].map(def);
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, more, triple, [run_e, start_e, later_e]) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = [run_d, start_d, later_d, more_d, triple_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (ids[0], ids[3], ids[4], [ids[0], ids[1], ids[2]].map(|id| u.entry(id)))
    });
    // the Cell (#[repr(C)]: `x`, `out`, then the fn pointer)
    let mut cell = [0u64; 2];
    cell[0] = 2;
    let cp = cell.as_mut_ptr() as u64;
    // the fn pointer is stored before the mark, the trait object after it (other code, both); the
    // trait object's mark is the next ticket
    unsafe { crate::jit::call_jit(up, start_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    unsafe { crate::jit::call_jit(up, later_e, 0) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    wait_realtime_compiled(ticket + 1);
    let next = crate::owner::call(crate::owner::Class::Program, || u.fns.iter().position(|f| f.name().contains("Ded as") && f.name().ends_with("::next")));
    // Report each missing target before running any of them.
    let holes: Vec<&str> = [
        (!next.is_some_and(|n| crate::jit::realtime_reached(n as u32))).then_some("the trait object marked as it went into the static: `<Ded as Route>::next` not reached"),
        (!crate::jit::realtime_reached(more)).then_some("the fn pointer in the root's value: `more` not reached"),
        (!crate::jit::realtime_reached(triple)).then_some("the fn pointer in TABLE: triple not reached"),
    ].into_iter().flatten().collect();
    assert!(holes.is_empty(), "{}", holes.join("; "));
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *((cp + 4) as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (4 * 100 + 11 + 6, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The reach takes in only what real-time code can call (11-18: a call-site rule took 356,121 slots
/// into a game's set, against 1,816, and its cold start spent the owner on walking them). The root
/// fills a HashMap, inits a OnceLock and a thread-local. Other code does the same for its own type:
/// the same erased helpers (a table's rehash drop and a slot's destructor are `fn(*mut u8)`,
/// a once init is `dyn FnMut(&OnceState)`) and a `fn(*mut u8)` of its own in a static the root
/// never names. The root's value holds a slot for the other code's trait object, which the root
/// never calls (its key crosses, no word of it is called: a hub type's case). None of the other
/// code's slots joins the set, and the real-time thread still meets no lazy compile.
#[test]
fn realtime_reach_leaves_out_other_codes_erased_helpers() {
    const CHILD: &str = "RELAX_RT_ERASED_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::realtime_reach_leaves_out_other_codes_erased_helpers", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-rt-erased-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(dir.join("app/src/lib.rs"), "use std::cell::RefCell;\n\
        use std::collections::HashMap;\n\
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};\n\
        use std::sync::OnceLock;\n\
        static RT_ONCE: OnceLock<u32> = OnceLock::new();\n\
        thread_local! { static RT_LOCAL: RefCell<Vec<u32>> = RefCell::new(Vec::new()); }\n\
        pub trait OtherTrait { fn other_poke(&self) -> u64; }\n\
        pub struct OtherImpl(pub u64);\n\
        impl OtherTrait for OtherImpl {\n\
            #[inline(never)]\n\
            fn other_poke(&self) -> u64 { other_dropped(self.0); self.0 }\n\
        }\n\
        #[repr(C)]\n\
        pub struct Cell { pub out: u32, pub hold: Option<Box<dyn OtherTrait>> }\n\
        pub fn run(c: &mut Cell) {\n\
            let mut m: HashMap<u32, Vec<u32>> = HashMap::new();\n\
            for i in 0..40 { m.insert(i, vec![i]); }\n\
            m.retain(|k, _| k % 2 == 0);\n\
            let o = *RT_ONCE.get_or_init(|| 7);\n\
            let l = RT_LOCAL.with(|v| { v.borrow_mut().push(1); v.borrow().len() as u32 });\n\
            c.out = m.len() as u32 + o + l;\n\
        }\n\
        pub struct OtherState { pub name: String, pub n: u64 }\n\
        impl Drop for OtherState { fn drop(&mut self) { other_dropped(self.n) } }\n\
        static OTHER_SEEN: AtomicU64 = AtomicU64::new(0);\n\
        static OTHER_ONCE: OnceLock<String> = OnceLock::new();\n\
        thread_local! { static OTHER_LOCAL: RefCell<Vec<OtherState>> = RefCell::new(Vec::new()); }\n\
        pub static OTHER_HOOK: AtomicUsize = AtomicUsize::new(0);\n\
        #[inline(never)]\n\
        pub fn other_dropped(n: u64) { OTHER_SEEN.fetch_add(n, Ordering::Relaxed); }\n\
        #[inline(never)]\n\
        pub fn other_init() -> String { String::from(\"other\") }\n\
        #[inline(never)]\n\
        pub unsafe fn other_erased(p: *mut u8) { other_dropped(p as u64) }\n\
        pub fn other() {\n\
            let mut m: HashMap<u64, OtherState> = HashMap::new();\n\
            for i in 0..40 { m.insert(i, OtherState { name: other_init(), n: i }); }\n\
            m.retain(|k, _| k % 2 == 0);\n\
            let s = OTHER_ONCE.get_or_init(other_init);\n\
            OTHER_LOCAL.with(|v| v.borrow_mut().push(OtherState { name: s.clone(), n: 1 }));\n\
            OTHER_HOOK.store(other_erased as unsafe fn(*mut u8) as usize, Ordering::Relaxed);\n\
            let held: Box<dyn OtherTrait> = Box::new(OtherImpl(2));\n\
            OTHER_SEEN.fetch_add(held.other_poke(), Ordering::Relaxed);\n\
            std::mem::forget(held);\n\
        }\n").unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "rt_erased_app", false).unwrap();
    let def = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (run_d, other_d) = (def("run"), def("other"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let upn = up as usize;
    let (root, run_e, other_e) = crate::owner::call(crate::owner::Class::Program, || {
        let [r, o] = [run_d, other_d].map(|d| u.fn_id(crate::jit::FnKey::Inst(d, vec![])));
        (r, u.entry(r), u.entry(o))
    });
    // the other code runs first: its helpers are compiled, and the addresses it took are known
    unsafe { crate::jit::call_jit(up, other_e, 0) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(up, vec![root]) });
    wait_realtime_compiled(ticket);
    let (reached, other): (usize, Vec<String>) = crate::owner::call(crate::owner::Class::Program, || {
        let reached = (0..u.fns.len() as u32).filter(|&i| crate::jit::realtime_reached(i)).count();
        let other = u.fns.iter().enumerate()
            .filter(|(i, f)| crate::jit::realtime_reached(*i as u32) && ["OtherState", "OtherImpl", "other_poke", "other_dropped", "other_init", "other_erased"].iter().any(|n| f.name().contains(n)))
            .map(|(_, f)| f.name().to_string()).collect();
        (reached, other)
    });
    assert!(other.is_empty(), "{} of the {reached} slots in the set belong to the other code (its erased helpers' instances, the fn pointer it stored, or the methods of its trait object the root's value can hold but the root never calls): {}", other.len(), other.join(", "));
    // the Cell (#[repr(C)]: `out`, then the trait object's slot, None)
    let mut cell = [0u64; 3];
    let cp = cell.as_mut_ptr() as u64;
    let (out, misses) = std::thread::spawn(move || {
        crate::jit::__relax_realtime_thread();
        let before = crate::jit::__relax_realtime_misses();
        unsafe { crate::jit::call_jit(upn as *mut crate::jit::Unit, run_e, cp) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        (unsafe { *(cp as *const u32) }, crate::jit::__relax_realtime_misses() - before)
    }).join().unwrap();
    assert_eq!((out, misses), (20 + 7 + 1, 0), "the real-time thread met lazy compiles (RELAX_RT_TRACE=1 names them)");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0, "the real-time set had holes (said on stderr)");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An app's live edit on a node (ICEs "key in collected table", "variance declaration"): a new module
/// file whose structs (a `#[cfg(relax)]` field of a std type among them) an existing struct holds
/// in `Option` fields, filled through `get_or_insert_with`. The edit patches, the new code runs.
#[test]
fn live_new_module_types_edit() {
    const CHILD: &str = "RELAX_NEW_MODULE_EDIT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::live_new_module_types_edit", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-new-module-edit-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let v1 = r#"pub struct App { pub n: u32 }
impl App { pub fn step(&mut self) -> u32 { self.n += 1; self.n } }
pub fn value(out: &mut u32) {
    let mut a = App { n: 10 };
    *out = a.step();
}
"#;
    let v2 = r#"pub mod extra;
pub struct App { pub n: u32, pub rt: Option<extra::RtPath>, pub armed: Option<extra::RtArmed> }
impl App {
    pub fn step(&mut self) -> u32 {
        let rt = self.rt.get_or_insert_with(|| extra::RtPath::mark(Some(wake)));
        match rt.arm_for(extra::Mode::Real) {
            Ok(armed) => self.armed = armed,
            Err(_) => return 0,
        }
        self.n += rt.lazy() + 10 + self.armed.is_some() as u32;
        self.n
    }
}
extern "C" fn wake() {}
pub fn value(out: &mut u32) {
    let mut a = App { n: 10, rt: None, armed: None };
    *out = a.step();
}
"#;
    let extra = r#"pub enum Mode { Sim, Real }
pub struct RtPath {
    #[cfg(relax)]
    ticket: u64,
    wake: Option<extern "C" fn()>,
}
pub struct RtArmed {
    #[cfg(relax)]
    _guard: Vec<u8>,
}
impl RtPath {
    pub fn mark(wake: Option<extern "C" fn()>) -> RtPath {
        #[cfg(relax)]
        { RtPath { ticket: 1, wake } }
        #[cfg(not(relax))]
        { RtPath { wake } }
    }
    pub fn lazy(&self) -> u32 { if self.wake.is_some() { 0 } else { 1 } }
    pub fn arm(&self) -> Option<RtArmed> {
        #[cfg(relax)]
        { Some(RtArmed { _guard: vec![self.ticket as u8] }) }
        #[cfg(not(relax))]
        { Some(RtArmed {}) }
    }
    pub fn arm_for(&self, mode: Mode) -> Result<Option<RtArmed>, String> {
        match mode {
            Mode::Sim => Ok(None),
            Mode::Real => self.arm().map(Some).ok_or_else(|| format!("{} lazy", self.lazy())),
        }
    }
}
"#;
    std::fs::write(dir.join("app/src/lib.rs"), v1).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "new_module_edit_app", false).unwrap();
    // a live session of this app (its structs take field edits in place)
    crate::borrowck::event::set_app_scope(vec![app.clone()]);
    crate::layout::set_root_crate(app_crate);
    crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(crate::jit::FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    assert_eq!(run(), 11);
    let file = u.prog.def(value).file;
    std::fs::write(dir.join("app/src/extra.rs"), extra).unwrap();
    let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: v2.as_bytes().to_vec() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert_eq!(run(), 21);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A live edit that renames a struct field finds the fns using it from the field uses typeck
/// resolved. A generic fn whose body names the old field's name (`window`'s local `plans`, an app's
/// slice's `FieldPlans::window`) is read as typeck left it: instantiating it at its own
/// parameters for codegen has no answer (`<impl IntoIterator as IntoIterator>::IntoIter`), and
/// the edit failed as an internal compiler error (NoSolution).
#[test]
fn a_renamed_field_reads_generic_fns_as_typeck_left_them() {
    const CHILD: &str = "RELAX_RENAMED_FIELD_EDIT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::a_renamed_field_reads_generic_fns_as_typeck_left_them", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-renamed-field-edit-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let v1 = r#"pub struct Boundary { pub plans: bool }
pub fn window(layers: impl IntoIterator<Item = u32>) -> u32 {
    let mut plans = 0;
    for l in layers { plans += l; }
    plans
}
pub fn value(out: &mut u32) {
    let b = Boundary { plans: true };
    *out = if b.plans { window([1u32, 2, 3]) } else { 0 };
}
"#;
    let v2 = v1.replace("pub plans: bool", "pub ready: bool").replace("Boundary { plans: true }", "Boundary { ready: true }")
        .replace("if b.plans { window([1u32, 2, 3]) }", "if b.ready { window([1u32, 2, 3]) + 10 }");
    std::fs::write(dir.join("app/src/lib.rs"), v1).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "renamed_field_edit_app", false).unwrap();
    crate::borrowck::event::set_app_scope(vec![app.clone()]);
    crate::layout::set_root_crate(app_crate);
    crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(crate::jit::FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    assert_eq!(run(), 6);
    let file = u.prog.def(value).file;
    let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: v2.into_bytes() }]) };
    assert!(o.failure.is_none() && o.rung == Rung::Patch, "{:?}", o.lines);
    assert_eq!(run(), 16);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// `--lib` tests of a package whose dev-dependency depends back on it (M50): the harness crate
/// and the plain library the dependency links are two crates of one file. A live edit of that
/// file patches both, so a call through the dependency runs the new body too.
#[test]
fn a_live_edit_reaches_both_crates_of_a_lib_test_root() {
    const CHILD: &str = "RELAX_TWIN_CRATE_EDIT_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::a_live_edit_reaches_both_crates_of_a_lib_test_root", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-twin-crate-edit-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("twinlib/src")).unwrap();
    std::fs::create_dir_all(dir.join("twinuser/src")).unwrap();
    let v1 = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\npub fn value(out: &mut u32) { *out = f() * 100 + twinuser::through(); }\n";
    std::fs::write(dir.join("twinlib/src/lib.rs"), v1).unwrap();
    std::fs::write(dir.join("twinuser/src/lib.rs"), "pub fn through() -> u32 { twinlib::f() }\n").unwrap();
    let lib = dir.join("twinlib/src/lib.rs").to_string_lossy().into_owned();
    let user = dir.join("twinuser/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    crate::pmhost::install();
    let mut prog = Program::new(&session);
    let (core, std_deps) = crate::load_std_crates(&session, &mut prog).unwrap();
    let plain = prog.load_crate_deferred("twinlib", &lib, 2021, crate::program_cfg(&session, &[]), std_deps.clone()).unwrap();
    let mut deps = std_deps.clone();
    deps.push((prog.syms.intern("twinlib"), plain));
    let through = prog.load_crate_deferred("twinuser", &user, 2021, crate::program_cfg(&session, &[]), deps).unwrap();
    let mut cfg = crate::program_cfg(&session, &[]);
    cfg.set.push("test".to_string());
    let mut deps = std_deps;
    deps.push((prog.syms.intern("twinuser"), through));
    let harness = prog.load_crate_deferred("twinlib", &lib, 2021, cfg, deps).unwrap();
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::borrowck::event::set_app_scope(vec![lib.clone(), user.clone()]);
    crate::layout::set_root_crate(harness);
    crate::layout::LIVE_SESSION.store(true, std::sync::atomic::Ordering::Relaxed);
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == harness && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(crate::jit::FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    assert_eq!(run(), 101);
    let file = u.prog.def(value).file;
    let o = unsafe { apply(up, vec![Edit { file, path: lib.clone(), src: v1.replace("{ 1 }", "{ 2 }").into_bytes() }]) };
    assert!(o.failure.is_none() && o.rung == Rung::Patch, "{:?}", o.lines);
    // the harness copy's f and the plain copy's f (reached through twinuser) both changed
    assert_eq!(run(), 202);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A closure stored by the running version (a boxed handler) runs every later edit of its body,
/// and an edit's work stays flat however many came before: a patch installs at most two
/// forwarders per closure (the lineage's cell jumps to the newest version, the previous newest to
/// the cell) and copies no code into the older versions; every older version reaches the newest in
/// at most two jumps; a build of an older version's own body never lands in it (a tier-up would
/// bring back old code); a rolled-back patch brings back the forwarders it replaced. From the
/// third edit on, the once shim holds a copy of the replaced closure and its vtable shim holds
/// a copy of the once shim. Each edit installs exactly make, the code holding a copy of make,
/// the once shim and its vtable shim. A boxed closure a fn makes and drops: an edit that keeps
/// a version of it holds that version for a restart only once the fn ran it (a trait object of it was made).
#[test]
fn stored_closure_follows_edits_with_flat_work() {
    const CHILD: &str = "RELAX_STORED_CLOSURE_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::stored_closure_follows_edits_with_flat_work", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::jit::{FnKey, Unit};
    use crate::reload::{apply, Edit, Rung, HELD};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-stored-closure-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = |i: u32| format!(r#"use std::cell::RefCell;
thread_local! {{ static H: RefCell<Option<Box<dyn Fn(u32) -> u32>>> = RefCell::new(None); }}
fn make() -> Box<dyn Fn(u32) -> u32> {{
    let k = 3;
    Box::new(move |x| x * k + {i})
}}
pub fn value(out: &mut u32) {{
    H.with(|h| {{
        if h.borrow().is_none() {{ *h.borrow_mut() = Some(make()); }}
        *out = (h.borrow().as_ref().unwrap())(5);
    }});
}}
"#);
    std::fs::write(dir.join("app/src/lib.rs"), src(1)).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "stored_closure_app", false).unwrap();
    let def = |prog: &Program, name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == name).then_some(id)
    }).unwrap();
    let (value, make) = (def(&prog, "value"), def(&prog, "make"));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let (entry, make_slot) = crate::owner::call(crate::owner::Class::Program, || {
        let f = u.fn_id(FnKey::Inst(value, vec![]));
        (u.entry(f), u.fn_id(FnKey::Inst(make, vec![])))
    });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    // the versions of make's closure, oldest first, and where each one's calls end up
    let versions = |u: &Unit| -> Vec<u32> { (0..u.fns.len() as u32).filter(|&id| matches!(*u.fns[id as usize].key(), FnKey::Closure(_, _, p) if p == make_slot) && u.fns[id as usize].is_compiled()).collect() };
    let reaches = |u: &Unit, mut s: u32| -> u32 {
        for _ in 0..2 {
            match u.forward_of(s) { Some((t, _)) => s = t, None => return s }
        }
        assert!(u.forward_of(s).is_none(), "more than two jumps from an older version to the newest");
        s
    };
    assert_eq!(run(), 16);
    let first = versions(&u)[0];
    let mut files = vec![u.prog.def(value).file];
    let mut undo = None;
    for i in 2..=6u32 {
        let before = u.forwards.len();
        // the shims (`FnOnce::call_once` through a box's vtable, its once shim copied in) holding a
        // copy of the version this edit replaces, and their code before it
        let replaced = *versions(&u).last().unwrap();
        let shims: Vec<(u32, u64)> = u.copies_of(replaced).iter()
            .filter(|&&h| u.fns[h as usize].name().contains(" shim")).map(|&h| (h, u.fns[h as usize].code)).collect();
        let shim_names = |u: &Unit| shims.iter().map(|&(h, _)| format!("{}#{h}", u.fns[h as usize].name())).collect::<Vec<_>>();
        // the code holding a copy of make (value's closure, while it inlines make)
        let make_holders: Vec<u32> = u.copies_of(make_slot).into_owned();
        let o = unsafe { apply(up, vec![Edit { file: *files.last().unwrap(), path: app.clone(), src: src(i).into_bytes() }]) };
        assert_eq!(o.rung, Rung::Patch, "edit {i}: {:?}", o.lines);
        // exactly make and the code holding a copy of it (value's closure, while it inlines make),
        // and from the third edit on the vtable shim holding a copy of the replaced version
        let mut want: Vec<String> = std::iter::once(make_slot).chain(make_holders.iter().copied()).map(|s| u.fns[s as usize].name().to_string()).collect();
        if i == 2 {
            assert!(!make_holders.is_empty(), "edit 2: value's closure inlines make");
            // the first version's shims were never built: no code to build again
            assert!(shims.is_empty(), "edit 2: shims hold a copy of the first version: {:?}", shim_names(&u));
        } else {
            // the previous edit built the replaced version's vtable shim with its body inline; this
            // edit builds it again, calling that version (its forwarder runs the new one)
            assert_eq!(shims.len(), 1, "edit {i}: the shims holding a copy of the replaced version: {:?}", shim_names(&u));
            let (shim, code) = shims[0];
            assert!(u.fns[shim as usize].name().ends_with(" - vtable shim"));
            want.push(u.fns[shim as usize].name().to_string());
            assert_ne!(u.fns[shim as usize].code, code, "edit {i}: the replaced version's shim was not built again");
            assert_eq!(u.has_copies(replaced), !u.copies_of(replaced).is_empty());
            assert!(!u.copies_of(replaced).contains(&shim), "edit {i}: the shim built again still holds a copy of the replaced version");
        }
        let mut got = o.names.clone();
        want.sort();
        got.sort();
        assert_eq!(got, want, "edit {i}: installs exactly make, its copy holders and, from edit 3, the vtable shim");
        files.push(o.files[0]);
        assert_eq!(run(), 15 + i, "edit {i}: the box stored at the first run runs the edited closure");
        assert_eq!(u.forwards.len() - before, if i == 2 { 1 } else { 2 }, "edit {i}: forwarders installed (the cell, the previous version)");
        let vs = versions(&u);
        let newest = *vs.last().unwrap();
        assert!(vs[..vs.len() - 1].iter().all(|&v| reaches(&u, v) == newest), "edit {i}: every older version reaches the newest");
        assert_eq!(u.forward_of(first), Some((newest, true)), "edit {i}: the first version is the lineage's cell");
        undo = o.undo;
    }
    // the old version's own body, built and installed as a tier-up would, does not replace its
    // forwarder; nor does it get an O3 build
    let at = u.fns[first as usize].code;
    let (code, map, relocs) = unsafe { crate::jit::compile_fn(up, first) }.unwrap();
    crate::owner::call(crate::owner::Class::Program, || u.install(first, &code, &relocs, map, 0)).unwrap();
    assert_eq!(u.fns[first as usize].code, at, "a build of the cell's own body was installed");
    assert!(!unsafe { crate::jit::compile_tier1(up, first) }, "an O3 build of a forwarder");
    assert_eq!(run(), 21);
    // edit 6 rolled back: the cell jumps to edit 5's closure again, which runs its own code
    let previous = versions(&u)[versions(&u).len() - 2];
    unsafe { crate::reload::rollback(up, undo.take().unwrap(), "test") }.unwrap();
    files.pop();
    assert_eq!(run(), 20, "after the rollback the stored box runs edit 5's closure");
    assert_eq!(u.forward_of(first), Some((previous, true)));
    assert_eq!(u.forward_of(previous), None, "edit 5's closure runs its own code again");
    let o = unsafe { apply(up, vec![Edit { file: *files.last().unwrap(), path: app.clone(), src: src(7).into_bytes() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert_eq!(run(), 22, "an edit after the rollback reaches the stored box");
    assert_eq!(u.forward_of(previous), Some((first, false)), "edit 5's closure forwards to the cell");
    // the lineage is paired by the code it runs, as the parent's two texts align: a closure of the
    // same shape above the box (`z`, whose place a pairing by order would give the box), the box's
    // body changed beside it, the two swapped, `z` deleted, then a new closure and a changed body
    // in one gap (which became which is not known: the box keeps its code and waits for a
    // restart), then `z` deleted again: the box's kept version and that text are one to one (the
    // box follows; z's old closure has no place, which says nothing). Then the box's text twice:
    // in a plain block the first one is the box (the same text is the same code), in a block that
    // declares items it pairs with neither (a name the block binds can make it other code). Each
    // edit installs at most two forwarders per lineage (its cell and its previous version).
    files.push(o.files[0]);
    // A boxed closure `w` in make, which runs again only when value calls it: an edit that keeps
    // a boxed closure w that a fn of its own makes and drops (make's closures are the z steps'):
    // the version side ran is held when an edit keeps it; the one only a patch built, which never
    // ran, made no trait object and holds nothing back (a kept line, no held one)
    let with_w = |w: &str, calls: bool| {
        let t = format!("{}fn side() -> u32 {{\n    let k = 3;\n    let w: Box<dyn Fn(u32) -> u32> = Box::new({w});\n    w(0) + k\n}}\n", src(7));
        if calls { t.replace("        if h.borrow().is_none()", "        let _ = side();\n        if h.borrow().is_none()") } else { t }
    };
    let w_steps = [
        ("side added, and value calls it", with_w("move |x: u32| x + 50", true), 0),
        ("w's captures changed and value stops calling side: the version side ran is kept", with_w("move |x: u32| x * k + 50", false), 1),
        ("w's captures changed back: the version side never ran is kept, the one it ran takes the new code", with_w("move |x: u32| x + 51", false), 0),
        ("side deleted, value as it was: the version the box side made runs is kept", src(7), 1),
    ];
    for (what, text, held) in w_steps {
        let o = unsafe { apply(up, vec![Edit { file: *files.last().unwrap(), path: app.clone(), src: text.into_bytes() }]) };
        assert_eq!(o.rung, Rung::Patch, "{what}: {:?}", o.lines);
        files.push(o.files[0]);
        assert_eq!(run(), 22, "{what}: the stored box's value");
        let lines: Vec<&String> = o.lines.iter().filter(|l| l.starts_with(HELD)).collect();
        assert_eq!(lines.len(), held, "{what}: held lines: {:?}", o.lines);
        if what.contains("is kept") {
            let why = if what.contains("deleted") { "the new text has no closure at its place" } else { "its captures or signature changed" };
            let kept = if held > 0 { lines.iter().all(|l| l.contains(why)) } else { o.lines.iter().any(|l| l.starts_with("kept: closure") && l.contains(why)) };
            assert!(kept, "{what}: w's old version is kept ({why}): {:?}", o.lines);
        }
    }
    let z = "    let z = move |x: u32| x * k + 100;\n    let _ = z(0);\n";
    let with = |body: String| src(7).replace("    Box::new(move |x| x * k + 7)\n", &body);
    let twice = "    let b: Box<dyn Fn(u32) -> u32> = Box::new(move |x| x * k + 9);\n    let _ = { let c = move |x| x * k + 9; c(0) };\n";
    let steps = [
        ("z inserted above the box", with(format!("{z}    Box::new(move |x| x * k + 7)\n")), 22, None),
        ("the box's body changed below z", with(format!("{z}    Box::new(move |x| x * k + 8)\n")), 23, None),
        ("the box and z swapped", with(format!("    let b: Box<dyn Fn(u32) -> u32> = Box::new(move |x| x * k + 8);\n{z}    b\n")), 23, None),
        ("z deleted", with("    Box::new(move |x| x * k + 8)\n".to_string()), 23, None),
        ("z inserted and the box's body changed in one gap", with(format!("{z}    Box::new(move |x| x * k + 9)\n")), 23, Some("how many closures stand between its unchanged neighbours")),
        ("z deleted: the box's kept version and the text one to one again", with("    Box::new(move |x| x * k + 9)\n".to_string()), 24, None),
        ("the box's text again in a plain block", with(format!("{twice}    b\n")), 24, None),
        ("the box's text again in a block that declares items", with(format!("{}    b\n", twice.replace("{ let c", "{ use std::ops::Add; let c").replace("c(0) }", "c(0).add(0) }"))), 24, Some("occurs more than once in a block that declares items")),
    ];
    for (what, text, want, held) in steps {
        let (before, cell) = (u.forwards.len(), u.forward_of(first));
        let o = unsafe { apply(up, vec![Edit { file: *files.last().unwrap(), path: app.clone(), src: text.into_bytes() }]) };
        assert_eq!(o.rung, Rung::Patch, "{what}: {:?}", o.lines);
        files.push(o.files[0]);
        assert_eq!(run(), want, "{what}: the stored box's value");
        let lines: Vec<&String> = o.lines.iter().filter(|l| l.starts_with(HELD)).collect();
        if let Some(why) = held {
            assert!(lines.len() == 1 && lines[0].contains(why), "{what}: one held line, for the box: {:?}", o.lines);
            assert_eq!(u.forward_of(first), cell, "{what}: the box's cell jumps to the code the box ran");
        } else {
            assert!(lines.is_empty(), "{what}: nothing waits for a restart: {:?}", o.lines);
            assert!(matches!(u.forward_of(first), Some((t, true)) if Some(t) != cell.map(|c| c.0)), "{what}: the box's cell jumps to its new version: {:?} (was {cell:?})", u.forward_of(first));
        }
        assert!(u.forwards.len() - before <= 4, "{what}: {} forwarders installed", u.forwards.len() - before);
    }
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A closure stored by the running version whose captures change keeps its old code (its values
/// hold the old environment). The edit lands, and the stored closure waits for a restart: a HELD
/// line, so the watcher offers the restart and `session view` lists it. A closure only called in
/// its parent's frame takes the new code with its parent and holds nothing back, also when an edit
/// leaves `let _ = s[i]` its only use of a captured slice (its bounds check reads that slice).
#[test]
fn a_stored_closure_whose_captures_change_waits_for_a_restart() {
    const CHILD: &str = "RELAX_STORED_CAPTURES_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::a_stored_closure_whose_captures_change_waits_for_a_restart", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::jit::{FnKey, Unit};
    use crate::reload::{apply, Edit, Rung, HELD};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-stored-captures-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = |made: &str, summed: &str| format!(r#"use std::cell::RefCell;
thread_local! {{ static H: RefCell<Option<Box<dyn Fn(u32) -> u32>>> = RefCell::new(None); }}
#[inline(never)]
fn make() -> Box<dyn Fn(u32) -> u32> {{
    let k = 3;
    {made}
}}
#[inline(never)]
fn sum() -> u32 {{
    let k = 2;
    {summed}
}}
pub fn value(out: &mut u32) {{
    H.with(|h| {{
        if h.borrow().is_none() {{ *h.borrow_mut() = Some(make()); }}
        *out = (h.borrow().as_ref().unwrap())(5) * 100 + sum();
    }});
}}
"#);
    std::fs::write(dir.join("app/src/lib.rs"), src("Box::new(move |x| x * k + 1)", "(0..3u32).map(|x| x * k).sum()")).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "stored_captures_app", false).unwrap();
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    // 16 from the stored closure, 0 + 2 + 4 summed
    assert_eq!(run(), 1606);
    // a closure of the box's shape put above it is not the box's new version: the box runs on
    let z = "let z = move |x: u32| x * k + 9;\n    let _ = z(0);\n    ";
    let above = src(&format!("{z}Box::new(move |x| x * k + 1)"), "(0..3u32).map(|x| x * k).sum()");
    let o = unsafe { apply(up, vec![Edit { file: u.prog.def(value).file, path: app.clone(), src: above.into_bytes() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert!(!o.lines.iter().any(|l| l.starts_with(HELD)), "a closure inserted above the box holds nothing back: {:?}", o.lines);
    assert_eq!(run(), 1606, "the stored box after a closure of its shape was put above it");
    let file = o.files[0];
    let edited = src(&format!("{z}let j = 4;\n    Box::new(move |x| x * k + j)"), "let j = 1;\n    (0..3u32).map(|x| x * k + j).sum()");
    let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: edited.into_bytes() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    let held: Vec<&String> = o.lines.iter().filter(|l| l.starts_with(HELD)).collect();
    assert!(held.len() == 1 && held[0].contains("make`") && held[0].contains("keep its old code (its captures or signature changed)"), "the stored closure, and only it, waits for a restart: {:?}", o.lines);
    // the stored box keeps its old code; `sum` runs its new one
    assert_eq!(run(), 1609);
    // `sum`'s closure reads a captured slice, then (Amp's wave line) keeps only `let _ = s[i]` of it,
    // one past its end on the last x: the index still captures `*s` and checks against its length,
    // or the patched parent's closure read s through another capture (Amp: "the len is 16 but the
    // index is 17" for a slice of `take` elements indexed below `take`)
    let made = format!("{z}let j = 4;\n    Box::new(move |x| x * k + j)");
    let s = "let s: &[u32] = &[7, 8, 9];\n    ";
    let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: src(&made, &format!("{s}(0..3u32).map(|x| s[x as usize] * k).sum()")).into_bytes() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert_eq!(run(), 1648, "the closure reading s");
    let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: src(&made, &format!("{s}(0..3u32).map(|x| {{ let _ = s[x as usize + 1]; x * k }}).sum()")).into_bytes() }]) };
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    assert!(o.lines.iter().filter(|l| l.starts_with(HELD)).all(|l| l.contains("make`")), "only the stored closure still waits: {:?}", o.lines);
    let mut result = 0u32;
    let p = unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.err().unwrap_or_else(|| panic!("s[3] of 3 elements did not panic: {result}"));
    assert!(p.message.contains("the len is 3 but the index is 3"), "the bounds check of the closure's `let _ = s[i]`: {}", p.message);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A field of a struct the app holds (its event loop's closure owns the app) changes its type, and
/// the fns using it change with it: the struct's layout cannot change under the running value, so
/// the edit's items wait for a restart (hold_back: a save's apply_update) while the save lands. Its
/// verdict says what is held: the save's report named it "patched" while the program ran the old
/// code (a drum board's `ClosedBox::say` took a parameter and its `said` tuple a field, 11-17).
#[test]
fn an_app_held_structs_retyped_field_waits_for_a_restart_and_says_so() {
    const CHILD: &str = "RELAX_APP_HELD_RETYPE_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::an_app_held_structs_retyped_field_waits_for_a_restart_and_says_so", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::jit::{FnKey, Unit};
    use crate::reload::{apply_update, Edit, Rung, HELD};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-app-held-retype-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let src = |field: &str, params: &str, said: &str, call: &str, read: &str| format!(r#"use std::cell::RefCell;
pub struct ClosedBox {{ said: Option<({field})>, n: u32 }}
impl ClosedBox {{
    fn say(&mut self, {params}) {{ self.said = Some(({said})); self.n += 1; }}
    pub fn handle_event(&mut self, out: &mut u32) {{
        {call};
        *out = {read};
    }}
}}
pub struct App {{ closed_box: ClosedBox }}
thread_local! {{ static LOOP: RefCell<Option<Box<dyn FnMut(&mut u32)>>> = RefCell::new(None); }}
#[inline(never)]
fn event_loop() -> Box<dyn FnMut(&mut u32)> {{
    let mut app: Option<App> = None;
    Box::new(move |out: &mut u32| {{
        if app.is_none() {{ app = Some(App {{ closed_box: ClosedBox {{ said: None, n: 0 }} }}); }}
        app.as_mut().unwrap().closed_box.handle_event(out);
    }})
}}
pub fn value(out: &mut u32) {{
    LOOP.with(|l| {{
        if l.borrow().is_none() {{ *l.borrow_mut() = Some(event_loop()); }}
        (l.borrow_mut().as_mut().unwrap())(out);
    }});
}}
"#);
    let v1 = src("usize, usize, bool, i64, &'static str", "a: usize, b: usize", "a, b, true, -1, \"held\"", "self.say(1, 2)", "self.said.map_or(0, |s| s.0 as u32 + 10)");
    std::fs::write(dir.join("app/src/lib.rs"), &v1).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "app_held_retype", false).unwrap();
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    assert_eq!(run(), 11, "the app's first event");
    let file = u.prog.def(value).file;
    let v2 = src("usize, usize, bool, i64, &'static str, usize", "a: usize, b: usize, down: usize", "a, b, true, -1, \"held\", down", "self.say(1, 2, 3)", "self.said.map_or(0, |s| s.5 as u32 + 20)");
    let o = unsafe { apply_update(up, vec![Edit { file, path: app.clone(), src: v2.into_bytes() }]) };
    // the save lands; the struct, and the fns that need its new form, keep their running code
    assert_eq!(o.rung, Rung::Patch, "{:?}", o.lines);
    let held = crate::reload::held_items(&o);
    assert!(held.iter().any(|l| l.starts_with(HELD) && l.contains("struct `ClosedBox` changed its layout")), "ClosedBox waits for a restart: {:?}", o.lines);
    assert!(held.len() >= 2, "the fns that need ClosedBox's new form are held with it: {:?}", o.lines);
    assert_eq!(run(), 11, "what is held runs its old code until a restart");
    // and its verdict says what is held (a verdict without it read "patched")
    crate::reload::patch_verified_event("lib.rs", o.group, &[], &held);
    let verdict = crate::inspect::events::newest().unwrap();
    assert!(verdict.contains("\"event\":\"patchverified\"") && verdict.contains("\"held\":[") && verdict.contains("ClosedBox"), "the verdict names what is held: {verdict}");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A thread runs a closure whose captures an edit changed: the closure keeps its old code there
/// (a slot of a replaced text: the edit's new closure is another slot). Its frame holds a value of
/// `S`, made by that old code, which it hands to `read` once its loop ends. A field added to `S`
/// would rebuild `read` for the new layout under that frame, so the layout patch must refuse it,
/// naming the closure: while its parent fn is the program's and uses `S` (its closures are rebuilt
/// with it), once the parent's text no longer names `S` (only the closure edit 1 kept does: the
/// record, Unit::kept_old), and once an edit replaced the parent too (renamed: its slots stay for
/// the code in flight, and nothing checks them against the new definitions: reload::retired_text)
/// (JP-L T3, T3c T1).
#[test]
fn a_thread_in_a_closure_an_edit_replaced_blocks_a_layout_patch() {
    isolated_test!(a_thread_in_a_closure_an_edit_replaced_blocks_a_layout_patch);
    use crate::jit::{FnKey, Unit};
    use crate::reload::{apply, Edit, Rung};
    use std::sync::atomic::{AtomicU64, Ordering};
    crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-retired-frame-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    // flags: [0] go on, [1] in the loop, [2] what `read` gave the thread, [3] the thread is done
    let src_of = |name: &str, fields: &str, made: &str, captured: &str, read: &str| format!(r#"use std::sync::atomic::{{AtomicU64, Ordering}};
pub struct S {{ {fields} }}
#[inline(never)]
pub fn read(s: &S) -> u64 {{ s.n }}
pub fn {name}(p: *mut u64) {{
    let at = p as usize;
    {captured}
    std::thread::spawn(move || {{
        let a = unsafe {{ &*(at as *const [AtomicU64; 4]) }};
        let s = {made};
        a[1].store(1, Ordering::SeqCst);
        while a[0].load(Ordering::SeqCst) == 0 {{ std::hint::spin_loop(); }}
        a[2].store({read}, Ordering::SeqCst);
        a[3].store(1, Ordering::SeqCst);
    }});
}}
"#);
    let named_src = |name: &str, fields: &str, made: &str, captured: &str, used: &str| src_of(name, fields, &format!("S {{ {made} }}"), captured, &format!("read(&s){used}"));
    let src = |fields: &str, made: &str, captured: &str, used: &str| named_src("start", fields, made, captured, used);
    std::fs::write(dir.join("app/src/lib.rs"), src("pub n: u64", "n: 5", "", "")).unwrap();
    let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "retired_frame_app", false).unwrap();
    let start = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "start").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, core);
    // (no tier-up: a frame in a replaced version of the same text is another case, JP-L T1)
    u.tier1 = None;
    let up = &mut *u as *mut Unit;
    let (start_slot, entry) = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(start, vec![])); (f, u.entry(f)) });
    let flags: Box<[AtomicU64; 4]> = Box::default();
    let wait = |k: usize| {
        let t0 = std::time::Instant::now();
        while flags[k].load(Ordering::SeqCst) == 0 {
            assert!(t0.elapsed().as_secs() < 30, "flag {k} never came");
            std::thread::yield_now();
        }
    };
    unsafe { crate::jit::call_jit(up, entry, flags.as_ptr() as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    wait(1);
    let closures = |u: &Unit| -> Vec<u32> {
        (0..u.fns.len() as u32).filter(|&s| matches!(*u.fns[s as usize].key(), FnKey::Closure(_, _, p) if p == start_slot) && u.fns[s as usize].is_compiled()).collect()
    };
    let old = closures(&u);
    assert_eq!(old.len(), 1, "the thread's closure has code");
    // named as a refused edit names a frame's closure: by the fn that makes it and its place
    let old_name = crate::reload::slot_shown(&u, old[0]);
    let file = u.prog.def(start).file;
    let apply_text = |text: String| unsafe { apply(up, vec![Edit { file, path: app.clone(), src: text.into_bytes() }]) };
    // edit 1: the closure captures another value -- the running one keeps its old code
    let o = apply_text(src("pub n: u64", "n: 5", "let k = 0u64;", " + k"));
    assert_eq!(o.rung, Rung::Patch, "the captures edit applies: {:?}", o.lines);
    assert!(closures(&u).contains(&old[0]) && u.fns[old[0] as usize].code != 0, "the thread's closure keeps its code: {:?}", o.lines);
    // a field added to S, whose value the old closure's frame holds
    let refused = |o: &crate::reload::Outcome| o.rung == Rung::Restart && o.lines.iter().any(|l| l.contains("struct `S` changed its layout") && l.contains(&old_name));
    let o = apply_text(src("pub m: u64, pub n: u64", "m: 0, n: 5", "let k = 0u64;", " + k"));
    let parent_kept = (refused(&o), format!("{:?} {:?}", o.rung, o.lines));
    // the closure's text no longer makes an S (edit 2): its parent's text names S nowhere, only
    // the old closure's does (the closure edit 1 kept: Unit::kept_old)
    let o = apply_text(src_of("start", "pub n: u64", "5u64", "let k = 0u64;", "s + k"));
    assert_eq!(o.rung, Rung::Patch, "the closure without S applies: {:?}", o.lines);
    let o = apply_text(src_of("start", "pub m: u64, pub n: u64", "5u64", "let k = 0u64;", "s + k"));
    let parent_clean = (refused(&o), format!("{:?} {:?}", o.rung, o.lines));
    // (whether that patch applied, by its verdict: what the edits below send does not hang on
    // the reason's wording)
    let clean_applied = o.rung == Rung::Patch;
    // the parent renamed (edit 3): its slots and the old closure's are no longer the program's
    // (S as the program has it now: with `m` if the patch above applied)
    let (fields, made) = if clean_applied { ("pub m: u64, pub n: u64", "m: 0, n: 5") } else { ("pub n: u64", "n: 5") };
    let o = apply_text(named_src("begin", fields, made, "let k = 0u64;", " + k"));
    assert_eq!(o.rung, Rung::Patch, "the rename applies: {:?}", o.lines);
    let o = apply_text(named_src("begin", &format!("pub z: u64, {fields}"), &format!("z: 0, {made}"), "let k = 0u64;", " + k"));
    let parent_gone = (refused(&o), format!("{:?} {:?}", o.rung, o.lines));
    flags[0].store(1, Ordering::SeqCst);
    wait(3);
    let got = flags[2].load(Ordering::SeqCst);
    assert!(parent_kept.0, "while its parent is the program's, a frame in the closure edit 1 replaced refuses the layout patch, naming it ({old_name}): {}", parent_kept.1);
    assert!(parent_clean.0, "once its parent's text no longer names S, the closure edit 1 kept refuses it still, naming it ({old_name}): {}", parent_clean.1);
    assert!(parent_gone.0, "once its parent was renamed too, the frame refuses it still, naming it ({old_name}): {}; the thread then read {got}", parent_gone.1);
    assert_eq!(got, 5, "the thread's value, read by the code it was made for");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The T3c rig: crate `app` of `files` (lib.rs first) in a unit with no tier-up, its fns
/// `names` (each `fn(p: *mut u64)`, called with four flags: [0] go on, [1] ready, [2] the value,
/// [3] done), and text substitutions applied live.
struct KeptRig {
    dir: std::path::PathBuf,
    // (process exit owns the runtime's teardown, as in live_app: never dropped)
    unit: std::mem::ManuallyDrop<Box<crate::jit::Unit>>,
    up: *mut crate::jit::Unit,
    texts: Vec<(String, String)>,
    names: Vec<&'static str>,
    entries: Vec<u64>,
    flags: Box<[std::sync::atomic::AtomicU64; 4]>,
    /// the app's crate
    app: u32,
}

impl KeptRig {
    fn new(tag: &str, files: &[(&str, &str)], names: &[&'static str]) -> KeptRig {
        // (O1 inlines no callee by its size: a closure called directly runs in a frame of its
        // own code, which the frame rules read; its RIR is not kept, so O3 inlines none either)
        KeptRig::with(tag, files, names, |o| o.inline_src = Some(0))
    }

    /// `new`, with the session's options as `set` leaves them.
    fn with(tag: &str, files: &[(&str, &str)], names: &[&'static str], set: impl FnOnce(&mut crate::options::Options)) -> KeptRig {
        let dir = std::env::temp_dir().join(format!("relax-kept-{tag}-{}", std::process::id()));
        KeptRig::with_in(dir, files, names, set)
    }

    /// `with`, its workspace in `dir`.
    fn with_in(dir: std::path::PathBuf, files: &[(&str, &str)], names: &[&'static str], set: impl FnOnce(&mut crate::options::Options)) -> KeptRig {
        use std::sync::atomic::Ordering;
        crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        std::fs::create_dir_all(dir.join("app/src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        for (f, text) in files {
            std::fs::write(dir.join("app/src").join(f), text).unwrap();
        }
        let lib = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
        let mut session = crate::Session::default();
        set(&mut session.options);
        let session = Arc::new(session);
        let (prog, core, app_crate) = crate::load_with_std(&session, &lib, "kept_app", false).unwrap();
        let defs: Vec<_> = names.iter().map(|name| prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = crate::program::DefId(i as u32);
            (d.krate == app_crate && prog.name(id) == *name).then_some(id)
        }).unwrap_or_else(|| panic!("no fn `{name}`"))).collect();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut unit = crate::jit::Unit::new(prog, tcx, core);
        unit.tier1 = None;
        let up = &mut *unit as *mut crate::jit::Unit;
        let entries: Vec<u64> = crate::owner::call(crate::owner::Class::Program, || defs.iter().map(|&d| { let f = unit.fn_id(crate::jit::FnKey::Inst(d, vec![])); unit.entry(f) }).collect());
        let texts = files.iter().map(|(f, t)| (dir.join("app/src").join(f).to_string_lossy().into_owned(), t.to_string())).collect();
        KeptRig { dir, unit: std::mem::ManuallyDrop::new(unit), up, texts, names: names.to_vec(), entries, flags: Box::default(), app: app_crate }
    }

    fn call(&self, name: &str) {
        let entry = self.entries[self.names.iter().position(|n| *n == name).unwrap()];
        unsafe { crate::jit::call_jit(self.up, entry, self.flags.as_ptr() as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
    }

    fn flag(&self, k: usize) -> u64 {
        self.flags[k].load(std::sync::atomic::Ordering::SeqCst)
    }

    fn wait(&self, k: usize) {
        let t0 = std::time::Instant::now();
        while self.flag(k) == 0 {
            assert!(t0.elapsed().as_secs() < 30, "flag {k} never came");
            std::thread::yield_now();
        }
    }

    /// Lets the thread go on and waits for it to end: what it read.
    fn release(&self) -> u64 {
        self.flags[0].store(1, std::sync::atomic::Ordering::SeqCst);
        self.wait(3);
        self.flag(2)
    }

    /// Substitutions in `file`'s text as the rig last set it, applied live.
    fn edit(&mut self, file: &str, subs: &[(&str, &str)]) -> crate::reload::Outcome {
        let mut text = self.texts.iter().find(|(p, _)| p.replace('\\', "/").ends_with(&format!("/{file}"))).unwrap().1.clone();
        for (from, to) in subs {
            assert!(text.contains(from), "{file}: {from}");
            text = text.replacen(from, to, 1);
        }
        self.set(file, &text)
    }

    /// Substitutions in `file`'s text, applied as the watcher applies a saved file
    /// (`apply_update`: items a restart needs are held back, and the rest applies).
    fn save(&mut self, file: &str, subs: &[(&str, &str)]) -> crate::reload::Outcome {
        let mut text = self.texts.iter().find(|(p, _)| p.replace('\\', "/").ends_with(&format!("/{file}"))).unwrap().1.clone();
        for (from, to) in subs {
            assert!(text.contains(from), "{file}: {from}");
            text = text.replacen(from, to, 1);
        }
        let (path, kept) = self.texts.iter_mut().find(|(p, _)| p.replace('\\', "/").ends_with(&format!("/{file}"))).unwrap();
        *kept = text.clone();
        let norm = |s: &str| s.replace('\\', "/").to_lowercase();
        let want = norm(path);
        let (path, index) = self.unit.prog.current_source_files(|q| norm(q) == want).into_iter().next().map(|(p, i)| (p.clone(), i)).unwrap();
        unsafe { crate::reload::apply_update(self.up, vec![crate::reload::Edit { file: index, path, src: text.into_bytes() }]) }
    }

    /// `file`'s whole text, applied live.
    fn set(&mut self, file: &str, text: &str) -> crate::reload::Outcome {
        let (path, kept) = self.texts.iter_mut().find(|(p, _)| p.replace('\\', "/").ends_with(&format!("/{file}"))).unwrap();
        *kept = text.to_string();
        // (the program names a file by its normalized path: `c:/..` where a Windows path is `C:\..`)
        let norm = |s: &str| s.replace('\\', "/").to_lowercase();
        let want = norm(path);
        let (path, index) = self.unit.prog.current_source_files(|q| norm(q) == want).into_iter().next().map(|(p, i)| (p.clone(), i)).unwrap();
        unsafe { crate::reload::apply(self.up, vec![crate::reload::Edit { file: index, path, src: text.as_bytes().to_vec() }]) }
    }

    /// O3 code for every instance of fn `name` that has code (one for a fn that is not generic;
    /// tiering is otherwise off: no count reaches the threshold): their slots.
    fn tier_up(&mut self, name: &str) -> Vec<u32> {
        self.tier_up_with(name, |_| {})
    }

    /// tier_up, with the O3 tier's config set by `set` (a no-inline set of the lower tiers only)
    fn tier_up_with(&mut self, name: &str, set: impl FnOnce(&mut crate::jit::Tier1Cfg)) -> Vec<u32> {
        let session = unsafe { crate::jit::unit_session(self.up) };
        self.unit.tier1 = crate::jit::Tier1Cfg::from_options(&session.options).map(|mut t| { t.threshold = u64::MAX; set(&mut t); t });
        let u = &self.unit;
        let slots: Vec<u32> = (0..u.fns.len() as u32).filter(|&s| u.fns[s as usize].is_compiled() && matches!(u.fns[s as usize].key(), crate::jit::FnKey::Inst(d, _) if u.prog.name(*d) == name)).collect();
        for &s in &slots {
            assert!(unsafe { crate::jit::compile_tier1(self.up, s) }, "O3 code for `{}`", self.unit.fns[s as usize].name());
        }
        slots
    }

    /// The compiled closures of fn `parent`.
    fn closures(&self, parent: &str) -> Vec<u32> {
        use crate::jit::FnKey;
        let u = &self.unit;
        (0..u.fns.len() as u32).filter(|&s| u.fns[s as usize].is_compiled() && matches!(*u.fns[s as usize].key(), FnKey::Closure(_, _, p)
            if matches!(u.fns[p as usize].key(), FnKey::Inst(d, _) if u.prog.name(*d) == parent))).collect()
    }

    fn name(&self, slot: u32) -> String {
        self.unit.fns[slot as usize].name().to_string()
    }

    /// Slot `slot` as a refused edit names a frame in it: a closure by the fn that makes it and
    /// its place (reload::slot_shown)
    fn shown(&self, slot: u32) -> String {
        crate::reload::slot_shown(&self.unit, slot)
    }
}

impl Drop for KeptRig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Readers built with an edit take the new value of a const whose initializer runs as code (the
/// evaluator takes no labelled loop), again after the next edit, and the old one after a rollback.
#[test]
fn readers_take_an_edited_const_whose_initializer_runs() {
    isolated_test!(readers_take_an_edited_const_whose_initializer_runs);
    use crate::reload::Rung;
    let lib = "const RAN: u64 = 'a: loop { break 'a 4 };
const NAMES: u64 = 'a: loop { break 'a RAN + 1 };
#[inline(never)] fn ran() -> u64 { RAN }
#[inline(never)] fn names() -> u64 { NAMES }
pub fn read(p: *mut u64) { unsafe { *p = ran(); *p.add(1) = names(); } }
";
    let mut rig = KeptRig::new("constcode", &[("lib.rs", lib)], &["read"]);
    let read = |rig: &KeptRig| { rig.call("read"); [rig.flag(0), rig.flag(1)] };
    assert_eq!(read(&rig), [4, 5]);
    assert!(rig.unit.stats.ctfe_code >= 2, "the initializers ran");
    let o = rig.edit("lib.rs", &[("break 'a 4", "break 'a 7")]);
    assert_eq!((o.rung, read(&rig)), (Rung::Patch, [7, 8]), "{:?}", o.lines);
    let o = rig.edit("lib.rs", &[("break 'a 7", "break 'a 2")]);
    assert_eq!((o.rung, read(&rig)), (Rung::Patch, [2, 3]), "{:?}", o.lines);
    // SAFETY: the undo is of the rig's latest patch, on its own thread.
    unsafe { crate::reload::rollback(rig.up, o.undo.unwrap(), "test") }.unwrap();
    assert_eq!(read(&rig), [7, 8]);
    let o = rig.set("lib.rs", &lib.replace("break 'a 4", "break 'a false"));
    assert_eq!((o.rung, read(&rig)), (Rung::Refuse, [7, 8]), "{:?}", o.lines);
    let o = rig.set("lib.rs", &lib.replace("break 'a 4", "break 'a 9"));
    assert_eq!((o.rung, read(&rig)), (Rung::Patch, [9, 10]), "{:?}", o.lines);
}

#[test]
fn drop_impl_edits_reach_swept_glue_and_once_shims() {
    isolated_test!(drop_impl_edits_reach_swept_glue_and_once_shims);
    use crate::jit::{FnKey, GLUE_DROP};
    use crate::types::TyKind;
    use relax_types::instance::ShimKind;

    let model = r#"pub struct Leaf(*mut u64);
impl Leaf { pub fn touch(&self) { unsafe { *self.0.add(2) += 1; } } }
struct Anchor(*mut u64);
impl Drop for Anchor { fn drop(&mut self) { unsafe { *self.0 += 1; } } }
pub struct Outer(Leaf, Anchor);
#[inline(never)]
pub fn outer(p: *mut u64) -> Outer { Outer(Leaf(p), Anchor(p)) }
pub fn leaf(p: *mut u64) -> Leaf { Leaf(p) }
"#;
    let with_drop = format!("{model}impl Drop for Leaf {{ fn drop(&mut self) {{ unsafe {{ *self.0.add(1) += 1; }} }} }}");
    let lib = r#"mod model;
pub fn host(p: *mut u64) { let _value = model::outer(p); }
#[inline(never)]
fn invoke(f: Box<dyn FnOnce()>) { f() }
pub fn via_once(p: *mut u64) {
    let v = model::leaf(p);
    let f = move || v.touch();
    invoke(Box::new(f));
}
"#;
    let mut rig = KeptRig::with("drop-impl", &[("lib.rs", lib), ("model.rs", model)], &["host", "via_once"], |o| o.live = true);
    let host = (0..rig.unit.fns.len() as u32).find(|&s| matches!(*rig.unit.fns[s as usize].key(),
        FnKey::Inst(d, _) if rig.unit.prog.name(d) == "host")).unwrap();
    unsafe { crate::jit::compile_slot(rig.up, host); }
    assert_eq!(rig.tier_up("host"), [host]);
    rig.call("host");
    rig.call("via_once");
    assert_eq!((rig.flag(0), rig.flag(1), rig.flag(2)), (1, 0, 1));

    let u = &rig.unit;
    let glue = u.code.read().unwrap().inlined_at(u.fns[host as usize].code).unwrap().iter().filter_map(|&c| c.as_slot()).find(|&s| {
        matches!(*u.fns[s as usize].key(), FnKey::Glue(GLUE_DROP, t) if matches!(u.tcx.tys.kind(t), TyKind::Adt(d, ..) if u.prog.name(*d) == "Outer"))
    }).expect("the host's O3 code inlines Outer drop glue");
    let shim = |kind: fn(&ShimKind) -> bool| (0..u.fns.len()).find(|&s| matches!(u.fns[s].key(),
        FnKey::Shim(sh) if kind(&sh.kind) && matches!(u.tcx.tys.kind(sh.args[0]), TyKind::Closure(file, ..) if *file == u.fns[host as usize].file)));
    let vtable = shim(|k| matches!(k, ShimKind::VTable(_))).expect("vtable shim for the boxed closure");
    let once = shim(|k| matches!(k, ShimKind::ClosureOnce { .. })).expect("once shim adapting Fn to FnOnce");
    // Either shim may have run only as an inline copy. Give each its own code to check at install.
    for s in [vtable, once] { unsafe { crate::jit::compile_slot(rig.up, s as u32); } }
    let watched = [host as usize, once, vtable];
    crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::settle_drop(rig.up) }).release();
    let f = &rig.unit.fns[glue as usize];
    assert!(!f.is_compiled() && f.meta().rir.is_none() && rig.unit.copies_of(glue).contains(&host),
        "the swept glue exists only in its host");

    for (text, host_drops, expected) in [(with_drop.as_str(), 1, (2, 2, 2)), (model, 2, (3, 2, 3))] {
        let old = watched.map(|s| rig.unit.fns[s].code);
        let patch = rig.set("model.rs", text);
        assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
        assert!(rig.unit.fns[glue as usize].is_patched(std::sync::atomic::Ordering::Relaxed), "the replaced glue is no inline candidate");
        for (s, before) in watched.into_iter().zip(old) {
            assert_ne!(rig.unit.fns[s].code, before, "{} must rebuild", rig.unit.fns[s].name());
        }
        rig.call("host");
        assert_eq!(rig.flag(1), host_drops, "Leaf drops after running the host");
        rig.call("via_once");
        assert_eq!((rig.flag(0), rig.flag(1), rig.flag(2)), expected, "wrapper drops, Leaf drops, closure calls");
    }
}

/// An edit that holds items back for a restart keeps their fns on their running texts, which it
/// type-checks against the rest of it, every fn of them, compiled or not, with the closures in
/// them. A held method that never ran and whose closure names a const the same edit renames
/// cannot be held: the edit takes the restart whole, and says so at the running text's line; the
/// running code goes on. Without the rename the hold applies, and that method, first called after
/// it, builds from its running text against the edit. (An app, 11-17: such a closure was built at
/// its first call after the edit, named a line in neither version of the file, E0425 parked its
/// main thread at the call, and every later edit of the file was refused.) A held method's line!()
/// and the location it passes a #[track_caller] fn (as panics take theirs) name its line in the
/// running text, as its code runs as it was: not the held copy's line past the end of the text
/// parsed, nor the line its new form has in the saved file.
#[test]
fn a_held_item_s_never_run_closure_is_checked_with_the_edit() {
    isolated_test!(a_held_item_s_never_run_closure_is_checked_with_the_edit);
    let lib = format!("{KEPT_FLAGS}{}", r#"pub const PEAK_FALL: u64 = 3;
pub trait Show { fn show(&self) -> u64; }
pub struct Scope { pub a: u64 }
impl Scope {
    pub fn new(a: u64) -> Scope { Scope { a } }
    #[inline(never)]
    pub fn tick(&mut self) -> u64 {
        let fall = |x: u64| x + PEAK_FALL;
        fall(self.a)
    }
    #[inline(never)]
    pub fn at(&self) -> u64 { line!() as u64 * 1000 + std::panic::Location::caller().line() as u64 }
}
impl Show for Scope { fn show(&self) -> u64 { self.a } }
pub fn warm(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    let shown: Box<dyn Show> = Box::new(Scope::new(1));
    let s = Scope::new(4);
    flags()[2].store(s.a + shown.show(), Ordering::SeqCst);
}
pub fn fall(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    let mut s = Scope::new(4);
    flags()[2].store(s.tick(), Ordering::SeqCst);
}
pub fn place(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    flags()[2].store(Scope::new(4).at(), Ordering::SeqCst);
}
"#);
    // where the closure names the const in the running text
    let (line, col) = lib.lines().enumerate().find_map(|(i, l)| l.find("x + PEAK_FALL").map(|c| (i + 1, c + 5))).unwrap();
    let running_at = lib.lines().position(|l| l.contains("line!()")).unwrap() as u64 + 1;
    let mut rig = KeptRig::new("heldclosure", &[("lib.rs", &lib)], &["warm", "fall", "place"]);
    rig.call("warm");
    assert_eq!(rig.flag(2), 5, "before the edit: a trait object of Scope, and tick has not run");
    // Scope takes a field (trait objects of it were made: held for a restart; its new form has
    // more lines), new needs it (its impl, with tick and at, held with it), and the const tick's
    // closure reads is renamed
    let o = rig.save("lib.rs", &[
        ("pub const PEAK_FALL: u64 = 3;", "pub const PEAK_FALL_DB: u64 = 3;"),
        ("pub struct Scope { pub a: u64 }", "pub struct Scope {\n    pub a: u64,\n    pub meter_at: u64,\n}"),
        ("Scope { a } }", "Scope { a, meter_at: 0 } }"),
        ("let fall = |x: u64| x + PEAK_FALL;", "let fall = |x: u64| x + PEAK_FALL_DB;"),
    ]);
    let at = format!("lib.rs:{line}:{col}: E0425");
    assert!(o.rung == crate::reload::Rung::Restart && o.lines.iter().any(|l| l.starts_with(crate::reload::NOT_HELD) && l.contains(&at)),
        "the held impl's tick cannot build against the rename: the edit restarts whole, naming {at} of the running text: {:?} {:?}", o.rung, o.lines);
    rig.call("fall");
    assert_eq!(rig.flag(2), 7, "the running code goes on: tick's closure reads the running const");
    // the field alone: Scope and its impl held, tick built from its running text at its first call
    let o = rig.save("lib.rs", &[
        ("pub const PEAK_FALL_DB: u64 = 3;", "pub const PEAK_FALL: u64 = 3;"),
        ("let fall = |x: u64| x + PEAK_FALL_DB;", "let fall = |x: u64| x + PEAK_FALL;"),
    ]);
    assert!(o.rung == crate::reload::Rung::Patch && o.lines.iter().any(|l| l.starts_with("incomplete:")), "the field's edit applies with Scope and its impl held: {:?} {:?}", o.rung, o.lines);
    rig.call("fall");
    assert_eq!(rig.flag(2), 7, "tick, first built after the hold, runs its running text");
    rig.call("place");
    assert_eq!(rig.flag(2), running_at * 1000 + running_at, "at, first built after the hold: its line!() and its call's location name its running line {running_at}");
}

fn refused_with(o: &crate::reload::Outcome, all: &[&str]) -> (bool, String) {
    (o.rung == crate::reload::Rung::Restart && o.lines.iter().any(|l| all.iter().all(|x| l.contains(x))), format!("{:?} {:?}", o.rung, o.lines))
}

const KEPT_FLAGS: &str = r#"use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
static AT: AtomicUsize = AtomicUsize::new(0);
fn flags() -> &'static [AtomicU64; 4] { unsafe { &*(AT.load(Ordering::SeqCst) as *const [AtomicU64; 4]) } }
fn spin(a: &[AtomicU64; 4]) {
    a[1].store(1, Ordering::SeqCst);
    while a[0].load(Ordering::SeqCst) == 0 { std::hint::spin_loop(); }
}
pub struct S { pub n: u64 }
#[inline(never)]
pub fn read(s: &S) -> u64 { s.n }
"#;

/// T3c T2: a thread runs a closure whose text edit 1 removed (its parent's new text has no
/// closure at its place: a keep no line reports). The record takes every closure a patch does
/// not rebind, so a field added to `S`, a value of which the closure's frame holds, is refused
/// naming the closure and edit 1, and the thread reads its value with the code it was made for.
#[test]
fn a_thread_in_a_closure_an_edit_removed_blocks_a_layout_patch() {
    isolated_test!(a_thread_in_a_closure_an_edit_removed_blocks_a_layout_patch);
    let lib = format!("{KEPT_FLAGS}{}", r#"pub fn worker() {
    let a = flags();
    let c = move || { let s = S { n: 5 }; spin(a); read(&s) };
    a[2].store(c(), Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#);
    let mut rig = KeptRig::new("removed", &[("lib.rs", &lib)], &["start"]);
    rig.call("start");
    rig.wait(1);
    let old = rig.closures("worker");
    assert_eq!(old.len(), 1, "the thread's closure has code");
    let name = rig.shown(old[0]);
    let o = rig.edit("lib.rs", &[("    let c = move || { let s = S { n: 5 }; spin(a); read(&s) };\n    a[2].store(c(), Ordering::SeqCst);", "    a[2].store(0, Ordering::SeqCst);")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the closure's removal applies: {:?}", o.lines);
    let o = rig.edit("lib.rs", &[("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }")]);
    let refused = refused_with(&o, &["struct `S` changed its layout", &name, "patch gen 1 kept it on"]);
    let got = rig.release();
    assert!(refused.0, "a frame in the closure edit 1 removed refuses the layout patch, naming it ({name}) and edit 1: {}", refused.1);
    assert_eq!(got, 5, "the thread's value, read by the code it was made for");
}

/// T3c T3: a generic fn over a closure an edit kept on its old code waits between two calls of
/// it on its own thread: no frame is in the closure, but the instance can call it after the
/// install. Edit 1 changes the closure's captures, edit 2 takes `S` out of the text; a field
/// added to `S` is refused naming the instance and the closure. The instance's O3 code, built
/// before edit 1 with the closure inline (no build takes in a kept closure's body), is then the
/// frame of a second wait: refused naming the copy. Both second calls read 5. Edit 1 also changes
/// the captures of a closure the frame boxes after its waits (and of the two written inside it):
/// held for a restart only once the old code makes that box (`late_held`, the live loop's look),
/// and the box runs the old text, its inner closures included. (O1 inlines nothing
/// into `pump` and no closure anywhere, so its first code calls the closure; O3 inlines as a
/// session does: the no-inline set is the lower tiers' only.)
#[test]
fn a_frame_over_a_kept_closure_blocks_a_layout_patch() {
    isolated_test!(a_frame_over_a_kept_closure_blocks_a_layout_patch);
    let lib = format!("{KEPT_FLAGS}{}", r#"fn gate(a: &[AtomicU64; 4], n: u64) {
    a[1].store(n, Ordering::SeqCst);
    while a[0].load(Ordering::SeqCst) < n { std::hint::spin_loop(); }
}
#[inline(never)]
pub fn pump<F: Fn() -> u64>(f: &F, a: &[AtomicU64; 4], n: u64) -> u64 {
    let first = f();
    gate(a, n);
    first * 0 + f()
}
static mut LATE_BOX: Option<Box<dyn Fn() -> u64>> = None;
pub fn worker() {
    let a = flags();
    let k = 0u64;
    let c = move || { let s = S { n: 5 }; read(&s) + k };
    let late = move || { let mid = move || { let inner = move || 11 + k; inner() + 10 }; mid() + 100 };
    let x = pump(&c, a, 1);
    a[2].store(x + pump(&c, a, 2), Ordering::SeqCst);
    let b: Box<dyn Fn() -> u64> = Box::new(late);
    unsafe { LATE_BOX = Some(b); }
    a[1].store(unsafe { (*std::ptr::addr_of!(LATE_BOX)).as_ref().unwrap()() }, Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#);
    use std::sync::atomic::Ordering;
    let mut rig = KeptRig::with("over", &[("lib.rs", &lib)], &["start"], |o| {
        o.noinl = Some("pump".to_string());
        o.noinl_callee = Some("{closure#".to_string());
    });
    let at = |rig: &KeptRig, n: u64| {
        let t0 = std::time::Instant::now();
        while rig.flag(1) != n {
            assert!(t0.elapsed().as_secs() < 30, "gate {n} never came");
            std::thread::yield_now();
        }
    };
    rig.call("start");
    at(&rig, 1);
    let old = rig.closures("worker");
    assert_eq!(old.len(), 1, "the closure has code");
    // named as a refused edit names a closure: by the fn that makes it and its place
    let name = rig.shown(old[0]);
    // (the frame of the first wait stays in the instance's first code; its O3 build takes no
    // no-inline set)
    let pumps = rig.tier_up_with("pump", |t| {
        t.noinl = None;
        t.noinl_callee = None;
    });
    assert_eq!(pumps.len(), 1, "one instance of pump");
    let o3 = rig.unit.fns[pumps[0] as usize].code;
    let copied = rig.unit.code.read().unwrap().inlined_at(o3).is_some_and(|l| l.contains(&crate::jit::Callee::from_slot(old[0])));
    assert!(copied, "the instance's O3 code holds a copy of the closure");
    let o = rig.edit("lib.rs", &[("let k = 0u64;", "let k = 0u64;\n    let j = 0u64;"), ("read(&s) + k }", "read(&s) + k + j }"), ("11 + k;", "12 + k + j;")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the captures edit applies: {:?}", o.lines);
    let late_at = format!("lib.rs:{}:", lib.lines().position(|l| l.contains("let late = move ||")).unwrap() + 1);
    let held_late = |lines: &[String]| lines.iter().any(|l| l.starts_with(crate::reload::HELD) && l.contains(&late_at) && l.contains("its captures or signature changed"));
    assert!(!held_late(&o.lines), "the frame boxes the closure only later: no trait object of it to hold yet ({late_at}): {:?}", o.lines);
    let o = rig.edit("lib.rs", &[("{ let s = S { n: 5 }; read(&s) + k + j }", "5u64 + k + j")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the closure without S applies: {:?}", o.lines);
    let o = rig.edit("lib.rs", &[("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }")]);
    let refused = refused_with(&o, &["struct `S` changed its layout", "pump", "can still call", &name, "patch gen 1 kept"]);
    let kept = rig.unit.fns[pumps[0] as usize].code == o3;
    rig.flags[0].store(1, Ordering::SeqCst);
    at(&rig, 2);
    // (the refused text again)
    let o = rig.edit("lib.rs", &[("pub struct S { pub m: u64, pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }")]);
    let tiered = refused_with(&o, &["struct `S` changed its layout", "pump", "holds a copy of", &name, "patch gen 1 kept"]);
    rig.flags[0].store(2, Ordering::SeqCst);
    rig.wait(3);
    let late: Vec<String> = unsafe { crate::reload::late_held(rig.up) }.into_iter().map(|x| x.1).collect();
    assert!(refused.0, "a frame of an instance over the closure edit 1 kept refuses the layout patch, naming it and the closure ({name}): {}", refused.1);
    assert!(held_late(&late) && late.len() == 1, "the old frame's box of the closure edit 1 kept, made after the patch, holds it for a restart then ({late_at}): {late:?}");
    assert_eq!(rig.flag(1), 121, "the box runs the text the old frame made it with, the closures written inside it too (their captures changed: a new one would read past the old captures)");
    assert!(kept, "the edits leave the instance's O3 code in place");
    assert!(tiered.0, "a frame in the instance's O3 code, which holds a copy of the closure, refuses it naming the copy ({name}): {}", tiered.1);
    assert_eq!(rig.flag(2), 10, "the second calls, by the code the closure was made with");
}

/// T3c T4: a closure an edit kept on its old code is stored as a trait object, and no thread
/// runs it. Edit 1 changes its captures, edit 2 takes `S` out of the text; a field added to `S`
/// is refused naming edit 1 (a stored value runs that code at its next call), and the call
/// made after reads 5. Two more are stored and never called before edit 1 (no code of theirs
/// exists, as a callback's that has not fired): edit 1 changes the first one's body, which its
/// stored value then runs, and the second one's captures, which holds it for a restart (its
/// stored value builds the old text at its first call); an edit of another fn of the file says
/// that one again (a patch of the file that held nothing back would end its wait for a restart).
#[test]
fn a_stored_kept_closure_blocks_a_layout_patch() {
    isolated_test!(a_stored_kept_closure_blocks_a_layout_patch);
    let lib = format!("{KEPT_FLAGS}{}", r#"static mut STORED: Option<Box<dyn Fn() -> u64>> = None;
static mut UNRUN: Option<Box<dyn Fn() -> u64>> = None;
static mut UNRUN_KEPT: Option<Box<dyn Fn() -> u64>> = None;
pub fn start(_p: *mut u64) {
    let k = 0u64;
    let c: Box<dyn Fn() -> u64> = Box::new(move || { let s = S { n: 5 }; read(&s) + k });
    unsafe { STORED = Some(c); }
    let d: Box<dyn Fn() -> u64> = Box::new(move || 7 + k);
    let e: Box<dyn Fn() -> u64> = Box::new(move || 9 + k);
    unsafe { UNRUN = Some(d); UNRUN_KEPT = Some(e); }
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(STORED)).as_ref().unwrap()() }, Ordering::SeqCst);
}
pub fn unrun(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[1].store(unsafe { (*std::ptr::addr_of!(UNRUN)).as_ref().unwrap()() }, Ordering::SeqCst);
    a[3].store(unsafe { (*std::ptr::addr_of!(UNRUN_KEPT)).as_ref().unwrap()() }, Ordering::SeqCst);
}
"#);
    let unrun_kept_at = format!("lib.rs:{}:", lib.lines().position(|l| l.contains("move || 9 + k")).unwrap() + 1);
    let mut rig = KeptRig::new("stored", &[("lib.rs", &lib)], &["start", "later", "unrun"]);
    rig.call("start");
    rig.call("later");
    assert_eq!(rig.flag(2), 5, "the stored closure runs");
    let old = rig.closures("start");
    assert_eq!(old.len(), 1, "the stored closure has code");
    let name = rig.shown(old[0]);
    let o = rig.edit("lib.rs", &[("let k = 0u64;", "let k = 0u64;\n    let j = 0u64;"), ("read(&s) + k }", "read(&s) + k + j }"), ("7 + k", "8 + k"), ("9 + k", "10 + k + j")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the captures edit applies: {:?}", o.lines);
    let unrun_held = o.lines.iter().any(|l| l.starts_with(crate::reload::HELD) && l.contains(&unrun_kept_at) && l.contains("its captures or signature changed"));
    assert!(unrun_held, "a stored closure that never ran, its captures changed, is held for a restart ({unrun_kept_at}): {:?}", o.lines);
    rig.call("unrun");
    assert_eq!(rig.flag(1), 8, "a stored closure that never ran, its body changed, runs the new body");
    assert_eq!(rig.flag(3), 9, "the held one runs the text it was stored with");
    let o = rig.edit("lib.rs", &[("pub fn unrun(p: *mut u64) {", "pub fn unrun(p: *mut u64) {\n    let _ = 0u64;")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the edit of another fn applies: {:?}", o.lines);
    let still_held = o.lines.iter().any(|l| l.starts_with(crate::reload::HELD) && l.contains(&unrun_kept_at));
    assert!(still_held, "a patch of another fn of the file says the held closure again, or the file's wait for a restart would end ({unrun_kept_at}): {:?}", o.lines);
    let o = rig.edit("lib.rs", &[("{ let s = S { n: 5 }; read(&s) + k + j }", "5u64 + k + j")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the closure without S applies: {:?}", o.lines);
    let o = rig.edit("lib.rs", &[("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }")]);
    let refused = refused_with(&o, &["struct `S` changed its layout", "trait objects", &name, "patch gen 1 kept"]);
    rig.flags[2].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.call("later");
    assert!(refused.0, "a stored value of the closure edit 1 kept refuses the layout patch, naming it ({name}) and edit 1: {}", refused.1);
    assert_eq!(rig.flag(2), 5, "the stored closure's call after it");
}

#[test]
fn stored_closures_require_the_same_owned_paths_and_receiver() {
    isolated_test!(stored_closures_require_the_same_owned_paths_and_receiver);
    let lib = r#"static mut FIELD: Option<Box<dyn Fn() -> u64>> = None;
static mut CALL: Option<Box<dyn Fn() -> u64>> = None;
pub fn start(p: *mut u64) {
    let pair = (Box::new(11u64), Box::new(22u64));
    let field = move || *pair.0;
    let n = 7u64;
    let call = move || n;
    unsafe {
        *p = field() + call();
        FIELD = Some(Box::new(field));
        CALL = Some(Box::new(call));
    }
}
"#;
    let mut rig = KeptRig::new("call-contract", &[("lib.rs", lib)], &["start"]);
    rig.call("start");
    assert_eq!(rig.flag(0), 18);
    let old = rig.closures("start");
    assert_eq!(old.len(), 2);
    let patch = rig.save("lib.rs", &[
        ("pair.0", "pair.1"),
        ("let n = 7u64;", "let mut n = 7u64;"),
        ("let call = move || n;", "let mut call = move || { n += 1; n };"),
        ("CALL = Some(Box::new(call));", ""),
    ]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    let held = crate::reload::held_items(&patch);
    assert_eq!(held.iter().filter(|l| l.contains("its captures or signature changed")).count(), 2, "{held:?}");
    assert!(old.iter().all(|&s| rig.unit.kept_old.contains_key(&s) && rig.unit.forward_of(s).is_none()));
}

#[test]
fn a_stored_closure_can_rebind_an_empty_closure_field() {
    isolated_test!(a_stored_closure_can_rebind_an_empty_closure_field);
    let lib = format!("{KEPT_FLAGS}{}", r#"static mut SAVED: Option<Box<dyn Fn() -> u64>> = None;
pub fn start(_: *mut u64) {
    let inner = || 12u64;
    let outer = move || inner() + 1;
    unsafe { SAVED = Some(Box::new(outer)); }
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(SAVED)).as_ref().unwrap()() }, Ordering::SeqCst);
}
"#);
    let mut rig = KeptRig::new("empty-field", &[("lib.rs", &lib)], &["start", "later"]);
    rig.call("start");
    rig.call("later");
    assert_eq!(rig.flag(2), 13);
    let patch = rig.save("lib.rs", &[("12u64", "22u64"), ("inner() + 1", "inner() + 2")]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    assert!(crate::reload::held_items(&patch).is_empty(), "{:?}", patch.lines);
    rig.call("later");
    assert_eq!(rig.flag(2), 24);
    let held = rig.save("lib.rs", &[("let inner = || 22u64;", "let n = 32u64; let inner = move || n;")]);
    assert!(crate::reload::held_items(&held).iter().any(|line| line.contains("its captures or signature changed")), "{:?}", held.lines);
    rig.call("later");
    assert_eq!(rig.flag(2), 24);
}

/// T3c T10: two closures stored behind `pump::<C>`, whose O3 code holds each one's body inline:
/// one never called on its own (its body exists only in its copies), one also called through a
/// trait object (code of its own). Edit 1 changes both bodies, which rebinds both: the next calls
/// through `pump` run the new bodies. Edit 2 adds a field to `S`, which the bodies make: it
/// applies, and the calls give the new bodies' values from the new layout.
#[test]
fn a_rebound_closure_inline_in_a_host_runs_its_new_body() {
    isolated_test!(a_rebound_closure_inline_in_a_host_runs_its_new_body);
    let lib = format!("{KEPT_FLAGS}{}", r#"pub trait Run { fn run(&self) -> u64; }
pub struct Pumped<F>(pub F);
#[inline(never)]
pub fn pump<F: Fn() -> u64>(f: &F) -> u64 { f() }
impl<F: Fn() -> u64> Run for Pumped<F> { fn run(&self) -> u64 { pump(&self.0) } }
static mut ONLY: Option<Box<dyn Run>> = None;
static mut OWN: Option<Box<dyn Run>> = None;
pub fn start(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    let k = 0u64;
    let only = move || { let s = S { n: 5 }; read(&s) + k };
    let own = move || { let s = S { n: 7 }; read(&s) + k };
    let d: &dyn Fn() -> u64 = std::hint::black_box(&own);
    a[1].store(d(), Ordering::SeqCst);
    unsafe { ONLY = Some(Box::new(Pumped(only))); OWN = Some(Box::new(Pumped(own))); }
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(ONLY)).as_ref().unwrap().run() }, Ordering::SeqCst);
    a[3].store(unsafe { (*std::ptr::addr_of!(OWN)).as_ref().unwrap().run() }, Ordering::SeqCst);
}
"#);
    // (O1 inlines small callees, closures among them, as a session does)
    let mut rig = KeptRig::with("rebound", &[("lib.rs", &lib)], &["start", "later"], |_| {});
    rig.call("start");
    rig.call("later");
    let pumps = rig.tier_up("pump");
    rig.call("later");
    let tiered = (rig.flag(2), rig.flag(3));
    // (the closures of `start`: the stored ones' slots, with code or not, and what pump's O3 code holds)
    let (copies, only_code) = {
        use crate::jit::FnKey;
        let u = &rig.unit;
        let of_start: Vec<u32> = (0..u.fns.len() as u32).filter(|&s| matches!(*u.fns[s as usize].key(), FnKey::Closure(_, _, p)
            if matches!(u.fns[p as usize].key(), FnKey::Inst(d, _) if u.prog.name(*d) == "start"))).collect();
        let code = u.code.read().unwrap();
        let copies: Vec<u32> = pumps.iter().flat_map(|&p| code.inlined_at(u.fns[p as usize].code).map(|v| v.to_vec()).unwrap_or_default()).filter_map(|c| c.as_slot()).filter(|c| of_start.contains(c)).collect();
        let only_code = of_start.iter().filter(|&&c| !u.fns[c as usize].is_compiled()).count();
        (copies, only_code)
    };
    let edit1 = rig.edit("lib.rs", &[("S { n: 5 }; read(&s) + k }", "S { n: 5 }; read(&s) + k + 1 }"), ("S { n: 7 }; read(&s) + k }", "S { n: 7 }; read(&s) + k + 1 }")]);
    rig.call("later");
    let rebound = (rig.flag(2), rig.flag(3));
    let edit2 = rig.edit("lib.rs", &[("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }"), ("S { n: 5 }", "S { m: 0, n: 5 }"), ("S { n: 7 }", "S { m: 0, n: 7 }")]);
    rig.flags[2].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.flags[3].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.call("later");
    let layout = (rig.flag(2), rig.flag(3));
    // a third closure of their shape between them: each stored one stays itself
    let edit3 = rig.edit("lib.rs", &[("read(&s) + k + 1 };\n    let own", "read(&s) + k + 1 };\n    let _mid = move || { let s = S { m: 0, n: 6 }; read(&s) + k + 1 };\n    let own")]);
    rig.flags[2].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.flags[3].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.call("later");
    let inserted = (rig.flag(2), rig.flag(3));
    assert_eq!((pumps.len(), copies.len(), only_code, tiered), (2, 2, 1, (5, 7)), "both instances of pump have O3 code holding their closure's body, one closure has no code of its own");
    assert_eq!(edit1.rung, crate::reload::Rung::Patch, "the bodies' edit applies: {:?}", edit1.lines);
    assert_eq!(rebound, (6, 8), "the calls through pump's hosts run the new bodies (the one only inline, the one with code): {:?}", edit1.lines);
    assert_eq!(edit2.rung, crate::reload::Rung::Patch, "the field applies: {:?}", edit2.lines);
    assert_eq!(layout, (6, 8), "the calls after the field, by the new bodies in the new layout");
    assert_eq!(edit3.rung, crate::reload::Rung::Patch, "the closure between them applies: {:?}", edit3.lines);
    assert_eq!(inserted, (6, 8), "after a closure of their shape went between them, each stored closure runs its own body");
}

/// A C ABI body's call in tail position became a sibling call (a jump that frees its frame first)
/// because the callee its frame address goes to keeps no copy of it (`Func::nocapture`, answered
/// from that callee's body). An edit makes that callee keep the address: the body that took the
/// fact is built again with the patch, without it, and its frame is there when the callee after it
/// reads the kept address (a callee-body fact reaches its caller as an inlined copy does).
#[test]
fn a_caller_that_took_a_callees_nocapture_is_rebuilt_when_its_body_changes() {
    isolated_test!(a_caller_that_took_a_callees_nocapture_is_rebuilt_when_its_body_changes);
    let lib = format!("{KEPT_FLAGS}{}", r#"static KEPT: AtomicUsize = AtomicUsize::new(0);
#[inline(never)]
pub fn note(p: &u64) -> u64 {
    *p
}
#[inline(never)]
pub extern "C" fn last(n: u64) -> u64 {
    let p = KEPT.load(Ordering::SeqCst);
    if p == 0 { n } else { n + unsafe { *(p as *const u64) } }
}
#[inline(never)]
pub extern "C" fn outer(n: u64) -> u64 {
    let x = std::hint::black_box(n);
    let k = note(&x);
    last(k)
}
pub fn start(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(outer(5), Ordering::SeqCst);
}
"#);
    let mut rig = KeptRig::new("nocapture", &[("lib.rs", &lib)], &["start"]);
    rig.call("start");
    let before = rig.flag(2);
    let slot_of = |rig: &KeptRig, name: &str| (0..rig.unit.fns.len() as u32).find(|&s| matches!(rig.unit.fns[s as usize].key(), crate::jit::FnKey::Inst(d, _) if rig.unit.prog.name(*d) == name)).unwrap_or_else(|| panic!("no slot for `{name}`"));
    let (outer, note) = (slot_of(&rig, "outer"), slot_of(&rig, "note"));
    // (the rig keeps no RIR: the bodies a build read for its facts are noted only when every
    // frame address it passes is vouched for, jit::tail_nocapture_facts)
    let took = rig.unit.body_deps.get(&outer).is_some_and(|v| v.contains(&note));
    let o = rig.edit("lib.rs", &[("pub fn note(p: &u64) -> u64 {\n    *p", "pub fn note(p: &u64) -> u64 {\n    KEPT.store(p as *const u64 as usize, Ordering::SeqCst);\n    *p")]);
    let gen = rig.unit.patch_log.iter().filter(|(s, _)| *s == note).map(|(_, g)| *g).max();
    let rebuilt = gen.is_some_and(|g| rig.unit.patch_log.iter().any(|&(s, x)| s == outer && x == g));
    rig.call("start");
    let after = rig.flag(2);
    assert_eq!((before, took), (5, true), "`outer` was built on `note` keeping no copy of `&x` (its tail call a sibling call)");
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the edit applies: {:?}", o.lines);
    assert!(rebuilt, "the patch that changes `note` builds `outer` again, which took a fact from its body: {:?}", o.lines);
    assert_eq!(after, 10, "`last` reads `x` through the kept address while `outer`'s frame holds it");
}

/// A thread waits in `host`'s O3 code while an edit lets `slot_of` return more than 7. Without
/// guards the frame still reaches the new `slot_of` through the call it kept, so the bounds check
/// of its result may not have gone by the range the old body had.
#[test]
fn a_running_live_host_holds_no_fact_of_a_callee_an_edit_replaces() {
    isolated_test!(a_running_live_host_holds_no_fact_of_a_callee_an_edit_replaces);
    let lib = format!("{KEPT_FLAGS}{}", r#"#[inline(never)]
pub fn slot_of(x: u64) -> u64 { (x >> 3) & 7 }
#[inline(never)]
pub fn host(a: &[AtomicU64; 4], table: &[u64; 8]) -> u64 {
    spin(a);
    table.get(slot_of(a[2].load(Ordering::SeqCst)) as usize).copied().unwrap_or(99)
}
pub fn worker() {
    let a = flags();
    // (a read past the eight finds the fields after them)
    let all = [[5u64; 8], [1111; 8]];
    let seen = host(a, std::hint::black_box(&all[0]));
    std::hint::black_box(&all);
    a[2].store(seen, Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#);
    let mut rig = KeptRig::with("livefacts", &[("lib.rs", &lib)], &["start"], |o| o.live = true);
    rig.call("start");
    rig.wait(1);
    let first = rig.release();
    let host = rig.tier_up("host");
    for k in 0..4 {
        rig.flags[k].store(0, std::sync::atomic::Ordering::SeqCst);
    }
    rig.call("start");
    rig.wait(1);
    let o = rig.edit("lib.rs", &[("(x >> 3) & 7", "(x >> 3) & 7 | 8")]);
    let seen = rig.release();
    assert_eq!((first, host.len()), (5, 1), "an entry of the table before the edit, and `host` has O3 code");
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the edit applies: {:?}", o.lines);
    assert_eq!(seen, 99, "the running frame checks what the new `slot_of` returns");
}

/// Bodies that lower std's calls over `Item` in place, none naming it: `inferred` has it only from
/// inference, `through` only as `S::Item`, which no part of its key shows.
const DIRECT_APP: &str = r#"
static DROPS: AtomicU64 = AtomicU64::new(0);
pub mod model {
    pub struct Item { pub a: u64 }
    pub fn make(n: u64) -> Vec<Item> { (1..n + 1).map(|a| Item { a }).collect() }
    #[inline(never)]
    pub fn one() -> Item { let a = 1; Item { a } }
    pub fn value(x: &Item) -> u64 { x.a }
}
pub trait Source { type Item; fn items(&self) -> Vec<Self::Item>; fn value(x: &Self::Item) -> u64; }
pub struct Three;
impl Source for Three {
    type Item = model::Item;
    fn items(&self) -> Vec<model::Item> { model::make(3) }
    fn value(x: &model::Item) -> u64 { model::value(x) }
}
#[inline(never)]
pub fn inferred() -> u64 {
    let mut v = model::make(4);
    drop(v.pop());
    let mut n = 0;
    for x in v.iter() { n = n * 10 + model::value(x); }
    n
}
#[inline(never)]
pub fn through<S: Source>(s: &S, a: Option<&[AtomicU64; 4]>) -> u64 {
    let mut v = s.items();
    let mut last = v.pop();
    if let Some(a) = a { spin(a); }
    let mut n = 0;
    for x in &v { n = n * 10 + S::value(x); }
    n = n * 10 + last.as_ref().map_or(0, |x| S::value(x));
    drop(last.take());
    n
}
pub fn go(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(inferred() * 1000 + through(&Three, None), Ordering::SeqCst);
    a[3].store(DROPS.swap(0, Ordering::SeqCst), Ordering::SeqCst);
}
/// These read facts of the type and call nothing an edit of it builds again.
#[inline(never)]
pub fn facts<S: Source>(_: &S) -> u64 {
    std::mem::size_of::<S::Item>() as u64 * 10 + std::mem::needs_drop::<S::Item>() as u64
}
/// Holds the type in a field only its projection names.
pub struct Keep<S: Source> { pub x: [S::Item; 2] }
#[inline(never)]
pub fn kept<S: Source>(_: &S) -> u64 { std::mem::size_of::<Keep<S>>() as u64 }
pub const fn width<S: Source>() -> u64 { std::mem::size_of::<S::Item>() as u64 }
pub const WIDTH: u64 = width::<Three>();
#[inline(never)]
pub fn toss() { drop(model::one()); }
#[inline(never)]
pub fn leave() { let _x = model::one(); }
pub struct Ones(u64);
impl Iterator for Ones {
    type Item = model::Item;
    fn next(&mut self) -> Option<model::Item> {
        if self.0 == 0 { return None; }
        self.0 -= 1;
        Some(model::one())
    }
}
/// Std's `count` drops them: its key names `Ones` alone.
#[inline(never)]
pub fn counted() -> u64 { Ones(3).count() as u64 }
pub fn lone(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(facts(&Three) + kept(&Three) * 1000 + WIDTH * 1_000_000, Ordering::SeqCst);
    let mut drops = 0;
    for (f, unit) in [(toss as fn(), 1), (leave, 10), (|| assert_eq!(counted(), 3), 100)] {
        f();
        drops += DROPS.swap(0, Ordering::SeqCst) * unit;
    }
    a[3].store(drops, Ordering::SeqCst);
}
pub fn worker() {
    let a = flags();
    a[2].store(through(&Three, Some(a)), Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#;

fn direct_rig(tag: &str) -> KeptRig {
    let mut rig = KeptRig::with(tag, &[("lib.rs", &format!("{KEPT_FLAGS}{DIRECT_APP}"))], &["go", "lone", "start"], |o| o.live = true);
    assert_eq!((rig.run_direct(), rig.run_lone()), ((123_123, 0), (8_016_080, 0)));
    for name in ["inferred", "through", "facts", "kept", "toss", "leave", "counted"] {
        assert_eq!(rig.tier_up(name).len(), 1, "{name}");
    }
    assert_eq!((rig.run_direct(), rig.run_lone()), ((123_123, 0), (8_016_080, 0)), "the same by O3 code");
    rig
}

impl KeptRig {
    /// `go`'s value and how many destructors it ran.
    fn run_direct(&self) -> (u64, u64) {
        self.call("go");
        (self.flag(2), self.flag(3))
    }

    /// The type's size as `facts`, `kept` (two of them) and `WIDTH` read it, with whether it needs
    /// dropping; and the destructors `toss`, `leave` and `counted` ran, a digit each.
    fn run_lone(&self) -> (u64, u64) {
        self.call("lone");
        (self.flag(2), self.flag(3))
    }
}

/// A field added, all of them gone (no size) and one back: every stride and offset a body holds
/// follows, also where the type is only inferred or projected.
#[test]
fn a_layout_edit_rebuilds_bodies_that_only_infer_the_type() {
    isolated_test!(a_layout_edit_rebuilds_bodies_that_only_infer_the_type);
    let mut rig = direct_rig("directlayout");
    let texts = [("pub struct Item { pub a: u64 }", "Item { a }", "x.a"),
        ("pub struct Item { pub pad: [u64; 3], pub a: u64 }", "Item { pad: [a + 50; 3], a }", "x.a"),
        ("pub struct Item {}", "{ let _ = a; Item {} }", "{ let _ = x; 7 }"),
        ("pub struct Item { pub a: u64 }", "Item { a }", "x.a")];
    for (w, want) in texts.windows(2).zip([(123_123, 32_064_320), (777_777, 0), (123_123, 8_016_080)]) {
        let (was, now) = (w[0], w[1]);
        // (`make` and `one` build it alike)
        let o = rig.edit("lib.rs", &[(was.0, now.0), (was.1, now.1), (&format!("let a = 1; {}", was.1), &format!("let a = 1; {}", now.1)), (was.2, now.2)]);
        assert_eq!(o.rung, crate::reload::Rung::Patch, "{}: {:?}", now.0, o.lines);
        assert_eq!((rig.run_direct(), rig.run_lone()), ((want.0, 0), (want.1, 0)), "{}", now.0);
    }
}

/// A thread waits in `through` with values of the old layout: the edit is refused naming it.
#[test]
fn a_layout_edit_finds_a_frame_that_only_projects_the_type() {
    isolated_test!(a_layout_edit_finds_a_frame_that_only_projects_the_type);
    let mut rig = direct_rig("directframe");
    for f in rig.flags.iter() { f.store(0, std::sync::atomic::Ordering::SeqCst); }
    rig.call("start");
    rig.wait(1);
    let o = rig.edit("lib.rs", &[("pub struct Item { pub a: u64 }", "pub struct Item { pub pad: [u64; 3], pub a: u64 }"), ("Item { a }", "Item { pad: [a; 3], a }"), ("a = 1; Item { a }", "a = 1; Item { pad: [a; 3], a }")]);
    let refused = refused_with(&o, &["struct `Item` changed its layout", "through"]);
    assert_eq!(rig.release(), 123, "the frame goes on with the layout it was built for");
    assert!(refused.0, "{}", refused.1);
}

/// A static holds values of it in a field only a projection names: the edit asks for a restart.
#[test]
fn a_layout_edit_finds_a_static_that_only_projects_the_type() {
    isolated_test!(a_layout_edit_finds_a_static_that_only_projects_the_type);
    let app = DIRECT_APP.replacen("pub fn go(p: *mut u64) {\n", "pub static KEPT: std::sync::Mutex<Option<Keep<Three>>> = std::sync::Mutex::new(None);\npub fn go(p: *mut u64) {\n    KEPT.lock().unwrap().get_or_insert_with(|| Keep { x: [model::one(), model::one()] });\n", 1);
    let mut rig = KeptRig::with("directstatic", &[("lib.rs", &format!("{KEPT_FLAGS}{app}"))], &["go"], |o| o.live = true);
    assert_eq!(rig.run_direct(), (123_123, 0));
    let o = rig.edit("lib.rs", &[("pub struct Item { pub a: u64 }", "pub struct Item { pub pad: [u64; 3], pub a: u64 }"), ("Item { a }", "Item { pad: [a; 3], a }"), ("a = 1; Item { a }", "a = 1; Item { pad: [a; 3], a }")]);
    let refused = refused_with(&o, &["struct `Item` changed its layout", "KEPT"]);
    assert!(refused.0, "{}", refused.1);
    assert_eq!(rig.run_direct(), (123_123, 0), "the program goes on with the old layout");
}

/// A destructor added and removed: every value `go` makes runs it exactly once while it is there.
#[test]
fn a_drop_edit_rebuilds_bodies_that_only_infer_the_type() {
    isolated_test!(a_drop_edit_rebuilds_bodies_that_only_infer_the_type);
    let mut rig = direct_rig("directdrop");
    let (no, yes) = ("pub fn value(x: &Item)", "impl Drop for Item { fn drop(&mut self) { super::DROPS.fetch_add(1, super::Ordering::SeqCst); } }\n    pub fn value(x: &Item)");
    for (from, to, drops) in [(no, yes, 7), (yes, no, 0)] {
        let o = rig.edit("lib.rs", &[(from, to)]);
        assert_eq!(o.rung, crate::reload::Rung::Patch, "{drops}: {:?}", o.lines);
        let lone = if drops > 0 { (8_016_081, 311) } else { (8_016_080, 0) };
        assert_eq!((rig.run_direct(), rig.run_lone()), ((123_123, drops), lone));
    }
}

/// Which impl a type selects changes: a derive replaced by hand, provided methods overridden.
#[test]
fn an_impl_edit_reaches_direct_calls_of_what_it_replaces() {
    isolated_test!(an_impl_edit_reaches_direct_calls_of_what_it_replaces);
    let lib = format!("{KEPT_FLAGS}{}", r#"use std::hash::Hasher;
#[derive(Clone)]
pub struct Key { pub a: u64 }
fn key() -> Key { Key { a: 5 } }
pub struct Sum(u64);
impl Hasher for Sum {
    fn write(&mut self, b: &[u8]) { self.0 += b.len() as u64; }
    fn finish(&self) -> u64 { self.0 }
}
fn sum() -> Sum { Sum(0) }
#[inline(never)]
pub fn twice<T: Clone>(x: &T) -> T { x.clone() }
#[inline(never)]
pub fn hash<H: Hasher>(mut h: H) -> u64 { h.write_u32(1); h.finish() }
#[inline(never)]
pub fn direct() -> u64 {
    let k = key();
    let mut h = sum();
    h.write_u32(1);
    k.clone().a + h.finish() * 1000
}
pub fn go(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(direct(), Ordering::SeqCst);
    a[3].store(twice(&key()).a + hash(sum()) * 1000, Ordering::SeqCst);
}
"#);
    let mut rig = KeptRig::with("directimpl", &[("lib.rs", &lib)], &["go"], |o| o.live = true);
    assert_eq!(rig.run_direct(), (4_005, 4_005));
    for name in ["direct", "twice", "hash"] {
        assert_eq!(rig.tier_up(name).len(), 1, "{name}");
    }
    assert_eq!(rig.run_direct(), (4_005, 4_005));
    let edits = [("#[derive(Clone)]\npub struct Key { pub a: u64 }", "pub struct Key { pub a: u64 }\nimpl Clone for Key { fn clone(&self) -> Key { Key { a: self.a + 1 } } }"),
        ("fn finish(&self) -> u64 { self.0 }", "fn finish(&self) -> u64 { self.0 }\n    fn write_u32(&mut self, n: u32) { self.0 += n as u64 + 6; }")];
    for (edit, want) in edits.iter().zip([(4_006, 4_006), (7_006, 7_006)]) {
        let o = rig.edit("lib.rs", &[*edit]);
        assert_eq!(o.rung, crate::reload::Rung::Patch, "{}: {:?}", edit.1, o.lines);
        assert_eq!(rig.run_direct(), want, "{}", edit.1);
    }
}

/// A thread loops in `hot`'s first code; O3 code replaces that code under its frame (a tier-up
/// moves no frame), then an edit of `hot`'s body is patched. The landing check of the patch finds
/// the thread in code from before it, naming `hot`: that loop never runs the edit. The tier-up's
/// retired code is code of the slot's earlier patch group like any replaced version (before,
/// the check took code it found in neither the slot's code nor its patch versions for the
/// patch's own: a stale pass). A field added to `S` before the body's edit applies: the frame
/// runs the text `hot` has, built with no copy of what the patch rebuilds (a layout edit named
/// a log thread parked in std code since before that code's tier-up, and its restart offer
/// pointed at that thread, 11-21). One after the body's edit is refused naming `hot`, whose
/// frame runs the text from before it. Then a thread waits in `host`'s O3 code, which holds a
/// copy of `peek`, and a second O3 build replaces that code under the frame: a field of `S`,
/// which `peek` makes, is refused naming `host` (an earlier build's code is no less stale for a
/// copy of a fn the patch rebuilds). That edit's own build of `host` takes in no copy (its `peek`
/// is past the size O1 takes in); an edit of `peek`'s body after the refusal builds `host` again
/// all the same, as its running code holds the copy.
#[test]
fn a_loop_entered_before_its_tier_up_is_old_code_to_the_landing_check() {
    isolated_test!(a_loop_entered_before_its_tier_up_is_old_code_to_the_landing_check);
    let lib = format!("{KEPT_FLAGS}{}", r#"#[inline(never)]
pub fn hot(a: &[AtomicU64; 4]) -> u64 {
    a[1].store(1, Ordering::SeqCst);
    let mut n = 0u64;
    while a[0].load(Ordering::SeqCst) == 0 { n = n.wrapping_add(1); std::hint::spin_loop(); }
    n * 0 + 5
}
pub fn worker() {
    let a = flags();
    a[2].store(hot(a), Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(read(&S { n: 7 }), Ordering::SeqCst);
}
fn peek() -> u64 {
    let s = std::hint::black_box(S { n: 5 });
    s.n
}
#[inline(never)]
pub fn host(a: &[AtomicU64; 4]) -> u64 {
    let v = peek();
    a[1].store(1, Ordering::SeqCst);
    while a[0].load(Ordering::SeqCst) == 0 { std::hint::spin_loop(); }
    v + peek()
}
pub fn hosted() {
    let a = flags();
    a[2].store(host(a), Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn begin(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(hosted);
}
"#);
    // (O1 inlines small callees, as a session does)
    let mut rig = KeptRig::with("tierloop", &[("lib.rs", &lib)], &["start", "later", "begin"], |_| {});
    rig.call("later");
    rig.call("start");
    rig.wait(1);
    let first = |rig: &KeptRig, s: u32| rig.unit.fns[s as usize].code;
    let hot = rig.tier_up("hot");
    assert_eq!(hot.len(), 1, "hot has code, and O3 code now");
    let (slot, name) = (hot[0], rig.name(hot[0]));
    let o3 = first(&rig, slot);
    let field = rig.edit("lib.rs", &[("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }"), ("S { n: 7 }", "S { m: 0, n: 7 }"), ("S { n: 5 }", "S { m: 0, n: 5 }")]);
    rig.call("later");
    let read = rig.flag(2);
    let o = rig.edit("lib.rs", &[("n * 0 + 5", "n * 0 + 6")]);
    let gen = rig.unit.patch_log.iter().filter(|(s, _)| *s == slot).map(|(_, g)| *g).max();
    let old = gen.map(|g| crate::reload::running_old_code(&rig.unit, g));
    assert!(crate::reload::needs_landing_check(field.group), "layout edits still check old frames");
    assert!(!crate::reload::needs_landing_check(o.group), "an active body is allowed to finish before reentry");
    let after = rig.edit("lib.rs", &[("pub struct S { pub m: u64, pub n: u64 }", "pub struct S { pub l: u64, pub m: u64, pub n: u64 }"), ("S { m: 0, n: 7 }", "S { l: 0, m: 0, n: 7 }"), ("S { m: 0, n: 5 }", "S { l: 0, m: 0, n: 5 }")]);
    let refused = refused_with(&after, &["struct `S` changed its layout", &name, "runs code from before an earlier edit"]);
    let got = rig.release();
    // a host's O3 code with a copy of peek, and a thread in it under the next O3 build
    use std::sync::atomic::Ordering::SeqCst;
    rig.flags[3].store(0, SeqCst);
    rig.call("begin");
    rig.wait(3);
    let tiered = rig.tier_up("host");
    for k in 0..4 {
        rig.flags[k].store(0, SeqCst);
    }
    rig.call("begin");
    rig.wait(1);
    let slot_of = |rig: &KeptRig, name: &str| (0..rig.unit.fns.len() as u32).find(|&s| matches!(rig.unit.fns[s as usize].key(), crate::jit::FnKey::Inst(d, _) if rig.unit.prog.name(*d) == name)).unwrap_or_else(|| panic!("no slot for `{name}`"));
    let (host, peek) = (slot_of(&rig, "host"), slot_of(&rig, "peek"));
    let host_o3 = first(&rig, host);
    let copy = rig.unit.code.read().unwrap().inlined_at(host_o3).is_some_and(|l| l.contains(&crate::jit::Callee::from_slot(peek)));
    let tiered = tiered == [host] && rig.tier_up("host") == [host] && first(&rig, host) != host_o3;
    let host_name = rig.name(host);
    // (in the refused text peek is past the size O1 takes in: that text's build of host calls it)
    let grown = format!("{}    s.n\n}}", "    std::hint::black_box(0u64);\n".repeat(14));
    let copied = rig.edit("lib.rs", &[("pub struct S { pub l: u64, pub m: u64, pub n: u64 }", "pub struct S { pub k: u64, pub l: u64, pub m: u64, pub n: u64 }"), ("S { l: 0, m: 0, n: 7 }", "S { k: 0, l: 0, m: 0, n: 7 }"), ("S { l: 0, m: 0, n: 5 }", "S { k: 0, l: 0, m: 0, n: 5 }"), ("    s.n\n}", grown.as_str())]);
    let held = refused_with(&copied, &["struct `S` changed its layout", &host_name]);
    let hosted = rig.release();
    // peek's body alone, on the running text
    let body = rig.edit("lib.rs", &[
        ("pub struct S { pub k: u64, pub l: u64, pub m: u64, pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }"),
        ("S { k: 0, l: 0, m: 0, n: 7 }", "S { m: 0, n: 7 }"),
        ("S { k: 0, l: 0, m: 0, n: 5 }", "S { m: 0, n: 5 }"),
        (grown.as_str(), "    s.n + 1\n}"),
    ]);
    rig.flags[3].store(0, SeqCst);
    rig.call("begin");
    rig.wait(3);
    let peeked = rig.flag(2);
    assert_eq!(field.rung, crate::reload::Rung::Patch, "a field of S applies while the thread is in `{name}`'s code from before its tier-up: {:?}", field.lines);
    assert_eq!(read, 7, "the call after the field, in the new layout");
    assert_eq!(o.rung, crate::reload::Rung::Patch, "the body's edit applies: {:?}", o.lines);
    assert!(gen.is_some_and(|g| g > 0) && first(&rig, slot) != o3, "the patch installs new code for `{name}`: {:?}", o.lines);
    assert!(matches!(&old, Some(Ok(Some(n))) if *n == name), "the landing check names `{name}`, whose loop runs the code the tier-up replaced: {old:?}");
    assert!(refused.0, "a field after the body's edit is refused, naming `{name}`, whose frame runs the text from before it: {}", refused.1);
    assert_eq!(got, 5, "the thread ends in the code it was in");
    assert!(copy, "`{host_name}`'s O3 code holds a copy of peek");
    assert!(tiered, "a second O3 build replaced `{host_name}`'s O3 code under the frame");
    assert!(held.0, "a field of S is refused, naming `{host_name}`, whose frame's code holds a copy of peek: {}", held.1);
    assert_eq!(hosted, 10, "the host's thread ends in the code it was in");
    assert_eq!(body.rung, crate::reload::Rung::Patch, "peek's body applies: {:?}", body.lines);
    assert_eq!(peeked, 12, "`{host_name}`'s code, which still held its copy of peek when the refused edit's build of it took none, is built again by peek's edit and runs its new body: {:?}", body.lines);
}

/// T3c T11 (Q2, I3): a closure a patch retired is never built again from its text. Phase 1: the
/// closure ran in its parent only (no stored value, no frame) and an edit of its captures retired
/// it; then a field its old text reads goes from `U`: the layout patch applies with no build
/// error, and the retired closure keeps its code. Phase 2, not a layout: the same for a closure
/// whose old text reads a constant, then the constant's value changes (its readers are rebuilt):
/// the retired closure keeps its code, built while its text was the program's. The new texts run
/// after each. T5's addition: the layout patch left the retired closure on code of the layout
/// before, so rolling the retiring group back under it is a restart, and changes nothing; newest
/// first, every group rolls back and the boot text runs again.
#[test]
fn a_retired_closure_is_never_built_again_from_its_text() {
    isolated_test!(a_retired_closure_is_never_built_again_from_its_text);
    let lib = r#"use std::sync::atomic::{AtomicU64, Ordering};
pub struct U { pub a: u64, pub b: u64 }
pub const K: u32 = 4;
pub fn fields(p: *mut u64) {
    let f = unsafe { &*(p as *const [AtomicU64; 4]) };
    let k = 0u64;
    let c = move || { let u = U { a: 2, b: 3 }; u.a + u.b + k };
    f[2].store(c(), Ordering::SeqCst);
}
pub fn konst(p: *mut u64) {
    let f = unsafe { &*(p as *const [AtomicU64; 4]) };
    let k = 0u64;
    let c = move || { let x = K + 1; x as u64 + k };
    f[2].store(c(), Ordering::SeqCst);
}
"#;
    use std::sync::atomic::Ordering;
    let mut rig = KeptRig::new("retired", &[("lib.rs", lib)], &["fields", "konst"]);
    let errors = |o: &crate::reload::Outcome| o.lines.iter().filter(|l| l.contains("error")).cloned().collect::<Vec<_>>();
    // one phase: run `parent`, retire its closure by an edit of its captures, then `change`; what
    // ran before and after, and the retired closure's slots (in the record, code unchanged)
    let phase = |rig: &mut KeptRig, parent: &str, captures: &[(&str, &str)], change: &[(&str, &str)]| {
        rig.call(parent);
        let before = rig.flag(2);
        let old = rig.closures(parent);
        let mut retire = rig.edit("lib.rs", captures);
        let retired = !old.is_empty() && old.iter().all(|o| rig.unit.kept_old.contains_key(o));
        let code: Vec<u64> = old.iter().map(|&o| rig.unit.fns[o as usize].code).collect();
        let mut o = rig.edit("lib.rs", change);
        let kept_code = old.iter().zip(&code).all(|(&s, &c)| rig.unit.fns[s as usize].code == c);
        rig.flags[2].store(0, Ordering::SeqCst);
        rig.call(parent);
        let undos = (retire.undo.take(), o.undo.take(), old);
        ((before, retire.rung, retired, o.rung, errors(&o), format!("{:?}", o.lines), kept_code, rig.flag(2)), undos)
    };
    let (fields, (retire1, layout2, old1)) = phase(&mut rig, "fields",
        &[("let k = 0u64;\n    let c = move || { let u", "let k = 0u64;\n    let j = 0u64;\n    let c = move || { let u"), ("u.a + u.b + k }", "u.a + u.b + k + j }")],
        &[("pub struct U { pub a: u64, pub b: u64 }", "pub struct U { pub b: u64 }"), ("U { a: 2, b: 3 }; u.a + u.b + k + j", "U { b: 3 }; u.b + k + j")]);
    let (konst, (retire3, const4, _)) = phase(&mut rig, "konst",
        &[("let k = 0u64;\n    let c = move || { let x", "let k = 0u64;\n    let j = 0u64;\n    let c = move || { let x"), ("x as u64 + k }", "x as u64 + k + j }")],
        &[("pub const K: u32 = 4;", "pub const K: u32 = 6;")]);
    for (what, (before, retire, retired, rung, errs, lines, kept_code, after), now) in [("a field gone", fields, 3), ("a const's new value", konst, 7)] {
        assert_eq!(before, 5, "{what}: the closure ran");
        assert!(retire == crate::reload::Rung::Patch && retired, "{what}: the captures edit applies and retires the closure ({retire:?})");
        assert!(rung == crate::reload::Rung::Patch && errs.is_empty(), "{what}: applies with no build error (the retired closure's old text is never built): {rung:?} {lines}");
        assert!(kept_code, "{what}: the retired closure keeps its code");
        assert_eq!(after, now, "{what}: the new text runs");
    }
    // T5's addition. Newest first down to the layout patch, then the retiring group under it
    let run = |rig: &KeptRig, parent: &str| { rig.flags[2].store(0, Ordering::SeqCst); rig.call(parent); rig.flag(2) };
    let back = |rig: &KeptRig, undo: Option<crate::reload::Undo>| unsafe { crate::reload::rollback(rig.up, undo.expect("an undo record"), "test") };
    let (g1, g2) = (retire1.as_ref().map(|x| x.group), layout2.as_ref().map(|x| x.group));
    back(&rig, const4).expect("the const's group rolls back");
    back(&rig, retire3).expect("the second retiring group rolls back: no layout patch after it");
    let konst_back = run(&rig, "konst");
    let refused = back(&rig, retire1);
    let (refused, retire1) = match refused {
        Err(r) => (Some(r.why), Some(r.undo)),
        Ok(names) => panic!("rolling gen {g1:?} back under the layout patch {g2:?} must be a restart, it rolled back {names:?}"),
    };
    let still_kept = old1.iter().all(|o| rig.unit.kept_old.contains_key(o));
    let fields_still = run(&rig, "fields");
    back(&rig, layout2).expect("the layout patch rolls back");
    back(&rig, retire1).expect("then the retiring group rolls back");
    let (fields_boot, konst_boot) = (run(&rig, "fields"), run(&rig, "konst"));
    assert_eq!(konst_back, 5, "konst's groups rolled back: its boot text runs");
    let why = refused.unwrap_or_default();
    assert!(why.contains("restart the app") && why.contains(&rig.shown(old1[0])), "the refusal names the retired closure and asks for a restart: {why}");
    assert!(still_kept && fields_still == 3, "a refused rollback changes nothing: the closure stays retired ({still_kept}), the new text runs ({fields_still})");
    assert_eq!(fields_boot, 5, "newest first, the layout patch and then the retiring group roll back: the boot text runs");
    assert_eq!(konst_boot, 5, "konst too");
}

const KEPT_U: &str = r#"pub struct U { pub a: u64 }
#[inline(never)]
pub fn tick() -> u64 { let u = U { a: 1 }; u.a }
"#;

/// T3c T5: the record follows rollbacks. A thread runs a closure edit 1 kept on its old code;
/// edit 2 rebuilds its parent again (it keeps the same closure: the entry keeps edit 1). A field
/// added to an unrelated struct `U` is refused; rolling edit 2 back leaves it refused (the entry
/// is edit 1's); rolling edit 1 back makes the closure its parent's again, and the field applies.
#[test]
fn the_kept_closure_record_follows_rollbacks() {
    isolated_test!(the_kept_closure_record_follows_rollbacks);
    let lib = format!("{KEPT_FLAGS}{KEPT_U}{}", r#"pub fn worker() {
    let a = flags();
    let k = 7u64;
    let c = move || { spin(a); k };
    a[2].store(c() + tick() * 0, Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#);
    let t0 = lib.clone();
    let t1 = t0.replacen("let k = 7u64;", "let k = 7u64;\n    let j = 0u64;", 1).replacen("spin(a); k }", "spin(a); k + j }", 1);
    let t2 = t1.replacen("tick() * 0", "tick() * 0 + 0", 1);
    let with_field = |t: &str| t.replacen("pub struct U { pub a: u64 }", "pub struct U { pub b: u64, pub a: u64 }", 1).replacen("U { a: 1 }", "U { b: 0, a: 1 }", 1);
    let mut rig = KeptRig::new("rollback", &[("lib.rs", &lib)], &["start"]);
    rig.call("start");
    rig.wait(1);
    let old = rig.closures("worker");
    assert_eq!(old.len(), 1, "the thread's closure has code");
    let name = rig.shown(old[0]);
    let mut o1 = rig.set("lib.rs", &t1);
    assert_eq!(o1.rung, crate::reload::Rung::Patch, "edit 1 (captures) applies: {:?}", o1.lines);
    let mut o2 = rig.set("lib.rs", &t2);
    assert_eq!(o2.rung, crate::reload::Rung::Patch, "edit 2 (the parent again) applies: {:?}", o2.lines);
    let o = rig.set("lib.rs", &with_field(&t2));
    let both = refused_with(&o, &["struct `U` changed its layout", &name, "patch gen 1 kept it on"]);
    unsafe { crate::reload::rollback(rig.up, o2.undo.take().unwrap(), "test") }.unwrap();
    let o = rig.set("lib.rs", &with_field(&t1));
    let one = refused_with(&o, &["struct `U` changed its layout", &name, "patch gen 1 kept it on"]);
    unsafe { crate::reload::rollback(rig.up, o1.undo.take().unwrap(), "test") }.unwrap();
    let o = rig.set("lib.rs", &with_field(&t0));
    let none = (o.rung == crate::reload::Rung::Patch, format!("{:?} {:?}", o.rung, o.lines));
    let got = rig.release();
    assert!(both.0, "after edits 1 and 2 the closure edit 1 kept refuses the layout patch, naming it and edit 1: {}", both.1);
    assert!(one.0, "edit 2 rolled back, the entry is edit 1's and still refuses: {}", one.1);
    assert!(none.0, "edit 1 rolled back too, the closure is its parent's again and the field applies: {}", none.1);
    assert_eq!(got, 7, "the thread's value");
}

const KEPT_SPARE: &str = r#"use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
pub struct U { pub a: u64 }
#[inline(never)]
pub fn make_u() -> U { U { a: 1 } }
pub static mut STORED: Option<Box<dyn Fn() -> u64>> = None;
pub static mut KEPT: Option<Box<dyn Fn() -> u64>> = None;
static mut HELD: Option<Pin<Box<dyn Future<Output = u64>>>> = None;
macro_rules! plus { ($k:expr) => { move |y: u64| y + $k } }
pub struct Yield(pub bool);
impl Future for Yield {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.0 { Poll::Ready(()) } else { self.0 = true; Poll::Pending }
    }
}
fn noop_raw() -> RawWaker {
    fn clone(_: *const ()) -> RawWaker { noop_raw() }
    fn noop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    RawWaker::new(std::ptr::null(), &VT)
}
pub async fn job() -> u64 {
    let k = other::K2;
    Yield(false).await;
    k + other::K2 + 10
}
pub fn spare() -> u64 { 1 }
pub fn twice(x: u64) -> u64 { let k = 1u64; let c = move |y: u64| y + k; c(x) + c(x) }
pub fn start(_p: *mut u64) {
    let k = other::K;
    let m = plus!(k);
    let base = m(0) + twice(0) * 0;
    let c: Box<dyn Fn() -> u64> = Box::new(move || base + 1);
    unsafe { STORED = Some(c); }
    other::keep();
    let mut f: Pin<Box<dyn Future<Output = u64>>> = Box::pin(job());
    let waker = unsafe { Waker::from_raw(noop_raw()) };
    let _ = f.as_mut().poll(&mut Context::from_waker(&waker));
    unsafe { HELD = Some(f); }
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(STORED)).as_ref().unwrap()() }, Ordering::SeqCst);
    a[3].store(unsafe { (*std::ptr::addr_of!(KEPT)).as_ref().unwrap()() }, Ordering::SeqCst);
}
pub fn resume(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    let mut f = unsafe { (*std::ptr::addr_of_mut!(HELD)).take().unwrap() };
    let waker = unsafe { Waker::from_raw(noop_raw()) };
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) {
            a[1].store(v, Ordering::SeqCst);
            break;
        }
    }
}
"#;

const KEPT_OTHER: &str = r#"pub const K: u64 = 1;
pub const K2: u64 = 1;
pub fn spare() -> u64 { 1 }
pub fn keep() {
    let a = crate::make_u().a;
    let c: Box<dyn Fn() -> u64> = Box::new(move || a + 100);
    unsafe { crate::KEPT = Some(c); }
}
"#;

/// A constant only the file of `other` names is edited while a future made by `job` is suspended,
/// the file of `job` never edited: the future goes on in code with the new value (it read the old one
/// before its await), and one made after the edit has the new value throughout.
fn a_const_edit_in_another_file_reaches(tag: &str, job: &str) {
    let mut rig = job_rig(tag, job);
    rig.call("start");
    // (a refused edit first: nothing of it stays)
    let refused = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = false")]);
    assert_eq!(refused.rung, crate::reload::Rung::Refuse, "{:?}", refused.lines);
    let o = rig.edit("other.rs", &[("K2: u64 = false", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), 13, "the suspended future: {:?}", o.lines);
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), 14, "a future made after the edit: {:?}", o.lines);
    rig.call("hold");
    let mut o = rig.edit("other.rs", &[("K2: u64 = 2", "K2: u64 = 3")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), 16, "a future made before the edit and not polled yet: {:?}", o.lines);
    unsafe { crate::reload::rollback(rig.up, o.undo.take().unwrap(), "test") }.unwrap();
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), 14, "a future made after the rollback");
}

/// `KEPT_SPARE` with `job` for its async fn, and `hold`, which stores a future it does not poll.
fn job_rig(tag: &str, job: &str) -> KeptRig { job_rig_over(tag, job, KEPT_OTHER, false) }

/// `job_rig` with the text of `other.rs`, in a live session (`live`: the digest has its types) or not
/// (the digest is what a pool records).
fn job_rig_over(tag: &str, job: &str, other: &str, live: bool) -> KeptRig {
    let spare = KEPT_SPARE.replacen(JOB, job, 1);
    assert!(spare.contains(job));
    let lib = format!("mod other;\n{KEPT_FLAGS}{spare}pub fn hold(_p: *mut u64) {{ let f: Pin<Box<dyn Future<Output = u64>>> = Box::pin(job()); unsafe {{ HELD = Some(f); }} }}\n");
    KeptRig::with(tag, &[("lib.rs", &lib), ("other.rs", other)], &["start", "resume", "hold"], |o| { o.inline_src = Some(0); o.live = live; })
}

const JOB: &str = "pub async fn job() -> u64 {
    let k = other::K2;
    Yield(false).await;
    k + other::K2 + 10
}
";

#[test]
fn a_const_edit_in_another_file_reaches_a_suspended_async_fn() {
    isolated_test!(a_const_edit_in_another_file_reaches_a_suspended_async_fn);
    a_const_edit_in_another_file_reaches("async-fn", JOB);
}

#[test]
fn a_const_edit_in_another_file_reaches_a_suspended_async_block() {
    isolated_test!(a_const_edit_in_another_file_reaches_a_suspended_async_block);
    a_const_edit_in_another_file_reaches("async-block", "pub fn job() -> Pin<Box<dyn Future<Output = u64>>> {
    Box::pin(async { let k = other::K2; Yield(false).await; k + other::K2 + 10 })
}
");
}

#[test]
fn a_const_edit_in_another_file_reaches_a_suspended_opaque_async_block() {
    isolated_test!(a_const_edit_in_another_file_reaches_a_suspended_opaque_async_block);
    a_const_edit_in_another_file_reaches("async-opaque", "pub fn job() -> impl Future<Output = u64> {
    async { let k = other::K2; Yield(false).await; k + other::K2 + 10 }
}
");
}

/// The edited constant decides what the future saves at its await: a suspended one cannot go on in
/// the new code, so the edit asks for a restart and the running code stays whole.
#[test]
fn a_const_edit_that_changes_a_suspended_state_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_changes_a_suspended_state_asks_for_a_restart);
    let mut rig = job_rig("async-state", "pub async fn job() -> u64 {
    let k = other::K2;
    if other::K2 == 2 {
        let more = [k; 9];
        Yield(false).await;
        return more[k as usize];
    }
    Yield(false).await;
    k + other::K2 + 10
}
");
    rig.call("start");
    let o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Restart, "{:?}", o.lines);
    assert!(o.lines.iter().any(|l| l.contains("hold the state their code saved")), "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), 12, "the suspended future");
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), 12, "a future made after the edit");
    // the running code's state is the one the next edit is compared with
    rig.call("start");
    let o = rig.edit("other.rs", &[("K2: u64 = 2", "K2: u64 = 3")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), 14, "a future suspended over the refused edit");
}

/// An edit of `K2` from 1 to 2 that the suspended future of `job` cannot follow: a restart, and the future
/// and a new one both give `old`, by the running code.
fn restarts_over_a_suspended_future(rig: &mut KeptRig, old: [u64; 2]) {
    rig.call("start");
    let o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Restart, "{:?}", o.lines);
    assert!(o.lines.iter().any(|l| l.contains("hold the state their code saved")), "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), old[0], "the suspended future");
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), old[1], "a future made after the edit");
}

/// Both arms save the same at their one await: a future suspended in the first must not go on in the
/// second.
const TWO_AWAITS: &str = "pub async fn job() -> u64 {
    if other::K2 != 2 { Yield(false).await; 100 } else { Yield(false).await; 200 }
}
";

#[test]
fn a_const_edit_that_moves_a_suspended_await_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_moves_a_suspended_await_asks_for_a_restart);
    let mut rig = job_rig("async-await", TWO_AWAITS);
    restarts_over_a_suspended_future(&mut rig, [100, 100]);
}

/// The value is dropped before the await in the running code and after it in the new: one its first
/// code dropped must not be dropped again.
#[test]
fn a_const_edit_that_moves_a_drop_over_an_await_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_moves_a_drop_over_an_await_asks_for_a_restart);
    let mut rig = job_rig("async-drop", "static DROPS: AtomicU64 = AtomicU64::new(0);
pub struct Owned(Box<u64>);
impl Drop for Owned { fn drop(&mut self) { DROPS.fetch_add(*self.0, Ordering::SeqCst); } }
#[inline(never)]
pub fn see(v: &Owned) { std::hint::black_box(v); }
pub async fn job() -> u64 {
    let v = Owned(Box::new(7));
    see(&v);
    if other::K2 == 1 { drop(v); }
    Yield(false).await;
    DROPS.load(Ordering::SeqCst)
}
");
    restarts_over_a_suspended_future(&mut rig, [7, 14]);
}

/// Each operand of the call is a saved address in one text and a known `None` in the other, in the
/// same places: the integer saved for the first must not be read as the second's `&str`.
#[test]
fn a_const_edit_that_swaps_two_saved_operands_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_swaps_two_saved_operands_asks_for_a_restart);
    let other = format!("{KEPT_OTHER}pub const X: Option<&u64> = if K2 == 1 {{ Some(&5) }} else {{ None }};
pub const Y: Option<&&str> = if K2 == 1 {{ None }} else {{ Some(&\"s\") }};
");
    for live in [false, true] {
        let mut rig = job_rig_over(&format!("async-operands-{live}"), "#[inline(never)]
pub fn h(x: Option<&u64>, y: Option<&&str>, _: ()) -> u64 { x.map_or(0, |x| *x) + y.map_or(0, |y| 100 + y.len() as u64) }
pub async fn job() -> u64 { h(other::X, other::Y, Yield(false).await) }
", &other, live);
        restarts_over_a_suspended_future(&mut rig, [5, 5]);
    }
}

/// Two temporaries without a drop flag, each in a slot: in one text the first is dropped and the
/// second borrowed at the await, in the other it is the reverse.
#[test]
fn a_const_edit_that_swaps_two_saved_temporaries_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_swaps_two_saved_temporaries_asks_for_a_restart);
    for live in [false, true] {
        let mut rig = job_rig_over(&format!("async-temps-{live}"), "static DROPS: AtomicU64 = AtomicU64::new(0);
pub struct Owned(Box<u64>);
impl Drop for Owned { fn drop(&mut self) { DROPS.fetch_add(*self.0, Ordering::SeqCst); } }
#[inline(never)]
pub fn mk(k: u64) -> Owned { Owned(Box::new(k)) }
#[inline(never)]
pub fn see(n: usize, v: &Owned) { std::hint::black_box((n, v)); }
#[inline(never)]
pub fn g(n: usize, v: &Owned, _: ()) -> u64 { n as u64 * 1000 + *v.0 * 100 + DROPS.load(Ordering::SeqCst) }
pub async fn job() -> u64 {
    let n = std::hint::black_box(1usize);
    if other::K2 == 1 { see(n, &mk(1)); }
    g(n, &mk(2), { if other::K2 == 2 { see(n, &mk(1)); } Yield(false).await })
}
", KEPT_OTHER, live);
        // (the first future drops 1 before its await and 2 after its value is read)
        restarts_over_a_suspended_future(&mut rig, [1201, 1204]);
    }
}

/// Each text first moves one field out early, so the move flag first made at `..t` is the other field's
/// in the other text: at one place and turn, set in both. (With each field given back in its own arm, a
/// temporary there is saved too; with one `drop` and `t` given back whole, the flag is all that differs.)
#[test]
fn a_const_edit_that_swaps_two_moved_fields_asks_for_a_restart() {
    isolated_test!(a_const_edit_that_swaps_two_moved_fields_asks_for_a_restart);
    let early = [
        ("parts", "if other::K2 == 1 { drop(t.a); t.a = mk(3); } else { drop(t.b); t.b = mk(4); }", [1, 11]),
        ("whole", "drop(if other::K2 == 1 { t.a } else { t.b }); t = T { a: mk(3), b: mk(4), pad: [0; 8] };", [3, 15]),
    ];
    for ((how, early, [before, all]), (tag, live, adopt)) in early.into_iter().flat_map(|e| [("session", true, false), ("stable", false, false), ("pool", true, true)].map(|m| (e, m))) {
        let job = "static DROPS: AtomicU64 = AtomicU64::new(0);
pub struct Owned(Box<u64>);
impl Drop for Owned { fn drop(&mut self) { DROPS.fetch_add(*self.0, Ordering::SeqCst); } }
#[inline(never)]
pub fn mk(k: u64) -> Owned { Owned(Box::new(k)) }
pub struct T { a: Owned, b: Owned, pad: [u64; 8] }
pub async fn job() -> u64 {
    let mut t = T { a: mk(1), b: mk(2), pad: [0; 8] };
    EARLY
    let u = T { pad: [0; 8], ..t };
    if other::K2 == 1 { t.a = mk(5); } else { t.b = mk(6); }
    Yield(false).await;
    u.pad[0] + DROPS.load(Ordering::SeqCst)
}
".replace("EARLY", early);
        let mut rig = job_rig_over(&format!("async-moved-{how}-{tag}"), &job, KEPT_OTHER, live);
        // (a future drops `before` by its await and `all` in the end)
        let mut old = [before, all + before];
        if adopt {
            rig.call("start");
            rig.call("resume");
            adopt_coroutines(&mut rig);
            old = old.map(|x| x + all);
        }
        restarts_over_a_suspended_future(&mut rig, old);
        assert!(rig.unit.tcx.coro_shapes.snapshot().iter().all(|(_, s)| *s != crate::lower::UNNAMED_STATE), "{how} {tag}");
    }
}

/// Values of every kind held across an await, none with a name: an edit that leaves them alone patches,
/// so each of them is named the same in both lowerings.
#[test]
fn a_const_edit_leaves_unnamed_saved_values_alone() {
    isolated_test!(a_const_edit_leaves_unnamed_saved_values_alone);
    for live in [false, true] {
        let mut rig = job_rig_over(&format!("async-unnamed-{live}"), "pub struct P { pub v: Vec<u64>, pub s: String }
#[inline(never)]
pub fn p(k: u64) -> Box<P> { Box::new(P { v: vec![k, k + 1], s: \"abc\".to_string() }) }
macro_rules! sum { ($a:expr, $b:expr) => { $a + $b } }
#[inline(never)]
pub fn all(v: &[u64], s: &str, f: &dyn Fn(u64) -> u64, t: (u8, f64, u128), _: ()) -> u64 { f(v[1]) + s.len() as u64 + t.0 as u64 + t.1 as u64 + t.2 as u64 }
pub async fn job() -> u64 {
    let n = std::hint::black_box(1u64);
    let mut out = 0;
    for (i, x) in p(n).v.iter().enumerate() {
        out += sum!(*x + i as u64, { Yield(false).await; n });
    }
    out += all(&p(n).v, &p(n).s[..2], &|x| x + n, (n as u8, n as f64, n as u128), Yield(false).await);
    out * 10 + other::K2
}
", KEPT_OTHER, live);
        for (was, now) in [(1, 2), (2, 3)] {
            rig.call("start");
            let o = rig.edit("other.rs", &[(&format!("K2: u64 = {was}"), &format!("K2: u64 = {now}"))]);
            assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
            rig.call("resume");
            // (1 + 0 + 1) + (2 + 1 + 1), then 3 + 2 + 1 + 1 + 1
            assert_eq!(rig.flag(1), 140 + now, "live {live}");
        }
        assert!(rig.unit.tcx.coro_shapes.snapshot().iter().all(|(_, s)| *s != crate::lower::UNNAMED_STATE));
    }
}

/// A constant read in a loop around the await is not part of what the future holds there: no restart.
#[test]
fn a_const_edit_reaches_a_future_suspended_in_a_loop() {
    isolated_test!(a_const_edit_reaches_a_future_suspended_in_a_loop);
    let mut rig = job_rig("async-loop", "#[inline(never)]
pub fn add(v: &mut Vec<u64>, k: u64) { v.push(k); }
pub async fn job() -> u64 {
    let mut v = Vec::new();
    for _ in 0..2 {
        add(&mut v, other::K2);
        if other::K2 == 2 { add(&mut v, 10); }
        Yield(false).await;
    }
    v.iter().sum()
}
");
    rig.call("start");
    let o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("resume");
    assert_eq!(rig.flag(1), 13, "1 before the edit, 2 and 10 after it");
}

/// What the program knows of its coroutines: lowerings, frames, states and types, by slot or type.
fn coroutines_known(u: &crate::jit::Unit) -> [Vec<u32>; 4] {
    let sorted = |mut v: Vec<u32>| { v.sort_unstable(); v };
    [sorted(u.coro_rir.keys().into_iter().collect()), sorted(u.tcx.coro_slot_ty.keys().into_iter().collect()),
        sorted(u.tcx.coro_frames.keys().into_iter().map(|t| t.0).collect()), sorted(u.tcx.coro_shapes.keys().into_iter().map(|t| t.0).collect())]
}

/// A coroutine only the refused text makes leaves nothing behind: the next edit lowers it with
/// another frame.
#[test]
fn a_coroutine_first_lowered_by_a_refused_edit_is_forgotten() {
    isolated_test!(a_coroutine_first_lowered_by_a_refused_edit_is_forgotten);
    let mut rig = job_rig("async-first", "pub async fn job() -> u64 {
    if other::K2 == 2 { Yield(false).await; return finish(Box::pin(job2())); }
    Yield(false).await;
    if other::K2 == 3 { return finish(Box::pin(job2())); }
    1
}
fn finish(mut f: Pin<Box<dyn Future<Output = u64>>>) -> u64 {
    let waker = unsafe { Waker::from_raw(noop_raw()) };
    loop { if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(&waker)) { return v; } }
}
pub async fn job2() -> u64 {
    if other::K2 == 2 { let a = [5u64; 9]; Yield(false).await; return a[std::hint::black_box(3)]; }
    Yield(false).await;
    30
}
");
    rig.call("start");
    let before = coroutines_known(&rig.unit);
    let o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Restart, "{:?}", o.lines);
    assert_eq!(coroutines_known(&rig.unit), before);
    let o = rig.edit("other.rs", &[("K2: u64 = 2", "K2: u64 = 3")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    assert!(coroutines_known(&rig.unit)[1].len() > before[1].len(), "the edit is the first to lower job2");
    rig.call("resume");
    assert_eq!(rig.flag(1), 30);
}

/// A coroutine an edit first made may be suspended when the edit is rolled back: the lowering goes,
/// and a later text has to save the state that code saved.
#[test]
fn a_coroutine_first_lowered_by_a_rolled_back_edit_keeps_its_state() {
    isolated_test!(a_coroutine_first_lowered_by_a_rolled_back_edit_keeps_its_state);
    let mut rig = job_rig("async-undo", "pub fn job() -> Pin<Box<dyn Future<Output = u64>>> {
    if other::K2 == 1 { Box::pin(async { Yield(false).await; 1 }) } else { Box::pin(job2()) }
}
pub async fn job2() -> u64 {
    if other::K2 == 3 { Yield(false).await; 30 } else { Yield(false).await; 20 + other::K2 }
}
");
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), 1);
    let before = coroutines_known(&rig.unit);
    let mut o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("start");
    unsafe { crate::reload::rollback(rig.up, o.undo.take().unwrap(), "test") }.unwrap();
    let new: Vec<u32> = coroutines_known(&rig.unit)[1].iter().copied().filter(|s| !before[1].contains(s)).collect();
    assert!(!new.is_empty() && new.iter().all(|s| rig.unit.coro_rir.get(s).is_none()), "no lowering of the text rolled back stays");
    // (it ends in code that fits its state)
    rig.call("resume");
    let o = rig.edit("other.rs", &[("K2: u64 = 2", "K2: u64 = 3")]);
    assert_eq!(o.rung, crate::reload::Rung::Restart, "{:?}", o.lines);
    let o = rig.edit("other.rs", &[("K2: u64 = 3", "K2: u64 = 4")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("start");
    rig.call("resume");
    assert_eq!(rig.flag(1), 24);
}

/// A program thread compiled something while the edit was staged: a future of a coroutine the edit
/// first lowered may be in that code, so its frame stays and every later lowering has to give it.
#[test]
fn a_refused_edit_keeps_a_new_coroutine_that_running_code_uses() {
    isolated_test!(a_refused_edit_keeps_a_new_coroutine_that_running_code_uses);
    for (tag, which) in [("none", 0), ("maker", 1), ("twin", 2), ("caller", 3)] {
        let rig = job_rig(&format!("async-meanwhile-{tag}"), &format!("{JOB}pub async fn job2() -> u64 {{ Yield(false).await; 30 }}
pub fn caller() -> usize {{ let f = job2(); std::mem::size_of_val(&f) }}
"));
        rig.call("start");
        let up = rig.up;
        let slot = |name: &str| {
            let u = &*rig.unit;
            let d = (0..u.prog.defs.len() as u32).map(crate::program::DefId).find(|&d| u.prog.def(d).krate == rig.app && u.prog.name(d) == name).unwrap();
            u.fn_id(crate::jit::FnKey::Inst(d, vec![]))
        };
        let (maker, caller) = (slot("job2"), slot("caller"));
        let before = coroutines_known(&rig.unit);
        // SAFETY: nothing else runs in this unit.
        unsafe {
            crate::reload::refuse_over(up, || match which {
                // (lowered by the edit alone)
                0 => { crate::owner::call(crate::owner::Class::Program, || crate::jit::compile_fn(up, caller)).unwrap(); }
                1 => { crate::jit::compile_slot(up, maker); }
                2 => { crate::jit::compile_slot(up, (*up).plain_twin(maker)); }
                _ => { crate::jit::compile_slot(up, caller); }
            });
        }
        let after = coroutines_known(&rig.unit);
        assert!(after[0] == before[0], "{tag}: its lowering goes");
        let new: Vec<u32> = after[1].iter().copied().filter(|s| !before[1].contains(s)).collect();
        assert_eq!(new.len(), (which != 0) as usize, "{tag}");
        for s in new {
            let t = rig.unit.tcx.coro_slot_ty.get(&s).unwrap();
            let f = rig.unit.pool_frames.get(&s).expect("pinned");
            assert_eq!(Some((f.size, f.align)), rig.unit.tcx.coro_frames.get(&t), "{tag}");
            assert_eq!(Some(f.shape.0), rig.unit.tcx.coro_shapes.get(&t), "{tag}");
        }
        if which == 0 { assert_eq!(after, before); }
    }
}

/// Makes the states of the coroutines lowered since `before` ones without a name: their poll functions.
fn unname_new_coroutines(u: &crate::jit::Unit, before: &[Vec<u32>; 4]) -> Vec<u32> {
    let new: Vec<(u32, crate::types::TyId)> = u.tcx.coro_slot_ty.snapshot().into_iter().filter(|(s, _)| !before[1].contains(s)).collect();
    for &(_, t) in &new { u.tcx.coro_shapes.insert(t, crate::lower::UNNAMED_STATE); }
    new.into_iter().map(|(s, _)| s).collect()
}

/// A kept coroutine whose state has no name still lowers from the unchanged text: from the lowering its
/// code came from, or from the text when it has no code.
#[test]
fn a_refused_edit_leaves_a_new_coroutine_without_a_named_state_lowerable() {
    isolated_test!(a_refused_edit_leaves_a_new_coroutine_without_a_named_state_lowerable);
    for ran in [false, true] {
        let rig = job_rig(&format!("async-unnamed-kept-{ran}"), &format!("{JOB}pub async fn job2() -> u64 {{ Yield(false).await; 30 }}
pub fn caller() -> usize {{ let f = job2(); std::mem::size_of_val(&f) }}
"));
        rig.call("start");
        let up = rig.up;
        let caller = {
            let u = &*rig.unit;
            let d = (0..u.prog.defs.len() as u32).map(crate::program::DefId).find(|&d| u.prog.def(d).krate == rig.app && u.prog.name(d) == "caller").unwrap();
            u.fn_id(crate::jit::FnKey::Inst(d, vec![]))
        };
        let before = coroutines_known(&rig.unit);
        let mut polls = Vec::new();
        // SAFETY: nothing else runs in this unit.
        unsafe {
            crate::reload::refuse_over(up, || {
                crate::jit::compile_slot(up, caller);
                polls = unname_new_coroutines(&*up, &before);
                if ran { for &s in &polls { crate::jit::compile_slot(up, s); } }
            });
        }
        assert_eq!(polls.len(), 1);
        let poll = polls[0];
        assert!(rig.unit.pool_frames.get(&poll).is_none(), "no later lowering could give it");
        assert_eq!(rig.unit.fns[poll as usize].is_compiled(), ran);
        assert_eq!(rig.unit.coro_rir.get(&poll).is_some(), ran);
        unsafe {
            let twin = (*up).plain_twin(poll);
            for s in [poll, twin] { crate::owner::call(crate::owner::Class::Program, || crate::jit::compile_fn(up, s)).unwrap(); }
        }
    }
}

/// What the group's code suspended cannot be checked against the restored text: a restart, and the
/// group's code goes on.
#[test]
fn a_rollback_over_a_coroutine_without_a_named_state_asks_for_a_restart() {
    isolated_test!(a_rollback_over_a_coroutine_without_a_named_state_asks_for_a_restart);
    let mut rig = job_rig("async-unnamed-undo", "pub fn job() -> Pin<Box<dyn Future<Output = u64>>> {
    if other::K2 == 1 { Box::pin(async { Yield(false).await; 1 }) } else { Box::pin(job2()) }
}
pub async fn job2() -> u64 { Yield(false).await; 20 + other::K2 }
");
    rig.call("start");
    rig.call("resume");
    let before = coroutines_known(&rig.unit);
    let mut o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("start");
    assert!(!unname_new_coroutines(&rig.unit, &before).is_empty());
    let Err(r) = (unsafe { crate::reload::rollback(rig.up, o.undo.take().unwrap(), "test") }) else { panic!("rolled back") };
    assert!(r.why.contains("restart the app"), "{}", r.why);
    rig.call("resume");
    assert_eq!(rig.flag(1), 22);
}

/// The rig's coroutines as a launch from the disk pool has them: each one's frame is known by its slot
/// alone, and nothing of it was lowered here.
fn adopt_coroutines(rig: &mut KeptRig) {
    let u = &mut *rig.unit;
    for s in u.tcx.coro_slot_ty.keys() { u.keep_coro_frame(s); }
    assert!(!u.pool_frames.is_empty());
    let _fw = crate::jit::front_write();
    // SAFETY: nothing else runs in this unit.
    unsafe {
        u.coro_rir.retain_exclusive(|_, _| false);
        u.tcx.coro_slot_ty.retain_exclusive(|_, _| false);
        u.tcx.coro_shapes.retain_exclusive(|_, _| false);
    }
}

/// An edit changes what a coroutine of the disk pool's code saves, or only which await it waits
/// at: a restart, and the refusal leaves nothing that the next edit trips over.
#[test]
fn a_const_edit_over_an_adopted_coroutine_asks_for_a_restart() {
    isolated_test!(a_const_edit_over_an_adopted_coroutine_asks_for_a_restart);
    for (tag, job) in [("pool-await", TWO_AWAITS), ("pool-frame", "pub async fn job() -> u64 {
    if other::K2 == 2 {
        let more = [other::K2; 9];
        Yield(false).await;
        return more[std::hint::black_box(3)];
    }
    Yield(false).await;
    100
}
")] {
        let mut rig = job_rig(tag, job);
        rig.call("start");
        rig.call("resume");
        adopt_coroutines(&mut rig);
        let before = coroutines_known(&rig.unit);
        restarts_over_a_suspended_future(&mut rig, [100, 100]);
        assert_eq!(coroutines_known(&rig.unit), before);
        rig.call("start");
        let o = rig.edit("other.rs", &[("K2: u64 = 2", "K2: u64 = 3")]);
        assert_eq!(o.rung, crate::reload::Rung::Patch, "{tag}: {:?}", o.lines);
        rig.call("resume");
        assert_eq!(rig.flag(1), 100, "{tag}");
    }
}

/// A const's value comes back with what it was computed from, after a refusal and after a rollback:
/// code compiled later that reads it is reached by an edit of its input.
#[test]
fn a_restored_const_value_keeps_its_inputs() {
    isolated_test!(a_restored_const_value_keeps_its_inputs);
    let spare = KEPT_SPARE.replacen(JOB, "pub async fn job() -> u64 {
    if other::MID == 7 { Yield(false).await; 100 } else { Yield(false).await; 200 }
}
", 1);
    let lib = format!("mod other;\n{KEPT_FLAGS}{spare}{}", ["mid", "late", "later_still"].map(|n| format!("pub fn {n}(p: *mut u64) {{ unsafe {{ *p.add(1) = other::MID }} }}\n")).concat());
    let other = format!("{KEPT_OTHER}pub const BASE: u64 = 1;\npub const fn via() -> u64 {{ BASE }}\npub const MID: u64 = via();\n");
    let mut rig = KeptRig::new("origin", &[("lib.rs", &lib), ("other.rs", &other)], &["start", "resume", "mid", "late", "later_still"]);
    fn gives(rig: &KeptRig, name: &str, want: u64) {
        rig.call(name);
        assert_eq!(rig.flag(1), want, "{name}");
    }
    gives(&rig, "mid", 1);
    rig.call("start");
    // (evaluated, then refused: the suspended future's await is another)
    let o = rig.edit("other.rs", &[("MID: u64 = via()", "MID: u64 = 7")]);
    assert_eq!(o.rung, crate::reload::Rung::Restart, "{:?}", o.lines);
    gives(&rig, "late", 1);
    let o = rig.edit("other.rs", &[("MID: u64 = 7", "MID: u64 = via()"), ("BASE: u64 = 1", "BASE: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    gives(&rig, "mid", 2);
    gives(&rig, "late", 2);
    let mut o = rig.edit("other.rs", &[("MID: u64 = via()", "MID: u64 = 8")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    gives(&rig, "mid", 8);
    unsafe { crate::reload::rollback(rig.up, o.undo.take().unwrap(), "test") }.unwrap();
    gives(&rig, "later_still", 2);
    let o = rig.edit("other.rs", &[("MID: u64 = 8", "MID: u64 = via()"), ("BASE: u64 = 2", "BASE: u64 = 3")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    for n in ["mid", "late", "later_still"] { gives(&rig, n, 3); }
}

/// A stored closure is the only code that reads the constant: an edit of it rebuilds the closure.
#[test]
fn a_const_only_a_closure_reads_reaches_its_stored_values() {
    isolated_test!(a_const_only_a_closure_reads_reaches_its_stored_values);
    let lib = format!("mod other;\n{KEPT_FLAGS}{}", r#"
pub static mut STORED: Option<Box<dyn Fn() -> u64>> = None;
pub fn start(p: *mut u64) { let a = p as u64 & 0; unsafe { STORED = Some(Box::new(move || a + other::K)); } }
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(STORED)).as_ref().unwrap()() }, Ordering::SeqCst);
}
"#);
    let mut rig = KeptRig::new("only", &[("lib.rs", &lib), ("other.rs", "pub const BASE: u64 = 1;\npub const K: u64 = BASE;\n")], &["start", "later"]);
    rig.call("start");
    rig.call("later");
    assert_eq!(rig.flag(2), 1);
    let o = rig.edit("other.rs", &[("BASE: u64 = 1", "BASE: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    rig.call("later");
    assert_eq!(rig.flag(2), 2, "the stored closure reads the new value");
}

/// T3c T6: no refusal where no superseded code can run. Stored values of three closures, none
/// of them in a frame: one of a fn whose constant read changes (its text the same), one of a fn
/// in another file that uses `U`, and a suspended async fn. Each edit is followed by a field
/// added to `U`, which applies: (i) another fn of the closures' file; (ii) a closure called only
/// inside its parent, which returned, its captures changed (its record entry is the only one);
/// (iii) the constant the first closure's parent reads, which rebuilds the parent in a version
/// it moved to without being rebuilt; (iv) the constant the async fn reads; (v) another fn of
/// the file of `U`'s user, which the field then rebuilds. The stored values run the current
/// text, and no parent was rebuilt before its closures had their current lowering.
#[test]
fn layout_patches_apply_where_no_kept_code_can_run() {
    isolated_test!(layout_patches_apply_where_no_kept_code_can_run);
    let lib = format!("mod other;\n{KEPT_FLAGS}{KEPT_SPARE}");
    let mut rig = KeptRig::new("none", &[("lib.rs", &lib), ("other.rs", KEPT_OTHER)], &["start", "later", "resume"]);
    rig.call("start");
    rig.call("later");
    assert_eq!((rig.flag(2), rig.flag(3)), (2, 101), "the stored closures run");
    let twice = rig.closures("twice");
    assert_eq!(twice.len(), 1, "twice's closure has code");
    let mut fields = String::from("pub a: u64");
    let mut made = String::from("a: 1");
    let mut add = |rig: &mut KeptRig, f: &str| {
        let (old_fields, old_made) = (fields.clone(), made.clone());
        fields = format!("pub {f}: u64, {fields}");
        made = format!("{f}: 0, {made}");
        let (a, b) = (format!("pub struct U {{ {old_fields} }}"), format!("pub struct U {{ {fields} }}"));
        let (c, d) = (format!("U {{ {old_made} }}"), format!("U {{ {made} }}"));
        let o = rig.edit("lib.rs", &[(a.as_str(), b.as_str()), (c.as_str(), d.as_str())]);
        let u = &rig.unit;
        let stray: Vec<String> = u.kept_old.iter().filter(|e| !twice.contains(e.0)).map(|(&s, e)| format!("`{}` ({})", u.fns[s as usize].name(), e.1)).collect();
        (o.rung == crate::reload::Rung::Patch && stray.is_empty(), format!("{:?} {:?}, entries of closures its parent's lowering makes: {stray:?}", o.rung, o.lines))
    };
    // (i) another fn of the closures' file
    let o = rig.edit("lib.rs", &[("pub fn spare() -> u64 { 1 }", "pub fn spare() -> u64 { 2 }")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "(i) the edit elsewhere applies: {:?}", o.lines);
    let i = add(&mut rig, "b");
    // (ii) a closure called only in its parent's frame, which returned
    let o = rig.edit("lib.rs", &[("let k = 1u64; let c = move |y: u64| y + k;", "let k = 1u64; let j = 0u64; let c = move |y: u64| y + k + j;")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "(ii) the captures edit applies: {:?}", o.lines);
    let ii = add(&mut rig, "c");
    let ii_kept: Vec<u32> = rig.unit.kept_old.keys().copied().collect();
    // (iii) the constant the stored closure's parent reads, its text unchanged
    let o = rig.edit("other.rs", &[("K: u64 = 1", "K: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "(iii) the constant's edit applies: {:?}", o.lines);
    let iii = add(&mut rig, "d");
    rig.call("later");
    let iii_run = (rig.flag(2), rig.flag(3));
    // (iv) the constant the suspended async fn reads
    let o = rig.edit("other.rs", &[("K2: u64 = 1", "K2: u64 = 2")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "(iv) the async fn's constant applies: {:?}", o.lines);
    let iv = add(&mut rig, "e");
    rig.call("resume");
    let iv_run = rig.flag(1);
    // (v) another fn of the file of U's user, which the field rebuilds
    let o = rig.edit("other.rs", &[("pub fn spare() -> u64 { 1 }", "pub fn spare() -> u64 { 2 }")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "(v) the edit elsewhere applies: {:?}", o.lines);
    let v = add(&mut rig, "f");
    rig.flags[2].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.flags[3].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.call("later");
    let v_run = (rig.flag(2), rig.flag(3));
    let unlowered = crate::reload::UNLOWERED_PARENTS.load(std::sync::atomic::Ordering::Relaxed);
    assert!(i.0, "(i) a closure of a fn no edit rebuilt, in a file edited elsewhere: the field applies: {}", i.1);
    assert!(ii.0, "(ii) a kept closure no frame runs and no value stores: the field applies: {}", ii.1);
    assert_eq!(ii_kept, twice, "(ii) the record holds the closure whose captures changed");
    assert!(iii.0, "(iii) the stored closure's parent rebuilt for its constant: the field applies: {}", iii.1);
    assert_eq!(iii_run, (2, 101), "(iii) the stored values, by the current text");
    assert!(iv.0, "(iv) the suspended async fn's constant: the field applies: {}", iv.1);
    assert_eq!(iv_run, 13, "(iv) the suspended async fn resumes in the current text (the constant read after the await is the new one)");
    assert!(v.0, "(v) U's user, in a file edited earlier, rebuilt by the field itself: the field applies: {}", v.1);
    assert_eq!(v_run, (2, 101), "(v) the stored values, by the current text");
    assert_eq!(unlowered, 0, "no rebuilt parent without its closures' current lowering");
}

/// T3c T8: a patch's checks see the closures it keeps itself. One edit changes the captures
/// of a stored closure and adds a field to `S`, which its old text makes: refused naming the
/// closure and this edit (its stored value would run the old text on the new layout), and the
/// record holds nothing after; the call made after reads 5.
#[test]
fn a_layout_edit_that_keeps_a_stored_closure_is_refused() {
    isolated_test!(a_layout_edit_that_keeps_a_stored_closure_is_refused);
    let lib = format!("{KEPT_FLAGS}{}", r#"static mut STORED: Option<Box<dyn Fn() -> u64>> = None;
pub fn start(_p: *mut u64) {
    let k = 0u64;
    let c: Box<dyn Fn() -> u64> = Box::new(move || { let s = S { n: 5 }; read(&s) + k });
    unsafe { STORED = Some(c); }
}
pub fn later(p: *mut u64) {
    let a = unsafe { &*(p as *const [AtomicU64; 4]) };
    a[2].store(unsafe { (*std::ptr::addr_of!(STORED)).as_ref().unwrap()() }, Ordering::SeqCst);
}
"#);
    let mut rig = KeptRig::new("selfkeep", &[("lib.rs", &lib)], &["start", "later"]);
    rig.call("start");
    rig.call("later");
    assert_eq!(rig.flag(2), 5, "the stored closure runs");
    let old = rig.closures("start");
    assert_eq!(old.len(), 1, "the stored closure has code");
    let name = rig.shown(old[0]);
    let o = rig.edit("lib.rs", &[("let k = 0u64;", "let k = 0u64;\n    let j = 0u64;"), ("read(&s) + k }", "read(&s) + k + j }"), ("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }"), ("S { n: 5 }", "S { m: 0, n: 5 }")]);
    let refused = refused_with(&o, &["struct `S` changed its layout", "trait objects", &name, "patch gen 1 kept"]);
    let left = rig.unit.kept_old.len();
    rig.flags[2].store(0, std::sync::atomic::Ordering::SeqCst);
    rig.call("later");
    assert!(refused.0, "the closure this edit keeps refuses its layout change, naming it ({name}) and the edit: {}", refused.1);
    assert_eq!(left, 0, "a refused patch leaves no record entry");
    assert_eq!(rig.flag(2), 5, "the stored closure's call after it");
}

/// T3c T9: a patch's frame check sees the closures it rebinds. A thread runs a closure its
/// parent spawned (the parent returned); one edit takes `S` out of the closure's text, its
/// captures the same (rebound), and adds a field to `S`, which the frame holds: refused naming
/// the closure, and the thread reads 5.
#[test]
fn a_layout_edit_that_rebinds_a_running_closure_is_refused() {
    isolated_test!(a_layout_edit_that_rebinds_a_running_closure_is_refused);
    let lib = format!("{KEPT_FLAGS}{}", r#"pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    std::thread::spawn(move || { let a = flags(); let s = S { n: 5 }; spin(a); a[2].store(read(&s), Ordering::SeqCst); a[3].store(1, Ordering::SeqCst); });
}
"#);
    let mut rig = KeptRig::new("selfbind", &[("lib.rs", &lib)], &["start"]);
    rig.call("start");
    rig.wait(1);
    let old = rig.closures("start");
    assert_eq!(old.len(), 1, "the thread's closure has code");
    let name = rig.name(old[0]);
    let o = rig.edit("lib.rs", &[("let s = S { n: 5 }; spin(a); a[2].store(read(&s), Ordering::SeqCst);", "spin(a); a[2].store(5, Ordering::SeqCst);"), ("pub struct S { pub n: u64 }", "pub struct S { pub m: u64, pub n: u64 }")]);
    // named by the fn that makes it and its place, not by the JIT's number for it (`{name}`)
    let refused = refused_with(&o, &["struct `S` changed its layout", "the closure in `", "start` at ", "lib.rs:", "is running on thread"]);
    let got = rig.release();
    let said = o.lines.iter().find(|l| l.contains("is running on thread")).cloned().unwrap_or_default();
    assert!(refused.0 && !said.contains(&name), "a frame in the closure this edit rebinds refuses its layout change, naming it by its fn and place (not `{name}`): {}", refused.1);
    assert_eq!(got, 5, "the thread's value, read by the code it was made for");
}

/// A type's inherent methods split over several `impl` blocks, in its own file and in another:
/// an edit that adds methods to one block (plain, then with a doc comment and a `cfg`), or a new
/// block before the others, patches, and every other block's methods stay the type's, for
/// callers in unchanged files too (a
/// landing that added `cfg`'d methods to the first of two `impl Cx` blocks lost the second
/// block's methods: "no method named `dispatch_a11y_action` found for `&mut Cx`", 11-16).
#[test]
fn methods_added_to_one_impl_block_keep_the_other_blocks() {
    isolated_test!(methods_added_to_one_impl_block_keep_the_other_blocks);
    use crate::jit::{FnKey, Unit};
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-impl-blocks-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
    std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let lib_with = |first: &str, added: &str, used: &str| format!("mod other;\nmod split;\npub struct C {{ pub k: u32 }}\n{first}impl C {{\n    pub fn a(&self) -> u32 {{ self.k }}\n{added}}}\nimpl C {{\n    pub fn b(&self) -> u32 {{ self.k * 2 }}\n}}\npub fn value(out: &mut u32) {{\n    let c = C {{ k: 1 }};\n    *out = other::call(&c) * 100 + c.a() * 10 + c.d(){used};\n}}\n");
    let lib = |added: &str, used: &str| lib_with("", added, used);
    let src = dir.join("app/src");
    std::fs::write(src.join("lib.rs"), lib("", "")).unwrap();
    std::fs::write(src.join("other.rs"), "pub fn call(c: &super::C) -> u32 { c.b() }\n").unwrap();
    std::fs::write(src.join("split.rs"), "impl super::C {\n    pub fn d(&self) -> u32 { self.k + 2 }\n}\n").unwrap();
    let app = src.join("lib.rs").to_string_lossy().into_owned();
    let session = Arc::new(crate::Session::default());
    let (prog, core, app_crate) = crate::load_with_std(&session, &app, "impl_blocks_app", false).unwrap();
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || { let f = u.fn_id(FnKey::Inst(value, vec![])); u.entry(f) });
    let run = || {
        let mut out = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        out
    };
    assert_eq!(run(), 213, "b (second block, called from other.rs) 2, a (first block) 1, d (split.rs) 3");
    let edit = |what: &str, text: String, expect: u32| {
        let file = unsafe { &*up }.prog.def(value).file;
        let o = unsafe { apply(up, vec![Edit { file, path: app.clone(), src: text.into_bytes() }]) };
        assert_eq!(o.rung, Rung::Patch, "{what}: {:?}", o.lines);
        assert_eq!(run(), expect, "{what}: every block's methods after the edit");
    };
    edit("a plain method added to the first block", lib("    pub fn e(&self) -> u32 { 4 }\n", " + c.e() * 1000"), 4213);
    edit("a documented, cfg'd method added to the first block",
        lib("    pub fn e(&self) -> u32 { 4 }\n    /// The fifth.\n    #[cfg(not(target_arch = \"wasm32\"))]\n    pub fn f(&self) -> u32 { 5 }\n", " + c.e() * 1000 + c.f() * 10000"), 54213);
    edit("a new block before the others",
        lib_with("impl C {\n    pub fn g(&self) -> u32 { 6 }\n}\n", "    pub fn e(&self) -> u32 { 4 }\n    /// The fifth.\n    #[cfg(not(target_arch = \"wasm32\"))]\n    pub fn f(&self) -> u32 { 5 }\n", " + c.e() * 1000 + c.f() * 10000 + c.g() * 100000"), 654213);
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A type alias in a fn body is part of that body: its edit is the body's edit (the alias
/// goes and a new one comes with the body). An alias a nested item names restarts as before:
/// the nested item would keep the old type.
#[test]
fn body_type_aliases_are_part_of_their_body() {
    use crate::reload::{classify, Change};
    let session = Arc::new(crate::Session::default());
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let dir = std::env::temp_dir().join(format!("relax-body-aliases-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a_src = "pub fn f() -> u64 {\n    type Found = (u64, u64);\n    let p: Found = (1, 2);\n    p.0 + p.1\n}\npub struct S;\nimpl S {\n    pub fn g(&self) -> u64 {\n        type Pair = [u64; 2];\n        fn first(p: Pair) -> u64 { p[0] }\n        first([3, 4])\n    }\n}\n";
    let a_path = dir.join("a.rs");
    std::fs::write(&a_path, a_src).unwrap();
    let a_path = a_path.to_str().unwrap().to_string();
    let mut p = Program::new(&session);
    let a = p.load_crate("body_aliases", &a_path, 2021, cfg, vec![]).unwrap();
    p.resolve_imports();
    let file = p.mods[p.crates[a as usize].root_mod as usize].file;
    let plan_of = |src: String| {
        let v = p.parse_snapshot(file, &a_path).parse(src.into_bytes()).unwrap();
        classify(&p, file, &v.pf, &a_path, &Default::default())
    };
    let body = plan_of(a_src.replace("type Found = (u64, u64);\n    let p: Found = (1, 2);", "type Found = (u64, u64, u64);\n    let p: Found = (1, 2, 3);")).unwrap_or_else(|why| panic!("{why:?}"));
    let names: Vec<String> = body.changes.iter().map(|c| match c { Change::Body(d) => p.name(*d).to_string(), c => format!("{c:?}") }).collect();
    assert_eq!(names, ["f"], "the holder's body edit");
    assert!(body.added.is_empty() && body.removed.is_empty(), "the alias comes and goes with the body");
    let named = plan_of(a_src.replace("type Pair = [u64; 2];", "type Pair = [u64; 3];").replace("first([3, 4])", "first([3, 4, 5])")).err().expect("a nested fn names the alias");
    assert!(named.iter().any(|w| w.contains("type alias `Pair` changed")), "{named:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An inline module's body is its items, classified one by one as a file's are: an edit of the
/// text between them (an item macro's arguments, an item its cfg leaves out, a test fn added to
/// a test module) patches, and so does a module made more visible. A module made less visible,
/// or given other attributes, restarts and says so (each said "a module's item list changed").
#[test]
fn module_bodies_classify_by_item() {
    use crate::reload::{classify, Change};
    let session = Arc::new(crate::Session::default());
    let mut cfg = crate::cfg::CfgSet::host(&session, &[]);
    cfg.set.push("test".into());
    let dir = std::env::temp_dir().join(format!("relax-module-bodies-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a_src = "mod other;\nmacro_rules! mk { ($n:ident, $v:expr) => { pub fn $n() -> u32 { $v } } }\npub fn f() -> u32 { 1 }\npub mod inner {\n    pub fn g() -> u32 { 2 }\n    mk!(h, 3);\n    #[cfg(any())]\n    fn off() -> u32 { 4 }\n    thread_local! { static T: u32 = 5; }\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn one() { assert_eq!(f(), 1); }\n}\n";
    let a_path = dir.join("a.rs");
    std::fs::write(&a_path, a_src).unwrap();
    std::fs::write(dir.join("other.rs"), "pub fn o() -> u32 { 9 }\n").unwrap();
    let a_path = a_path.to_str().unwrap().to_string();
    let mut p = Program::new(&session);
    let a = p.load_crate("module_bodies", &a_path, 2021, cfg, vec![]).unwrap();
    p.resolve_imports();
    let file = p.mods[p.crates[a as usize].root_mod as usize].file;
    let plan_of = |src: String| {
        let v = p.parse_snapshot(file, &a_path).parse(src.into_bytes()).unwrap();
        classify(&p, file, &v.pf, &a_path, &Default::default())
    };
    let name = |c: &Change| match c { Change::Body(d) | Change::Const(d) | Change::StaticInit(d) | Change::Vis(d) => p.name(*d).to_string(), _ => String::new() };
    let patched = |what: &str, src: String| plan_of(src).unwrap_or_else(|why| panic!("{what}: {why:?}"));
    let macro_arg = patched("an item macro's argument", a_src.replace("mk!(h, 3)", "mk!(h, 33)"));
    assert_eq!(macro_arg.changes.iter().map(name).collect::<Vec<_>>(), ["h"], "the macro's fn has a new body");
    let off = patched("an item its cfg leaves out", a_src.replace("{ 4 }", "{ 44 }"));
    assert!(off.changes.is_empty() && off.added.is_empty() && off.removed.is_empty());
    let tls = patched("a thread_local! initializer", a_src.replace("= 5;", "= 55;"));
    assert!(!tls.changes.is_empty());
    let test = patched("a test fn added to a test module", a_src.replace("    fn one() { assert_eq!(f(), 1); }\n", "    fn one() { assert_eq!(f(), 1); }\n    #[test]\n    fn two() { assert_eq!(f(), 1); }\n"));
    assert_eq!((test.added.len(), test.changes.len()), (1, 0));
    let wider = patched("a module in a file of its own made public", a_src.replace("mod other;", "pub mod other;"));
    assert_eq!(wider.changes.iter().map(name).collect::<Vec<_>>(), ["other"]);
    assert!(matches!(wider.changes[0], Change::Vis(_)));
    let restart = |what: &str, src: String, says: &str| {
        let why = plan_of(src).err().unwrap_or_else(|| panic!("{what}: patched"));
        assert!(why.len() == 1 && why[0].contains(says), "{what}: {why:?}");
    };
    restart("a module made less visible", a_src.replace("pub mod inner {", "pub(crate) mod inner {"), "mod `inner` is less visible than before (`pub` to `pub(crate)`)");
    restart("a module given an attribute", a_src.replace("pub mod inner {", "#[allow(dead_code)]\npub mod inner {"), "mod `inner` changed: its attributes changed");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A new item in one JIT-compiled crate and its first use in another, saved together, patch in one
/// edit: the dependent crate's new code calls the new fn (no restart, nothing refused). The
/// counterpart, an item a crate the host provides lacks (its items are the running makepad's):
/// with makepad's inputs unchanged a use of it is the edit's own error, and once they changed it
/// waits for the rebuilt makepad, the restart offered -- also where this process cannot build
/// makepad and nothing on the ring builds (a dock app's sync, 11-10: E0425 on a new `makepad_hal`
/// op stood as the edit's own error). So does a new variant, associated fn or method of a provided
/// crate's type (a dock app's sync, 11-12: E0599 on a new `HalEvent` variant and `HalInfo` fn,
/// and E0425 on the binding of the variant's pattern, refused the landed edit); a missing item
/// of a type another crate also names stays the edit's own error.
#[test]
fn a_new_item_in_another_crate_patches_unless_the_host_provides_that_crate() {
    const CHILD: &str = "RELAX_CROSS_ITEM_TEST";
    if std::env::var(CHILD).is_err() {
        let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lazy_reload_tests::a_new_item_in_another_crate_patches_unless_the_host_provides_that_crate", "--nocapture", "--test-threads=1", "--format=terse"])
            .env(CHILD, "1").env("RELAX_GANDALF_ALL", "0"));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && out.contains("1 passed"), "{out}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    use crate::reload::{apply, Edit, Rung};
    crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let dir = std::env::temp_dir().join(format!("relax-cross-item-{}", std::process::id()));
    std::fs::write({ std::fs::create_dir_all(&dir).unwrap(); dir.join("Cargo.toml") }, "[workspace]\nmembers = [\"app\", \"parts\"]\n").unwrap();
    let src = |name: &str, text: &str| {
        std::fs::create_dir_all(dir.join(name).join("src")).unwrap();
        std::fs::write(dir.join(name).join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")).unwrap();
        let path = dir.join(name).join("src/lib.rs");
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    };
    let parts_src = "pub fn base() -> u32 { 11 }\npub enum Ev { Reset { n: u32 } }\npub struct Info(pub u32);\nimpl Info { pub fn new(n: u32) -> Info { Info(n) } }\n";
    let app_src = |call: &str| format!("pub fn value(out: &mut u32) {{ *out = parts::{call}(); }}\n");
    let (parts_path, app_path) = (src("parts", parts_src), src("app", &app_src("base")));
    let session = Arc::new(crate::Session::default());
    crate::pmhost::install();
    let mut prog = Program::new(&session);
    let (core, deps) = crate::load_std_crates(&session, &mut prog).unwrap();
    let cfg = crate::program_cfg(&session, &[]);
    let parts = prog.load_crate_deferred("parts", &parts_path, 2021, cfg.clone(), deps.clone()).unwrap();
    let mut app_deps = deps;
    app_deps.push((prog.syms.intern("parts"), parts));
    let app_crate = prog.load_crate_deferred("app", &app_path, 2021, cfg, app_deps).unwrap();
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    let value = prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = crate::program::DefId(i as u32);
        (d.krate == app_crate && prog.name(id) == "value").then_some(id)
    }).unwrap();
    let parts_file = prog.mods[prog.crates[parts as usize].root_mod as usize].file;
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = crate::jit::Unit::new(prog, tcx, core);
    let up = &mut *u as *mut crate::jit::Unit;
    let entry = crate::owner::call(crate::owner::Class::Program, || {
        let id = u.fn_id(crate::jit::FnKey::Inst(value, vec![]));
        u.entry(id)
    });
    let run = || {
        let mut result = 0u32;
        unsafe { crate::jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("JIT call panicked: {}", p.message));
        result
    };
    assert_eq!(run(), 11);
    let app_file = u.prog.def(value).file;
    let o = unsafe { apply(up, vec![
        Edit { file: parts_file, path: parts_path, src: format!("{parts_src}pub fn fresh() -> u32 {{ 29 }}\n").into_bytes() },
        Edit { file: app_file, path: app_path.clone(), src: app_src("fresh").into_bytes() },
    ]) };
    assert_eq!(o.rung, Rung::Patch, "a new fn and its first use in another crate, saved together: {:?}", o.lines);
    assert_eq!(run(), 29, "the dependent crate's new code calls the new fn");
    unsafe extern "C" fn no_panic(_: *mut *const u8, _: *mut usize) {}
    crate::provided::register("parts", Default::default(), Default::default(), Default::default(), Default::default(), Default::default(), no_panic, 0, &[], Vec::new());
    let use_later = || vec![Edit { file: app_file, path: app_path.clone(), src: app_src("later").into_bytes() }];
    let o = unsafe { apply(up, use_later()) };
    assert_eq!(o.rung, Rung::Refuse, "a fn the provided crate lacks, with relax's inputs unchanged: {:?}", o.lines);
    // makepad's inputs changed, and this process cannot build it (no loader package here)
    assert!(crate::reload::host::request("a provided crate changed".into(), Vec::new()).is_err(), "the test process has no relax to rebuild");
    assert!(crate::reload::host::route() == crate::reload::host::Route::Plain, "nothing builds: the ring has no rebuild to offer");
    let o = unsafe { apply(up, use_later()) };
    assert!(o.lines.iter().any(|l| l.contains("E0425") && l.contains("needs the rebuilt relax: restart to apply")), "once relax's inputs changed, the use waits for the rebuilt relax: {:?} {:?}", o.rung, o.lines);
    assert_eq!(run(), 29, "the running code stays until the restart");
    let read = |local: &str| vec![Edit { file: app_file, path: app_path.clone(), src: format!("{}{local}pub fn read(e: parts::Ev) -> u32 {{ match e {{ parts::Ev::Reset {{ n }} => parts::Info::new(n).width(), parts::Ev::Changed {{ info }} => parts::Info::from_bytes(info).0 }} }}\n", app_src("fresh")).into_bytes() }];
    let o = unsafe { apply(up, read("")) };
    assert!(!o.lines.iter().any(|l| l.contains("E0425")), "the binding of a pattern whose variant is not found still exists: {:?}", o.lines);
    for item in ["`Changed`", "`from_bytes`", "`width`"] {
        assert!(o.lines.iter().any(|l| l.contains("E0599") && l.contains(item) && l.contains("needs the rebuilt relax: restart to apply")), "{item}, new in the provided crate's type, waits for the rebuilt relax: {:?}", o.lines);
    }
    assert_eq!(o.rung, Rung::Restart, "new items of a provided crate's types: {:?}", o.lines);
    let o = unsafe { apply(up, read("pub struct Info;\nimpl Info { pub fn width(&self) -> u32 { 0 } }\n")) };
    assert_eq!(o.rung, Rung::Refuse, "`Info` names a type of the app too: its missing item is the edit's own error: {:?}", o.lines);
    assert_eq!(run(), 29, "the running code stays until the restart");
    std::mem::forget(u);
    std::fs::remove_dir_all(dir).unwrap();
}

// ---------------------------------------------------------------- SPCS under live edits (W2.2c)

/// The W2.2c app: two watched structs of one shape (`WatchedA`, `WatchedB`: a u64 and a 24-byte
/// vector) whose `Vec::push`, drop glue and generic fns (`tag`, `outer` -> `inner`, `spin_raw`)
/// share code by shape. `go` drops one value of each type through its drop glue's fn pointer, writes [1] the generic fns' answers (`tag + outer * 1000` per type,
/// A's * 1_000_000 + B's) and [2] the Vecs' sums (A's * 1000 + B's), and stores
/// `Vec::<WatchedB>::push` as a fn pointer, which `later` calls ([2]: the sum it pushed).
const ALIAS_APP: &str = r#"use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
static AT: AtomicUsize = AtomicUsize::new(0);
static FP: AtomicUsize = AtomicUsize::new(0);
static FP2: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicUsize = AtomicUsize::new(0);
static DROPS: AtomicU64 = AtomicU64::new(0);
fn flags() -> &'static [AtomicU64; 4] { unsafe { &*(AT.load(Ordering::SeqCst) as *const [AtomicU64; 4]) } }
pub struct WatchedA { pub x: u64, pub s: String }
pub struct WatchedB { pub y: u64, pub v: Vec<u8> }
fn mk_a(x: u64, s: &str) -> WatchedA { WatchedA { x, s: String::from(s) } }
fn mk_b(y: u64) -> WatchedB { WatchedB { y, v: vec![1, 2, 3] } }
fn sum_a(v: &[WatchedA]) -> u64 { v.iter().map(|a| a.x + a.s.len() as u64 * 10).sum() }
fn sum_b(v: &[WatchedB]) -> u64 { v.iter().map(|b| b.y + b.v.len() as u64 * 10).sum() }
#[inline(never)]
pub fn tag<T>(x: &T) -> u64 { let _ = x; std::mem::size_of::<T>() as u64 }
#[inline(never)]
pub fn inner<T>() -> u64 { std::mem::align_of::<T>() as u64 }
#[inline(never)]
pub fn outer<T>(x: &T) -> u64 { let _ = x; inner::<T>() }
#[inline(never)]
pub fn spin_raw<T>(p: *const u8, a: &[AtomicU64; 4]) -> u64 {
    a[1].store(1, Ordering::SeqCst);
    while a[0].load(Ordering::SeqCst) == 0 { std::hint::spin_loop(); }
    let _ = p as *const T;
    std::mem::size_of::<T>() as u64
}
pub fn go(p: *mut u64) {
    // (each type's push called as its own slot: a direct call is lowered in place)
    let mut a: Vec<WatchedA> = Vec::new();
    let fa: fn(&mut Vec<WatchedA>, WatchedA) = std::hint::black_box(Vec::<WatchedA>::push);
    fa(&mut a, mk_a(1, "ab"));
    fa(&mut a, mk_a(2, "c"));
    let mut b: Vec<WatchedB> = Vec::new();
    let f: fn(&mut Vec<WatchedB>, WatchedB) = std::hint::black_box(Vec::<WatchedB>::push);
    f(&mut b, mk_b(5));
    f(&mut b, mk_b(7));
    FP.store(f as usize, Ordering::SeqCst);
    // (each type's drop glue called as its own slot: a Vec's drop inlines its elements')
    let mut da = std::mem::ManuallyDrop::new(mk_a(3, "x"));
    let mut db = std::mem::ManuallyDrop::new(mk_b(4));
    let ga: unsafe fn(*mut WatchedA) = std::ptr::drop_in_place::<WatchedA>;
    let gb: unsafe fn(*mut WatchedB) = std::ptr::drop_in_place::<WatchedB>;
    unsafe { ga(&mut *da); gb(&mut *db); }
    let ta = tag(&a[0]) + outer(&a[0]) * 1000;
    let tb = tag(&b[0]) + outer(&b[0]) * 1000;
    unsafe {
        *p.add(1) = ta * 1_000_000 + tb;
        *p.add(2) = sum_a(&a) * 1000 + sum_b(&b);
    }
}
pub fn later(p: *mut u64) {
    let f: fn(&mut Vec<WatchedB>, WatchedB) = unsafe { std::mem::transmute(FP.load(Ordering::SeqCst)) };
    let mut v = Vec::new();
    f(&mut v, mk_b(3));
    f(&mut v, mk_b(4));
    unsafe { *p.add(2) = sum_b(&v); }
}
pub fn drops(p: *mut u64) { unsafe { *p.add(2) = DROPS.load(Ordering::SeqCst); } }
pub fn worker() {
    let a = flags();
    let f: fn(*const u8, &[AtomicU64; 4]) -> u64 = unsafe { std::mem::transmute(FP2.load(Ordering::SeqCst)) };
    a[2].store(f(HELD.load(Ordering::SeqCst) as *const u8, a), Ordering::SeqCst);
    a[3].store(1, Ordering::SeqCst);
}
pub fn start(p: *mut u64) {
    AT.store(p as usize, Ordering::SeqCst);
    let a = flags();
    let xa = mk_a(1, "a");
    a[0].store(1, Ordering::SeqCst);
    let fa: fn(*const u8, &[AtomicU64; 4]) -> u64 = spin_raw::<WatchedA>;
    fa(&xa as *const WatchedA as *const u8, a);
    a[0].store(0, Ordering::SeqCst);
    a[1].store(0, Ordering::SeqCst);
    let fb: fn(*const u8, &[AtomicU64; 4]) -> u64 = spin_raw::<WatchedB>;
    FP2.store(fb as usize, Ordering::SeqCst);
    HELD.store(Box::into_raw(Box::new(mk_b(9))) as usize, Ordering::SeqCst);
    std::thread::spawn(worker);
}
"#;

/// `go`'s [1] before any edit: `tag` (32) + `outer` (align 8) * 1000 for both types.
const ALIAS_TAGS: u64 = 8032 * 1_000_000 + 8032;
/// `go`'s [2] before any edit: A's (1 + 20) + (2 + 10), B's (5 + 30) + (7 + 30).
const ALIAS_SUMS: u64 = 33 * 1000 + 72;

impl KeptRig {
    /// The ALIAS_APP rig: a live session (its file is watched), no inlining by size.
    fn alias(tag: &str) -> KeptRig {
        KeptRig::with(tag, &[("lib.rs", ALIAS_APP)], &["go", "later", "drops", "start"], |o| {
            o.live = true;
            o.inline_src = Some(0);
        })
    }

    /// `alias` (the ALIAS_APP rig, its text `text`) in workspace `dir`, with the disk cache in
    /// `dir/cache` open as a run has it. Each phase of a warm-start test is a process of its own
    /// (`w22c_phases`) on the same `dir`: the crates' identities are their paths.
    /// `RELAX_W22C_SHAPE_VERIFY=1`: the rig's unit verifies every alias it makes in the run
    /// (RELAX_SHAPE_VERIFY, set here: the JIT running the tests keeps its own setting).
    fn alias_cached(dir: &std::path::Path, text: &str) -> KeptRig {
        if std::env::var_os("RELAX_W22C_SHAPE_VERIFY").is_some_and(|v| v == "1") {
            std::env::set_var("RELAX_SHAPE_VERIFY", "1");
        }
        std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
        let rig = KeptRig::with_in(dir.to_path_buf(), &[("lib.rs", text)], &["go", "later", "drops", "start"], |o| {
            o.live = true;
            o.inline_src = Some(0);
        });
        crate::layout::set_root_crate(rig.app);
        let up = rig.up;
        crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::test_open_cache(up) });
        rig
    }

    /// The run's end: every record (and with `manifest`, the startup manifest of every slot
    /// installed so far, with its startup image) written. The entries written.
    fn write_cache(&self, manifest: bool) -> usize {
        let (up, root) = (self.up, self.app);
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            u.flush_cache_records();
            if manifest {
                let order = u.start_order.clone();
                let mut c = u.cache.take().unwrap();
                assert!(c.record_manifest(u, root, &order, order.len(), &|| false), "the startup manifest is recorded");
                u.cache = Some(c);
            }
            crate::jit::test_write_cache(up)
        })
    }

    /// A warm start's prelink of the loaded manifest's startup image: the cache's counters then.
    fn prelink(&self) -> crate::cache::CacheStats {
        let (up, root) = (self.up, self.app);
        crate::owner::call(crate::owner::Class::Program, || unsafe { (&mut *up).cache.as_mut().unwrap().load_manifest(root) });
        let report = unsafe { crate::jit::prelink_startup_report(up) };
        assert!(report.has_startup_image, "the cold run's manifest carries a startup image");
        report.stats.unwrap()
    }

    /// The cache's counters now.
    fn stats(&self) -> crate::cache::CacheStats {
        let up = self.up;
        crate::owner::call(crate::owner::Class::Program, || unsafe { (&*up).cache.as_ref().unwrap().stats.clone() })
    }

    /// Whether the app's generic fn `name` had its shape summary made in this run.
    fn summarised(&self, name: &str) -> bool {
        let u = &*self.unit;
        let d = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| u.prog.name(d) == name && u.prog.def(d).krate == self.app).unwrap();
        u.param_summaries.get(&d).is_some()
    }

    /// Runs fn `name`: what it wrote to [1] and [2].
    fn run(&self, name: &str) -> (u64, u64) {
        self.call(name);
        (self.flag(1), self.flag(2))
    }

    /// The slot of instance `f::<T, ..>` whose first type argument is the app's struct `ty`.
    fn inst(&self, f: &str, ty: &str) -> u32 {
        self.try_inst(f, ty).unwrap_or_else(|| panic!("no {f}::<{ty}>"))
    }

    /// `inst`, when the instance exists.
    fn try_inst(&self, f: &str, ty: &str) -> Option<u32> {
        use crate::jit::FnKey;
        let u = &self.unit;
        (0..u.fns.len() as u32).find(|&s| matches!(u.fns[s as usize].key(), FnKey::Inst(d, args) if u.prog.name(*d) == f
            && args.first().is_some_and(|a| self.is_adt(*a, ty))))
    }

    /// The slot of the app's struct `ty`'s own drop glue.
    fn glue(&self, ty: &str) -> u32 {
        use crate::jit::{FnKey, GLUE_DROP};
        let u = &self.unit;
        (0..u.fns.len() as u32).find(|&s| matches!(u.fns[s as usize].key(), FnKey::Glue(GLUE_DROP, t) if self.is_adt(*t, ty))).unwrap_or_else(|| panic!("no drop glue of {ty}"))
    }

    fn is_adt(&self, t: crate::types::TyId, name: &str) -> bool {
        let u = &self.unit;
        matches!(u.tcx.tys.kind(t), crate::types::TyKind::Adt(d, ..) if u.prog.name(*d) == name && u.prog.def(*d).krate != u.core_crate)
    }

    /// What a test failure shows of drop glue slot `g`.
    fn glue_state(&self, g: u32) -> String {
        let u = &*self.unit;
        let f = &u.fns[g as usize];
        let live = match f.key() {
            crate::jit::FnKey::Glue(_, t) => crate::owner::call(crate::owner::Class::Program, || crate::lower::drop_plan::live_glue_key(u, *t)),
            _ => None,
        };
        let plan = match f.key() {
            crate::jit::FnKey::Glue(_, t) => crate::owner::call(crate::owner::Class::Program, || crate::lower::drop_plan::build_drop_plan_live(u, *t)),
            _ => None,
        };
        format!("#{g} {}: compiled {} alias_of {:?} code_len {} live key {:?} plan {:?}", f.name(), f.is_compiled(), f.alias_of(), f.code_len, live, plan)
    }

    fn alias_of(&self, s: u32) -> Option<u32> {
        self.unit.fns[s as usize].alias_of()
    }

    /// Slot `s` runs code of its own, built by a patch.
    fn own_patched(&self, s: u32) -> bool {
        let f = &self.unit.fns[s as usize];
        f.alias_of().is_none() && f.is_compiled() && f.code_len > 0 && f.patch_gen() > 0
    }

    fn word(&self, s: u32) -> u64 {
        crate::jit::slot_word(&self.unit, s)
    }
}

/// W2.2c: in a live session two watched structs of one shape share `Vec::push`, their generic
/// fns and their drop glue's code (a drop plan's slot), each keeping its own slot, key and fn
/// pointer. A summary that read a callee outside Relax std is the run's only (no disk-cache
/// alias): `outer` read `inner`'s, `tag` none.
#[test]
fn live_alias_watched_drop_plan_and_generic_sharing() {
    isolated_test!(live_alias_watched_drop_plan_and_generic_sharing);
    use crate::jit::{FnKey, GLUE_DROP};
    let rig = KeptRig::alias("alias-share");
    assert!(rig.unit.prog.session.options.live);
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS), "the program runs as written");
    assert_eq!(rig.run("later").1, 33 + 34, "the stored push runs");
    for f in ["push", "tag", "outer"] {
        let (a, b) = (rig.inst(f, "WatchedA"), rig.inst(f, "WatchedB"));
        assert!(rig.unit.fns[a as usize].is_compiled() && rig.unit.fns[b as usize].is_compiled(), "{f}: both instances ran");
        assert_eq!(rig.alias_of(b), Some(a), "{f}::<WatchedB> runs {f}::<WatchedA>'s code (the first compiled is the exemplar)");
        assert!(rig.alias_of(a).is_none() && rig.unit.aliased_by.get(&a).is_some_and(|v| v.contains(&b)), "{f}: one hop, and the reverse index names the alias");
        assert_ne!(rig.unit.fns[a as usize].key(), rig.unit.fns[b as usize].key(), "{f}: each keeps its own key");
        assert_ne!(rig.unit.slots.thunk(a), rig.unit.slots.thunk(b), "{f}: each keeps its own fn pointer");
    }
    let (ga, gb) = (rig.glue("WatchedA"), rig.glue("WatchedB"));
    let plan = rig.alias_of(ga).unwrap_or_else(|| panic!("WatchedA's drop glue runs its plan's code: {}", rig.glue_state(ga)));
    assert_eq!(rig.alias_of(gb), Some(plan), "both watched types' drop glues run one plan's code");
    for (g, ty) in [(ga, "WatchedA"), (gb, "WatchedB")] {
        assert!(matches!(*rig.unit.fns[g as usize].key(), FnKey::Glue(GLUE_DROP, t) if rig.is_adt(t, ty)), "{ty}'s glue keeps its own key (an edit of {ty} finds it)");
    }
    assert!(!matches!(*rig.unit.fns[plan as usize].key(), FnKey::Glue(GLUE_DROP, t) if rig.is_adt(t, "WatchedA") || rig.is_adt(t, "WatchedB")), "the shared code is no watched type's own glue");
    let u = &*rig.unit;
    let summary = |f: &str| {
        let d = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| u.prog.name(d) == f && u.prog.def(d).krate != u.core_crate).unwrap();
        crate::owner::call(crate::owner::Class::Program, || crate::lower::shape::param_summary(u, d))
    };
    assert!(summary("tag").cacheable_alias, "tag read no callee: its aliases may be stored");
    assert!(!summary("outer").cacheable_alias, "outer read inner's summary, a callee outside std: its aliases are the run's");
}

/// W2.2c: a field added to `WatchedB` (an alias, 32 -> 48 bytes) builds `Vec::<WatchedB>::push`,
/// `tag::<WatchedB>` and `WatchedB`'s drop glue their own code; `WatchedA`'s exemplars run on
/// untouched, and the fn pointer stored before the edit pushes 48-byte values.
#[test]
fn live_alias_watched_layout_edit_detaches_alias_only() {
    isolated_test!(live_alias_watched_layout_edit_detaches_alias_only);
    let mut rig = KeptRig::alias("alias-layout");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    let (pa, pb, ta, tb) = (rig.inst("push", "WatchedA"), rig.inst("push", "WatchedB"), rig.inst("tag", "WatchedA"), rig.inst("tag", "WatchedB"));
    let (ga, gb) = (rig.glue("WatchedA"), rig.glue("WatchedB"));
    assert_eq!((rig.alias_of(pb), rig.alias_of(tb)), (Some(pa), Some(ta)), "WatchedB's instances run WatchedA's");
    let plan = rig.alias_of(ga);
    assert!(plan.is_some() && rig.alias_of(gb) == plan, "both glues run the plan's code");
    let (pa_code, ta_code) = (rig.unit.fns[pa as usize].code, rig.unit.fns[ta as usize].code);
    let o = rig.edit("lib.rs", &[
        ("pub struct WatchedB { pub y: u64, pub v: Vec<u8> }", "pub struct WatchedB { pub y: u64, pub v: Vec<u8>, pub w: [u64; 2] }"),
        ("WatchedB { y, v: vec![1, 2, 3] }", "WatchedB { y, v: vec![1, 2, 3], w: [y * 100, 1] }"),
        ("b.y + b.v.len() as u64 * 10", "b.y + b.v.len() as u64 * 10 + b.w[0] + b.w[1]"),
    ]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    for (s, what) in [(pb, "Vec::<WatchedB>::push"), (tb, "tag::<WatchedB>"), (gb, "WatchedB's drop glue")] {
        assert!(rig.own_patched(s), "{what} builds its own code for the new layout");
    }
    assert!(!rig.unit.aliased_by.get(&pa).is_some_and(|v| v.contains(&pb)), "the exemplar forgets the alias");
    assert_eq!((rig.unit.fns[pa as usize].code, rig.unit.fns[ta as usize].code), (pa_code, ta_code), "WatchedA's exemplars keep their code");
    assert!(rig.alias_of(pa).is_none() && rig.alias_of(ga) == plan, "WatchedA's glue still runs the plan's code");
    assert_eq!(rig.run("later").1, (3 + 30 + 300 + 1) + (4 + 30 + 400 + 1), "the fn pointer stored before the edit pushes the new layout");
    assert_eq!(rig.run("go"), (8032 * 1_000_000 + 8048, 33 * 1000 + (5 + 30 + 501) + (7 + 30 + 701)), "both types run, WatchedB at 48 bytes");
}

/// W2.2c: a field added to `WatchedA`, the exemplar: its rebuilt instances replace the code
/// `WatchedB`'s aliases ran, and the layout patch trap-fills that first code. The aliases build
/// their own code first, so no live slot word points into the filled range, and WatchedB runs.
#[test]
fn live_alias_exemplar_layout_edit_migrates_surviving_aliases() {
    isolated_test!(live_alias_exemplar_layout_edit_migrates_surviving_aliases);
    let mut rig = KeptRig::alias("alias-exemplar");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    assert_eq!(rig.run("later").1, 67);
    let pairs: Vec<(u32, u32)> = ["push", "tag", "outer"].iter().map(|f| (rig.inst(f, "WatchedA"), rig.inst(f, "WatchedB"))).collect();
    for &(a, b) in &pairs {
        assert_eq!(rig.alias_of(b), Some(a), "{} runs {}'s code", rig.name(b), rig.name(a));
    }
    let (ga, gb) = (rig.glue("WatchedA"), rig.glue("WatchedB"));
    let plan = rig.alias_of(gb);
    let old: Vec<u64> = pairs.iter().map(|&(a, _)| rig.unit.fns[a as usize].code).collect();
    let o = rig.edit("lib.rs", &[
        ("pub struct WatchedA { pub x: u64, pub s: String }", "pub struct WatchedA { pub x: u64, pub s: String, pub z: u64 }"),
        ("WatchedA { x, s: String::from(s) }", "WatchedA { x, s: String::from(s), z: 0 }"),
    ]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    assert!(!o.lines.iter().any(|l| l.contains("Skipped trap fill")), "no live slot word points into the replaced code: {:?}", o.lines);
    for (k, &(a, b)) in pairs.iter().enumerate() {
        assert!(rig.own_patched(a), "{} is rebuilt", rig.name(a));
        assert!(crate::stale::lookup(old[k]).is_some(), "{}'s first code is retired", rig.name(a));
        assert!(rig.own_patched(b), "{} builds its own code, outside the retired range", rig.name(b));
        let w = rig.word(b);
        assert!(crate::stale::lookup(w).is_none(), "{}'s word is no retired code", rig.name(b));
    }
    assert!(rig.own_patched(ga), "WatchedA's glue builds its own code");
    assert_eq!(rig.alias_of(gb), plan, "WatchedB's glue still runs the plan's code: the plan is no watched type's");
    assert_eq!(rig.run("later").1, 67, "WatchedB's stored push runs after the edit");
    assert_eq!(rig.run("go"), (8040 * 1_000_000 + 8032, ALIAS_SUMS), "WatchedA at 40 bytes, WatchedB as before");
}

/// W2.2c: `inner` edited to name its parameter (`type_name`): the summaries are made again, and
/// `outer::<WatchedB>`, whose body did not change but whose callee now reads WatchedB's identity,
/// stops running `outer::<WatchedA>`'s code; `tag`, which the edit does not reach, stays shared.
#[test]
fn live_alias_body_edit_adds_nominal_op_breaks_sharing() {
    isolated_test!(live_alias_body_edit_adds_nominal_op_breaks_sharing);
    let mut rig = KeptRig::alias("alias-nominal");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    let (oa, ob, ia, ta, tb) = (rig.inst("outer", "WatchedA"), rig.inst("outer", "WatchedB"), rig.inst("inner", "WatchedA"), rig.inst("tag", "WatchedA"), rig.inst("tag", "WatchedB"));
    assert_eq!((rig.alias_of(ob), rig.alias_of(tb)), (Some(oa), Some(ta)));
    // (RELAX_SHAPE_VERIFY's lowering of outer::<WatchedB> names the slot; nothing compiles it)
    assert!(rig.try_inst("inner", "WatchedB").is_none_or(|s| !rig.unit.fns[s as usize].is_compiled()), "outer::<WatchedB> runs outer::<WatchedA>'s code, which calls inner::<WatchedA>");
    let o = rig.edit("lib.rs", &[("std::mem::align_of::<T>() as u64", "std::any::type_name::<T>().as_bytes().last().copied().unwrap_or(0) as u64")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    assert!(rig.own_patched(ia), "the edited fn's instance builds its own code");
    assert!(rig.own_patched(ob), "outer::<WatchedB> reads WatchedB's name through inner now: its own code");
    assert_eq!(rig.alias_of(tb), Some(ta), "tag, which the edit does not reach, stays shared");
    let u = &*rig.unit;
    let outer = (0..u.prog.defs.len()).map(|i| crate::program::DefId(i as u32)).find(|&d| u.prog.name(d) == "outer" && u.prog.def(d).krate != u.core_crate).unwrap();
    let s = crate::owner::call(crate::owner::Class::Program, || crate::lower::shape::param_summary(u, outer));
    assert_eq!(s.params[..], [crate::lower::shape::ParamUsage::Nominal], "outer's summary, made again, reads T's identity");
    assert_eq!(rig.run("go").0, (32 + b'A' as u64 * 1000) * 1_000_000 + 32 + b'B' as u64 * 1000, "each type's own name");
    let ib = rig.inst("inner", "WatchedB");
    assert!(rig.alias_of(ib).is_none(), "inner::<WatchedB>, made by outer::<WatchedB>'s own code, runs its own");
}

/// W2.2c: a frame in a rebuilt alias runs its exemplar's code: a layout edit of `WatchedB` while a
/// thread spins in `spin_raw::<WatchedB>` (called through a fn pointer from a fn that names no
/// WatchedB) is refused for a restart, and every alias stays as it was. A patch of `inner` rolled
/// back gives `outer::<WatchedB>` its exemplar's code again.
#[test]
fn live_alias_refused_edit_and_rollback_restore() {
    isolated_test!(live_alias_refused_edit_and_rollback_restore);
    use std::sync::atomic::Ordering;
    let mut rig = KeptRig::alias("alias-refuse");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    rig.call("start");
    let t0 = std::time::Instant::now();
    while rig.flag(1) != 1 {
        assert!(t0.elapsed().as_secs() < 30, "the worker never spun");
        std::thread::yield_now();
    }
    let (sa, sb) = (rig.inst("spin_raw", "WatchedA"), rig.inst("spin_raw", "WatchedB"));
    assert_eq!(rig.alias_of(sb), Some(sa), "the worker runs spin_raw::<WatchedA>'s code for WatchedB");
    let watched: Vec<u32> = [("push", "WatchedB"), ("tag", "WatchedB"), ("spin_raw", "WatchedB")].iter().map(|(f, t)| rig.inst(f, t)).chain([rig.glue("WatchedB")]).collect();
    let before: Vec<(Option<u32>, u64)> = watched.iter().map(|&s| (rig.alias_of(s), rig.word(s))).collect();
    let o = rig.edit("lib.rs", &[
        ("pub struct WatchedB { pub y: u64, pub v: Vec<u8> }", "pub struct WatchedB { pub y: u64, pub v: Vec<u8>, pub w: [u64; 2] }"),
        ("WatchedB { y, v: vec![1, 2, 3] }", "WatchedB { y, v: vec![1, 2, 3], w: [y, y] }"),
    ]);
    let refused = refused_with(&o, &["struct `WatchedB` changed its layout", "spin_raw"]);
    let after: Vec<(Option<u32>, u64)> = watched.iter().map(|&s| (rig.alias_of(s), rig.word(s))).collect();
    rig.flags[0].store(1, Ordering::SeqCst);
    rig.wait(3);
    assert!(refused.0, "the thread's frame in the exemplar's code refuses the layout patch: {}", refused.1);
    assert_eq!(after, before, "the refused edit leaves every alias and slot word as it was");
    assert!(before.iter().all(|x| x.0.is_some()), "all of them were aliases: {before:?}");
    assert_eq!(rig.flag(2), 32, "the worker read WatchedB's running layout");
    // (the running text again)
    rig.set("lib.rs", ALIAS_APP);
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    let (oa, ob) = (rig.inst("outer", "WatchedA"), rig.inst("outer", "WatchedB"));
    assert_eq!(rig.alias_of(ob), Some(oa));
    let word = rig.word(ob);
    let mut o = rig.edit("lib.rs", &[("std::mem::align_of::<T>() as u64", "std::any::type_name::<T>().as_bytes().last().copied().unwrap_or(0) as u64")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    assert!(rig.own_patched(ob), "the patch builds the alias its own code");
    assert_eq!(rig.run("go").0, (32 + b'A' as u64 * 1000) * 1_000_000 + 32 + b'B' as u64 * 1000);
    let undo = o.undo.take().expect("an undo record");
    assert!(undo.detached_aliases.contains(&(ob, oa)), "the undo record names the detached alias: {:?}", undo.detached_aliases);
    unsafe { crate::reload::rollback(rig.up, undo, "test") }.unwrap();
    assert_eq!(rig.alias_of(ob), Some(oa), "the rollback makes it an alias again");
    assert_eq!(rig.word(ob), word, "with the slot word it had");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS), "the running text again");
}

/// W2.2c: `impl Drop for WatchedB` added: WatchedB's drop glue stops running the plan's code (no
/// destructor) and `Vec::<WatchedB>::push` stops running WatchedA's; the new destructor runs for
/// every WatchedB dropped after the edit.
#[test]
fn live_alias_watched_drop_impl_added() {
    isolated_test!(live_alias_watched_drop_impl_added);
    let mut rig = KeptRig::alias("alias-drop");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    let (pa, pb, ga, gb) = (rig.inst("push", "WatchedA"), rig.inst("push", "WatchedB"), rig.glue("WatchedA"), rig.glue("WatchedB"));
    let plan = rig.alias_of(ga);
    assert!(plan.is_some() && rig.alias_of(gb) == plan && rig.alias_of(pb) == Some(pa));
    assert_eq!(rig.run("drops").1, 0);
    let o = rig.edit("lib.rs", &[("pub struct WatchedB { pub y: u64, pub v: Vec<u8> }",
        "pub struct WatchedB { pub y: u64, pub v: Vec<u8> }\nimpl Drop for WatchedB { fn drop(&mut self) { DROPS.fetch_add(self.y, Ordering::SeqCst); } }")]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    assert!(rig.own_patched(gb), "WatchedB's drop glue builds its own code, which calls the destructor");
    assert!(rig.own_patched(pb), "Vec::<WatchedB>::push builds its own code");
    assert_eq!(rig.alias_of(ga), plan, "WatchedA's glue still runs the plan's code");
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    assert_eq!(rig.run("drops").1, 4 + 5 + 7, "go's three WatchedB values ran the new destructor (one through the glue's fn pointer)");
    assert_eq!(rig.run("later").1, 67);
    assert_eq!(rig.run("drops").1, 4 + 5 + 7 + 3 + 4, "and later's");
}

fn watched_rig(name: &str, source: &str, entries: &[&'static str]) -> KeptRig {
    KeptRig::with(name, &[("lib.rs", source)], entries, |o| {
        o.live = true;
        o.inline_src = Some(0);
    })
}

const PROBE_APP: &str = r#"
pub struct WatchedA { pub x: u64, pub s: String }
pub struct WatchedB { pub y: u64, pub v: Vec<u8> }
pub trait Probe: Sized {
    #[inline(never)]
    fn probe(&self) -> u64 { std::mem::size_of::<Self>() as u64 }
}
impl Probe for WatchedA {}
impl Probe for WatchedB {}
pub fn go(p: *mut u64) {
    let a = WatchedA { x: 1, s: String::new() };
    let b = WatchedB { y: 2, v: Vec::new() };
    unsafe { *p.add(1) = Probe::probe(&a); *p.add(2) = Probe::probe(&b); }
}
pub fn call_loaded(p: *mut u64) {
    let f: fn(&WatchedB) -> u64 = unsafe { std::mem::transmute(*p as usize) };
    let b = WatchedB { y: 42, v: vec![1, 2, 3] };
    unsafe { *p.add(2) = f(&b); }
}
#[inline(never)]
pub fn tag<T>() -> u64 { std::mem::size_of::<T>() as u64 }
pub fn tags(p: *mut u64) {
    unsafe { *p.add(1) = tag::<WatchedA>(); *p.add(2) = tag::<WatchedB>(); }
}
"#;
const PROBE_OVERRIDE: (&str, &str) = ("impl Probe for WatchedA {}",
    "impl Probe for WatchedA { fn probe(&self) -> u64 { 999 } }");

#[test]
fn live_alias_trait_default_override_and_undo() {
    isolated_test!(live_alias_trait_default_override_and_undo);
    let mut rig = watched_rig("alias-override", PROBE_APP, &["go"]);
    assert_eq!(rig.run("go"), (32, 32));
    let (a, b) = (rig.inst("probe", "WatchedA"), rig.inst("probe", "WatchedB"));
    assert_eq!(rig.alias_of(b), Some(a));
    let patch = rig.edit("lib.rs", &[PROBE_OVERRIDE]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    assert_eq!(rig.run("go"), (999, 32), "only A overrides the default");
    assert_eq!(rig.alias_of(b), None);
    let undo = patch.undo.unwrap();
    assert!(undo.detached_aliases.contains(&(b, a)));
    unsafe { crate::reload::rollback(rig.up, undo, "restore default") }.unwrap();
    assert_eq!(rig.alias_of(b), Some(a));
    assert_eq!(rig.run("go"), (32, 32));
}

#[test]
fn an_undone_edit_has_the_items_the_key_graph_was_made_from() {
    isolated_test!(an_undone_edit_has_the_items_the_key_graph_was_made_from);
    let text = "pub fn one() -> u32 { 1 }\npub fn go(out: &mut u64) { *out = one() as u64; }\n";
    let mut rig = KeptRig::new("undone-key", &[("lib.rs", text)], &["go"]);
    rig.call("go");
    let one = (0..rig.unit.prog.defs.len() as u32).map(crate::program::DefId)
        .find(|&d| rig.unit.prog.def(d).krate == rig.app && rig.unit.prog.name(d) == "one").unwrap();
    let mut cache = crate::cache::Cache::open(&rig.unit, crate::cache::Mode::ReadOnly).unwrap();
    let graph = cache.deps_graph(&rig.unit);
    let boot = graph.def_closure(&rig.unit.prog, one);
    assert!(boot.is_some());
    assert_eq!(rig.edit("lib.rs", &[("{ 1 }", "{ 2 }")]).rung, crate::reload::Rung::Patch);
    assert_eq!(graph.def_closure(&rig.unit.prog, one), None, "the graph has no item of the edited text");
    assert_eq!(rig.edit("lib.rs", &[("{ 2 }", "{ 1 }")]).rung, crate::reload::Rung::Patch);
    assert_eq!(graph.def_closure(&rig.unit.prog, one), boot);
}

#[test]
fn live_alias_loaded_slot_word_survives_exemplar_non_layout_patch() {
    isolated_test!(live_alias_loaded_slot_word_survives_exemplar_non_layout_patch);
    use std::sync::atomic::Ordering;
    if crate::os::mem::no_codegen() || crate::options::Options::from_env().no_codegen { return; }
    let mut rig = watched_rig("alias-loaded", PROBE_APP, &["go", "call_loaded", "tags"]);
    assert_eq!(rig.run("go"), (32, 32));
    assert_eq!(rig.run("tags"), (32, 32));
    let (p, l) = (rig.inst("probe", "WatchedA"), rig.inst("probe", "WatchedB"));
    let (tp, tl) = (rig.inst("tag", "WatchedA"), rig.inst("tag", "WatchedB"));
    assert_eq!((rig.alias_of(l), rig.alias_of(tl)), (Some(p), Some(tp)));
    let up = rig.up;
    crate::owner::call(crate::owner::Class::Program, || unsafe {
        let u = &mut *up;
        u.tier1 = crate::jit::Tier1Cfg::from_options(&u.prog.session.options);
    });
    let target = rig.word(l);
    assert_eq!(target, rig.unit.fns[p as usize].code);
    assert_eq!(target, rig.word(p));
    assert_ne!(target, rig.unit.slots.thunk(p));
    assert_eq!(rig.run("tags"), (32, 32));
    let old = rig.word(tl);
    let new = crate::owner::call(crate::owner::Class::Program, || unsafe {
        let (code, map, relocs) = crate::jit::compile_fn(up, tp).unwrap();
        (*up).install(tp, &code, &relocs, map, 0).unwrap()
    });
    assert_ne!(new, old);
    assert_eq!(rig.word(tl), new, "a generation-zero install publishes the new body directly");

    let patch = rig.edit("lib.rs", &[PROBE_OVERRIDE]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    assert_eq!(rig.run("go"), (999, 32));
    assert_eq!(rig.alias_of(l), None);
    rig.flags[0].store(target, Ordering::SeqCst);
    assert_eq!(rig.run("call_loaded").1, 32, "resume using the address captured before the patch");
}

/// A live session erases direct calls of std code only. A fn an edit can reach keeps its nominal
/// slot, so its callers and its slot follow layout and usage edits, also across a rollback.
#[test]
fn live_alias_direct_shape_layout_and_summary_edits() {
    isolated_test!(live_alias_direct_shape_layout_and_summary_edits);
    use crate::jit::FnKey;
    use crate::types::TyKind;
    let src = r#"
use std::collections::VecDeque;
pub struct WatchedA { pub x: u64 }
pub struct WatchedB { pub x: u64 }
#[inline(never)]
pub fn bytes<T>() -> u64 { std::mem::size_of::<T>() as u64 }
#[inline(never)]
pub fn forward<T>() -> u64 { bytes::<T>() }
pub fn go(p: *mut u64) {
    let mut a: VecDeque<WatchedA> = VecDeque::new();
    let mut b: VecDeque<WatchedB> = VecDeque::new();
    unsafe {
        for _ in 0..9 { a.push_back(std::mem::zeroed()); b.push_back(std::mem::zeroed()); }
        a.back_mut().unwrap().x = 3;
        b.back_mut().unwrap().x = 4;
        *p.add(1) = forward::<WatchedA>() * 100 + a.pop_back().unwrap().x;
        *p.add(2) = forward::<WatchedB>() * 100 + b.pop_back().unwrap().x;
    }
}
pub fn late(p: *mut u64) {
    let mut a: VecDeque<WatchedA> = VecDeque::new();
    let mut b: VecDeque<WatchedB> = VecDeque::new();
    unsafe {
        a.push_front(std::mem::zeroed());
        b.push_front(std::mem::zeroed());
        *p.add(1) = std::mem::size_of_val(a.front().unwrap()) as u64;
        *p.add(2) = std::mem::size_of_val(b.front().unwrap()) as u64;
    }
}
"#;
    let mut rig = watched_rig("shape-edits", src, &["go", "late"]);
    let shapes = |rig: &KeptRig, name: &str| rig.unit.fns.iter().filter(|f| match f.key() {
        FnKey::Inst(d, a) => rig.unit.prog.name(*d) == name && a.iter().any(|&t| matches!(rig.unit.tcx.tys.kind(t), TyKind::Shape(_))),
        _ => false,
    }).count();
    assert_eq!(rig.run("go"), (803, 804));
    assert_eq!(shapes(&rig, "push_back"), 1, "one slot for both element types");
    for name in ["forward", "bytes"] { assert_eq!(shapes(&rig, name), 0, "an edit reaches `{name}`"); }
    let resize = rig.edit("lib.rs", &[("WatchedB { pub x: u64 }", "WatchedB { pub y: u64, pub x: u64 }")]);
    assert_eq!(resize.rung, crate::reload::Rung::Patch, "{:?}", resize.lines);
    assert_eq!(rig.run("go"), (803, 1604));
    assert_eq!(shapes(&rig, "push_back"), 2);
    let measure = "std::mem::size_of::<T>() as u64";
    let name = "std::any::type_name::<T>().as_bytes().last().copied().unwrap() as u64";
    let widen = rig.edit("lib.rs", &[(measure, name)]);
    assert_eq!(widen.rung, crate::reload::Rung::Patch, "{:?}", widen.lines);
    assert_eq!(rig.run("go"), (6503, 6604));
    unsafe { crate::reload::rollback(rig.up, widen.undo.unwrap(), "restore shape summaries") }.unwrap();
    assert_eq!(rig.run("go"), (803, 1604));
    unsafe { crate::reload::rollback(rig.up, resize.undo.unwrap(), "restore layout") }.unwrap();
    assert_eq!(rig.run("go"), (803, 804));
    // lowered first after the rollback: the element's shape is the restored one
    assert_eq!(rig.run("late"), (8, 8));
    assert_eq!(crate::lower::shape::stats().3, 0);
}

/// A frame from before an edit enters a callee nobody has called, after the edit made a fn below
/// it name its type parameter: it runs the new text at the type it was called with.
#[test]
fn live_alias_cold_shape_after_summary_widens() {
    isolated_test!(live_alias_cold_shape_after_summary_widens);
    let src = r#"
pub struct WatchedA { pub x: u64 }
pub struct WatchedB { pub x: u64 }
#[inline(never)]
pub fn cold<T>() -> u64 { std::mem::size_of::<T>() as u64 }
#[inline(never)]
pub fn later<T>(p: *mut u64) { unsafe { *p = cold::<T>(); } }
pub fn go(p: *mut u64) {
    unsafe {
        if *p != 0 { later::<WatchedA>(p.add(1)); later::<WatchedB>(p.add(2)); }
    }
}
"#;
    let mut rig = watched_rig("shape-cold", src, &["go"]);
    assert_eq!(rig.run("go"), (0, 0));
    // the addresses the old frame would call once its branch is taken
    let old = ["WatchedA", "WatchedB"].map(|ty| {
        let slot = rig.try_inst("later", ty).expect("each type has its own slot");
        assert!(!rig.unit.fns[slot as usize].is_compiled());
        crate::owner::call(crate::owner::Class::Program, || rig.unit.entry(slot))
    });
    let patch = rig.edit("lib.rs", &[("std::mem::size_of::<T>() as u64", "std::any::type_name::<T>().as_bytes().last().copied().unwrap() as u64")]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    let now = old.map(|entry| {
        let mut result = 0u64;
        // SAFETY: the pinned unit owns the slot and its output word stays live.
        unsafe { crate::jit::call_jit(rig.up, entry, &mut result as *mut u64 as u64) }.map_err(|p| p.message).unwrap();
        result
    });
    assert_eq!(now, [65, 66], "the last letter of each type's own name");
    rig.flags[0].store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(rig.run("go"), (65, 66));
    unsafe { crate::reload::rollback(rig.up, patch.undo.unwrap(), "restore cold shape") }.unwrap();
    assert_eq!(rig.run("go"), (8, 8));
}

#[test]
fn live_alias_lazy_post_patch_layout_rollback() {
    isolated_test!(live_alias_lazy_post_patch_layout_rollback);
    let src = r#"
pub struct WatchedA { pub words: [u64; 4] }
pub struct WatchedB { pub words: [u64; 4], pub extra: [u64; 2] }
#[inline(never)]
pub fn tag<T>() -> u64 { std::mem::size_of::<T>() as u64 }
pub fn before(p: *mut u64) { unsafe { *p.add(2) = std::mem::size_of::<WatchedB>() as u64; } }
pub fn a(p: *mut u64) { unsafe { *p.add(1) = tag::<WatchedA>(); } }
pub fn b(p: *mut u64) { unsafe { *p.add(2) = tag::<WatchedB>(); } }
"#;
    let mut rig = watched_rig("alias-late-rollback", src, &["before", "a", "b"]);
    assert_eq!(rig.run("before").1, 48);
    let patch = rig.edit("lib.rs", &[(", pub extra: [u64; 2]", "")]);
    assert_eq!(patch.rung, crate::reload::Rung::Patch, "{:?}", patch.lines);
    assert_eq!(rig.run("a").0, 32);
    let a = rig.inst("tag", "WatchedA");
    assert_eq!(rig.run("b").1, 32);
    let b = rig.inst("tag", "WatchedB");
    assert_eq!(rig.alias_of(b), Some(a), "first call shares under the patched layout");
    let undo = patch.undo.unwrap();
    assert!(!undo.attached_aliases.contains(&b));
    unsafe { crate::reload::rollback(rig.up, undo, "restore 48-byte layout") }.unwrap();
    assert_eq!(rig.alias_of(b), None);
    assert_eq!(rig.run("b").1, 48, "the lazy slot builds from the restored type");
}

#[test]
fn live_alias_realtime_reaches_exemplar_and_its_callee() {
    isolated_test!(live_alias_realtime_reaches_exemplar_and_its_callee);
    let src = PROBE_APP.replace("std::mem::size_of::<Self>() as u64", "leaf() + std::mem::size_of::<Self>() as u64")
        + "\n#[inline(never)] pub fn leaf() -> u64 { 10 }\n";
    let mut rig = watched_rig("alias-realtime", &src, &["go"]);
    assert_eq!(rig.run("go"), (42, 42));
    let (p, l) = (rig.inst("probe", "WatchedA"), rig.inst("probe", "WatchedB"));
    assert_eq!(rig.alias_of(l), Some(p));
    let leaf = rig.unit.fns.iter().position(|f| matches!(f.key(), crate::jit::FnKey::Inst(d, _) if rig.unit.prog.name(*d) == "leaf")).unwrap() as u32;
    let ticket = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::realtime_mark_slots(rig.up, vec![l]) });
    while !crate::jit::__relax_realtime_compiled(ticket) { std::thread::yield_now(); }
    assert!(crate::jit::realtime_reached(l) && crate::jit::realtime_reached(p));
    assert!(crate::jit::realtime_reached(leaf), "walk the reference record of the physical body");
    assert_eq!(crate::jit::__relax_realtime_holes(), 0);
    crate::jit::__relax_realtime_arm(true);
    let patch = rig.edit("lib.rs", &[PROBE_OVERRIDE]);
    crate::jit::__relax_realtime_arm(false);
    assert_eq!(patch.rung, crate::reload::Rung::Refuse, "{:?}", patch.lines);
    assert!(patch.lines.iter().any(|l| l.contains("frozen")));
    assert_eq!(rig.run("go"), (42, 42));
}

#[test]
fn live_alias_shape_verify_large_array_wrappers() {
    isolated_test!(live_alias_shape_verify_large_array_wrappers);
    use crate::jit::{FnKey, GLUE_DROP};
    use crate::lower::shape::{callee_equiv, CalleeEquiv};
    let src = r#"
pub struct WatchedArrA(pub [String; 40]);
pub struct WatchedArrB(pub [String; 40]);
#[inline(never)]
pub fn dispose<T>(value: T) { drop(value); }
pub fn go(p: *mut u64) {
    let a = WatchedArrA(std::array::from_fn(|_| String::from("a")));
    let b = WatchedArrB(std::array::from_fn(|_| String::from("bb")));
    unsafe { *p.add(1) = a.0[39].len() as u64; *p.add(2) = b.0[39].len() as u64; }
    dispose(a);
    dispose(b);
}
"#;
    let rig = watched_rig("alias-array", src, &["go"]);
    assert_eq!(rig.run("go"), (1, 2));
    let (a, b) = (rig.inst("dispose", "WatchedArrA"), rig.inst("dispose", "WatchedArrB"));
    assert_eq!(rig.alias_of(b), Some(a), "verification accepted the two wrapper instances");
    let u = &*rig.unit;
    crate::owner::call(crate::owner::Class::Program, || {
        let FnKey::Inst(_, args) = u.fns[a as usize].key() else { unreachable!() };
        let wrapper = u.fn_id(FnKey::Glue(GLUE_DROP, args[0]));
        let key = crate::lower::drop_plan::live_glue_key(u, args[0]).unwrap();
        assert!(matches!(key, FnKey::Glue(GLUE_DROP, t) if matches!(u.tcx.tys.kind(t), crate::types::TyKind::Array(..))));
        let array = u.fn_id(key.clone());
        assert_ne!(array, wrapper);
        let exact = callee_equiv(u, u32::MAX, array);
        assert_eq!(exact, CalleeEquiv::Key(key));
        assert_eq!(callee_equiv(u, u32::MAX, wrapper), exact);
    });
}

#[test]
fn live_alias_weak_and_mutex_guard_drop_glues() {
    isolated_test!(live_alias_weak_and_mutex_guard_drop_glues);
    use crate::jit::{FnKey, GLUE_DROP};
    use crate::lower::shape::PoolKey;
    let src = r#"
use std::rc::Rc;
use std::sync::Mutex;
pub struct WatchedA(pub u64);
pub struct WatchedB(pub u64);
#[inline(never)]
pub fn release<T>(value: T) {
    let mut v = std::mem::ManuallyDrop::new(value);
    let f: unsafe fn(*mut T) = std::ptr::drop_in_place::<T>;
    unsafe { f(&mut *v); }
}
pub fn go(p: *mut u64) {
    let a = Rc::new(WatchedA(1));
    let b = Rc::new(WatchedB(2));
    release(Rc::downgrade(&a));
    release(Rc::downgrade(&b));
    unsafe { *p.add(1) = (Rc::weak_count(&a) + Rc::weak_count(&b)) as u64; }
    let ma = Mutex::new(WatchedA(3));
    let mb = Mutex::new(WatchedB(4));
    release(ma.lock().unwrap());
    release(mb.lock().unwrap());
    unsafe { *p.add(2) = ma.try_lock().unwrap().0 + mb.try_lock().unwrap().0; }
}
"#;
    let rig = watched_rig("alias-guards", src, &["go"]);
    assert_eq!(rig.run("go"), (0, 7), "weak references released and both mutexes unlocked");
    for name in ["Weak", "MutexGuard"] {
        let u = &*rig.unit;
        let glue = |ty: &str| {
            let t = u.fns.iter().find_map(|f| match f.key() {
                FnKey::Inst(d, args) if u.prog.name(*d) == "release" => {
                    let &t = args.first()?;
                    match u.tcx.tys.kind(t) {
                        crate::types::TyKind::Adt(d, v, _) if u.prog.name(*d) == name
                            && u.tcx.tys.list(*v).iter().any(|&a| rig.is_adt(a, ty)) => Some(t),
                        _ => None,
                    }
                }
                _ => None,
            }).unwrap_or_else(|| panic!("no release<{name}<{ty}>>"));
            let id = crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Glue(GLUE_DROP, t)));
            unsafe { crate::jit::compile_slot(rig.up, id); }
            id
        };
        let (a, b) = (glue("WatchedA"), glue("WatchedB"));
        assert_ne!(a, b);
        let p = u.resolve_alias(a);
        assert_eq!(u.resolve_alias(b), p, "{name} drop glues still have separate code");
        let key = &u.shape_pool.key_of_phys[&p];
        assert!(matches!((name, key), ("Weak", PoolKey::DtorGlue(..)) | ("MutexGuard", PoolKey::PlanShape(_))), "{name}: {key:?}");
    }
}

// ---------------------------------------------------------------- SPCS on warm starts (WP1)

/// Runs warm-start test `test` (of this module) as one process per phase, in order, on one
/// workspace and disk cache; in a phase's process: that phase and the workspace.
fn w22c_phases(test: &str, phases: &[&str]) -> Option<(String, std::path::PathBuf)> {
    const PHASE: &str = "RELAX_W22C_PHASE";
    const DIR: &str = "RELAX_W22C_DIR";
    if let Ok(phase) = std::env::var(PHASE) {
        return Some((phase, std::path::PathBuf::from(std::env::var_os(DIR).unwrap())));
    }
    let dir = std::env::temp_dir().join(format!("relax-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for phase in phases {
        let output = crate::test_child::output(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("lazy_reload_tests::{test}"), "--nocapture", "--test-threads=1"])
                .env(PHASE, phase)
                .env(DIR, &dir)
                .env("RELAX_SPEC", "0"),
        );
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{phase}: {out}\n{}", String::from_utf8_lossy(&output.stderr));
        assert!(out.contains("1 passed"), "{phase}: the phase's process ran the test: {out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    None
}

/// The ALIAS_APP pairs whose WatchedB instance runs the WatchedA one's code: (fn, A's, B's).
fn w22c_pairs(rig: &KeptRig) -> Vec<(&'static str, Option<u32>, Option<u32>)> {
    ["push", "tag", "outer"].into_iter().map(|f| (f, rig.try_inst(f, "WatchedA"), rig.try_inst(f, "WatchedB"))).collect()
}

/// W2.2c on a warm start: `outer::<WatchedB>` runs `outer::<WatchedA>`'s code, a shape read from
/// `inner`, a callee outside Relax std. The alias is stored with the app crate's fingerprint
/// (KIND_ALIAS), and a warm run's lookup of `outer::<WatchedB>` attaches it to the exemplar: a
/// hit, with no shape computed and no miss. `inner` edited on disk to read `T`'s name: the
/// stored alias no longer holds, and each instance runs its own code.
#[test]
fn w22c_warm_nonstd_inst_alias_disk_cached_and_invalidated_on_callee_edit() {
    let Some((phase, dir)) = w22c_phases("w22c_warm_nonstd_inst_alias_disk_cached_and_invalidated_on_callee_edit", &["cold", "warm", "spec", "edited"]) else { return };
    let edited = phase == "edited";
    let text = if edited {
        ALIAS_APP.replace("std::mem::align_of::<T>() as u64", "*std::any::type_name::<T>().as_bytes().last().unwrap() as u64")
    } else {
        ALIAS_APP.to_string()
    };
    let rig = KeptRig::alias_cached(&dir, &text);
    let cached = crate::lower::shape::takes_stored_aliases();
    if phase == "spec" && cached {
        use crate::{jit, program::DefId, types::{TyKind, RegionArgsId}};
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &*rig.up;
            let def = |name| (0..u.prog.defs.len() as u32).map(DefId)
                .find(|&d| u.prog.def(d).krate == rig.app && u.prog.name(d) == name).unwrap();
            let ty = u.tcx.tys.intern(TyKind::Adt(def("WatchedB"), u.tcx.tys.mk_list(&[]), RegionArgsId::EMPTY));
            let [tag, outer] = ["tag", "outer"].map(|name| u.fn_id(jit::FnKey::Inst(def(name), vec![ty])));
            for id in [tag, outer] {
                assert!(matches!(jit::split_begin(rig.up, id, true), jit::Begin::Done(jit::Split::Spec)), "the alias needs no speculative backend");
            }
            for (id, name) in [(tag, "tag"), (outer, "outer")] {
                let f = &(&*rig.up).fns[id as usize];
                assert_eq!(f.alias_of(), Some(rig.inst(name, "WatchedA")), "{name} attached before its first call");
                assert!(f.meta().spec.is_none() && !(*rig.up).reload_specs.contains(&id), "{name} has no staged body");
            }
        });
    }
    // (edited: `outer` is `inner`, the last byte of the type's name: b'A' and b'B')
    let tags = if edited { (32 + 65 * 1000) * 1_000_000 + 32 + 66 * 1000 } else { ALIAS_TAGS };
    assert_eq!(rig.run("go"), (tags, ALIAS_SUMS), "{phase}: the program runs as written");
    let (oa, ob) = (rig.inst("outer", "WatchedA"), rig.inst("outer", "WatchedB"));
    match phase.as_str() {
        "cold" => {
            assert_eq!(rig.alias_of(ob), Some(oa), "outer::<WatchedB> runs outer::<WatchedA>'s code");
            assert!(rig.write_cache(false) > 0, "the cold run writes its code and aliases");
        }
        "warm" | "spec" => {
            // (RELAX_SHAPE_VERIFY: no alias is taken from the disk cache; the run's are verified)
            if cached {
                assert_eq!(rig.alias_of(ob), Some(oa), "the stored alias runs the exemplar's code");
                assert!(!rig.summarised("outer") && !rig.summarised("inner"), "the alias came from the disk cache: no shape was computed");
                let s = rig.stats();
                assert!(s.hits > 0 && s.misses == 0, "every slot linked from the cache, the alias a hit: {} hits, {} misses", s.hits, s.misses);
            }
        }
        _ => {
            assert!(rig.alias_of(ob).is_none() && rig.unit.fns[ob as usize].code_len > 0, "outer::<WatchedB> reads its own type's name: its own code");
            assert!(rig.alias_of(oa).is_none(), "and outer::<WatchedA> runs its own");
        }
    }
    std::mem::forget(rig);
}

/// W2.2c on a warm start: the aliases of the cold run's startup (`Vec::push`, `tag`, `outer` of
/// WatchedB; both watched types' drop glues on their plan's slot) are in its startup image, and
/// the warm start's prelink attaches each to its exemplar's prelinked code before any call; the
/// run then misses no lookup.
#[test]
fn w22c_warm_watched_glue_and_plan_shape_alias_prelinked() {
    let Some((phase, dir)) = w22c_phases("w22c_warm_watched_glue_and_plan_shape_alias_prelinked", &["cold", "warm"]) else { return };
    let rig = KeptRig::alias_cached(&dir, ALIAS_APP);
    let cached = crate::lower::shape::takes_stored_aliases();
    if phase == "cold" {
        assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
        assert_eq!(rig.run("later").1, 33 + 34);
        assert!(rig.write_cache(true) > 0, "the cold run writes its code, aliases and startup image");
    } else {
        let s = rig.prelink();
        if cached {
            assert!(s.prelink_aliases > 0, "the image attached aliases: {s:?}");
            for (f, a, b) in w22c_pairs(&rig) {
                let (a, b) = (a.unwrap_or_else(|| panic!("{f}::<WatchedA> prelinked")), b.unwrap_or_else(|| panic!("{f}::<WatchedB> prelinked")));
                assert!(rig.unit.fns[a as usize].code_len > 0, "{f}::<WatchedA>, the exemplar, prelinked");
                assert_eq!(rig.alias_of(b), Some(a), "{f}::<WatchedB> attached to its exemplar before any call");
            }
            let (ga, gb) = (rig.glue("WatchedA"), rig.glue("WatchedB"));
            let plan = rig.alias_of(ga);
            assert!(plan.is_some() && rig.alias_of(gb) == plan, "both watched glues run their plan's prelinked code: {} / {}", rig.glue_state(ga), rig.glue_state(gb));
            let outer = rig.inst("outer", "WatchedB");
            crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &mut *rig.up;
                let mut old = u.cache.take().unwrap();
                assert!(old.was_startup_slot(outer) && old.alias_crates[&outer].contains(&rig.app));
                old.alias_stale.insert(0x5eed);
                crate::jit::test_open_cache(rig.up);
                let rebuilt = (&mut *rig.up).cache.as_mut().unwrap();
                rebuilt.load_manifest(rig.app);
                rebuilt.inherit_run_state(&old);
                assert_eq!(rebuilt.alias_crates, old.alias_crates, "settle keeps the validation crates for every prelinked alias");
                assert!(rebuilt.alias_stale.contains(&0x5eed), "settle keeps rejected alias entries replaceable");
                assert!(rebuilt.was_startup_slot(outer), "the rebuilt cache can name the alias without recomputing its key");
            });
        }
        assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS), "the prelinked program runs as written");
        assert_eq!(rig.run("later").1, 33 + 34, "the stored push runs");
        if cached {
            let s = rig.stats();
            assert_eq!(s.misses, 0, "no slot of the warm run missed the cache: {} prelinked, {} hits", s.prelinked, s.hits);
            assert!(!rig.summarised("tag") && !rig.summarised("outer"), "no shape was computed");
        }
    }
    std::mem::forget(rig);
}

/// W2.2c: a live edit of a warm start whose aliases the startup image attached (their summaries
/// were never made in this run) takes the aliases it reaches apart as it does a cold run's: a
/// field added to WatchedB builds WatchedB's instances and drop glue their own code, and
/// WatchedA's exemplars and glue keep theirs.
#[test]
fn w22c_prelinked_alias_live_reload_detaches_on_edit() {
    let Some((phase, dir)) = w22c_phases("w22c_prelinked_alias_live_reload_detaches_on_edit", &["cold", "warm"]) else { return };
    let mut rig = KeptRig::alias_cached(&dir, ALIAS_APP);
    if phase == "cold" {
        assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
        assert!(rig.write_cache(true) > 0);
        std::mem::forget(rig);
        return;
    }
    rig.prelink();
    assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
    let (pa, pb, ta, tb) = (rig.inst("push", "WatchedA"), rig.inst("push", "WatchedB"), rig.inst("tag", "WatchedA"), rig.inst("tag", "WatchedB"));
    let (ga, gb) = (rig.glue("WatchedA"), rig.glue("WatchedB"));
    // (RELAX_SHAPE_VERIFY: nothing is attached from the disk cache, and the warm run's pool
    // starts without the linked exemplars: WatchedB's instances build their own code)
    if crate::lower::shape::takes_stored_aliases() {
        assert_eq!((rig.alias_of(pb), rig.alias_of(tb)), (Some(pa), Some(ta)), "WatchedB's instances run WatchedA's");
    }
    let plan = rig.alias_of(ga);
    assert!(plan.is_some() && rig.alias_of(gb) == plan, "both glues run the plan's code");
    let (pa_code, ta_code) = (rig.unit.fns[pa as usize].code, rig.unit.fns[ta as usize].code);
    let o = rig.edit("lib.rs", &[
        ("pub struct WatchedB { pub y: u64, pub v: Vec<u8> }", "pub struct WatchedB { pub y: u64, pub v: Vec<u8>, pub w: [u64; 2] }"),
        ("WatchedB { y, v: vec![1, 2, 3] }", "WatchedB { y, v: vec![1, 2, 3], w: [y * 100, 1] }"),
        ("b.y + b.v.len() as u64 * 10", "b.y + b.v.len() as u64 * 10 + b.w[0] + b.w[1]"),
    ]);
    assert_eq!(o.rung, crate::reload::Rung::Patch, "{:?}", o.lines);
    for (s, what) in [(pb, "Vec::<WatchedB>::push"), (tb, "tag::<WatchedB>"), (gb, "WatchedB's drop glue")] {
        assert!(rig.own_patched(s), "{what} builds its own code for the new layout");
    }
    assert!(!rig.unit.aliased_by.get(&pa).is_some_and(|v| v.contains(&pb)), "the exemplar forgets the alias");
    assert_eq!((rig.unit.fns[pa as usize].code, rig.unit.fns[ta as usize].code), (pa_code, ta_code), "WatchedA's exemplars keep their code");
    assert!(rig.alias_of(pa).is_none() && rig.alias_of(ga) == plan, "WatchedA's glue still runs the plan's code");
    assert_eq!(rig.run("go"), (8032 * 1_000_000 + 8048, 33 * 1000 + (5 + 30 + 501) + (7 + 30 + 701)), "both types run, WatchedB at 48 bytes");
    std::mem::forget(rig);
}

/// W2.2c: the exemplar's code in the startup image is older than its entry (an O3 build was
/// recorded after the image was written): neither it nor its alias is prelinked. The first call
/// of the alias links the exemplar's O3 entry and attaches to it through the alias's KIND_ALIAS
/// entry: a hit, no shape computed, no miss.
#[test]
fn w22c_stale_exemplar_in_image_falls_back_to_kind_alias() {
    let Some((phase, dir)) = w22c_phases("w22c_stale_exemplar_in_image_falls_back_to_kind_alias", &["cold", "o3", "warm"]) else { return };
    let mut rig = KeptRig::alias_cached(&dir, ALIAS_APP);
    let cached = crate::lower::shape::takes_stored_aliases();
    match phase.as_str() {
        "cold" => {
            assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
            assert!(rig.write_cache(true) > 0);
        }
        "o3" => {
            // (a warm run without the prelink: the image stays as the cold run wrote it)
            assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
            let ta = rig.inst("tag", "WatchedA");
            let session = unsafe { crate::jit::unit_session(rig.up) };
            rig.unit.tier1 = crate::jit::Tier1Cfg::from_options(&session.options).map(|mut t| { t.threshold = u64::MAX; t });
            assert!(unsafe { crate::jit::compile_tier1(rig.up, ta) }, "O3 code for tag::<WatchedA>");
            assert!(rig.write_cache(false) > 0, "the O3 entry is written");
        }
        _ => {
            rig.prelink();
            if cached {
                for (f, a, b) in w22c_pairs(&rig) {
                    if f != "tag" { continue; }
                    assert!(a.is_none_or(|a| !rig.unit.fns[a as usize].is_compiled()), "tag::<WatchedA>'s image code is stale: not prelinked");
                    assert!(b.is_none_or(|b| !rig.unit.fns[b as usize].is_compiled()), "nor is its alias");
                }
            }
            assert_eq!(rig.run("go"), (ALIAS_TAGS, ALIAS_SUMS));
            let (ta, tb) = (rig.inst("tag", "WatchedA"), rig.inst("tag", "WatchedB"));
            if cached {
                assert_eq!(rig.alias_of(tb), Some(ta), "tag::<WatchedB> runs tag::<WatchedA>'s code");
                assert!(rig.unit.fns[ta as usize].is_o3(std::sync::atomic::Ordering::Relaxed), "the exemplar linked its O3 entry");
                assert!(!rig.summarised("tag"), "the alias came from its KIND_ALIAS entry: no shape was computed");
                let s = rig.stats();
                assert_eq!(s.misses, 0, "no lookup missed: {} prelinked, {} hits", s.prelinked, s.hits);
            }
        }
    }
    std::mem::forget(rig);
}

mod pool_reload {
    use crate::cache::pool_cert::{inline_context, Cert, CertBuilder, Coverage, Fact, FactEnv, ReadKind, Subject};
    use crate::cache::pool_symbols::{tests::{crate_a, def}, Node, SymArena, SymRef};
    use crate::jit::{self, Unit};
    use crate::owner::{call, Class};
    use crate::program::DefId;
    use crate::reload::{self, Rung};
    use relax_pool_wire::{index::FunctionEntry, Digest32, LoweringMode, TierRank, TierVerdict};

    const KEY: Digest32 = Digest32([17; 32]);

    struct Answers<'a>(&'a Cert, Digest32);

    impl FactEnv for Answers<'_> {
        fn answer(&self, k: ReadKind, subject: &Subject, context: &Digest32) -> Option<Fact> {
            self.0.reads().iter().find(|r| {
                let s = if r.subject == Subject::SelfRef { Subject::Code(self.1) } else { r.subject };
                r.kind == k && s == *subject && r.context == *context
            }).map(|r| r.fact)
        }
        fn graph_env(&self) -> Option<Digest32> {
            match self.0.coverage() { Coverage::Exact => None, Coverage::GraphEnv(d) => Some(d) }
        }
    }

    fn reads(kind: ReadKind, subject: Subject) -> CertBuilder {
        let mut b = CertBuilder::new();
        b.read(ReadKind::OwnLowering, Subject::SelfRef, Digest32::ZERO, Fact::legacy(1));
        let ctx = if kind == ReadKind::InlineCopy { inline_context() } else { Digest32::ZERO };
        let fact = match kind {
            ReadKind::Nounwind => Fact::Bool(true),
            _ => Fact::legacy(2),
        };
        b.read(kind, subject, ctx, fact);
        b
    }

    fn entry(cert: &Cert, rank: TierRank, mode: LoweringMode) -> FunctionEntry {
        let pgo = rank == TierRank::O3Pgo;
        FunctionEntry {
            fn_code_key: Digest32([3; 32]), object_id: Digest32([4; 32]), cert_digest: cert.digest(), dep_summary_digest: cert.summary_digest(),
            verdict: TierVerdict { rank, mode, verified: true, provisional: false, counting_eligible: false, capped: false,
                profile_present: pgo, profile_gen: u64::from(pgo) },
            locator: Default::default(), cert_locator: None,
        }
    }

    fn symbol(a: &mut SymArena, name: &str) -> SymRef {
        a.intern(crate_a(), Node::Instance { def: def(name), args: vec![] }).unwrap()
    }

    fn named(u: &Unit, name: &str) -> DefId {
        (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap()
    }

    fn unit(tag: &str, src: &str, names: &[&str]) -> (Box<Unit>, Vec<u32>) {
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.live = true;
        let (mut u, slots) = jit::tests::unit_of_session(tag, src, names, session);
        assert!(u.cache.is_none());
        // SAFETY: this isolated test owns the runtime until the last edit.
        unsafe { jit::set_runtime_unit(&mut *u); }
        (u, slots)
    }

    // Install code from an equivalent leaf without lowering the linked slot.
    fn install(u: &mut Unit, template: u32, slot: u32, origin: u8, tier: u8) -> u64 {
        // SAFETY: compilation and installation run on the program owner.
        let (code, pc, relocs) = unsafe { jit::compile_fn(u, template) }.unwrap();
        let _kind = jit::code_as(jit::CodeKind::new(tier, origin));
        u.install(slot, &code, &relocs, pc, 0).unwrap()
    }

    fn edit(u: &mut Unit, src: &str) -> reload::Outcome {
        let file = u.prog.def(named(u, "leaf")).file;
        let path = u.prog.file_paths[file as usize].clone();
        // SAFETY: a single isolated runtime, outside the owner call.
        unsafe { reload::apply(u, vec![reload::Edit { file, path, src: src.as_bytes().to_vec() }]) }
    }

    #[test]
    fn installed_const_readers_survive_refusal_and_rollback() {
        isolated_test!(installed_const_readers_survive_refusal_and_rollback);
        let src = "#![no_std]\nconst N: u64 = 11; pub fn leaf(out: &mut u64) { *out = 11 } pub fn hot(out: &mut u64) { *out = N } pub fn cold(out: &mut u64) { *out = N }";
        let (mut u, slots) = unit("pool_values", src, &["leaf", "hot", "cold"]);
        let [leaf, hot, cold] = slots[..] else { unreachable!() };
        let n = named(&u, "N");
        let mut arena = SymArena::new();
        let mut old = Vec::new();
        call(Class::Program, || {
            for (s, name, origin, k) in [(hot, "hot", jit::origin::IMAGE, ReadKind::ConstValue), (cold, "cold", jit::origin::CACHE, ReadKind::ConstReader)] {
                let owner = symbol(&mut arena, name);
                let at = install(&mut u, leaf, s, origin, jit::tier::O1);
                let cert = reads(k, Subject::Key(KEY)).seal(None).unwrap();
                let e = entry(&cert, TierRank::O1, LoweringMode::Normal);
                let mut bind = u.pool_reload(s, at, e.selection()).unwrap();
                bind.definition(KEY, n);
                bind.bind(&e, &cert, &Answers(&cert, arena.sym(owner)), &arena, owner, |r| (r == owner).then_some(s)).unwrap();
                let mut newer = e.selection();
                newer.object_id = Digest32([19; 32]);
                assert!(u.pool_reload(s, at, newer).is_err());
                assert_eq!(u.pool_selection(s), Some(e.selection()));
                let version = u.fns[s as usize].version;
                assert!(u.pool_write_current(s, version, jit::patch_epoch(), e.selection()));
                old.push((s, at, version, e.selection()));
            }
        });
        assert_eq!(u.const_readers.lock().unwrap().of_const(n), [hot, cold]);
        let epoch = jit::patch_epoch();
        let bad = edit(&mut u, &src.replacen("= 11", "= false", 1));
        assert_eq!(bad.rung, Rung::Refuse, "{:?}", bad.lines);
        assert!(bad.undo.is_none());
        for &(s, at, _, selection) in &old {
            assert_eq!(u.fns[s as usize].code, at);
            assert_eq!(u.pool_selection(s), Some(selection));
        }
        let good = edit(&mut u, &src.replacen("= 11", "= 23", 1));
        assert_eq!(good.rung, Rung::Patch, "{:?}", good.lines);
        for &(s, at, version, selection) in &old {
            assert_ne!(u.fns[s as usize].code, at);
            assert_eq!(u.pool_selection(s), None);
            assert!(!u.pool_write_current(s, version, epoch, selection));
            let addr = call(Class::Program, || u.entry(s));
            let mut value = 0u64;
            // SAFETY: both entries write to this live, exclusive u64.
            unsafe { jit::call_jit(&mut *u, addr, &mut value as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            assert_eq!(value, 23);
        }
        // SAFETY: the undo belongs to this unit's most recent group.
        unsafe { reload::rollback(&mut *u, good.undo.unwrap(), "test") }.unwrap();
        for (s, at, version, selection) in old {
            assert_eq!(u.fns[s as usize].code, at);
            assert_eq!(u.pool_selection(s), Some(selection));
            assert!(!u.pool_write_current(s, version, epoch, selection));
        }
    }

    #[test]
    fn a_const_edit_rebuilds_every_slot_that_reuses_a_value_made_from_it() {
        isolated_test!(a_const_edit_rebuilds_every_slot_that_reuses_a_value_made_from_it);
        let src = "#![no_std]\nconst BASE: u64 = 11; const MID: u64 = BASE; pub fn leaf() {} pub fn first(out: &mut u64) { let v: &'static (u64,) = &(MID,); *out = v.0 } pub fn second(out: &mut u64) { *out = MID }";
        let (mut u, slots) = unit("reused_values", src, &["leaf", "first", "second"]);
        let twin = call(Class::Program, || u.fn_id(jit::FnKey::Plain(slots[1])));
        let users = [slots[1], slots[2], twin];
        fn run(u: &mut Unit, slot: u32) -> u64 {
            let addr = call(Class::Program, || u.entry(slot));
            let mut value = 0u64;
            // SAFETY: each user writes to this live, exclusive u64.
            unsafe { jit::call_jit(u, addr, &mut value as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            value
        }
        assert_eq!(users.map(|s| run(&mut u, s)), [11; 3]);
        let base = named(&u, "BASE");
        for s in users { assert!(u.const_readers.lock().unwrap().of_const(base).contains(&s), "{}", u.fns[s as usize].name()); }
        let out = edit(&mut u, &src.replacen("= 11", "= 23", 1));
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        assert_eq!(users.map(|s| run(&mut u, s)), [23; 3]);
    }

    #[test]
    fn type_const_and_blind_installs_restart() {
        isolated_test!(type_const_and_blind_installs_restart);
        let src = "#![no_std]\nconst N: usize = 2; pub struct A([u8; N]); pub fn leaf() {} pub fn host() {}";
        let (mut u, slots) = unit("pool_type_const", src, &["leaf", "host"]);
        let [leaf, host] = slots[..] else { unreachable!() };
        let changed = src.replace("= 2", "= 3");
        u.hydrate = std::sync::Arc::new(jit::HydrateGate::deferred());
        let waiting = edit(&mut u, &changed);
        assert_eq!(waiting.rung, Rung::Restart);
        assert!(waiting.undo.is_none());
        u.hydrate.mark_ready();
        let fresh = edit(&mut u, &changed);
        assert_eq!(fresh.rung, Rung::Restart, "{:?}", fresh.lines);
        let mut arena = SymArena::new();
        let owner = symbol(&mut arena, "host");
        let at = call(Class::Program, || install(&mut u, leaf, host, jit::origin::IMAGE, jit::tier::O1));
        let n = named(&u, "N");
        let cert = reads(ReadKind::ConstReader, Subject::Key(KEY)).seal(None).unwrap();
        let e = entry(&cert, TierRank::O1, LoweringMode::Normal);
        let missing = edit(&mut u, &src.replace("fn host() {}", "fn host() { let _x = 1; }"));
        assert_eq!(missing.rung, Rung::Restart, "{:?}", missing.lines);
        assert!(missing.lines.join(" ").contains("incomplete"));
        for state in 0..4 {
            call(Class::Program, || {
                let mut bind = u.pool_reload(host, at, e.selection()).unwrap();
                if state == 0 { return; }
                if state >= 2 { bind.type_const(KEY, n); }
                let mut candidate = e;
                if state == 2 { candidate.verdict.rank = TierRank::O2; }
                let result = bind.bind(&candidate, &cert, &Answers(&cert, arena.sym(owner)), &arena, owner, |_| Some(host));
                assert_eq!(result.is_ok(), state == 3);
            });
            let out = edit(&mut u, &changed);
            assert_eq!(out.rung, fresh.rung, "{:?}", out.lines);
            assert!(out.lines.join(" ").contains(if state == 3 { "used in a type" } else { "incomplete" }), "{:?}", out.lines);
            assert_eq!(u.fns[host as usize].code, at);
            assert!(out.undo.is_none());
        }
        let mut blind = reads(ReadKind::ConstValue, Subject::Key(KEY));
        blind.unknown(ReadKind::Source);
        let blind = blind.seal(Some(Digest32([9; 32]))).unwrap();
        call(Class::Program, || {
            let at = install(&mut u, leaf, leaf, jit::origin::CACHE, jit::tier::O1);
            let e = entry(&blind, TierRank::O1, LoweringMode::Normal);
            let owner = symbol(&mut arena, "leaf");
            let mut bind = u.pool_reload(leaf, at, e.selection()).unwrap();
            bind.definition(KEY, n);
            assert!(bind.bind(&e, &blind, &Answers(&blind, arena.sym(owner)), &arena, owner, |_| Some(leaf)).is_err());
        });
        let out = edit(&mut u, &src.replace("fn leaf() {}", "fn leaf() { let _x = 1; }"));
        assert_eq!(out.rung, Rung::Restart, "{:?}", out.lines);
        assert!(out.lines.join(" ").contains("blind"));
    }

    #[test]
    fn hosts_tiers_and_borrowed_twin() {
        isolated_test!(hosts_tiers_and_borrowed_twin);
        use ReadKind::*;
        let names = ["leaf", "unwind", "capture", "summary", "copy", "escape", "guard", "kept", "borrower", "other"];
        let mut src = String::from("#![no_std]\n");
        for name in names { src.push_str(&format!("pub fn {name}() -> u64 {{ 11 }}\n")); }
        let (mut u, slots) = unit("pool_hosts", &src, &names);
        let leaf = slots[0];
        let mut a = SymArena::new();
        let syms: Vec<_> = names.iter().map(|name| symbol(&mut a, name)).collect();
        let twin = call(Class::Program, || {
            let kinds = [Nounwind, Nocapture, IpSummary, InlineCopy, AddressTaken, GuardedTarget, KeptCall];
            for (i, k) in kinds.into_iter().enumerate() {
                let s = slots[i + 1];
                let owner = syms[i + 1];
                let rank = [TierRank::O2, TierRank::O3Baseline, TierRank::O3Pgo][i % 3];
                let tier = if rank == TierRank::O2 { jit::tier::O2 } else { jit::tier::O3 };
                let at = install(&mut u, leaf, s, jit::origin::CACHE, tier);
                let target = a.sym(syms[0]);
                let subject = if k == InlineCopy { Subject::InlineOnly(target) } else { Subject::Code(target) };
                let cert = reads(k, subject).seal(None).unwrap();
                let e = entry(&cert, rank, LoweringMode::Normal);
                u.pool_reload(s, at, e.selection()).unwrap().bind(&e, &cert, &Answers(&cert, a.sym(owner)), &a, owner, |r| slots.get(r.index()).copied()).unwrap();
            }
            assert_eq!(u.copies_of(leaf).as_ref(), &[slots[4]]);
            assert!(u.code.read().unwrap().taken_slots().contains(&leaf));
            let base = slots[8];
            let twin = u.plain_twin(base);
            let owner = a.intern(crate_a(), Node::Plain { base: syms[8] }).unwrap();
            let at = install(&mut u, leaf, twin, jit::origin::IMAGE, jit::tier::O3);
            assert!(u.borrow_twin(base).is_some());
            let cert = reads(InlineCopy, Subject::InlineOnly(a.sym(syms[4]))).seal(None).unwrap();
            let e = entry(&cert, TierRank::O3Pgo, LoweringMode::Plain);
            u.pool_reload(base, at, e.selection()).unwrap().bind(&e, &cert, &Answers(&cert, a.sym(owner)), &a, owner,
                |r| if r == owner { Some(twin) } else { slots.get(r.index()).copied() }).unwrap();
            assert_eq!(u.pool_selection(base), Some(e.selection()));
            twin
        });
        let before: Vec<_> = u.fns.iter().map(|f| f.version).collect();
        let out = edit(&mut u, &src.replacen("11", "25", 1));
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        for &s in slots[1..8].iter().chain([&twin]) {
            assert!(u.fns[s as usize].version > before[s as usize], "missed {}", u.fns[s as usize].name());
        }
        assert_eq!(u.fns[slots[9] as usize].version, before[slots[9] as usize]);
        // SAFETY: this test owns the only live patch group.
        unsafe { reload::rollback(&mut *u, out.undo.unwrap(), "test") }.unwrap();
        let copy = slots[4] as usize;
        let old = u.fns[copy].code;
        let retry = edit(&mut u, &src.replacen("11", "42", 1));
        assert_eq!(retry.rung, Rung::Patch, "{:?}", retry.lines);
        assert_ne!(u.fns[copy].code, old);
    }

    #[derive(PartialEq, Eq)]
    enum Save { Body, Watch, Include, Atomic, Blanket, Graph, Stale, LinkFailure, Excluded, WatchExcluded }

    fn sparse_save(save: Save) {
        use crate::cache::{pool_bind as bind, pool_identity as ident, pool_symbols::DefBytes};
        use crate::codedb::{self, AppRecipe, DemandFront, GraphFacts, MemoryStore, PinnedSources, SealedStore};
        use crate::reload::watch_events::PoolWatch;
        use crate::types::{List, RegionArgsId, TyKind};
        use relax_pool_wire::{FileId16, GenTuple, PoolLease, SelectorV2, SourceFence};
        use relax_types::codedb_types::{CandidateQuery, ImplIndex};
        use std::sync::{Arc, RwLock, atomic::{AtomicBool, Ordering}};
        struct Lease(SelectorV2);
        impl PoolLease for Lease {
            fn selector(&self) -> &SelectorV2 { &self.0 }
        }
        struct Dir(std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let dir = Dir(std::env::temp_dir().join(format!("relax-pool-save-{}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::env::set_var("MAKEPAD_HOME", &dir.0);
        std::env::set_var("RELAX_LIVE_LOG", dir.0.join("live.jsonl"));
        std::env::remove_var("RELAX_DOCK_REVISION");
        let shapes = if save == Save::Atomic { "src/shapes.rs" } else { "shapes.rs" };
        let file = dir.0.join(shapes);
        let sources = file.parent().unwrap();
        std::fs::create_dir_all(sources).unwrap();
        let path = file.to_str().unwrap().to_owned();
        let app = dir.0.join("app.rs").to_str().unwrap().to_owned();
        // A sibling module its cfg excludes. The live watcher's package walk
        // still records it as a source input of the root crate.
        let web = dir.0.join("web.rs").to_str().unwrap().to_owned();
        let excluded = matches!(save, Save::Excluded | Save::WatchExcluded);
        let watched = matches!(save, Save::Watch | Save::Include | Save::Atomic | Save::WatchExcluded);
        let src = r#"#![no_std]
            #[repr(C)] pub struct Cell { pub v: u64, pub low: u64, pub high: u64 }
            pub trait Flag {}
            mod intrinsics_mem {
                extern "relax-intrinsic" {
                    pub fn type_id<T>() -> u64;
                    pub fn type_id_hi<T>() -> u64;
                }
            }
            pub fn leaf(out: &mut Cell) {
                out.v = 11;
                unsafe {
                    out.low = intrinsics_mem::type_id::<Cell>();
                    out.high = intrinsics_mem::type_id_hi::<Cell>();
                }
            }"#;
        // The value comes from a file the body includes, and only that file is saved.
        let include = save == Save::Include;
        let note = dir.0.join("note.bin").to_str().unwrap().to_owned();
        if include { std::fs::write(&note, [11]).unwrap(); }
        // The first demand is then the app's root, so shapes is not crate 0, whose intrinsics are core's.
        let src = if include {
            r#"#![no_std]
                #[repr(C)] pub struct Cell { pub v: u64, pub low: u64, pub high: u64 }
                pub trait Flag {}
                pub fn leaf(out: &mut Cell) { out.v = include_bytes!("note.bin")[0] as u64; }"#.to_owned()
        } else { src.to_owned() };
        let src = if excluded { format!("{src}\n#[cfg(any())] mod web;") } else { src };
        let caller = "#![no_std] pub fn host(out: &mut u64) { *out = 17 } pub fn spare() {}";
        std::fs::write(&path, &src).unwrap();
        std::fs::write(&app, caller).unwrap();
        if excluded { std::fs::write(&web, "pub fn only_on_the_web() {}").unwrap(); }
        // G-ALLOWLIST: a live edit and its rollback persist nothing beside PoolV2 and CodeDB.
        let allowlisted = |phase: &str| {
            // `devhub/`: the hot-reload outbox a live save notifies, no JIT state
            let outside = crate::cache::pool_runtime::persisted_outside_allowlist(&dir.0, &["app.rs", "live.jsonl", shapes, "web.rs", "note.bin", "devhub/"]);
            assert!(outside.is_empty(), "{phase}: persisted outside PoolV2 and CodeDB: {outside:?}");
            let c = crate::jit::jit_obs().snapshot().counters;
            assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0), "{phase}");
        };

        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        session.options.ctfe = crate::options::Ctfe::Off;
        let session = Arc::new(session);
        let mut prog = crate::program::Program::new(&session);
        let cfg = crate::cfg::CfgSet::host(&session, &[]);
        let node = 0x456789abcdef01234567;
        let env = crate::crates::CrateEnv::from_recorded("shapes", node, 23, &[("NAME".into(), "shapes".into())]);
        prog.set_crate_env(crate::preload::crate_key("shapes", &path, &cfg), Arc::new(env));
        prog.load_crate("shapes", &path, 2021, cfg.clone(), vec![]).unwrap();
        prog.load_crate("app", &app, 2021, cfg, vec![(prog.crates[0].name, 0)]).unwrap();
        prog.resolve_imports();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        codedb::settle_declarations(&prog, &tcx);
        let mut facts = GraphFacts { root: 1, ..GraphFacts::default() };
        if excluded { facts.inputs.insert((1, codedb::Input { kind: codedb::InputKind::Source, name: web.clone() })); }
        if save == Save::Atomic {
            facts.inputs.insert((0, codedb::Input { kind: codedb::InputKind::Directory, name: sources.to_str().unwrap().into() }));
        }
        let recipe = AppRecipe::of_program(&prog, &facts).unwrap();
        let mut files = crate::cache::pool_runtime::desktop::witnesses(&recipe).unwrap();
        if save == Save::Atomic {
            // A probe's anchored order need not match the resolved paths.
            let i = files.iter().position(|f| f.path == sources.to_str().unwrap()).unwrap();
            let directory = files.remove(i);
            files.push(directory);
        }
        assert_eq!(files.iter().any(|f| f.path == web && f.role == crate::codedb::probe::FileRole::Source), excluded);
        let mut pinned = PinnedSources::default();
        for f in &files {
            assert!(f.current());
            if matches!(f.role, crate::codedb::probe::FileRole::Source | crate::codedb::probe::FileRole::Include) { pinned.pin(&f.path, &std::fs::read(&f.path).unwrap()); }
        }
        let root = ident::CrateLogicalId(recipe.crates[1].id.logical);
        let revision = ident::CrateRevId(recipe.crates[1].id.revision);
        let seal = ident::Launch { entry: b"host", mode: b"host", allocator: b"", host: b"", std: b"",
            codegen: b"", build_env: b"", feature_flags: 0, profile_flags: 0 }
            .seal(ident::app_key("app", "host", "test"), revision, ident::AbiId(KEY));
        let source = SourceFence { sequence: 1, seal: seal.source_seal };
        let current = Arc::new(RwLock::new(source));
        let store = Arc::new(SealedStore::new(MemoryStore::new(current.clone()), seal, source));
        let anchors = crate::dirs::Anchors::current(&crate::std_dir());
        let find = |name| (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == name).unwrap();
        let identity = |d| {
            let krate = ident::CrateLogicalId(recipe.crates[prog.def(d).krate as usize].id.logical);
            ident::DefPathId::of(&prog, krate, d, &anchors).unwrap()
        };
        let blanket = save == Save::Blanket;
        let body = if blanket { "host" } else { "leaf" };
        let target = find(body);
        let key = identity(if blanket { find("Flag") } else { target }).digest();
        let mut arena = SymArena::new();
        let [sym, spare] = [body, "spare"].map(|name| {
            let d = find(name);
            let owner = recipe.crates[prog.def(d).krate as usize].id.logical;
            let def = DefBytes(identity(d).bytes().into());
            let r = arena.intern(owner, Node::Instance { def, args: vec![] }).unwrap();
            arena.sym(r)
        });
        let hash = |p: &crate::program::Program, t: &crate::tcx::Tcx, cell| {
            let ty = t.tys.intern(TyKind::Adt(cell, List::EMPTY, RegionArgsId::EMPTY));
            crate::stable::type_hash(p, t, ty)
        };
        let expected = hash(&prog, &tcx, find("Cell"));
        codedb::write_generation(&*store, &prog, &tcx, recipe).unwrap();
        // Keep the linked RX text alive. These leaf bodies have no dependencies
        // on the source unit's runtime data, slots or symbol table.
        let mut template = Unit::new(prog, tcx, 0);
        let (old, old_len) = call(Class::Program, || {
            let id = template.fn_id(jit::FnKey::Inst(target, vec![]));
            // SAFETY: this isolated test holds the unit through owner codegen.
            let (code, pc, relocs) = unsafe { jit::compile_fn(&mut *template, id) }.unwrap();
            let old = template.install(id, &code, &relocs, pc, 0).unwrap();
            (old, template.fns[id as usize].code_len)
        });
        jit::jit_obs().reset();
        let mut u = Unit::new_code_only(&session, false);
        let kind = if blanket { ReadKind::TraitImpl } else { ReadKind::Source };
        let proof = if blanket {
            let mut proof = CertBuilder::new();
            proof.read(ReadKind::OwnLowering, Subject::SelfRef, Digest32::ZERO, Fact::legacy(1));
            proof.read(kind, Subject::Key(key), Digest32::ZERO, Fact::Absent);
            proof.seal(None).unwrap()
        } else {
            reads(kind, Subject::Key(key)).seal((save == Save::Graph).then_some(KEY)).unwrap()
        };
        let e = entry(&proof, TierRank::O1, LoweringMode::Normal);
        let index = GenTuple { generation: 1, index_id: FileId16([2; 16]), root_len: 1, root_sha256: KEY };
        let launch = bind::Launch { index, seal, source, root, revision, dispatch_abi: KEY, routes_allocator: false,
            ctors: vec![], main: sym, lang: None };
        let bindings = [(sym, body), (spare, "spare")].into_iter().map(|(sym, name)| bind::Binding {
            sym, family: e.fn_code_key, name: name.into(), prepared: true, forward: None,
        }).collect();
        let boot = bind::Boot { launch, lease: Arc::new(Lease(SelectorV2::new(index, None).unwrap())),
            current: current.clone(), arena, bindings, sharing: Default::default(), storage: Default::default() };
        jit::pool_demand::freeze(&mut u, boot, &relax_pool_wire::NeverCancel).unwrap();
        assert!(u.immutable_dispatch());
        let unused = reads(ReadKind::Source, Subject::Key(KEY)).seal(None).unwrap();
        for (symbol, proof, at) in [(sym, proof, old), (spare, unused, u.hydrate_fail_stub)] {
            let entry = entry(&proof, TierRank::O1, LoweringMode::Normal);
            let mut object = bind::Object::new(entry, proof, 0, Default::default()).unwrap();
            object.digest = KEY;
            let object = Arc::new(object);
            let env = Answers(&object.proof, symbol);
            assert!(call(Class::Program, || bind::Bridge::publish(&mut u, symbol, 0, object.clone(), &env, |u, id| {
                let f = &mut u.fns[id as usize];
                f.code = at;
                if id == 0 { f.code_len = old_len; }
                f.set_compiled(true);
                f.version += 1;
                jit::SlotWord::of(&u.slots, id).store(at, Ordering::Release);
            })));
        }
        // SAFETY: the isolated test owns the only live runtime.
        unsafe { jit::set_runtime_unit(&mut *u); }
        let execute = |u: &mut Unit| {
            let addr = call(Class::Program, || u.entry(0));
            let mut value = [0u64; 3];
            // SAFETY: leaf receives one exclusive repr(C) Cell. The host
            // fixture only accesses the first word of the same buffer.
            unsafe { jit::call_jit(u, addr, value.as_mut_ptr() as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            if !blanket && !include { assert_eq!(u128::from(value[1]) | (u128::from(value[2]) << 64), expected); }
            value[0]
        };
        assert_eq!(execute(&mut u), if blanket { 17 } else { 11 });
        assert_eq!(jit::jit_obs().snapshot().counters.frontend_starts, 0);
        let next = if blanket { format!("{src} impl<T> Flag for T {{}}") } else { src.replace("11", "23") };
        let files = Arc::new(files);
        let gate = u.hydrate.clone();
        let timeout = std::time::Duration::from_secs(3);
        struct Watching;
        impl Drop for Watching {
            fn drop(&mut self) {
                let pending = crate::run_threads::end_all(std::time::Duration::from_secs(3));
                assert!(pending.is_empty(), "{pending:?}");
                crate::run_threads::begin_run();
            }
        }
        let web_next = "pub fn only_on_the_web() -> u32 { 2 }";
        let observed = if watched {
            jit::relax_first_present();
            let watch = PoolWatch::arm(files.iter().map(|f| f.path.clone()).collect()).unwrap();
            let (urgent, request) = std::sync::mpsc::channel();
            gate.set_on_urgent(Box::new(move || urgent.send(()).unwrap()));
            let (sent, received) = std::sync::mpsc::channel();
            reload::watch_events::SAVED.set(sent).unwrap();
            gate.set_sources_pinned();
            let running = Watching;
            // SAFETY: Watching joins the run thread before the pinned unit can drop.
            unsafe { watch.start_live(files.clone(), gate.clone(), (&mut *u as *mut Unit) as usize) }.unwrap();
            if save == Save::Atomic {
                let tmp = sources.join("save.tmp");
                std::fs::write(&tmp, &next).unwrap();
                std::fs::rename(tmp, &path).unwrap();
            } else if excluded { std::fs::write(&web, web_next).unwrap(); } else if include { std::fs::write(&note, [23]).unwrap(); } else { std::fs::write(&path, &next).unwrap(); }
            request.recv_timeout(timeout).expect("first save did not request hydration");
            Some((running, received))
        } else {
            std::fs::write(&path, &next).unwrap();
            if excluded { std::fs::write(&web, web_next).unwrap(); }
            let dirty: Vec<_> = (0..files.len()).filter(|&i| !files[i].current()).collect();
            assert_eq!(dirty.len(), 1 + excluded as usize);
            gate.request_edit(PoolWatch::source_edits(&files, &dirty).unwrap());
            None
        };
        let first = match save { Save::WatchExcluded => web_next.as_bytes(), Save::Include => &[23][..], _ => next.as_bytes() };
        assert_eq!(gate.edits()[0].1.as_ref(), first);
        assert_eq!(gate.edits().iter().any(|(p, _)| *p == web), excluded);
        let front = DemandFront::open(store, &session, Arc::default()).unwrap().with_pinned(Arc::new(pinned)).unwrap();
        // The excluded file has no CodeDB instance. Staging never fails the gate for it.
        let stage = gate.stage_codedb_demand(&front, &AtomicBool::new(false)).unwrap();
        assert!(gate.failure_message().is_none());
        assert!(!stage.program().file_paths.contains(&web));
        // The includer is not in the first demand: its running text comes with the patch.
        if include { assert!(!stage.program().file_paths.contains(&path)); }
        if !include && save != Save::WatchExcluded {
            assert_eq!(stage.program().crates.len(), 1);
            assert_eq!(stage.program().crates[0].node(), Some(node));
        }
        if save == Save::Excluded {
            // A landing can move the excluded file again while the restore runs.
            let restored = || crate::cache::pool_runtime::desktop::check_restore_inputs(&files, gate.edits(), &front);
            std::fs::write(&web, "pub fn only_on_the_web() -> u32 { 4 }").unwrap();
            restored().unwrap();
            std::fs::write(&app, caller.replace("17", "31")).unwrap();
            assert!(restored().unwrap_err().contains("app.rs changed during CodeDB restore"));
            std::fs::write(&app, caller).unwrap();
            restored().unwrap();
        }
        if save == Save::Stale {
            std::fs::write(&app, caller.replace("17", "31")).unwrap();
            assert!(files.iter().any(|f| f.path == app && !f.current()));
            current.write().unwrap().sequence += 1;
        }
        let cache = watched.then(|| crate::cache::Cache::open_pool_only(&stage).unwrap());
        // SAFETY: owner access is exclusive and the unit stays pinned.
        let attach = unsafe { Unit::attach_pool_front_with_cache(&mut *u, stage, cache, |_| {}) };
        if save == Save::Stale {
            assert!(attach.unwrap_err().contains("source changed"));
            assert!(u.prog.crates.is_empty());
            assert!(!gate.is_ready());
            assert_eq!(jit::SlotWord::of(&u.slots, 0).load(Ordering::Acquire), old);
            assert_eq!(execute(&mut u), 11);
            let obs = jit::jit_obs().snapshot();
            eprint!("{}", obs.format("G3e"));
            assert_eq!(obs.counters.frontend_completions, 0);
            assert_eq!(obs.counters.slots_bound, 0);
            return;
        }
        attach.unwrap();
        if let Some((running, received)) = observed {
            let (rung, lines) = received.recv_timeout(timeout).expect("no live transaction");
            assert_eq!(rung, Rung::Patch, "{lines:?}");
            if excluded {
                // Nothing the app runs read the saved file: no restart, no source revision.
                assert_eq!(lines, ["no loaded source items changed"]);
                assert_eq!(*current.read().unwrap(), source);
                assert_eq!(execute(&mut u), 11);
                // A mixed save patches the hydrated root and leaves the excluded file out.
                std::fs::write(&web, "pub fn only_on_the_web() -> u32 { 3 }").unwrap();
                std::fs::write(&app, caller.replace("17", "31")).unwrap();
                let (rung, lines) = received.recv_timeout(timeout).expect("mixed save lost after hydration");
                assert_eq!(rung, Rung::Patch, "{lines:?}");
                assert_eq!(current.read().unwrap().sequence, source.sequence + 1);
                drop(running);
                assert!(reload::restart_pending().is_empty());
                assert!(!u.prog.file_paths.contains(&web));
                assert_eq!(execute(&mut u), 11);
                allowlisted("excluded-watch");
                return;
            }
            if include { std::fs::write(&note, [122]).unwrap(); } else { std::fs::write(&path, next.replace("23", "122")).unwrap(); }
            let (rung, lines) = received.recv_timeout(timeout).expect("second save lost during handoff");
            assert_eq!(rung, Rung::Patch, "{lines:?}");
            drop(running);
            assert!(reload::restart_pending().is_empty());
            assert_eq!(current.read().unwrap().sequence, source.sequence + 2);
            assert_eq!(execute(&mut u), 122);
            assert_eq!(hash(&u.prog, &u.tcx, named(&u, "Cell")), expected);
            assert!(matches!(jit::settle_rebuild::run(&mut *u, false), jit::settle_rebuild::Outcome::Done));
            jit::jit_obs().record_memory(jit::MemoryObs::sample());
            let obs = jit::jit_obs().snapshot();
            eprintln!("type_id={expected:032x} {}", obs.format("G4-two-saves"));
            assert!(obs.memory.mem_valid && obs.memory.exec_rss.is_some_and(|n| n > 0));
            assert!(obs.memory.compiler_arena_rss.is_some_and(|n| n < 200 << 20));
            assert_eq!((obs.counters.legacy_reads, obs.counters.legacy_mappings, obs.counters.legacy_writes), (0, 0, 0));
            allowlisted("G4-two-saves");
            return;
        }
        let type_id = |u: &Unit| hash(&u.prog, &u.tcx, named(u, "Cell"));
        assert_eq!(type_id(&u), expected);
        let query = CandidateQuery { index: ImplIndex::Trait(named(&u, "Flag")), view: None };
        let before = u.tcx.candidate_universe().unwrap();
        assert!(u.tcx.impl_candidates(&u.prog, query).unwrap().is_empty());
        if save == Save::Body {
            let refused = edit(&mut u, &src.replace("11", "false"));
            assert_eq!(refused.rung, Rung::Refuse, "{:?}", refused.lines);
            assert!(refused.undo.is_none());
            assert_eq!(*current.read().unwrap(), source);
            assert_eq!(u.fns[0].patch_gen(), 0);
            assert_eq!(u.fns[0].version, 1);
            assert_eq!(jit::SlotWord::of(&u.slots, 0).load(Ordering::Acquire), old);
            assert_eq!(execute(&mut u), 11);
        }
        if excluded {
            // A later save of the excluded file adds nothing to the running program.
            let loaded = u.prog.file_paths.len();
            assert_eq!(jit::demand_test_file(&mut u, &web), None);
            assert_eq!(u.prog.file_paths.len(), loaded);
        }
        if save == Save::LinkFailure {
            // Exhaust the immutable install's semantic version after attach.
            call(Class::Program, || u.fns[0].version = u32::MAX);
            let out = edit(&mut u, &next);
            assert_eq!(out.rung, Rung::Restart, "{:?}", out.lines);
            assert!(out.lines.join(" ").contains("link error"), "{:?}", out.lines);
            assert!(out.undo.is_none());
            assert_eq!(*current.read().unwrap(), source);
            assert_eq!(u.fns[0].patch_gen(), 0);
            assert_eq!(u.fns[0].version, u32::MAX);
            assert_eq!(jit::SlotWord::of(&u.slots, 0).load(Ordering::Acquire), old);
            assert_eq!(execute(&mut u), 11);
            return;
        }
        let out = edit(&mut u, &next);
        if save == Save::Graph {
            assert_eq!(out.rung, Rung::Restart, "{:?}", out.lines);
            assert!(out.lines.join(" ").contains("blind"));
            assert_eq!(*current.read().unwrap(), source);
            assert_eq!(execute(&mut u), 11);
            return;
        }
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        assert_eq!(u.fns[0].patch_gen(), 1);
        assert_eq!(current.read().unwrap().sequence, source.sequence + 1);
        assert_ne!(u.fns[0].code, old);
        assert_eq!(execute(&mut u), if blanket { 17 } else { 23 });
        assert_eq!(type_id(&u), expected);
        assert_eq!(u.fns[1].version, 1);
        if blanket {
            assert!(u.tcx.candidate_universe().unwrap().declarations > before.declarations);
            let candidates = u.tcx.impl_candidates(&u.prog, query).unwrap();
            assert_eq!(candidates.len(), 1);
            assert!(candidates[0].is_blanket(&u.tcx.tys));
        }
        let obs = jit::jit_obs().snapshot();
        eprintln!("type_id={expected:032x} {}", obs.format(if blanket { "G3d" } else { "G3c" }));
        let c = obs.counters;
        assert_eq!((c.frontend_starts, c.genuine_misses, c.dep_records_materialized), (1, 0, 1));
        assert!(c.crates_deserialized <= 15 && c.files_parsed <= 4 && c.keys_decoded <= 64 && c.slots_bound <= 64);
        assert!(c.codedb_phys_bytes <= 6 * 1024 * 1024);
        assert_eq!((c.legacy_reads, c.legacy_mappings, c.legacy_writes), (0, 0, 0));
        if blanket {
            // SAFETY: undo belongs to this unit's only patch.
            unsafe { reload::rollback(&mut *u, out.undo.unwrap(), "test") }.unwrap();
            assert!(u.tcx.impl_candidates(&u.prog, query).unwrap().is_empty());
            assert_eq!(jit::SlotWord::of(&u.slots, 0).load(Ordering::Acquire), old);
        }
        allowlisted(if blanket { "G3d" } else { "G3c" });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn sparse_pool_watch_first_and_second_save() {
        isolated_test!(sparse_pool_watch_first_and_second_save);
        sparse_save(Save::Watch);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn sparse_pool_watch_patches_a_saved_include() {
        isolated_test!(sparse_pool_watch_patches_a_saved_include);
        sparse_save(Save::Include);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn sparse_pool_watch_first_save_replaces_a_file_in_a_watched_directory() {
        isolated_test!(sparse_pool_watch_first_save_replaces_a_file_in_a_watched_directory);
        sparse_save(Save::Atomic);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    fn sparse_pool_watch_ignores_a_cfg_excluded_save() {
        isolated_test!(sparse_pool_watch_ignores_a_cfg_excluded_save);
        sparse_save(Save::WatchExcluded);
    }

    #[test]
    fn sparse_save_hydrates_past_a_cfg_excluded_file() {
        isolated_test!(sparse_save_hydrates_past_a_cfg_excluded_file);
        sparse_save(Save::Excluded);
    }

    #[test]
    fn sparse_first_save_and_refusal() {
        isolated_test!(sparse_first_save_and_refusal);
        sparse_save(Save::Body);
    }

    #[test]
    fn sparse_blanket_invalidates_caller() {
        isolated_test!(sparse_blanket_invalidates_caller);
        sparse_save(Save::Blanket);
    }

    #[test]
    fn sparse_graph_coverage_restarts() {
        isolated_test!(sparse_graph_coverage_restarts);
        sparse_save(Save::Graph);
    }

    #[test]
    fn sparse_stale_attach_keeps_running_body() {
        isolated_test!(sparse_stale_attach_keeps_running_body);
        sparse_save(Save::Stale);
    }

    #[test]
    fn sparse_failed_link_reverts_source() {
        isolated_test!(sparse_failed_link_reverts_source);
        sparse_save(Save::LinkFailure);
    }

    #[test]
    fn first_edit_consumes_closed_install_log() {
        isolated_test!(first_edit_consumes_closed_install_log);
        use crate::cache::{pool_bind as bind, pool_identity as ident, pool_symbols::DefBytes};
        use relax_pool_wire::{FileId16, GenTuple, PoolLease, SelectorV2, SourceFence};
        use std::sync::{Arc, RwLock};
        struct Lease(SelectorV2);
        impl PoolLease for Lease {
            fn selector(&self) -> &SelectorV2 { &self.0 }
        }

        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.live = true;
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let session = Arc::new(session);
        let src = "#![no_std]\npub fn leaf() {} pub fn host() {}";
        let mut prog = crate::program::Program::new(&session);
        prog.sources = Arc::new(prog.sources.overlay("src/lib.rs", Arc::from(src.as_bytes())));
        prog.load_crate("linked", "src/lib.rs", 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let anchors = crate::dirs::Anchors::current("");
        let root = ident::CrateLogicalId(KEY);
        let mut arena = SymArena::new();
        let defs: Vec<_> = (0..prog.defs.len() as u32).map(DefId).collect();
        let [host, leaf] = ["host", "leaf"].map(|name| {
            let d = *defs.iter().find(|&&d| prog.name(d) == name).unwrap();
            let def = DefBytes(ident::DefPathId::of(&prog, root, d, &anchors).unwrap().bytes().into());
            let r = arena.intern(KEY, Node::Instance { def, args: vec![] }).unwrap();
            arena.sym(r)
        });
        let proof = reads(ReadKind::IpSummary, Subject::InlineOnly(leaf)).seal(None).unwrap();
        let e = entry(&proof, TierRank::O1, LoweringMode::Normal);
        let index = GenTuple { generation: 1, index_id: FileId16([2; 16]), root_len: 1, root_sha256: KEY };
        let revision = ident::CrateRevId(KEY);
        let seal = ident::Launch { entry: b"host", mode: b"host", allocator: b"", host: b"", std: b"",
            codegen: b"", build_env: b"", feature_flags: 0, profile_flags: 0 }
            .seal(ident::app_key("linked", "host", "test"), revision, ident::AbiId(KEY));
        let source = SourceFence { sequence: 1, seal: seal.source_seal };
        let launch = bind::Launch { index, seal, source, root, revision, dispatch_abi: KEY, routes_allocator: false,
            ctors: vec![], main: host, lang: None };
        let bindings = [(host, "host"), (leaf, "leaf")].into_iter().map(|(sym, name)| bind::Binding {
            sym, family: e.fn_code_key, name: name.into(), prepared: true, forward: None,
        }).collect();
        let mut u = Unit::new_code_only(&session, false);
        let boot = bind::Boot { launch: launch.clone(), lease: Arc::new(Lease(SelectorV2::new(index, None).unwrap())),
            current: Arc::new(RwLock::new(source)), arena, bindings, sharing: Default::default(), storage: Default::default() };
        let bridge = bind::Bridge::freeze(&mut u, boot).unwrap();
        let mut object = bind::Object::new(e, proof, 0, Default::default()).unwrap();
        object.digest = KEY;
        let object = Arc::new(object);
        let env = Answers(&object.proof, host);
        assert!(call(Class::Program, || bind::Bridge::publish(&mut u, host, 0, object.clone(), &env, |u, id| {
            // A non-callable marker for the body the edit must replace.
            let f = &mut u.fns[id as usize];
            f.code = u.hydrate_fail_stub;
            f.set_compiled(true);
            f.version += 1;
            jit::SlotWord::of(&u.slots, id).store(f.code, std::sync::atomic::Ordering::Release);
        })));
        let ids = bind::FrontIds { launch, crates: vec![root], defs, anchors, files: Default::default() };
        let stage = Unit::stage_pool_front(&u.hydrate, prog, tcx, 0, vec![], ids).unwrap();
        // SAFETY: this test pins the running unit and exclusively owns its front.
        unsafe {
            Unit::attach_pool_front(&mut *u, stage, |_| {}).unwrap();
            jit::set_runtime_unit(&mut *u);
        }
        assert!(u.cache.is_none());
        let old = bridge.installed(0).unwrap().code;
        let out = edit(&mut u, &src.replace("leaf() {}", "leaf() { let _x = 1; }"));
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        assert_ne!(u.fns[0].code, old);
        assert_eq!(u.fact_deps.ip_summary_of(0), &[1]);
    }

    #[test]
    fn slotless_input_and_coarse_readers() {
        isolated_test!(slotless_input_and_coarse_readers);
        use ReadKind::*;
        let names = ["leaf", "copied", "file", "interface", "allocator", "folded"];
        let mut src = String::from("#![no_std]\nconst N: u64 = 11; pub fn input() -> u64 { 11 }\n");
        for name in names { src.push_str(&format!("pub fn {name}() -> u64 {{ 11 }}\n")); }
        let (mut u, slots) = unit("pool_inputs", &src, &names);
        let mut a = SymArena::new();
        let symbol_id = symbol(&mut a, "input");
        let sym = a.sym(symbol_id);
        let d = named(&u, "input");
        let n = named(&u, "N");
        let file = u.prog.def(d).file;
        let krate = u.prog.def(d).krate;
        call(Class::Program, || {
            for (i, k) in [InlineCopy, CoarseFile, CoarseInterface, Allocator, FoldedLoad].into_iter().enumerate() {
                let s = slots[i + 1];
                let owner = symbol(&mut a, names[i + 1]);
                let at = install(&mut u, slots[0], s, jit::origin::CACHE, jit::tier::O1);
                let subject = if k == InlineCopy { Subject::InlineOnly(sym) } else { Subject::Key(KEY) };
                let cert = reads(k, subject).seal(None).unwrap();
                let e = entry(&cert, TierRank::O1, LoweringMode::Normal);
                let mut bind = u.pool_reload(s, at, e.selection()).unwrap();
                match k {
                    InlineCopy => bind.definition(sym, d),
                    CoarseFile => bind.file(KEY, file),
                    CoarseInterface => bind.interface(KEY, krate),
                    Allocator => bind.definition(KEY, d),
                    FoldedLoad => bind.definition(KEY, n),
                    _ => unreachable!(),
                }
                bind.bind(&e, &cert, &Answers(&cert, a.sym(owner)), &a, owner, |r| (r == owner).then_some(s)).unwrap();
            }
        });
        let changed = src.replace("input() -> u64 { 11 }", "input() -> u64 { 12 }");
        let out = edit(&mut u, &changed);
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        for &s in &slots[1..5] { assert!(u.pool_selection(s).is_none(), "missed {}", u.fns[s as usize].name()); }
        assert!(u.pool_selection(slots[5]).is_some());
        let out = edit(&mut u, &changed.replace("= 11", "= 13"));
        assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
        assert!(u.pool_selection(slots[5]).is_none());
    }

    #[test]
    fn restored_vtable_blocks_layout_change() {
        isolated_test!(restored_vtable_blocks_layout_change);
        use crate::types::{List, RegionArgsId, RegionId, TyKind};
        let src = "#![no_std]\npub struct Cell { pub n: u32 } pub trait Probe {} impl Probe for Cell {} pub fn leaf() {}";
        let (mut u, slots) = unit("pool_vtable", src, &["leaf"]);
        let leaf = slots[0];
        let mut a = SymArena::new();
        let owner = symbol(&mut a, "leaf");
        let (addr, ty, dy) = call(Class::Program, || {
            let ty = u.tcx.tys.intern(TyKind::Adt(named(&u, "Cell"), List::EMPTY, RegionArgsId::EMPTY));
            let dy = u.tcx.tys.intern(TyKind::Dyn(named(&u, "Probe"), List::EMPTY, List::EMPTY, RegionArgsId::EMPTY, RegionId::ERASED, 0, List::EMPTY));
            let addr = u.vtable(ty, dy).unwrap();
            (addr, ty, dy)
        });
        let changed = src.replace("n: u32", "n: u64");
        let fresh = edit(&mut u, &changed);
        assert_eq!(fresh.rung, Rung::Restart, "{:?}", fresh.lines);
        let at = call(Class::Program, || {
            u.vtables.clear();
            let at = install(&mut u, leaf, leaf, jit::origin::IMAGE, jit::tier::O1);
            let cert = reads(ReadKind::VtableMaker, Subject::Key(KEY)).seal(None).unwrap();
            let e = entry(&cert, TierRank::O1, LoweringMode::Normal);
            let mut bind = u.pool_reload(leaf, at, e.selection()).unwrap();
            bind.vtable(KEY, addr, ty, dy);
            bind.bind(&e, &cert, &Answers(&cert, a.sym(owner)), &a, owner, |_| Some(leaf)).unwrap();
            at
        });
        assert!(u.vtables.snapshot().is_empty());
        assert_eq!(u.vtable_makers.lock().unwrap()[&addr], [leaf]);
        let out = edit(&mut u, &changed);
        assert_eq!(out.rung, fresh.rung, "{:?}", out.lines);
        assert!(out.lines.join(" ").contains("trait objects"), "{:?}", out.lines);
        assert_eq!(u.fns[leaf as usize].code, at);
        assert!(out.undo.is_none());
    }
}
