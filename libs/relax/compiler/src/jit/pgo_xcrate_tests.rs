use super::*;
use std::path::PathBuf;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The helper crate's kernel is this many rounds, written out one after the other: a body with
/// no loop and no call, past the size a crate boundary lets through as a leaf (rustc's 100
/// statements) and within what a counted hot site takes (`XCratePolicy::max_hot_insts`).
const ROUNDS: u64 = 14;
const LOOP_ITERS: u64 = 10_000;
const SETUP_CALLS: u64 = 14;

fn round_key(i: u64) -> u64 {
    0x9E37_79B9_7F4A_7C15u64.wrapping_mul(2 * i + 1)
}

/// `pgo_helper::kernel` in rustc.
fn kernel(a: u64, b: u64) -> u64 {
    let (mut x, mut y) = (a, b);
    for i in 0..ROUNDS {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= y;
        y = (y << 17 | y >> 47) ^ x ^ round_key(i);
    }
    x ^ y
}

/// `pgo_app::run_into` in rustc: (cold_setup, hot_loop) of `seed`.
fn reference(seed: u64) -> (u64, u64) {
    let mut s = seed;
    for k in 1..=SETUP_CALLS {
        s = kernel(s, seed ^ k);
    }
    let mut acc = seed;
    for i in 0..LOOP_ITERS {
        acc = kernel(acc, i);
    }
    (s, acc)
}

fn helper_source() -> String {
    let mut src = String::from("pub fn kernel(a: u64, b: u64) -> u64 {\n    let (mut x, mut y) = (a, b);\n");
    for i in 0..ROUNDS {
        src.push_str(&format!("    x ^= x << 13; x ^= x >> 7; x ^= y; y = (y << 17 | y >> 47) ^ x ^ {:#x}u64;\n", round_key(i)));
    }
    src.push_str("    x ^ y\n}\n");
    src
}

/// The kernel in a loop the counts see run (`hot_loop`), and at straight-line sites that each run
/// once per call with arguments no site knows (`cold_setup`: `ModelDraw::set_material`'s shape).
fn app_source() -> String {
    let mut src = format!("#[inline(never)] pub fn hot_loop(seed: u64) -> u64 {{\n    let mut acc = seed;\n    let mut i = 0u64;\n    while i < {LOOP_ITERS} {{ acc = pgo_helper::kernel(acc, i); i += 1; }}\n    acc\n}}\n");
    src.push_str("#[inline(never)] pub fn cold_setup(seed: u64) -> u64 {\n    let mut s = seed;\n");
    for k in 1..=SETUP_CALLS {
        src.push_str(&format!("    s = pgo_helper::kernel(s, seed ^ {k});\n"));
    }
    src.push_str("    s\n}\n");
    src.push_str("pub fn run_into(io: *mut [u64; 3]) {\n    let io = unsafe { &mut *io };\n    io[1] = cold_setup(io[0]);\n    io[2] = hot_loop(io[0]);\n}\n");
    src
}

