//! Interprocedural summaries end to end: a caller's O3 build reads what its callees' bodies show
//! (`IpSummary`), hoists and folds on it, records the callees as its inputs, and is built again
//! when one of them changes.
//! (Each case is a process of its own: the options are the session's, and a process runs one
//! unit's tiers.)

use super::*;
use relax_backend::rir::{Callee, Func, IpSummary};
use std::path::PathBuf;

/// The test's folder, removed when the test ends, also by a failed assertion.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("relax-ip-summary-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
    fn write(&self, name: &str, text: &str) -> String {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs each case of test `test` of this module in a child process; in the child, `body(case)`.
fn in_child(test: &str, cases: &[&str], body: impl FnOnce(&str)) {
    const CHILD: &str = "RELAX_IP_SUMMARY_CASE";
    let Ok(case) = std::env::var(CHILD) else {
        for case in cases {
            let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("jit::ip_summary_tests::{test}"), "--nocapture", "--test-threads=1", "--format=terse"])
                .env(CHILD, case).env("RELAX_GANDALF_ALL", "0").env_remove("RELAX_OPT"));
            let out = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{case}: {out}\n{}", String::from_utf8_lossy(&output.stderr));
            assert!(out.contains(&format!("ip-summary {case}: done")), "{case}: the child ran its case: {out}");
        }
        return;
    };
    crate::borrowck::lazy::disable_gandalf();
    if std::env::var_os("RELAX_STD").is_none() {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    }
    body(&case);
    // (what the parent reads: this case ran to its end)
    println!("ip-summary {case}: done");
}

/// Blocks of `f` that call slot `callee`, and of those the ones on a cycle (in a loop).
fn call_blocks(f: &Func, callee: u32) -> (usize, usize) {
    let n = f.blocks.len();
    let (mut sites, mut looped) = (0, 0);
    for b in 0..n {
        if !f.blocks.insts(b).iter().any(|i| matches!(f.ops.as_call(i), Some(relax_backend::rir::CallRef { callee: Callee::Fn(c), .. }) if c == callee)) {
            continue;
        }
        sites += 1;
        let mut seen = vec![false; n];
        let mut work: Vec<u32> = f.blocks[b].term.succs(&f.ops).collect();
        while let Some(x) = work.pop() {
            if !std::mem::replace(&mut seen[x as usize], true) {
                work.extend(f.blocks[x as usize].term.succs(&f.ops));
            }
        }
        looped += seen[b] as usize;
    }
    (sites, looped)
}

