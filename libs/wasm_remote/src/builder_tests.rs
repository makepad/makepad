//! Builds that only pretend: the builder's one build at a time, its cooldown and its progress.

use super::*;
use crate::{bundle::{BundleStatus, BundleStore}, pack::{pack_mtwb, stage_bundle, PackInput}, tests::SPEC};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A driver with no process behind it: it waits for the test's go, and ends as the test says.
struct Mock { builds: AtomicUsize, fails: AtomicUsize, go: Mutex<mpsc::Receiver<()>>, workspace: PathBuf }

impl WasmCompileDriver for Mock {
    fn workspace(&self) -> Option<PathBuf> { Some(self.workspace.clone()) }
    fn preflight(&self) -> Result<PreflightResult, (NotReadyReason, String)> {
        Ok(PreflightResult { workspace_root: self.workspace.clone(), toolchain: ToolchainMode::PrebuiltStd { sysroot: "/nowhere".into() } })
    }
    fn build(&self, _: &PreflightResult, _: PackProfile, cache_dir: &Path, fingerprint: Option<&str>, _: &BuildStop, step: &mut dyn FnMut(BuildStep)) -> Result<[u8; 32], String> {
        let build = self.builds.fetch_add(1, Ordering::SeqCst) + 1;
        self.go.lock().unwrap().recv().map_err(|_| "the test ended".to_owned())?;
        step(BuildStep { phase: BuildPhase::Compiling, percent: 40, compiled: 70, total: 185, current: "/Users/someone/evil".into() });
        step(BuildStep { phase: BuildPhase::Packing, percent: 88, compiled: 185, total: 185, current: String::new() });
        let mut bundle = pack_mtwb(&SPEC, &PackInput { host_js: format!("// build {build}").into_bytes(), wasm: b"\0asm\x01\0\0\0".to_vec(), fonts: vec![("makepad_widgets/resources/a.ttf".into(), vec![3; 400])],
            assets: vec![("makepad_widgets/resources/icons/a.svg".into(), b"<svg/>".to_vec())],
            build_id: format!("mock-{build}") }, PackProfile::OnDemand)?;
        bundle.manifest.source_fingerprint = fingerprint.map(str::to_owned);
        let staged = stage_bundle(&SPEC, cache_dir, &bundle).map_err(|e| e.to_string())?;
        // A build that fails here leaves its staged files to be dropped, and the old bundle whole.
        if self.fails.load(Ordering::SeqCst) != 0 { return Err("error[E0432]: unresolved import\n --> /Users/someone/src/lib.rs:3:5".into()) }
        staged.commit().map_err(|e| e.to_string())?;
        Ok(bundle.manifest.sha256)
    }
}