/// PGO-budgeted cross-crate inlining end to end, on a two-crate program with real counts: the
/// counted hot loop takes the other crate's kernel (RULE_XCRATE_PGO), the counted straight-line
/// setup keeps its 14 calls, RELAX_OPT=-pgo-xcrate keeps the wall at both, and every tier of
/// either build gives rustc's result. (Each case is a process of its own: the options are the
/// session's, and a process runs one unit's tiers.)
#[test]
fn xcrate_pgo_diff_matches_rustc_and_speeds_hot_loop() {
    const CHILD: &str = "RELAX_PGO_XCRATE_TEST";
    let Ok(case) = std::env::var(CHILD) else {
        for case in ["on", "off"] {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jit::pgo_xcrate_tests::xcrate_pgo_diff_matches_rustc_and_speeds_hot_loop", "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case));
            let out = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{case}: {out}\n{}", String::from_utf8_lossy(&output.stderr));
            assert!(out.contains(&format!("pgo-xcrate {case}: lifted")), "{case}: the child ran its case: {out}");
        }
        return;
    };
    let lifts = case == "on";
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    let dir = std::env::temp_dir().join(format!("relax-pgo-xcrate-{case}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = TempDir(dir);
    let write = |name: &str, text: String| {
        let path = dir.0.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    };
    let (helper_path, app_path) = (write("pgo_helper.rs", helper_source()), write("pgo_app.rs", app_source()));
    let mut session = crate::Session::default();
    session.options.tyck_ahead = false;
    // (the counted tier is opt-in: RELAX_PGO=1)
    session.options.pgo = true;
    if !lifts {
        session.options.opt.push("-pgo-xcrate".into());
    }
    let session = std::sync::Arc::new(session);
    crate::pmhost::install();
    let mut prog = Program::new(&session);
    let (core, deps) = crate::load_std_crates(&session, &mut prog).unwrap();
    let cfg = crate::program_cfg(&session, &[]);
    let helper = prog.load_crate_deferred("pgo_helper", &helper_path, 2021, cfg.clone(), deps.clone()).unwrap();
    let mut app_deps = deps;
    app_deps.push((prog.syms.intern("pgo_helper"), helper));
    let app = prog.load_crate_deferred("pgo_app", &app_path, 2021, cfg, app_deps).unwrap();
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    assert!(prog.errors.is_empty(), "{:?}", prog.errors);
    crate::layout::set_root_crate(app);
    let find = |krate: u32, name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == krate && prog.name(id) == name).then_some(id)
    }).unwrap_or_else(|| panic!("no {name}"));
    let defs = [find(helper, "kernel"), find(app, "hot_loop"), find(app, "cold_setup"), find(app, "run_into")];
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    let up = &mut *u as *mut Unit;
    unsafe { UNIT = up };
    let ([kernel_slot, hot, cold, _], entry) = crate::owner::call(crate::owner::Class::Program, || {
        let ids = defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new())));
        precompile_from(&ids, true);
        (ids, u.entry(ids[3]))
    });
    const SEED: u64 = 0x0123_4567_89AB_CDEF;
    let want = reference(SEED);
    let run = |tier: &str| {
        let mut io = [SEED, 0, 0];
        unsafe { call_jit(up, entry, &mut io as *mut [u64; 3] as u64) }.unwrap_or_else(|p| panic!("{tier}: {}", p.message));
        assert_eq!((io[1], io[2]), want, "{case}, {tier}: (cold_setup, hot_loop) as rustc");
    };
    run("first code");
    // both callers are counted: only what the counts say decides between them
    for (slot, name) in [(hot, "hot_loop"), (cold, "cold_setup")] {
        assert!(unsafe { counted_build(up, slot, false) }, "{case}: {name} gets its counted build");
    }
    for _ in 0..3 {
        run("counted code");
    }
    for (slot, name) in [(hot, "hot_loop"), (cold, "cold_setup")] {
        assert!(unsafe { compile_tier1(up, slot) }, "{case}: {name} gets O3 code");
        assert!(u.fns[slot as usize].is_o3(Ordering::Relaxed), "{case}: {name} runs O3 code");
    }
    run("O3 code");
    let took = |caller: u32| u.copies_of(kernel_slot).contains(&caller);
    let lifted = u.stats.inline_rules[relax_codegen::opt::RULE_XCRATE_PGO];
    let rules = || relax_codegen::opt::RULE_NAMES.iter().zip(u.stats.inline_rules).map(|(n, c)| format!("{n} {c}")).collect::<Vec<_>>().join(", ");
    assert!(!took(cold), "{case}: cold_setup's {SETUP_CALLS} straight-line sites stay calls ({})", rules());
    if lifts {
        assert!(took(hot), "hot_loop's counted loop takes the other crate's kernel ({})", rules());
        assert_eq!(lifted, 1, "one counted cross-crate call site ({})", rules());
    } else {
        assert!(!took(hot), "-pgo-xcrate: the crate boundary holds in the hot loop ({})", rules());
        assert_eq!(lifted, 0, "-pgo-xcrate: nothing is lifted ({})", rules());
    }
    // (what the parent reads: this case ran to its end)
    println!("pgo-xcrate {case}: lifted {lifted}, inlined {}", rules());
    // (process exit owns the runtime's teardown)
    std::mem::forget(u);
}