/// A unit over the one-crate program `source` (std loaded), and the slots of its fns `names`.
/// `edited`: the test edits it live, in a live session or (`live` false) one that takes every fact.
fn std_unit(dir: &TempDir, source: &str, names: &[&str], edited: bool, live: bool, opt: &[&str]) -> (Box<Unit>, Vec<u32>) {
    if edited {
        CHECK_FIRST.store(false, Ordering::Relaxed);
        crate::layout::LIVE_SESSION.store(live, Ordering::Relaxed);
        dir.write("Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
        dir.write("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    }
    let lib = dir.write("app/src/lib.rs", source);
    let mut session = crate::Session::default();
    session.options.live = live;
    session.options.tyck_ahead = false;
    session.options.opt.extend(opt.iter().map(|o| o.to_string()));
    let session = std::sync::Arc::new(session);
    let (mut prog, core, app) = crate::load_with_std(&session, &lib, "ip_app", false).unwrap();
    if edited {
        prog.crates[app as usize].validate = true;
        crate::borrowck::event::set_app_scope(vec![lib.clone()]);
    }
    let defs: Vec<DefId> = names.iter().map(|name| prog.defs.iter().enumerate().find_map(|(i, d)| {
        let id = DefId(i as u32);
        (d.krate == app && prog.name(id) == *name).then_some(id)
    }).unwrap_or_else(|| panic!("no fn `{name}`"))).collect();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
    let mut u = Unit::new(prog, tcx, core);
    unsafe { UNIT = &mut *u as *mut Unit };
    let ids = crate::owner::call(crate::owner::Class::Program, || defs.iter().map(|&d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect());
    (u, ids)
}

/// Runs the fn `slot` of the shape `fn(io: *mut [u64; 3])` on `io`.
fn run_io(up: *mut Unit, slot: u32, io: &mut [u64; 3], what: &str) {
    let entry = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).entry(slot) });
    unsafe { call_jit(up, entry, io as *mut [u64; 3] as u64) }.unwrap_or_else(|p| panic!("{what}: {}", p.message));
}

const ITERS: u64 = 1000;

/// `ip_helper::mix` in rustc.
fn mix(x: u64) -> u64 {
    (x ^ (x >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x51
}

/// `ip_helper::slot_of` in rustc: an index below 8.
fn slot_of(x: u64) -> u64 {
    (x >> 3) & 7
}

const HELPER: &str = "#[inline(never)] pub fn mix(x: u64) -> u64 { (x ^ (x >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x51 }\n#[inline(never)] pub fn slot_of(x: u64) -> u64 { (x >> 3) & 7 }\n";

/// The other crate's `mix` at a site whose argument no iteration changes, and its `slot_of` as
/// the index of an array of 8.
fn xcrate_app() -> String {
    format!("#[inline(never)] pub fn hot_loop(seed: u64, table: &[u64; 8]) -> u64 {{\n    let mut acc = 0u64;\n    let mut i = 0u64;\n    while i < {ITERS} {{\n        acc = acc.wrapping_add(ip_helper::mix(seed) ^ i);\n        acc ^= table[ip_helper::slot_of(acc) as usize];\n        i += 1;\n    }}\n    acc\n}}\npub fn run_into(io: *mut [u64; 3]) {{\n    let io = unsafe {{ &mut *io }};\n    let table = [3u64, 5, 7, 11, 13, 17, 19, 23];\n    io[1] = hot_loop(io[0], &table);\n}}\n")
}

/// `ip_app::hot_loop` in rustc.
fn xcrate_reference(seed: u64) -> u64 {
    let table = [3u64, 5, 7, 11, 13, 17, 19, 23];
    let mut acc = 0u64;
    for i in 0..ITERS {
        acc = acc.wrapping_add(mix(seed) ^ i);
        acc ^= table[slot_of(acc) as usize];
    }
    acc
}

/// What the source's own words add: `pure` over a loop the analysis cannot prove to end, and
/// `no_alias` over raw pointers lowering knows nothing about.
const HINTED: &str = r#"
#[relax_api::pure]
pub fn hinted_loop(n: u64) -> u64 { let mut a = 1u64; let mut i = 0u64; while i < n { a = a.wrapping_mul(3); i += 1; } a }
pub fn plain_loop(n: u64) -> u64 { let mut a = 1u64; let mut i = 0u64; while i < n { a = a.wrapping_mul(3); i += 1; } a }
#[relax_api::no_alias]
pub fn hinted_ptrs(a: *mut u64, b: *const u64, n: u64) -> u64 { unsafe { *a = n; *b } }
pub fn plain_ptrs(a: *mut u64, b: *const u64, n: u64) -> u64 { unsafe { *a = n; *b } }
"#;

/// The `hints` case: a package that depends on relax-api, loaded as a check loads it.
fn hints_case() {
    let dir = TempDir::new("hints");
    let api = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../relax_api");
    dir.write("Cargo.toml", &format!("[package]\nname = \"ip_hint_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"lib.rs\"\n[workspace]\n[dependencies]\nrelax-api = {{ path = '{}' }}\n", api.display()));
    dir.write("lib.rs", HINTED);
    std::env::set_current_dir(&dir.0).unwrap();
    std::env::set_var("RELAX_CACHE", "off");
    CHECK_FIRST.store(false, Ordering::Relaxed);
    let session = std::sync::Arc::new(crate::session_from_env(&[]).unwrap());
    let mut loaded = crate::run::load_check_session(&session, &["ip_hint_app".to_string()]).unwrap();
    let krate = loaded.root;
    let up = &mut *loaded.unit as *mut Unit;
    let u = &mut *loaded.unit;
    let rir = |name: &str| -> Func {
        let def = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap_or_else(|| panic!("no fn `{name}`"));
        crate::owner::call(crate::owner::Class::Program, || {
            let id = u.fn_id(FnKey::Inst(def, vec![]));
            unsafe { source_rir(up, id) }
        }).unwrap_or_else(|e| panic!("`{name}` does not lower: {e}"))
    };
    let summary = |f: &Func| relax_codegen::opt::summarize_body(f, &|_| IpSummary::UNKNOWN, &|_| IpSummary::UNKNOWN, &|_| false);
    let (hinted, plain) = (summary(&rir("hinted_loop")), summary(&rir("plain_loop")));
    // (a body as lowered: its calls of core's integer methods are unknown callees here)
    assert!(!plain.is_pure() && !plain.is_willreturn() && !plain.is_speculatable(), "a loop over unknown calls shows nothing: {plain:?}");
    assert!(hinted.is_pure() && hinted.is_readonly() && hinted.is_willreturn(), "`#[relax_api::pure]` says the loop ends: {hinted:?}");
    let (hinted, plain) = (rir("hinted_ptrs"), rir("plain_ptrs"));
    assert!(!plain.any_marked(relax_backend::rir::NOALIAS) && !plain.has_withheld(), "raw pointers may alias: {:?}", plain.vregs);
    assert_eq!(hinted.noalias().count() + hinted.withheld_noalias().count(), 2, "`#[relax_api::no_alias]` covers both raw pointers and no integer: {:?} {:?}", hinted.vregs, hinted.params);
    std::mem::forget(loaded);
}

/// A caller's O3 build across a crate boundary: the other crate's `mix(seed)` leaves the loop
/// (speculatable, its argument loop-invariant), `slot_of`'s result range (0..=7) drops the
/// bounds check of an array of 8, `RELAX_OPT=-ipsummary` keeps both in the loop, and every tier
/// of either build gives rustc's result. The `hints` case: `#[relax_api::pure]` and
/// `#[relax_api::no_alias]` reach the summary and `Func::noalias`.
#[test]
fn ip_summary_cross_crate_diff_and_relax_hints() {
    in_child("ip_summary_cross_crate_diff_and_relax_hints", &["on", "off", "hints"], |case| {
        if case == "hints" {
            return hints_case();
        }
        let on = case == "on";
        let dir = TempDir::new(case);
        let (helper_path, app_path) = (dir.write("ip_helper.rs", HELPER), dir.write("ip_app.rs", &xcrate_app()));
        let mut session = crate::Session::default();
        session.options.tyck_ahead = false;
        if !on {
            session.options.opt.push("-ipsummary".into());
        }
        let session = std::sync::Arc::new(session);
        crate::pmhost::install();
        let mut prog = Program::new(&session);
        let (core, deps) = crate::load_std_crates(&session, &mut prog).unwrap();
        let cfg = crate::program_cfg(&session, &[]);
        let helper = prog.load_crate_deferred("ip_helper", &helper_path, 2021, cfg.clone(), deps.clone()).unwrap();
        let mut app_deps = deps;
        app_deps.push((prog.syms.intern("ip_helper"), helper));
        let app = prog.load_crate_deferred("ip_app", &app_path, 2021, cfg, app_deps).unwrap();
        prog.prelude_crate = Some(core);
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        crate::layout::set_root_crate(app);
        let find = |krate: u32, name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = DefId(i as u32);
            (d.krate == krate && prog.name(id) == name).then_some(id)
        }).unwrap_or_else(|| panic!("no {name}"));
        let defs = [find(helper, "mix"), find(helper, "slot_of"), find(app, "hot_loop"), find(app, "run_into")];
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        let [mix_slot, slot_of_slot, hot, entry] = crate::owner::call(crate::owner::Class::Program, || {
            let ids = defs.map(|d| u.fn_id(FnKey::Inst(d, Vec::new())));
            precompile_from(&ids, true);
            ids
        });
        const SEED: u64 = 0x0123_4567_89AB_CDEF;
        let want = xcrate_reference(SEED);
        let run = |tier: &str| {
            let mut io = [SEED, 0, 0];
            run_io(up, entry, &mut io, tier);
            assert_eq!(io[1], want, "{case}, {tier}: hot_loop as rustc");
        };
        run("first code");
        let o3 = unsafe { export_o3_rir(up, hot) }.expect("hot_loop's O3 RIR");
        let (mix_sites, mix_looped) = call_blocks(&o3, mix_slot);
        assert_eq!(mix_sites, 1, "{case}: `mix` is of another crate: called, not inlined\n{}", o3.dump());
        assert!(unsafe { compile_tier1(up, hot) }, "{case}: hot_loop gets O3 code");
        assert!(u.fns[hot as usize].is_o3(Ordering::Relaxed), "{case}: hot_loop runs O3 code");
        run("O3 code");
        let deps = u.fact_deps.ip_summary_of(hot).to_vec();
        if on {
            let m = u.ip_summaries.get(mix_slot).expect("mix has a summary");
            assert!(m.is_pure() && m.is_nounwind() && m.is_speculatable(), "mix: {m:?}");
            assert_eq!(u.ip_summaries.get(slot_of_slot).and_then(|s| s.return_range()).map(|r| (r.1, r.2)), Some((0, 7)), "slot_of's result is below 8");
            assert_eq!(mix_looped, 0, "`mix(seed)` is hoisted out of the loop\n{}", o3.dump());
            assert!(deps.contains(&mix_slot) && deps.contains(&slot_of_slot), "hot_loop's code read both summaries: {deps:?}");
            assert!(!o3.dump().contains("bounds"), "the index is in range by `slot_of`'s summary: no bounds check\n{}", o3.dump());
        } else {
            assert!(o3.aux().call_summaries.is_empty(), "-ipsummary: no summary reaches the build");
            assert_eq!(mix_looped, 1, "-ipsummary: the call stays in the loop\n{}", o3.dump());
            assert!(deps.is_empty(), "-ipsummary: nothing is recorded: {deps:?}");
        }
        // (process exit owns the runtime's teardown)
        std::mem::forget(u);
    });
}

const LIVE: &str = r#"use std::sync::atomic::{AtomicU64, Ordering};
pub static COUNT: AtomicU64 = AtomicU64::new(0);
#[inline(never)] pub fn helper(x: u64) -> u64 { let y = x ^ (x >> 7); y.wrapping_mul(31) }
#[inline(never)] pub fn caller(n: u64, seed: u64) -> u64 {
    let mut acc = 0u64;
    let mut i = 0u64;
    while i < n { acc = acc.wrapping_add(helper(seed) ^ i); i += 1; }
    acc
}
pub fn run_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    io[1] = caller(io[0], 77);
    io[2] = COUNT.load(Ordering::Relaxed);
}
"#;

