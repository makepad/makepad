//! Run on a drained lease with cargo run --release -p relax-compiler --example baseline_o3.
#[path = "src/baseline.rs"]
mod inputs;
#[path = "src/levenshtein.rs"]
mod levenshtein;
pub use inputs::deterministic_f64;
use relax_compiler::{jit, owner, program::{DefId, DefKind}, tcx::Tcx, Session};
use std::{hint::black_box, sync::{Arc, atomic::Ordering}, time::Instant};

fn main() {
    let words = std::env::var_os("BASELINE_WORDS").is_some();
    let path = if words {
        concat!(env!("CARGO_MANIFEST_DIR"), "/bench_rt/src/levenshtein.rs")
    } else {
        concat!(env!("CARGO_MANIFEST_DIR"), "/bench_rt/src/baseline.rs")
    };
    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let mut session = Session::default();
    let env = relax_session::Options::from_env();
    session.options.opt = env.opt;
    #[cfg(target_arch = "x86_64")]
    {
        session.options.no_avx = env.no_avx;
        session.options.no_avx512 = env.no_avx512;
        session.options.no_bmi2 = env.no_bmi2;
        session.options.no_bitops = env.no_bitops;
        session.options.cpu = relax_backend::x64::detect_cpu(&session.options);
        println!("cpu={:?}", session.options.cpu);
    }
    if !session.options.opt.is_empty() { println!("opt={:?}", session.options.opt); }
    session.options.tier1 = true;
    session.options.spec = false;
    session.options.tyck_ahead = false;
    let start = Instant::now();
    let (prog, core, krate) = relax_compiler::load_with_std(&Arc::new(session), path, "baseline", false).unwrap();
    let collect = Instant::now();
    relax_compiler::layout::set_root_crate(krate);
    let mut tcx = Tcx::new();
    tcx.collect_declarations(&prog);
    let coherence = Instant::now();
    if relax_backend::stats::opt_off(&prog.session.options, "-rootcoherence") {
        tcx.check_coherence(&prog);
    } else {
        tcx.check_coherence_of(&prog, Some(&[krate]));
    }
    if std::env::var("BASELINE_FRONT_TRACE").as_deref() == Ok("1") {
        eprintln!("baseline front collect={:?} coherence={:?}", coherence - collect, coherence.elapsed());
    }
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut unit = jit::Unit::new(prog, tcx, core);
    let root = if words { "baseline::measure_distances" } else { "baseline::run" };
    let def = (0..unit.prog.defs.len() as u32).map(DefId)
        .find(|&d| unit.prog.def(d).kind == DefKind::Fn && unit.prog.def_path(d) == root).unwrap();
    let up = &mut *unit as *mut jit::Unit;
    // SAFETY: this is the only unit. It stays boxed and alive through all calls,
    // with mutation on its owner and no outstanding borrow across an entry.
    unsafe { jit::set_runtime_unit(up) };
    let cache = std::env::var_os("BASELINE_CACHE").map(std::path::PathBuf::from);
    if let Some(dir) = &cache {
        // SAFETY: the unit has not executed any code yet.
        unsafe { jit::attach_disk_cache(up, dir.clone(), krate) }.unwrap();
    }
    let (id, entry) = owner::call(owner::Class::Program, || {
        // SAFETY: this runs on the owner before launching the workers.
        let u = unsafe { &*up };
        let id = u.fn_id(jit::FnKey::Inst(def, Vec::new()));
        (id, u.entry(id))
    });
    let front = start.elapsed();
    let workers = std::env::var("BASELINE_WORKERS").map(|v| v.parse::<usize>().unwrap())
        .unwrap_or_else(|_| std::thread::available_parallelism().unwrap().get());
    let build = Instant::now();
    // SAFETY: the owner serves the unit until all workers have joined.
    let (report, slots) = unsafe { jit::precompile_o3_parallel(up, &[id], workers, &|| false, &|_| {}) }.unwrap();
    println!("front={front:?} precompile={:?} workers={workers} {report:?}", build.elapsed());
    // Measure the installed code, including cold O1 bodies that can still count calls.
    jit::stop_background_tiers();
    let installs = jit::TIER1_INSTALLS.load(Ordering::Relaxed);
    let compiled = jit::COMPILED_FNS.load(Ordering::Relaxed);
    let (bodies, optimized, bytes) = owner::call(owner::Class::Program, || {
        // SAFETY: the owner has exclusive access to the slot table here.
        let u = unsafe { &*up };
        u.fns.iter().filter(|f| f.is_compiled()).fold((0, 0, 0u64), |(n, opt, bytes), f|
            (n + 1, opt + u32::from(f.is_o3(Ordering::Relaxed)), bytes + u64::from(f.code_len)))
    });
    println!("installed={bodies} o3={optimized} code_bytes={bytes}");
    if cache.is_some() {
        let record = Instant::now();
        // SAFETY: the slots were reached in this live unit.
        unsafe { jit::record_slots_manifest_and_flush(up, krate, &slots) }.unwrap();
        println!("persist={:?}", record.elapsed());
    }
    let names: &[&str] = if words { &["levenshtein_words"] } else { &["sparse_lu_newton", "sdf_dual_contour", "audio_dsp_synth", "ui_draw_batch", "crdt_log_fold", "json_ast_walk", "levenshtein"] };
    let mut slower = Vec::new();
    println!("kernel rustc_us relax_us ratio checksum");
    for (i, name) in names.iter().enumerate() {
        let measure = |engine| {
            if words {
                let mut out = [0u64; 2];
                if engine == 0 {
                    levenshtein::measure_distances(&mut out);
                } else {
                    // SAFETY: the word-list entry writes two u64s to this exclusive buffer.
                    unsafe { jit::call_jit(up, entry, out.as_mut_ptr() as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
                }
                (out[0], out[1] as u128)
            } else {
                let mut word = black_box(i as u64);
                let t = Instant::now();
                if engine == 0 {
                    inputs::run(&mut word);
                } else {
                    // SAFETY: the dispatch entry expects one exclusive word, live until it returns.
                    unsafe { jit::call_jit(up, entry, &mut word as *mut u64 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
                }
                (black_box(word), t.elapsed().as_nanos())
            }
        };
        let expected = measure(0).0;
        if words {
            if let Ok(sum) = std::env::var("BASELINE_EXPECT_SUM") { assert_eq!(expected, sum.parse::<u64>().unwrap()); }
        }
        assert_eq!(measure(1).0, expected, "{name}");
        let mut times = [[0u128; 11]; 2];
        for round in 0..times[0].len() {
            for engine in [round % 2, 1 - round % 2] {
                let (checksum, ns) = measure(engine);
                times[engine][round] = ns;
                assert_eq!(checksum, expected, "{name}");
            }
        }
        let [a, b] = times.map(|mut t| { t.sort_unstable(); t[t.len() / 2] as f64 });
        if b > a { slower.push(*name); }
        println!("{name} {:.2} {:.2} {:.3} {expected}", a / 1000., b / 1000., b / a);
    }
    let extra = jit::COMPILED_FNS.load(Ordering::Relaxed).saturating_sub(compiled);
    let upgrades = jit::TIER1_INSTALLS.load(Ordering::Relaxed).saturating_sub(installs);
    println!("additional_compiles={extra} additional_o3_installs={upgrades}");
    assert_eq!((extra, upgrades), (0, 0), "execution had lazy builds or upgrades");
    println!("slower_than_rustc={}", slower.join(","));
    if std::env::var("BASELINE_REQUIRE_PARITY").as_deref() == Ok("1") {
        assert!(slower.is_empty(), "slower than rustc: {slower:?}");
    }
}