#[test]
fn one_build_serves_every_browser_and_a_failed_update_keeps_the_old_bundle() {
    let dir = std::env::temp_dir().join(format!("wasm-remote-builder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let source = dir.join("ws/platform/src/os/web/web.js");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"runtime").unwrap();
    let ((go, wait), (ended, end)) = (mpsc::channel(), mpsc::channel());
    let mock = Arc::new(Mock { builds: AtomicUsize::new(0), fails: AtomicUsize::new(0), go: Mutex::new(wait), workspace: dir.join("ws") });
    let told = Arc::new(Mutex::new(Vec::new()));
    let wake = { let told = told.clone(); Arc::new(move |event: BuildEvent| match event {
        BuildEvent::Progress(progress) => told.lock().unwrap().push(progress),
        _ => { let _ = ended.send(()); }
    }) };
    let finish = || { go.send(()).unwrap(); end.recv_timeout(Duration::from_secs(20)).expect("the build ends"); };
    let cache = dir.join("cache");
    let builder = BundleBuilder::new(&SPEC, cache.clone(), wake, mock.clone(), true);
    let mut store = BundleStore::with_dirs(&SPEC, vec![cache.clone()]);
    let ids: Vec<u64> = std::thread::scope(|scope| {
        let callers: Vec<_> = (0..5).map(|_| scope.spawn(|| match builder.ensure_building(BuildTrigger::Visitor, PackProfile::OnDemand) {
            BuildState::Building(progress) => progress.build_id, other => panic!("{other:?}") })).collect();
        callers.into_iter().map(|caller| caller.join().unwrap()).collect()
    });
    assert_eq!(ids, [1; 5], "five callers, one build");
    finish();
    let expected = builder.expected_fingerprint().expect("a checkout has a fingerprint");
    let BundleStatus::Ready(first) = store.status_checked(Some(&expected)) else { panic!("the build is current") };
    assert_eq!(mock.builds.load(Ordering::SeqCst), 1);
    assert!(matches!(builder.ensure_building_for_fingerprint(BuildTrigger::Visitor, PackProfile::OnDemand, Some(expected)), BuildState::Ready { .. }), "a current bundle is not built again");

    // An edit: the bundle is stale and still served, and the update that fails takes nothing away.
    std::fs::write(&source, b"runtime, edited").unwrap();
    builder.recheck_sources();
    let edited = builder.expected_fingerprint();
    assert!(matches!(store.status_checked(edited.as_deref()), BundleStatus::Stale { bundle, .. } if bundle.manifest == first.manifest));
    mock.fails.store(1, Ordering::SeqCst);
    let stale = |now| builder.ensure_at(BuildTrigger::StaleRebuild, PackProfile::OnDemand, edited.clone(), now);
    assert!(matches!(stale(Instant::now()), BuildState::Building(progress) if progress.updating && progress.build_id == 2));
    finish();
    let BuildState::Failed { failed_at, ref local_error, .. } = builder.snapshot() else { panic!("the update failed") };
    assert!(local_error.contains("/Users/someone"), "the host keeps the whole diagnostic");
    assert!(matches!(store.status_checked(edited.as_deref()), BundleStatus::Stale { bundle, .. } if bundle.manifest == first.manifest));
    assert!(matches!(stale(failed_at + BUILD_FAILURE_COOLDOWN - Duration::from_millis(1)), BuildState::Failed { .. }), "the same sources wait out the cooldown");
    // A save after the failure: no cooldown, only the gap that keeps quick saves from a run of builds.
    let saved = |now| builder.ensure_at(BuildTrigger::StaleRebuild, PackProfile::OnDemand, Some("f".repeat(64)), now);
    assert!(matches!(saved(failed_at + STALE_RETRY_MIN_GAP - Duration::from_millis(1)), BuildState::Failed { .. }), "a save right after the failure starts nothing");
    assert!(matches!(saved(failed_at + STALE_RETRY_MIN_GAP), BuildState::Building(progress) if progress.build_id == 3), "changed sources are built without waiting");
    finish();
    let BuildState::Failed { failed_at, .. } = builder.snapshot() else { panic!("the retry failed") };
    mock.fails.store(0, Ordering::SeqCst);
    assert!(matches!(stale(failed_at + BUILD_FAILURE_COOLDOWN), BuildState::Building(_)));
    finish();
    assert!(matches!(store.status_checked(edited.as_deref()), BundleStatus::Ready(bundle) if bundle.manifest != first.manifest));

    let told = told.lock().unwrap();
    assert_eq!(told[..3].iter().map(|p| (p.phase, p.percent)).collect::<Vec<_>>(), [(BuildPhase::Preparing, 1), (BuildPhase::Compiling, 40), (BuildPhase::Packing, 88)]);
    for progress in told.iter() {
        let json = progress.to_value().to_json();
        assert!(!json.contains("/Users") && !json.contains("evil"), "no path of the host's reaches a page: {json}");
    }
    drop(builder);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn parses_relax_cold_and_incremental_progress() {
    let initial = || BuildStep { phase: BuildPhase::Compiling, percent: 5, compiled: 0, total: 0, current: "wasm-workspace".into() };
    let start = Instant::now();
    let run = |events: &[&str], updating, previous_build| {
        let mut step = initial();
        let mut progress = BuildProgress::begin(1, updating);
        let mut throttle = ProgressThrottle::default();
        let mut labels = Vec::new();
        for (i, event) in events.iter().enumerate() {
            let last = progress.percent;
            assert!(step.relax_line(&format!("wasm-aot {event}"), RelaxExpect { previous_build, closure: CLOSURE_SEED }), "{event}");
            assert!(step.percent >= last && step.percent < 82, "{event}");
            assert_eq!(step.current, sanitize_step(&step.current));
            assert!(progress.advance(step.clone(), start, start + BUILD_PROGRESS_MIN_INTERVAL * i as u32, &mut throttle));
            assert_eq!(progress.detail, progress.words());
            assert_eq!(progress.detail.starts_with("Updating"), updating);
            for jargon in ["lowering", "inlining", "replaying", "checking-cache", "emitting", "validating", "wasm-"] {
                assert!(!progress.detail.contains(jargon), "{}", progress.detail);
            }
            labels.push(progress.detail.clone());
        }
        (step, labels.join(" "))
    };
    let (cold, labels) = run(&["workspace", "loading", "crates 120 250", "resolve", "check", "exports", "start",
        "discover", "functions 4096", "functions 128000", "functions 600000", "closure", "retire",
        "optimize 1 270000 600000", "optimize 2 500 1000", "optimized", "assemble", "calls 1", "calls 2", "calls 3", "abi",
        "link 4096 8000", "data", "place", "emit", "cache publish"], false, false);
    assert_eq!(cold.percent, 81);
    for label in ["Loading crates (120 / 250)", "Compiling WebAssembly (128,000 functions)", "600,000 functions",
        "Optimizing functions (round 1)", "Optimizing functions (round 2)", "Linking WebAssembly (4,096 / 8,000)", "Writing WebAssembly"] {
        assert!(labels.contains(label), "{labels}");
    }
    assert!(!labels.contains('%'), "only the bar says how far: {labels}");
    let (mut warm, labels) = run(&["workspace", "crates 70 194", "resolve", "check", "exports", "start", "cache read", "cache integrity", "cache configuration", "cache key", "cache inputs",
        "cache inline", "reuse 73456", "cache bodies", "calls 1", "calls 2", "calls 3", "cache abi", "cached-link 4096 73456", "cache data", "cache place", "cache emit"], true, true);
    assert_eq!(warm.percent, 80);
    assert!(labels.contains("Reusing cached code (73,456 functions)") && !labels.contains("Recompiling"));
    let (_, edit) = run(&["start", "cache inputs", "cache edit", "cache references", "cache inline", "reuse 32000",
        "cache bodies", "calls 1", "calls 2", "calls 3", "cache abi", "cached-link 4096 73456", "cache data", "cache place", "cache emit"], true, true);
    assert!(edit.contains("Recompiling changed functions") && edit.contains("Reusing cached code"));
    let (fallback, labels) = run(&["crates 100 194", "resolve", "check", "exports", "start", "cache inputs", "discover",
        "functions 264000"], false, true);
    assert_eq!(fallback.percent, 45);
    assert!(labels.contains("264,000 functions") && !labels.contains("Reusing"));
    let warm_expect = RelaxExpect { previous_build: true, closure: CLOSURE_SEED };
    let before = warm.clone();
    for line in ["wasm-aot private/path", "wasm-aot functions 2 extra", "wasm-aot inline bad", "diagnostic", "wasm-aot functions 4294967296",
        "wasm-aot crates 3 2", "wasm-aot optimize 0 1 2", "wasm-aot optimize 1 2 0", "wasm-aot link 1 2 private/path", "wasm-aot reuse private"] {
        assert!(!warm.relax_line(line, warm_expect));
        assert_eq!(warm, before);
    }
    // A rejected cache witness falls through to ordinary discovery.
    assert!(warm.relax_line("wasm-aot functions 4096", warm_expect));
    assert_eq!((warm.percent, warm.compiled), (80, 4096));
    assert!(!warm.relax_line("wasm-aot functions 4096", warm_expect));
}

#[test]
fn relax_sub_steps_pack_steps_and_closure_estimate_only_move_forward() {
    let walk = |events: &[&str], closure: u32| {
        let mut step = BuildStep { phase: BuildPhase::Compiling, percent: 5, compiled: 0, total: 0, current: "wasm-workspace".into() };
        events.iter().map(|event| {
            assert!(step.relax_line(&format!("wasm-aot {event}"), RelaxExpect { previous_build: false, closure }), "{event}");
            step.percent
        }).collect::<Vec<_>>()
    };
    let cold = ["discover", "functions 200000", "functions 400000", "closure", "optimize 1 0 400000", "optimize 1 400000 400000",
        "optimize 2 400000 400000", "loops 0 9000", "loops 4500 9000", "loops 9000 9000", "loops", "optimized", "snapshot 200000 400000",
        "assemble", "assemble 400000 400000", "calls 1 0 1000", "calls 1 500 1000", "calls 2", "calls 3 1000 1000", "abi", "link 0 8000",
        "link 8000 8000", "data", "place", "emit", "cache publish"];
    let seen = walk(&cold, 400_000);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "never back: {seen:?}");
    assert_eq!(seen, [10, 32, 52, 55, 55, 68, 69, 69, 70, 72, 72, 72, 72, 73, 74, 74, 74, 75, 77, 77, 77, 78, 78, 79, 80, 81]);
    // A seventh round keeps the sixth's band and says its own number.
    let mut late = BuildStep { phase: BuildPhase::Compiling, percent: 73, compiled: 0, total: 0, current: "wasm-optimize-6".into() };
    assert!(late.relax_line("wasm-aot optimize 7 5 10", RelaxExpect { previous_build: false, closure: CLOSURE_SEED }));
    assert_eq!((late.percent, late.current.as_str()), (73, "wasm-optimize-7"));
    // Discovery spreads over the closure the last builds reached, and creeps past it.
    assert_eq!(walk(&cold[..2], CLOSURE_SEED)[1], 27);
    assert_eq!(walk(&["discover", "functions 800000"], 400_000)[1], 52);
    // The cached rounds of the ABI pass spread over their own bands.
    let mut warm = BuildStep { phase: BuildPhase::Compiling, percent: 35, compiled: 0, total: 0, current: String::new() };
    let expect = RelaxExpect { previous_build: true, closure: CLOSURE_SEED };
    for (event, percent) in [("cache inline", 38), ("reuse 0 73456", 38), ("reuse 36728 73456", 39), ("cache bodies", 40),
        ("calls 1 500 1000", 47), ("calls 2 0 1000", 54), ("calls 3 1000 1000", 62), ("cache abi", 62)] {
        assert!(warm.relax_line(&format!("wasm-aot {event}"), expect), "{event}");
        assert_eq!(warm.percent, percent, "{event}");
    }

    // The packer's steps fill each phase between its floor and its top; the commit is 99.
    let mut told = Vec::new();
    let mut tell = |step: BuildStep| told.push((step.phase, step.percent));
    let mut pack = PackSteps { tell: &mut tell, phase: BuildPhase::Optimizing, compiled: 9, total: 9 };
    pack.phase(PackPhase::Optimizing);
    for done in 1..=6 { pack.step(done, 6); }
    pack.phase(PackPhase::Packing);
    pack.step(1, 1);
    pack.phase(PackPhase::Compressing);
    for done in [1, 2, 3, 4] { pack.step(done * 100, 400); }
    assert_eq!(told.iter().map(|t| t.1).collect::<Vec<_>>(), [82, 82, 83, 84, 85, 86, 87, 88, 92, 93, 94, 95, 96, 98]);

    // Each build that reaches its closure moves the estimate most of the way to it.
    let dir = std::env::temp_dir().join(format!("wasm-remote-closure-{}", std::process::id()));
    assert_eq!(ClosureEstimate::load(&dir).functions, CLOSURE_SEED, "no build yet: the seed");
    ClosureEstimate::load(&dir).record(400_000);
    assert_eq!(ClosureEstimate::load(&dir).functions, 432_000);
    ClosureEstimate::load(&dir).record(400_000);
    assert_eq!(ClosureEstimate::load(&dir).functions, 408_000);
    std::fs::write(dir.join(CLOSURE_FILE), "not a number").unwrap();
    assert_eq!(ClosureEstimate::load(&dir).functions, CLOSURE_SEED, "an unreadable count is the seed");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn relax_preflight_never_falls_through_to_cargo() {
    let root = std::env::temp_dir().join(format!("wasm-remote-preflight-{}", std::process::id()));
    let probe = |_: &str, _: &[&str]| -> Option<String> { panic!("no rustc probe") };
    let (reason, local) = preflight_check(Some(root.clone()), Compiler::Relax, &probe).unwrap_err();
    assert_eq!(reason, NotReadyReason::MissingToolchain);
    assert!(!local.is_empty());
    let host = root.join("target/host").join(format!("makepad{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(host.parent().unwrap()).unwrap();
    std::fs::write(&host, []).unwrap();
    let plan = preflight_check(Some(root.clone()), Compiler::Relax, &probe).unwrap();
    assert_eq!(plan.toolchain, ToolchainMode::Relax { host });
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn parses_cargo_json_progress_monotonically() {
    // A recorded plan and message stream, cut to its shape: a build script, crates, a
    // rendered diagnostic, a name that is a path, the client's own lib and bin, the end.
    let graph = br#"{"version":1,"units":[{"pkg_id":"a"},{"pkg_id":"b"},{"pkg_id":"c"},{"pkg_id":"d"},{"pkg_id":"e"},{"pkg_id":"f"}],"roots":[5]}"#;
    assert_eq!(CargoProgress::units(graph), Some(6));
    assert_eq!(CargoProgress::units(b"not json"), None);
    assert_eq!(CargoProgress::new("client", None).total, UNITS_GUESS, "an unreadable plan gets the fallback count");
    let artifact = |name: &str, kind: &str, file: &str| format!(
        r#"{{"reason":"compiler-artifact","package_id":"path+file:///Users/someone/src#{name}@0.1.0","target":{{"kind":["{kind}"],"name":"{name}","src_path":"/Users/someone/src/{name}/lib.rs"}},"filenames":["{file}"],"fresh":false}}"#);
    let lines = [
        r#"{"reason":"build-script-executed","package_id":"path+file:///Users/someone/src#makepad-platform@1.0.0","out_dir":"/Users/someone/target/out"}"#.to_owned(),
        artifact("makepad-platform", "lib", "/t/libmakepad_platform.rlib"),
        "warning: unused variable: `x`".to_owned(),
        r#"{"reason":"compiler-message","message":{"rendered":"warning: unused"}}"#.to_owned(),
        artifact("/Users/someone/evil crate", "lib", "/t/libevil.rlib"),
        artifact("client-ui", "lib", "/t/libclient_ui.rlib"),
        artifact("client", "lib", "/t/libclient.rlib"),
        artifact("client", "bin", "/t/wasm32-unknown-unknown/release/client.wasm"),
        r#"{"reason":"build-finished","success":true}"#.to_owned(),
    ];
    let mut progress = CargoProgress::new("client", CargoProgress::units(graph));
    let mut seen = vec![(progress.percent, progress.compiled, progress.current.clone())];
    for line in &lines {
        if progress.line(line) { seen.push((progress.percent, progress.compiled, progress.current.clone())); }
    }
    assert_eq!(seen.iter().map(|s| s.0).collect::<Vec<_>>(), [5, 17, 30, 42, 55, 67, 81], "0 to 5 to 81, never back: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 + 1 == w[1].1), "each artifact and build script counts once");
    assert_eq!((progress.compiled, progress.total), (6, 6), "the counts match the plan's units");
    assert_eq!(seen.iter().map(|s| s.2.as_str()).collect::<Vec<_>>(),
        ["", "", "makepad-platform", "makepad-platform", "client-ui", "client", "client"],
        "only crate names are kept; a name that is a path is dropped");
    assert!(seen.iter().all(|s| !s.2.contains('/') && !s.2.contains(' ')));
    assert_eq!(progress.linked_wasm.as_deref(), Some(Path::new("/t/wasm32-unknown-unknown/release/client.wasm")), "the bin's own artifact names the module");
    assert_eq!(progress.success, Some(true));
    // A plan that undercounted: the bar holds below its end until the client links.
    let mut short = CargoProgress::new("client", Some(2));
    for name in ["a", "b", "c", "d"] { short.line(&artifact(name, "lib", "/t/x.rlib")); }
    assert!(short.percent <= 80 && short.total == 5, "more units than planned never reaches the end early: {} of {}", short.percent, short.total);
    short.line(&artifact("client", "bin", "/t/g.wasm"));
    assert_eq!(short.percent, 81);

    // Twenty a second, and every change of phase at once.
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut throttle = ProgressThrottle::default();
    let told: Vec<bool> = [(BuildPhase::Preparing, 0), (BuildPhase::Preparing, 20), (BuildPhase::Compiling, 22), (BuildPhase::Compiling, 40),
        (BuildPhase::Compiling, 71), (BuildPhase::Compiling, 72), (BuildPhase::Compiling, 100), (BuildPhase::Compiling, 122), (BuildPhase::Optimizing, 123)]
        .into_iter().map(|(phase, ms)| throttle.admits(phase, at(ms))).collect();
    assert_eq!(told, [true, false, true, false, false, true, false, true, true], "the first, each phase edge, then one per 50 ms");

}