/// A live edit of a callee whose summary a caller's O3 code was built on: `helper` was pure and
/// its call hoisted out of `caller`'s loop; the edit makes it count its calls. The edit patches
/// (no restart), `caller` loses its code built on the old answer, and the next run counts one
/// call per iteration; the O3 build after it reads the new body (not pure) and keeps the call in
/// the loop. In a live session `helper` gives no summary at all: a frame running while the edit
/// lands reaches the new body through the call it kept.
#[test]
fn ip_summary_hot_reload_invalidates_and_rebuilds_caller() {
    in_child("ip_summary_hot_reload_invalidates_and_rebuilds_caller", &["edited", "live"], |case| {
        let live = case == "live";
        let dir = TempDir::new(case);
        let (mut u, ids) = std_unit(&dir, LIVE, &["helper", "caller", "run_into"], true, live, &[]);
        let up = &mut *u as *mut Unit;
        let [helper, caller, entry]: [u32; 3] = ids.try_into().unwrap();
        let want = (0..ITERS).fold(0u64, |acc, i| acc.wrapping_add((77u64 ^ (77 >> 7)).wrapping_mul(31) ^ i));
        let run = |what: &str| {
            let mut io = [ITERS, 0, 0];
            run_io(up, entry, &mut io, what);
            assert_eq!(io[1], want, "{what}: caller's result");
            io[2]
        };
        assert_eq!(run("first code"), 0);
        let o3 = unsafe { export_o3_rir(up, caller) }.expect("caller's O3 RIR");
        assert_eq!(call_blocks(&o3, helper), (1, live as usize), "the pure `helper(seed)` is hoisted out of the loop unless an edit can replace it\n{}", o3.dump());
        assert!(unsafe { compile_tier1(up, caller) }, "caller gets O3 code");
        assert!(u.fns[caller as usize].is_o3(Ordering::Relaxed), "caller runs O3 code");
        assert_eq!(u.ip_summaries.get(helper).is_some_and(|s| s.is_pure() && s.is_speculatable()), !live, "helper: {:?}", u.ip_summaries.get(helper));
        assert_eq!(u.fact_deps.ip_summary_of(caller).contains(&helper), !live, "caller's code is on helper's summary: {:?}", u.fact_deps.ip_summary_of(caller));
        if live {
            // a body no edit names is replaced all the same when it holds a copy of one that is
            let std_slot = (0..u.fns.len() as u32).find(|&s| matches!(u.fns[s as usize].key(), FnKey::Inst(..)) && !u.patchable(s)).expect("a std fn's slot");
            let mut body = Func::new("std".into(), 0);
            assert!(u.stable_body(std_slot, &body) && !u.stable_body(helper, &body));
            body.aux_mut().inl_slots.push(helper);
            assert!(!u.stable_body(std_slot, &body));
        }
        assert_eq!(run("O3 code"), 0);

        let lib = crate::vfs::normalize_path(&dir.0.join("app/src/lib.rs").to_string_lossy());
        let (path, file) = unsafe { (*up).prog.current_source_files(|q| crate::vfs::normalize_path(q) == lib) }.into_iter().next().expect("the app's lib.rs");
        let edited = LIVE.replace("let y = x ^ (x >> 7);", "COUNT.fetch_add(1, Ordering::Relaxed); let y = x ^ (x >> 7);");
        assert_ne!(edited, LIVE);
        let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path, src: edited.into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "a body edit patches: {:?}", outcome.lines);
        assert!(u.ip_summaries.get(helper).is_none(), "the edit drops helper's summary");
        assert_eq!(run("after the edit"), ITERS, "every iteration calls the edited helper");
        let o3 = unsafe { export_o3_rir(up, caller) }.expect("caller's O3 RIR after the edit");
        assert_eq!(call_blocks(&o3, helper), (1, 1), "a helper that counts stays in the loop\n{}", o3.dump());
        assert!(unsafe { compile_tier1(up, caller) }, "caller gets O3 code again");
        assert!(u.ip_summaries.get(helper).is_none_or(|s| !s.is_pure() && !s.is_readonly() && !s.is_speculatable()), "the new helper writes a static: {:?}", u.ip_summaries.get(helper));
        assert_eq!(run("O3 code after the edit"), 2 * ITERS, "the O3 code built after the edit calls it every iteration too");
        std::mem::forget(u);
    });
}

const OVERRIDE: &str = r#"use std::sync::atomic::{AtomicU64, Ordering};
pub static COUNT: AtomicU64 = AtomicU64::new(0);
pub trait Shape {
    fn sides() -> u64;
    #[inline(never)] fn weight(x: u64) -> u64 { let y = x ^ (x >> 7); y.wrapping_mul(31) }
}
pub struct Sq;
impl Shape for Sq { fn sides() -> u64 { 4 } }
#[inline(never)] pub fn caller(n: u64, seed: u64) -> u64 {
    let mut acc = 0u64;
    let mut i = 0u64;
    while i < n { acc = acc.wrapping_add(<Sq as Shape>::weight(seed) ^ i); i += 1; }
    acc
}
pub fn run_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    io[1] = caller(io[0], 77).wrapping_add(<Sq as Shape>::sides());
    io[2] = COUNT.load(Ordering::Relaxed);
}
"#;

/// A live edit that adds an override of a trait's provided method to an impl that stays: the
/// slot of the default method's instance becomes a forwarder to the override
/// (`retarget_overrides`). `caller`'s O3 code kept a direct call of that slot and, the default
/// body being pure, hoisted it out of its loop; the override counts its calls. The edit builds
/// `caller` again though it inlined nothing (it read the slot's summary: `fact_readers`), and
/// the next run counts one call per iteration. A live session takes no summary of it.
#[test]
fn ip_summary_hot_reload_trait_override_rebuilds_caller() {
    in_child("ip_summary_hot_reload_trait_override_rebuilds_caller", &["override", "live-override"], |case| {
        let live = case == "live-override";
        let dir = TempDir::new(case);
        let (mut u, ids) = std_unit(&dir, OVERRIDE, &["caller", "run_into"], true, live, &[]);
        let up = &mut *u as *mut Unit;
        let [caller, entry]: [u32; 2] = ids.try_into().unwrap();
        let want = (0..ITERS).fold(0u64, |acc, i| acc.wrapping_add((77u64 ^ (77 >> 7)).wrapping_mul(31) ^ i)).wrapping_add(4);
        let run = |what: &str| {
            let mut io = [ITERS, 0, 0];
            run_io(up, entry, &mut io, what);
            assert_eq!(io[1], want, "{what}: caller's result");
            io[2]
        };
        assert_eq!(run("first code"), 0);
        let o3 = unsafe { export_o3_rir(up, caller) }.expect("caller's O3 RIR");
        // (the default method's instance at `Sq`: the one slot `caller` calls)
        let weight = o3.blocks.iter().flat_map(|b| b.insts).find_map(|i| match i {
            _ if let Some(relax_backend::rir::CallRef { callee: Callee::Fn(c), .. }) = o3.ops.as_call(i) => Some(c),
            _ => None,
        }).expect("caller calls the default `weight`");
        assert!(u.fns[weight as usize].name().contains("weight"), "caller's callee: {}", u.fns[weight as usize].name());
        assert_eq!(call_blocks(&o3, weight), (1, live as usize), "the pure default `weight(seed)` is hoisted out of the loop unless an edit can replace it\n{}", o3.dump());
        assert!(unsafe { compile_tier1(up, caller) }, "caller gets O3 code");
        assert!(u.fns[caller as usize].is_o3(Ordering::Relaxed), "caller runs O3 code");
        assert_eq!(u.fact_deps.ip_summary_of(caller).contains(&weight), !live, "caller's code is on the default method's summary: {:?}", u.fact_deps.ip_summary_of(caller));
        assert!(!u.copies_of(weight).contains(&caller), "and holds no copy of it");
        assert_eq!(run("O3 code"), 0);

        let lib = crate::vfs::normalize_path(&dir.0.join("app/src/lib.rs").to_string_lossy());
        let (path, file) = unsafe { (*up).prog.current_source_files(|q| crate::vfs::normalize_path(q) == lib) }.into_iter().next().expect("the app's lib.rs");
        let edited = OVERRIDE.replace("fn sides() -> u64 { 4 } }", "fn sides() -> u64 { 4 } #[inline(never)] fn weight(x: u64) -> u64 { COUNT.fetch_add(1, Ordering::Relaxed); let y = x ^ (x >> 7); y.wrapping_mul(31) } }");
        assert_ne!(edited, OVERRIDE);
        let outcome = unsafe { crate::reload::apply(up, vec![crate::reload::Edit { file, path, src: edited.into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "an added override patches: {:?}", outcome.lines);
        assert_eq!(run("after the edit"), ITERS, "every iteration calls the override: caller's code built on the default body's summary is gone");
        assert!(unsafe { compile_tier1(up, caller) }, "caller gets O3 code again");
        assert_eq!(run("O3 code after the edit"), 2 * ITERS, "the O3 code built after the edit calls it every iteration too");
        std::mem::forget(u);
    });
}

const TWINS: &str = "#[inline(never)] pub fn leaf(x: u64) -> u64 { (x ^ 9).wrapping_mul(5) }\npub fn run_into(io: *mut [u64; 3]) { let io = unsafe { &mut *io }; io[1] = leaf(io[0]); }\n";

/// SPEC-V and the sandbox: a body whose verdict is pending gives no summary (its facts are
/// withheld until the verdict is clean), nor does a sandbox or unverified-mode twin; the same
/// body with a clean verdict does.
#[test]
fn ip_summary_skips_unverified_and_sandbox_callees() {
    in_child("ip_summary_skips_unverified_and_sandbox_callees", &["twins"], |_| {
        let dir = TempDir::new("twins");
        let (mut u, ids) = std_unit(&dir, TWINS, &["leaf", "run_into"], false, false, &[]);
        let up = &mut *u as *mut Unit;
        let [leaf, entry]: [u32; 2] = ids.try_into().unwrap();
        let mut io = [3, 0, 0];
        run_io(up, entry, &mut io, "first code");
        assert_eq!(io[1], (3u64 ^ 9).wrapping_mul(5));
        let (sandbox, plain) = crate::owner::call(crate::owner::Class::Program, || unsafe {
            build_rir_mode(up, leaf, RirMode::Normal).unwrap();
            let u = &mut *up;
            let twins = (u.fn_id(FnKey::Sandbox(leaf)), u.fn_id(FnKey::Plain(leaf)));
            // (a twin holds the base slot's body)
            let rir = u.fns[leaf as usize].meta().rir.clone();
            u.fns[twins.0 as usize].meta_mut().rir = rir.clone();
            u.fns[twins.1 as usize].meta_mut().rir = rir;
            twins
        });
        assert!(u.fns[leaf as usize].meta().rir.is_some(), "leaf has RIR to read");
        let asks = [leaf, sandbox, plain];
        u.fns[leaf as usize].set_unverified(true, Ordering::Relaxed);
        let (sums, deps, _) = unsafe { collect_ip_summaries(up, &asks) };
        assert!(sums.is_empty() && deps.is_empty(), "no verdict yet, and twins: no summary ({sums:?})");
        assert!(asks.iter().all(|&s| u.ip_summaries.get(s).is_none()), "nothing is kept for them");
        u.fns[leaf as usize].set_unverified(false, Ordering::Relaxed);
        let (sums, deps, _) = unsafe { collect_ip_summaries(up, &asks) };
        assert_eq!(sums.iter().map(|x| x.0).collect::<Vec<_>>(), [leaf], "the verified body alone has a summary");
        assert!(sums[0].1.is_pure() && sums[0].1.is_speculatable(), "leaf: {:?}", sums[0].1);
        assert_eq!(deps, [leaf], "whoever uses it reads leaf's body");
        assert!(u.ip_summaries.get(sandbox).is_none() && u.ip_summaries.get(plain).is_none(), "a twin never gets one");
        std::mem::forget(u);
    });
}

const CYCLE: &str = r#"#[inline(never)] pub fn a(p: &mut u64, n: u64) -> u64 { if n == 0 { 0 } else { b(p, n - 1) } }
#[inline(never)] pub fn b(p: &mut u64, n: u64) -> u64 { if n == 0 { 1 } else { c(p, n - 1) } }
#[inline(never)] pub fn c(p: &mut u64, n: u64) -> u64 { *p = n; if n == 0 { 2 } else { a(p, n - 1) } }
#[inline(never)] pub fn x(v: u64, n: u64) -> u64 { if n == 0 { v } else { y(v ^ n, n - 1) } }
#[inline(never)] pub fn y(v: u64, n: u64) -> u64 { if n == 0 { v } else { z(v ^ n, n - 1) } }
#[inline(never)] pub fn z(v: u64, n: u64) -> u64 { if n == 0 { v } else { x(v ^ n, n - 1) } }
pub fn run_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    let mut cell = 0u64;
    io[1] = a(&mut cell, io[0]) + cell;
    io[2] = x(1, io[0]);
}
"#;

/// A call cycle is solved as one: in `a -> b -> c -> a` the store is in `c` alone, and it takes
/// a round per member to reach `a`, so none of the three is readonly or pure (a fixed number of
/// rounds had left `a` readonly). The cycle `x -> y -> z -> x` stores nothing: its members are
/// pure, and like every member of a cycle not known to return, so never speculatable.
#[test]
fn ip_summary_scc_cycle_with_store_is_not_readonly() {
    in_child("ip_summary_scc_cycle_with_store_is_not_readonly", &["cycle"], |_| {
        let dir = TempDir::new("cycle");
        let (mut u, ids) = std_unit(&dir, CYCLE, &["a", "b", "c", "x", "y", "z", "run_into"], false, false, &[]);
        let up = &mut *u as *mut Unit;
        let entry = ids[6];
        let mut io = [7, 0, 0];
        run_io(up, entry, &mut io, "first code");
        // n = 7: a(7) b(6) c(5) a(4) b(3) c(2) a(1) b(0) = 1, the last store is c's 2
        assert_eq!((io[1], io[2]), (1 + 2, 1 ^ 7 ^ 6 ^ 5 ^ 4 ^ 3 ^ 2 ^ 1));
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            for &s in &ids[..6] {
                build_rir_mode(up, s, RirMode::Normal).unwrap();
            }
        });
        // asked from `a`: `c`, the storing member, is two calls away
        let (sums, _, missing) = unsafe { collect_ip_summaries(up, &[ids[0], ids[3]]) };
        assert!(missing.is_empty(), "every member has RIR: {missing:?}");
        for (k, name) in ["a", "b", "c"].iter().enumerate() {
            let s = u.ip_summaries.get(ids[k]).unwrap_or(IpSummary::UNKNOWN);
            assert!(!s.is_readonly() && !s.is_pure() && !s.is_willreturn() && !s.is_speculatable(), "{name} reaches c's store: {s:?}");
        }
        assert!(sums.iter().all(|x| x.0 != ids[0] || !x.1.is_readonly()), "a's answer to its asker: {sums:?}");
        for (k, name) in ["x", "y", "z"].iter().enumerate() {
            let s = u.ip_summaries.get(ids[3 + k]).unwrap_or_else(|| panic!("{name} has a summary"));
            assert!(s.is_pure() && s.is_readonly(), "{name} only computes: {s:?}");
            assert!(!s.is_willreturn() && !s.is_speculatable(), "{name} is in a cycle: not known to return: {s:?}");
        }
        std::mem::forget(u);
    });
}

#[test]
fn ip_summary_does_not_hoist_unreachable_closure_out_of_loop() {
    in_child("ip_summary_does_not_hoist_unreachable_closure_out_of_loop", &["unreachable", "literal"], |case| {
        let dir = TempDir::new(case);
        let source = r#"
#[inline]
fn decode(x: u64) -> u64 {
    if (x & 3) == 3 {
        let opt = if (x >> 32) == 1 { Some(42u64) } else { None };
        opt.unwrap_or_else(|| unsafe { core::hint::unreachable_unchecked() })
    } else {
        x & 3
    }
}
pub fn run_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    let mut acc = 0u64;
    let mut i = 0u64;
    while i < io[0] {
        acc = acc.wrapping_add(decode(io[1]));
        i += 1;
    }
    io[2] = acc;
}
"#;
        // A named closure exercises the interprocedural edge. A literal
        // puts the trap directly in decode's cold arm during lowering.
        let named = source.replace("opt.unwrap_or_else(|| unsafe { core::hint::unreachable_unchecked() })",
            "let fallback = || -> u64 { unsafe { core::hint::unreachable_unchecked() } }; opt.unwrap_or_else(fallback)");
        let literal = case == "literal";
        let (mut u, ids) = std_unit(&dir, if literal { source } else { &named }, &["decode", "run_into"], false, false, &[]);
        let [decode, entry]: [u32; 2] = ids.try_into().unwrap();
        let up = &mut *u as *mut Unit;
        let run = |n, x, expected, tier| {
            let mut io = [n, x, 0];
            run_io(up, entry, &mut io, tier);
            assert_eq!(io[2], expected, "{tier}, {n} iterations");
        };
        run(10, 2, 20, "baseline");

        // The baseline input skips the cold arm. Lower its callees without executing it.
        let (closure, trap) = crate::owner::call(crate::owner::Class::Program, || unsafe {
            build_rir_mode(up, decode, RirMode::Normal).unwrap();
            let closure = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Closure(_, _, parent) if parent == decode));
            assert_eq!(closure.is_none(), literal, "only the literal can bypass the closure slot");
            if let Some(slot) = closure {
                build_rir_mode(up, slot as u32, RirMode::Normal).unwrap();
            }
            let trap = u.fns.iter().position(|f| matches!(*f.key(), FnKey::Inst(d, _) if u.prog.def(d).krate == u.core_crate && u.prog.name(d) == "unreachable_unchecked"))
                .expect("core::hint::unreachable_unchecked") as u32;
            build_rir_mode(up, trap, RirMode::Normal).unwrap();
            (closure.map(|id| id as u32), trap)
        });
        let targets = [trap, closure.unwrap_or(decode)];
        let (sums, _, _) = unsafe { collect_ip_summaries(up, &targets) };
        for id in targets {
            let name = u.fns[id as usize].name();
            let (_, s) = sums.iter().find(|(slot, _)| *slot == id).unwrap_or_else(|| panic!("missing summary for {name}"));
            assert!(!s.is_willreturn() && !s.is_speculatable(), "{name}: {s:?}");
        }
        let o3 = unsafe { export_o3_rir(up, entry) }.expect("run_into's O3 RIR");
        if let Some(closure) = closure {
            let (sites, looped) = call_blocks(&o3, closure);
            assert!(sites > 0 && sites == looped, "every fallback call must stay in the loop\n{}", o3.dump());
        }
        assert!(unsafe { compile_tier1(up, entry) }, "install O3 for run_into");
        assert!(u.fns[entry as usize].is_o3(Ordering::Relaxed), "run_into uses O3");
        run(10, 2, 20, "O3");
        run(10, (1 << 32) | 3, 420, "O3");
        run(0, 3, 0, "O3");
        std::mem::forget(u);
    });
}
