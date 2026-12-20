//! `makepad test <package>`: the crate's `#[test]` fns, as rustc's `--test` collects them
//! (rustc_builtin_macros/src/test.rs: `#[test]`, `#[ignore]`, `#[should_panic(expected = ..)]`,
//! the test name = the fn's module path inside its crate), handed as one table to the harness that
//! runs in the program (std::relax::test::main: libtest's semantics).

use crate::jit::{self, FnKey, Unit};
use crate::program::{DefId, DefKind};

#[path = "harness_live.rs"]
pub(crate) mod live;
#[path = "harness_reach.rs"]
pub(crate) mod reach;

/// The loader's side of std::relax::test::Test (repr(C), same field order).
#[repr(C)]
struct Test {
    name: *const u8,
    name_len: usize,
    run: usize,
    start: usize,
    ignore: u32,
    should_panic: u32,
    expected: *const u8,
    expected_len: usize,
    file: *const u8,
    file_len: usize,
    line: u32,
    col: u32,
    result: u32,
    selected: u32,
    eligible: u32,
}

#[repr(C)]
struct Tests {
    tests: *mut Test,
    len: usize,
    code: i32,
    next: usize,
    fault: usize,
    reach: usize,
    context: usize,
    revision: u64,
    verbose: u32,
    unmatched: u32,
}

/// `makepad test` started this process as one of its targets (TEST_PACKAGE_ENV): read once at the
/// start (`take_test_package`) and taken out of the environment, so neither the program nor a
/// process it starts sees it. A test that runs its own binary again (with a filter) starts a test
/// binary of its own, whose exit is libtest's: carried, the name made that child's no-match exit
/// NO_TESTS_EXIT.
static TEST_PACKAGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// At the process start, before any thread reads the environment (session_from_env).
pub(crate) fn take_test_package() {
    if std::env::var_os(makepad_remote::hot::TEST_PACKAGE_ENV).is_some() {
        std::env::remove_var(makepad_remote::hot::TEST_PACKAGE_ENV);
        TEST_PACKAGE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// TEST_PACKAGE_ENV for the next process of this run (a restart in place, a rebuilt loader): it
/// goes on when this process is a target of `makepad test`, so that run's no-match exit is
/// NO_TESTS_EXIT too, and is taken out otherwise.
pub(crate) fn test_package_env() -> (&'static str, Option<std::ffi::OsString>) {
    (makepad_remote::hot::TEST_PACKAGE_ENV, TEST_PACKAGE.load(std::sync::atomic::Ordering::Relaxed).then(|| "1".into()))
}

/// This process is a target of `makepad test` (test_pkg.rs: a target it runs in its own process).
pub(crate) fn set_test_package(on: bool) {
    TEST_PACKAGE.store(on, std::sync::atomic::Ordering::Relaxed);
}

struct Found {
    def: DefId,
    name: String,
    ignore: bool,
    should_panic: u32,
    expected: String,
}

/// The `#[test]` fns of `krates` (where the background type check of a test run starts).
pub(crate) fn test_fns(prog: &crate::program::Program, krates: &[u32]) -> Vec<DefId> {
    collect(prog, krates).into_iter().map(|f| f.def).collect()
}

/// The `#[test]` fns of `krates` (each crate's root module is not part of the name).
fn collect(prog: &crate::program::Program, krates: &[u32]) -> Vec<Found> {
    let mut out = Vec::new();
    for (i, d) in prog.defs.iter().enumerate() {
        if d.kind != DefKind::Fn || !krates.contains(&d.krate) {
            continue;
        }
        if live::enabled() && prog.mods[d.scope as usize].values.get(&d.name) != Some(&DefId(i as u32)) {
            continue;
        }
        let f = &prog.files[d.file as usize];
        let it = f.ast.item(d.item);
        let (mut test, mut ignore, mut should_panic, mut expected) = (false, false, 0u32, String::new());
        for a in f.ast.list(it.attrs) {
            if a.toks.hi <= a.toks.lo {
                continue;
            }
            let toks: Vec<&str> = (a.toks.lo..a.toks.hi).map(|t| f.tok_text(t)).collect();
            match toks[0] {
                "test" if toks.len() == 1 => test = true,
                "ignore" => ignore = true,
                "should_panic" => (should_panic, expected) = should_panic_attr(&toks),
                _ => {}
            }
        }
        if !test {
            continue;
        }
        let path = prog.def_path(DefId(i as u32));
        let name = path.split_once("::").map_or(path.clone(), |(_, rest)| rest.to_string());
        out.push(Found { def: DefId(i as u32), name, ignore, should_panic, expected });
    }
    out
}

/// `#[should_panic]`'s tokens: 1, or 2 with the `expected` text.
fn should_panic_attr(toks: &[&str]) -> (u32, String) {
    // `should_panic = ".."` or `should_panic(expected = "..")`
    match toks.iter().position(|t| *t == "=").and_then(|k| toks.get(k + 1)) {
        Some(lit) => (2, relax_front::lit::unescape_str(lit)),
        None => (1, String::new()),
    }
}

/// Test fn `d`'s `#[should_panic]`: 0 without one, 1, or 2 with the `expected` text.
pub(crate) fn should_panic_of(prog: &crate::program::Program, d: DefId) -> (u32, String) {
    let def = prog.def(d);
    let f = &prog.files[def.file as usize];
    for a in f.ast.list(f.ast.item(def.item).attrs) {
        if a.toks.hi > a.toks.lo && f.tok_text(a.toks.lo) == "should_panic" {
            let toks: Vec<&str> = (a.toks.lo..a.toks.hi).map(|t| f.tok_text(t)).collect();
            return should_panic_attr(&toks);
        }
    }
    (0, String::new())
}

fn find_fn(u: &Unit, path: &str) -> Option<DefId> {
    (0..u.prog.defs.len() as u32).map(DefId).find(|d| u.prog.def(*d).kind == DefKind::Fn && u.prog.def_path(*d) == path)
}

/// Runs each crate's tests through the program's harness, crate after crate as cargo runs test
/// binaries (`label`: what cargo's "Running" line names); the exit status: libtest's (101 after a
/// failing crate; the crates after it still run), and for a target of `makepad test`
/// (`TEST_PACKAGE`) NO_TESTS_EXIT when the filters ran no test in any crate, which `makepad test`
/// sums over its targets.
pub(crate) fn run(u: &mut Unit, up: *mut Unit, groups: &[(String, u32)]) -> i32 {
    let (mut code, mut matched, mut unmatched) = (0, false, false);
    for (label, krate) in groups {
        // a silent run's stderr is the program's (a test re-running itself reads it)
        if !crate::run::silent() {
            eprintln!("     Running {label}");
        }
        let (c, none) = match run_crate(u, up, *krate) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("relax test: {e}");
                (101, false)
            }
        };
        if none {
            unmatched = true;
            continue;
        }
        matched = true;
        if c != 0 {
            code = 101;
        }
    }
    if unmatched && !matched && TEST_PACKAGE.load(std::sync::atomic::Ordering::Relaxed) { makepad_remote::hot::NO_TESTS_EXIT } else { code }
}

struct Run {
    up: *mut Unit,
    krate: u32,
    found: Vec<Found>,
    table: Vec<Test>,
    why: Option<String>,
    initial: bool,
    overhead_ms: f64,
}

/// Recollect after an edit so added tests and changed attributes take the same filters.
fn prepare(u: &mut Unit, krate: u32) -> Result<(Vec<Found>, Vec<Test>, u64), String> {
    let started = std::time::Instant::now();
    let _k = crate::zone_alloc::kept();
    let found = collect(&u.prog, &[krate]);
    let main = find_fn(u, "std::relax::test::main").ok_or("std has no relax::test::main (the test harness)")?;
    let start = find_fn(u, "std::relax::test::__relax_test_start");
    let (addrs, main_entry) = crate::owner::call(crate::owner::Class::Program, || -> Result<_, String> {
        let mut addrs = Vec::with_capacity(found.len());
        for t in &found {
            let ret = u.tcx.fn_sig(&u.prog, t.def).map(|s| s.ret);
            let id = u.fn_id(FnKey::Inst(t.def, Vec::new()));
            let run = u.entry(id) as usize;
            // a test returning a value runs through Termination (libtest assert_test_result)
            let start = match ret {
                Some(r) if r != u.tcx.tys.unit => {
                    let sd = start.ok_or("std has no relax::test::__relax_test_start")?;
                    let sid = u.fn_id(FnKey::Inst(sd, vec![r]));
                    u.entry(sid) as usize
                }
                _ => 0,
            };
            addrs.push((run, start));
        }
        let id = u.fn_id(FnKey::Inst(main, Vec::new()));
        Ok((addrs, u.entry(id)))
    })?;
    let table: Vec<Test> = found
        .iter()
        .zip(&addrs)
        .map(|(t, &(run, start))| Test {
            name: t.name.as_ptr(),
            name_len: t.name.len(),
            run,
            start,
            ignore: t.ignore as u32,
            should_panic: t.should_panic,
            expected: t.expected.as_ptr(),
            expected_len: t.expected.len(),
            file: std::ptr::null(),
            file_len: 0,
            line: 0,
            col: 0,
            result: 0,
            selected: 1,
            eligible: 0,
        })
        .collect();
    if u.session.options.verbose {
        eprintln!("relax test timing: prepare_ms={:.3} tests={} reused=false", started.elapsed().as_secs_f64() * 1000.0, table.len());
    }
    Ok((found, table, main_entry))
}

/// Owns the table and all the strings its rows point into until the harness returns.
/// The program copies test descriptions before handing them to worker threads.
pub(crate) struct Prepared {
    main: u64,
    tests: Tests,
    run: Run,
}

// SAFETY: the table points into the owned vectors and strings, whose buffers do not
// move. Only the live CLI callback uses the unit pointer, on the Program owner.
unsafe impl Send for Prepared {}

impl Prepared {
    /// The caller keeps this allocation in place until the call returns.
    pub(crate) fn entry(&mut self) -> (u64, u64) {
        if self.tests.next != 0 { self.tests.context = &mut self.run as *mut Run as usize; }
        (self.main, &mut self.tests as *mut Tests as u64)
    }

    pub(crate) fn result(&self) -> (i32, bool) {
        // SAFETY: the JIT has returned and no worker accesses the loader's table.
        unsafe { (std::ptr::read_volatile(&self.tests.code), std::ptr::read_volatile(&self.tests.unmatched) != 0) }
    }
}

pub(crate) fn prepare_entry(u: &mut Unit, krate: u32, live: bool) -> Result<Box<Prepared>, String> {
    let _k = crate::zone_alloc::kept();
    let (found, mut table, main) = crate::owner::call(crate::owner::Class::Program, || prepare(u, krate))?;
    if live { reach::reset(table.len()); }
    let tests = Tests {
        tests: table.as_mut_ptr(), len: table.len(), code: 101,
        next: if live { next_run as *const () as usize } else { 0 },
        fault: if live { live::take_fault as *const () as usize } else { 0 },
        reach: if live { reach::test as *const () as usize } else { 0 },
        context: 0, revision: 0, verbose: u.session.options.verbose as u32, unmatched: 0,
    };
    let run = Run { up: u, krate, found, table, why: None, initial: true, overhead_ms: 0.0 };
    Ok(Box::new(Prepared { main, tests, run }))
}

/// The program's exit status and whether its filters ran no test (`Tests::unmatched`).
fn run_crate(u: &mut Unit, up: *mut Unit, krate: u32) -> Result<(i32, bool), String> {
    let mut prepared = prepare_entry(u, krate, live::enabled())?;
    let (main_entry, tests) = prepared.entry();
    let _program = crate::os::program_thread();
    match unsafe { jit::call_jit(up, main_entry, tests) } {
        Ok(_) => Ok(prepared.result()),
        Err(p) => Err(format!("the test harness {}: {}", p.kind, p.message)),
    }
}

/// The program calls only after its test threads joined; no program frame reads the old table.
extern "C" fn next_run(t: *mut Tests, ms: f64) -> u32 {
    jit::host_boundary("test next run", || unsafe {
        let _k = crate::zone_alloc::kept();
        let t = &mut *t;
        let run = &mut *(t.context as *mut Run);
        if run.initial {
            let n = run.table.iter().filter(|t| t.eligible != 0 && t.result != 3).count();
            run.why = Some(format!("unknown reach: {n} tests"));
            run.initial = false;
        }
        let mut v = live::Verdict { ran: 0, passed: 0, ignored: 0, failures: Vec::new(), stale: Vec::new(), why: run.why.clone(), skipped: 0, tests: Vec::with_capacity(run.table.len()) };
        for (test, found) in run.table.iter().zip(&run.found) {
            let status = match test.result {
                1 => live::TestStatus::Passed,
                2 => live::TestStatus::Failed,
                3 => live::TestStatus::Ignored,
                _ => live::TestStatus::Filtered,
            };
            v.tests.push(live::TestResult { name: found.name.clone(), status, ran: test.selected != 0 && matches!(test.result, 1 | 2) });
            if test.result != 0 && test.selected == 0 { v.skipped += 1; }
            if matches!(test.result, 1 | 2) && test.selected != 0 { v.ran += 1; }
            match test.result {
                1 => v.passed += 1,
                2 => {
                    v.failures.push(found.name.clone());
                    if test.selected == 0 { v.stale.push(found.name.clone()); }
                }
                3 => v.ignored += 1,
                _ => {}
            }
        }
        t.code = if v.failures.is_empty() { 0 } else { 101 };
        let edit = live::complete(v, ms + run.overhead_ms);
        let started = std::time::Instant::now();
        crate::owner::call(crate::owner::Class::Program, || {
            let u = &mut *run.up;
            run.why = match edit.changed.as_deref() {
                None => Some("non-body edit".to_string()),
                Some(changed) => {
                    // an unattributed changed fn may run in any test: all; so may one no test
                    // reached here (it runs in a process a test started, or before the captures,
                    // or is reached only through data such as Splash script): when unsure, run.
                    // A test whose reach is unknown (it never finished a recorded run) or that
                    // started a process (an app it drives) reruns itself, the rest by reach
                    let (reach, unattributed) = reach::snapshot(u);
                    let why = changed.iter().find(|d| unattributed.contains(*d)).map(|d| format!("unattributed: {}", u.prog.def_path(*d)))
                        .or_else(|| changed.iter().find(|d| !reach.iter().any(|r| r.reaches(**d))).map(|d| format!("reached by no test here: {}", u.prog.def_path(*d))));
                    for (i, test) in run.table.iter_mut().enumerate() {
                        let unknown = reach.get(i).is_none_or(|r| r.unknown || r.spawned);
                        test.selected = (test.eligible != 0 && (why.is_some() || unknown ||
                            test.result != 3 && reach[i].affected(changed))) as u32;
                    }
                    why
                }
            };
            if edit.changed.is_none() {
                match prepare(u, run.krate) {
                    Ok((found, table, _)) => {
                        run.table = table;
                        run.found = found;
                        reach::reset(run.table.len());
                        t.tests = run.table.as_mut_ptr();
                        t.len = run.table.len();
                        t.revision += 1;
                    }
                    Err(e) => { eprintln!("relax test: {e}"); t.code = 101; return 0; }
                }
            }
            for (i, test) in run.table.iter().enumerate() {
                if test.selected != 0 { reach::pending(i); }
            }
            run.overhead_ms = started.elapsed().as_secs_f64() * 1000.0;
            if t.verbose != 0 {
                let changed: Vec<_> = edit.changed.iter().flatten().map(|d| u.prog.def_path(*d)).collect();
                eprintln!("relax test selection: changed={changed:?} select_ms={:.3} why={:?}", run.overhead_ms, run.why);
            }
            1
        })
    })
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    live::reset_statics();
    reach::reset_statics();
}

#[cfg(test)]
mod tests {
    use super::*;

    // The first test asks the loader to build the second test and its return value's adapter
    // (their addresses come in as argv[0]): with `--precompile` the harness built them, with all
    // they call, before the first test started, so nothing is left to build.
    const SOURCE: &str = r#"
use std::sync::atomic::{AtomicU32, Ordering};
static RAN: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
extern "C" {
    fn __relax_precompile(roots: *const usize, len: usize, exhaustive: bool) -> u64;
}
#[test]
fn chosen_first() {
    let roots: Vec<usize> = std::env::args().next().unwrap().split(',').map(|s| s.parse().unwrap()).collect();
    let built = unsafe { __relax_precompile(roots.as_ptr(), roots.len(), true) };
    assert_eq!(built, 0, "a selected test still had code to build when the first test started");
    RAN[0].fetch_add(1, Ordering::SeqCst);
}
#[test]
fn chosen_second() -> Result<(), String> {
    RAN[1].fetch_add(1, Ordering::SeqCst);
    Ok(())
}
#[test]
#[ignore]
fn chosen_ignored() {
    panic!("an ignored test ran");
}
#[test]
fn other() {
    panic!("a filtered-out test ran");
}
pub fn ran(out: *mut [u32; 2]) {
    unsafe { *out = [RAN[0].load(Ordering::SeqCst), RAN[1].load(Ordering::SeqCst)] };
}

#[inline(never)] fn table_a() -> u32 { 1 }
#[inline(never)] fn table_b() -> u32 { 2 }
static TABLE: [fn() -> u32; 2] = [table_a, table_b];

#[inline(never)] fn slice_a() -> u32 { 3 }
#[inline(never)] fn slice_b() -> u32 { 4 }
const C: &[fn() -> u32] = &[slice_a, slice_b];

#[inline(never)] fn deep_a() -> u32 { 5 }
#[inline(never)] fn deep_b() -> u32 { 6 }
const D0: &[fn() -> u32] = &[deep_a, deep_b];
const D1: &&[fn() -> u32] = &D0;
const D2: &&&[fn() -> u32] = &D1;
const D3: &&&&[fn() -> u32] = &D2;
const D4: &&&&&[fn() -> u32] = &D3;
const D5: &&&&&&[fn() -> u32] = &D4;
const D6: &&&&&&&[fn() -> u32] = &D5;
const D7: &&&&&&&&[fn() -> u32] = &D6;

#[inline(never)] fn method_leaf() -> u32 { 7 }
trait Tr: Sync { fn value(&self) -> u32; }
struct S;
impl Tr for S {
    #[inline(never)] fn value(&self) -> u32 { method_leaf() + 1 }
}
static OBJ: &dyn Tr = &S;

#[inline(never)] fn prefix() -> u32 { 9 }
#[inline(never)] fn inner_a() -> u32 { 10 }
#[inline(never)] fn inner_b() -> u32 { 11 }
static TABLE2: [fn() -> u32; 3] = [prefix, inner_a, inner_b];
static INNER: &[fn() -> u32] = TABLE2.split_at(1).1;

pub fn root(i: usize) -> u32 {
    let deep = *******D7;
    TABLE.get(i).map_or(0, |f| f())
        + C.get(i).map_or(0, |f| f())
        + deep.get(i).map_or(0, |f| f())
        + OBJ.value()
        + INNER.get(i).map_or(0, |f| f())
}

pub fn root_into(out: *mut u32) {
    unsafe { *out = root(1) };
}

#[inline(never)] fn late_a() -> u32 { 12 }
#[inline(never)] fn late_b() -> u32 { 13 }
#[inline(never)] fn late_call() -> u32 { 14 }
static LATE: [fn() -> u32; 2] = [late_a, late_b];
#[inline(never)] pub fn later(i: usize) -> u32 { LATE.get(i).map_or(0, |f| f()) + late_call() }

pub fn later_into(out: *mut u32) {
    unsafe { *out = later(1) };
}
"#;

    /// Precompile builds the selected tests before the first starts. It also builds functions
    /// reached only through data, including after a settle.
    #[test]
    fn precompile_builds_what_the_selected_tests_reach() {
        isolated_test!(precompile_builds_what_the_selected_tests_reach);
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let dir = std::env::temp_dir().join(format!("relax-harness-precompile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, SOURCE).unwrap();
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "harness_fixture", true).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { jit::UNIT = up };
        let slot = |u: &mut Unit, path: &str| {
            let d = find_fn(u, path).unwrap_or_else(|| panic!("no {path}"));
            u.fn_id(FnKey::Inst(d, Vec::new()))
        };
        let roots = crate::owner::call(crate::owner::Class::Program, || {
            let second = find_fn(&u, "harness_fixture::chosen_second").unwrap();
            let ret = u.tcx.fn_sig(&u.prog, second).unwrap().ret;
            let start = find_fn(&u, "std::relax::test::__relax_test_start").unwrap();
            let adapter = u.fn_id(FnKey::Inst(start, vec![ret]));
            let second = slot(&mut u, "harness_fixture::chosen_second");
            format!("{},{}", u.entry(second), u.entry(adapter))
        });
        jit::set_program_args(vec![roots.into_bytes(), b"chosen".to_vec(), b"--precompile".to_vec(), b"--test-threads=1".to_vec()]);
        assert_eq!(run(&mut u, up, &[("fixture".into(), krate)]), 0, "the selected tests pass");
        let (unbuilt, ran) = crate::owner::call(crate::owner::Class::Program, || {
            let unbuilt: Vec<bool> = ["harness_fixture::chosen_ignored", "harness_fixture::other"]
                .iter()
                .map(|p| {
                    let id = slot(&mut u, p);
                    !u.fns[id as usize].is_compiled()
                })
                .collect();
            let ran = slot(&mut u, "harness_fixture::ran");
            (unbuilt, u.entry(ran))
        });
        assert_eq!(unbuilt, [true, true], "the ignored and the filtered-out test stay unbuilt");
        let mut counts = [0u32; 2];
        unsafe { jit::call_jit(up, ran, &mut counts as *mut [u32; 2] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(counts, [1, 1], "each selected test ran once");

        // the slot of a fixture function or impl method, by name
        let named = |u: &mut Unit, name: &str| -> u32 {
            let def = u.prog.defs.iter().position(|d| {
                d.krate == krate && u.prog.syms.str(d.name) == name &&
                    (d.kind == DefKind::Fn || d.kind == DefKind::AssocFn && u.prog.def(d.parent).kind == DefKind::Impl)
            }).unwrap_or_else(|| panic!("no fixture function {name}"));
            u.fn_id(FnKey::Inst(DefId(def as u32), Vec::new()))
        };
        const TARGETS: [&str; 10] = ["table_a", "table_b", "slice_a", "slice_b", "deep_a", "deep_b", "value", "method_leaf", "inner_a", "inner_b"];
        let entry = crate::owner::call(crate::owner::Class::Program, || {
            let root_slot = named(&mut *u, "root");
            jit::precompile_from(&[root_slot], true);
            for name in TARGETS {
                let slot = named(&mut *u, name);
                assert!(u.fns[slot as usize].is_compiled(), "precompile missed {name} before the settle");
            }
            let into = named(&mut *u, "root_into");
            u.entry(into)
        });
        // the precompiled code runs: root(1) through every table
        let call = |entry: u64| {
            let mut result = 0u32;
            unsafe { jit::call_jit(up, entry, &mut result as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            result
        };
        assert_eq!(call(entry), 31, "root(1) through the tables before the settle");

        // A settle drops compiled code's RIR, and precompile must still reach through that code:
        // `later` is built alone (its table's targets and its callee stay unbuilt), the settle
        // evicts it, and a precompile from its caller has to build what it reaches.
        let (entries, mut drops) = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let later = named(&mut *u, "later");
            jit::compile_slot(up, later);
            for name in ["late_a", "late_b", "late_call"] {
                let slot = named(&mut *u, name);
                assert!(!u.fns[slot as usize].is_compiled(), "building later alone built {name}");
            }
            let drops = jit::settle_drop(up);
            assert!(u.fns[later as usize].meta().rir.is_none(), "the settle evicted later's RIR");
            let roots = [named(&mut *u, "root"), named(&mut *u, "later_into")];
            jit::precompile_from(&roots, true);
            for &name in TARGETS.iter().chain(&["late_a", "late_b", "late_call"]) {
                let slot = named(&mut *u, name);
                assert!(u.fns[slot as usize].is_compiled(), "precompile after the settle missed {name}");
            }
            let (root_into, later_into) = (named(&mut *u, "root_into"), named(&mut *u, "later_into"));
            ((u.entry(root_into), u.entry(later_into)), drops)
        });
        assert_eq!(call(entries.0), 31, "root(1) after the settle");
        assert_eq!(call(entries.1), 27, "later(1) through its evicted code");
        drops.release();
        // the harness's threads may still be retiring: the unit outlives them, as the CLI's does
        Box::leak(u);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const POOLED: &str = r#"
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
extern "C" { fn pthread_self() -> usize; }
static DROPPED: AtomicUsize = AtomicUsize::new(0);
static BAD: AtomicU32 = AtomicU32::new(0);
static OS: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());
static IDS: Mutex<Vec<std::thread::ThreadId>> = Mutex::new(Vec::new());
static HELD: Mutex<u32> = Mutex::new(0);
struct Counted;
impl Drop for Counted { fn drop(&mut self) { DROPPED.fetch_add(1, SeqCst); } }
thread_local! {
    static PLAIN: Cell<usize> = const { Cell::new(0) };
    static LAZY: Cell<usize> = Cell::new(7);
    static COUNTED: Counted = Counted;
}
fn body(name: &str, dropped_before: usize) {
    if PLAIN.with(|c| c.get()) != 0 { BAD.fetch_or(1, SeqCst); }
    if LAZY.with(|c| c.get()) != 7 { BAD.fetch_or(2, SeqCst); }
    if DROPPED.load(SeqCst) != dropped_before { BAD.fetch_or(4, SeqCst); }
    if std::thread::current().name() != Some(name) { BAD.fetch_or(8, SeqCst); }
    PLAIN.with(|c| c.set(41));
    LAZY.with(|c| c.set(9));
    COUNTED.with(|_| {});
    IDS.lock().unwrap().push(std::thread::current().id());
    OS.lock().unwrap().push((name.to_string(), unsafe { pthread_self() }));
}
#[test] fn a_first() { body("a_first", 0); }
#[test] #[should_panic(expected = "on purpose")] fn b_panics() { body("b_panics", 1); panic!("on purpose"); }
#[test] fn c_after_panic() { body("c_after_panic", 2); }
#[test] fn d_leaves_a_thread() {
    body("d_leaves_a_thread", 3);
    std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_millis(50)));
}
#[test] fn e_after_leak() { body("e_after_leak", 4); }
#[test] fn f_keeps_a_lock() { body("f_keeps_a_lock", 5); std::mem::forget(HELD.lock().unwrap()); }
#[test] fn g_after_lock() { body("g_after_lock", 6); }
pub fn report(out: *mut [u64; 4]) {
    let os = OS.lock().unwrap();
    let at = |n: &str| os.iter().find(|e| e.0 == n).map_or(0, |e| e.1);
    let ids = IDS.lock().unwrap();
    let distinct = (0..ids.len()).all(|i| (0..i).all(|j| ids[i] != ids[j]));
    let reused = at("a_first") != 0 && at("a_first") == at("b_panics") && at("b_panics") == at("c_after_panic") && at("c_after_panic") == at("d_leaves_a_thread");
    let after_leak = at("e_after_leak") != at("d_leaves_a_thread");
    let after_lock = at("g_after_lock") != at("f_keeps_a_lock") && at("f_keeps_a_lock") == at("e_after_leak");
    unsafe { *out = [BAD.load(SeqCst) as u64, reused as u64 | (after_leak as u64) << 1 | (after_lock as u64) << 2, distinct as u64, ids.len() as u64] };
}
"#;

    /// Pooled test workers (std::relax::test, RELAX_TEST_POOLED): each test on a reused worker
    /// sees its thread-locals at their initial values, the previous test's destructors already
    /// run, `thread::current()` named after it with a new id; a `#[should_panic]` test leaves the
    /// worker clean, a test that leaves a thread running or a lock held retires it and the next
    /// one runs on a new worker. (A thread-local destructor that panics aborts, as under rustc:
    /// LocalKey's destructor is `extern "C"`.)
    #[test]
    fn pooled_test_worker_resets_tls_and_thread_name() {
        isolated_test!(pooled_test_worker_resets_tls_and_thread_name);
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        std::env::remove_var("RELAX_TEST_POOLED");
        let dir = std::env::temp_dir().join(format!("relax-harness-pooled-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, POOLED).unwrap();
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "pooled_fixture", true).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { jit::UNIT = up };
        jit::set_program_args(vec![b"pooled".to_vec(), b"--test-threads=1".to_vec()]);
        assert_eq!(run(&mut u, up, &[("pooled".into(), krate)]), 0, "every test passes");
        let entry = crate::owner::call(crate::owner::Class::Program, || {
            let d = find_fn(&u, "pooled_fixture::report").expect("report");
            let id = u.fn_id(FnKey::Inst(d, Vec::new()));
            u.entry(id)
        });
        let mut out = [0u64; 4];
        unsafe { jit::call_jit(up, entry, &mut out as *mut [u64; 4] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out[0], 0, "a test saw a thread-local not at its initial value (1, 2), the last test's destructor not run (4) or the wrong thread name (8)");
        assert_eq!(out[1] & 1, 1, "the first four tests (a should_panic among them) shared one worker");
        assert_eq!(out[1] & 2, 2, "the test after a leaked thread ran on a new worker");
        assert_eq!(out[1] & 4, 4, "the test after one that kept a lock ran on a new worker");
        assert_eq!((out[2], out[3]), (1, 7), "each of the 7 tests had a ThreadId of its own");
        Box::leak(u);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A body whose RIR a settle let go is lowered again when it turns hot: its O3 build installs
    /// and computes what its first code did.
    #[test]
    fn an_evicted_body_tiers_up_to_o3_with_the_same_results() {
        isolated_test!(an_evicted_body_tiers_up_to_o3_with_the_same_results);
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let dir = std::env::temp_dir().join(format!("relax-harness-evicted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, r#"
#[inline(never)] fn step(v: &mut Vec<u64>, i: u64) { v.push(i * 3 + 1); }
#[inline(never)] pub fn work(n: u64) -> u64 {
    let mut v = Vec::new();
    for i in 0..n { step(&mut v, i); if i % 7 == 0 { v.push(i); } }
    v.iter().fold(v.len() as u64, |h, x| h.wrapping_mul(31).wrapping_add(*x))
}
pub fn work_into(out: *mut u64) { unsafe { *out = work(5000) }; }
"#).unwrap();
        let mut session = crate::Session::default();
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "evicted_fixture", false).unwrap();
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { jit::UNIT = up };
        let (work, into, entry) = crate::owner::call(crate::owner::Class::Program, || {
            let slot = |name: &str| {
                let d = find_fn(&u, name).unwrap_or_else(|| panic!("no {name}"));
                u.fn_id(FnKey::Inst(d, Vec::new()))
            };
            let (work, into) = (slot("evicted_fixture::work"), slot("evicted_fixture::work_into"));
            jit::precompile_from(&[into], true);
            (work, into, u.entry(into))
        });
        let call = || {
            let mut out = 0u64;
            unsafe { jit::call_jit(up, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let first = call();
        // (the same program in rustc: 5000 pushes of 3i + 1 and 715 of i)
        let mut want = Vec::new();
        for i in 0..5000u64 { want.push(i * 3 + 1); if i % 7 == 0 { want.push(i); } }
        assert_eq!(first, want.iter().fold(want.len() as u64, |h, x| h.wrapping_mul(31).wrapping_add(*x)));
        let mut drops = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let drops = jit::settle_drop(up);
            for id in [work, into] {
                assert!(u.fns[id as usize].is_compiled() && u.fns[id as usize].meta().rir.is_none(), "the settle evicted slot {id}'s RIR");
            }
            drops
        });
        drops.release();
        for id in [work, into] {
            assert!(unsafe { jit::compile_tier1(up, id) }, "slot {id}'s O3 build lowers it again");
        }
        crate::owner::call(crate::owner::Class::Program, || {
            assert!([work, into].iter().all(|&id| u.fns[id as usize].is_o3(std::sync::atomic::Ordering::Relaxed)), "both run O3 code");
        });
        assert_eq!(call(), first, "the O3 code computes what the first code did");
        Box::leak(u);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- guarded devirtualisation (jit.rs devirt_rewrite)

    const SHAPES: &str = r#"
pub trait Shape { fn area(&self) -> u64; fn grow(&mut self, k: u64); }
pub struct Sq(pub u64); pub struct Rect(pub u64, pub u64); pub struct Tri(pub u64); pub struct Late(pub u64);
impl Shape for Sq { fn area(&self) -> u64 { self.0 * self.0 } fn grow(&mut self, k: u64) { self.0 += k; } }
impl Shape for Rect { fn area(&self) -> u64 { self.0 * self.1 } fn grow(&mut self, k: u64) { self.1 += k; } }
impl Shape for Tri { fn area(&self) -> u64 { self.0 * 3 / 2 } fn grow(&mut self, k: u64) { self.0 += 2 * k; } }
impl Shape for Late { fn area(&self) -> u64 { if self.0 == 13 { panic!("late 13"); } self.0 + 1000 } fn grow(&mut self, k: u64) { self.0 += 3 * k; } }
#[inline(never)] pub fn total(v: &mut [Box<dyn Shape>]) -> u64 {
    let mut t = 0u64;
    for s in v.iter_mut() { t = t.wrapping_mul(31).wrapping_add(s.area()); s.grow(1); }
    t
}
// mode: how many of the types the 90 shapes cycle through
pub fn total_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    let mut v: Vec<Box<dyn Shape>> = Vec::new();
    for i in 0..90u64 {
        v.push(match i % io[0] { 0 => Box::new(Sq(i)), 1 => Box::new(Rect(i, 2)), 2 => Box::new(Tri(i)), _ => Box::new(Late(i)) });
    }
    io[1] = total(&mut v);
}
"#;

    /// `total_into` of SHAPES in rustc.
    fn shapes_total(types: u64) -> u64 {
        let mut t = 0u64;
        for i in 0..90u64 {
            let area = match i % types { 0 => i * i, 1 => i * 2, 2 => i * 3 / 2, _ => i + 1000 };
            t = t.wrapping_mul(31).wrapping_add(area);
        }
        t
    }

    /// A fixture program in this process: its unit, a file of it that a test may edit, and the
    /// slots of `roots`, each `<name>_into(io)` precompiled.
    struct Fixture {
        u: Box<Unit>,
        file: u32,
        dir: std::path::PathBuf,
    }

    impl Fixture {
        fn new(test: &str, source: &str, entries: &[&str]) -> Fixture {
            let dir = std::env::temp_dir().join(format!("relax-harness-{test}-{}", std::process::id()));
            Fixture::open(dir, source, entries, true)
        }

        /// `new` in folder `dir`; `precompiled`: everything the entries reach is built first, else
        /// each fn at its first call.
        fn open(dir: std::path::PathBuf, source: &str, entries: &[&str], precompiled: bool) -> Fixture {
            crate::borrowck::lazy::disable_gandalf();
            if std::env::var_os("RELAX_STD").is_none() {
                std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            }
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("lib.rs");
            std::fs::write(&path, source).unwrap();
            let mut session = crate::Session::default();
            session.options.tyck_ahead = false;
            // (the counted tier is opt-in: RELAX_PGO=1)
            session.options.pgo = true;
            let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "devirt_fixture", false).unwrap();
            crate::layout::set_root_crate(krate);
            let mut tcx = crate::tcx::Tcx::new();
            tcx.collect(&prog);
            assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
            let mut u = Unit::new(prog, tcx, core);
            let up = &mut *u as *mut Unit;
            unsafe { jit::UNIT = up };
            let file = crate::owner::call(crate::owner::Class::Program, || {
                let ids: Vec<u32> = entries.iter().map(|e| {
                    let d = find_fn(&u, &format!("devirt_fixture::{e}")).unwrap_or_else(|| panic!("no {e}"));
                    u.fn_id(FnKey::Inst(d, Vec::new()))
                }).collect();
                if precompiled {
                    jit::precompile_from(&ids, true);
                }
                u.prog.def(find_fn(&u, &format!("devirt_fixture::{}", entries[0])).unwrap()).file
            });
            Fixture { u, file, dir }
        }

        fn up(&self) -> *mut Unit {
            &*self.u as *const Unit as *mut Unit
        }

        fn slot(&mut self, name: &str) -> u32 {
            let up = self.up();
            crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &mut *up;
                let d = find_fn(u, &format!("devirt_fixture::{name}")).unwrap_or_else(|| panic!("no {name}"));
                u.fn_id(FnKey::Inst(d, Vec::new()))
            })
        }

        /// `<entry>(io)`.
        fn call(&mut self, entry: &str, mut io: [u64; 3]) -> [u64; 3] {
            let id = self.slot(entry);
            let up = self.up();
            let entry = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).entry(id) });
            unsafe { jit::call_jit(up, entry, &mut io as *mut [u64; 3] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            io
        }

        /// `root`'s counted build, the calls it records, its O3 build.
        fn tier(&mut self, root: &str, entry: &str, io: [u64; 3], calls: usize) -> u32 {
            let id = self.slot(root);
            let up = self.up();
            assert!(unsafe { jit::counted_build(up, id, false) }, "{root} gets its counted build");
            for _ in 0..calls {
                self.call(entry, io);
            }
            assert!(unsafe { jit::compile_tier1(up, id) }, "{root} gets O3 code");
            assert!(self.u.fns[id as usize].is_o3(std::sync::atomic::Ordering::Relaxed), "{root} runs O3 code");
            id
        }

        /// The names of the slots whose bodies the code of `root` took in.
        fn inlined_into(&self, root: u32) -> Vec<String> {
            (0..self.u.fns.len()).filter(|&c| self.u.copies_of(c as u32).contains(&root)).map(|c| self.u.fns[c].name().to_string()).collect()
        }

        /// How many of `root`'s inlined bodies are impls of `method`.
        fn took(&self, root: u32, types: &[&str], method: &str) -> usize {
            let names = self.inlined_into(root);
            types.iter().filter(|t| names.iter().any(|n| n.contains(*t) && n.ends_with(method))).count()
        }

        fn end(self) {
            // (process exit owns the runtime's teardown)
            let _ = std::fs::remove_dir_all(&self.dir);
            Box::leak(self.u);
        }
    }

    const TYPES: [&str; 4] = ["Sq", "Rect", "Tri", "Late"];

    // ---- run-ahead O3 (jit.rs ahead_o3_item)

    /// `go_into(io)` runs `heavy` only for io[0] != 0; `heavy` calls `inner`.
    const AHEAD: &str = r#"
pub fn inner(x: u64) -> u64 { x.rotate_left(7) ^ 0x9e37 }
#[inline(never)] pub fn heavy(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = t.wrapping_mul(31).wrapping_add(inner(i)); i += 1; } t }
#[inline(never)] pub fn root(n: u64) -> u64 { if n == 0 { 1 } else { heavy(n) } }
pub fn go_into(io: *mut [u64; 3]) { unsafe { (*io)[1] = root((*io)[0]) } }
"#;

    fn ahead_want(n: u64, add: u64) -> u64 {
        (0..n).fold(0u64, |t, i| t.wrapping_mul(31).wrapping_add((i.rotate_left(7) ^ 0x9e37).wrapping_add(add)))
    }

    impl Fixture {
        /// Whether the slot runs O3 code.
        fn o3(&self, id: u32) -> bool {
            let f = &self.u.fns[id as usize];
            f.is_compiled() && crate::inspect::codever::kind_at(&self.u, f.code).tier_name() == "O3"
        }

        /// Code lookups the unit's disk cache has answered.
        fn cache_hits(&mut self) -> u64 {
            let up = self.up();
            crate::owner::call(crate::owner::Class::Program, || unsafe { (&*up).cache.as_ref().map_or(0, |c| (*c.get()).stats.hits as u64) })
        }

        fn run_ahead(&mut self) {
            unsafe { jit::ahead_o3_drain(self.up()) };
        }

        fn standin(&mut self, id: u32) -> Option<u64> {
            let up = self.up();
            unsafe { jit::ahead_o3_standin(up, id) }
        }

        /// Asserts that slot `id` is as one nobody has called, its first code and stand-in ready.
        fn ready_uncalled(&mut self, id: u32, what: &str) {
            let stats = jit::ahead_o3_stats();
            assert!(self.standin(id).is_some(), "{what}: a stand-in: {stats:?}");
            let f = &self.u.fns[id as usize];
            assert!(!f.is_compiled() && f.meta().spec.is_some() && !f.is_o3(std::sync::atomic::Ordering::Relaxed), "{what}: first code waits, not installed and not O3");
            let up = self.up();
            assert!(!unsafe { jit::registered_for_rebuild(up, id) }, "{what}: nothing is built again for it, nor it for another");
        }
    }

    #[test]
    fn ahead_o3_stands_in_for_the_first_call_and_leaves_tiering_as_it_was() {
        isolated_test!(ahead_o3_stands_in_for_the_first_call_and_leaves_tiering_as_it_was);
        let dir = std::env::temp_dir().join(format!("relax-harness-ahead-{}", std::process::id()));
        let mut x = Fixture::open(dir, AHEAD, &["go_into"], false);
        assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
        let (root, heavy) = (x.slot("root"), x.slot("heavy"));
        assert!(!x.u.fns[heavy as usize].is_compiled(), "nothing has called `heavy`");
        let ran = x.u.fns[root as usize].code;
        x.run_ahead();
        x.ready_uncalled(heavy, "`heavy`");
        assert_eq!(x.u.fns[root as usize].code, ran, "`root` ran: the tiering owns it");
        assert!(x.standin(root).is_none());
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0), "as rustc");
        assert_eq!(jit::ahead_o3_stats()[5], 1, "the first call ran the stand-in: {:?}", jit::ahead_o3_stats());
        assert!(x.standin(heavy).is_none(), "once");
        assert!(x.u.fns[heavy as usize].is_compiled() && !x.o3(heavy), "the slot has its first code");
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
        assert_eq!(jit::ahead_o3_stats()[5], 1);
        // and it reaches its O3 build as any hot slot does
        x.tier("heavy", "go_into", [500, 0, 0], 1);
        assert!(x.o3(heavy));
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
        x.end();
    }

    #[test]
    fn ahead_o3_respects_live_hot_patch_invalidation() {
        isolated_test!(ahead_o3_respects_live_hot_patch_invalidation);
        let dir = std::env::temp_dir().join(format!("relax-harness-ahead-patch-{}", std::process::id()));
        let mut x = Fixture::open(dir, AHEAD, &["go_into"], false);
        assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
        x.run_ahead();
        let (heavy, inner) = (x.slot("heavy"), x.slot("inner"));
        assert!(x.standin(heavy).is_some(), "built ahead");
        // `inner`'s body is inside `heavy`'s stand-in; neither has run
        assert!(x.u.copies_of(inner).contains(&heavy), "{:?}", x.inlined_into(heavy));
        let edited = AHEAD.replace("x.rotate_left(7) ^ 0x9e37", "(x.rotate_left(7) ^ 0x9e37).wrapping_add(5)");
        let path = x.dir.join("lib.rs");
        std::fs::write(&path, &edited).unwrap();
        let outcome = unsafe { crate::reload::apply(x.up(), vec![crate::reload::Edit { file: x.file, path: path.to_string_lossy().into_owned(), src: edited.into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 5), "the first call after the edit runs the edit");
        assert_eq!(jit::ahead_o3_stats()[5], 0, "no stand-in from before the edit ran");
        x.end();
    }

    #[test]
    fn ahead_o3_leaves_profiled_cache_entries_and_a_second_run_links_them() {
        const PHASE: &str = "RELAX_AHEAD_CACHE_PHASE";
        const DIR: &str = "RELAX_AHEAD_CACHE_DIR_TEST";
        let Ok(phase) = std::env::var(PHASE) else {
            let dir = std::env::temp_dir().join(format!("relax-harness-ahead-cache-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            for phase in ["cold", "warm"] {
                let output = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "harness::tests::ahead_o3_leaves_profiled_cache_entries_and_a_second_run_links_them", "--nocapture", "--test-threads=1"])
                    .env(PHASE, phase).env(DIR, &dir).env("RELAX_SPEC", "0"));
                assert!(output.status.success(), "{phase}: {}
{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            }
            std::fs::remove_dir_all(dir).unwrap();
            return;
        };
        let dir = std::path::PathBuf::from(std::env::var_os(DIR).unwrap());
        std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
        let mut x = Fixture::open(dir.join("src"), AHEAD, &["go_into"], false);
        let up = x.up();
        crate::owner::call(crate::owner::Class::Program, || unsafe { jit::test_open_cache(up) });
        assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
        x.run_ahead();
        let heavy = x.slot("heavy");
        let stats = jit::ahead_o3_stats();
        if phase == "cold" {
            x.ready_uncalled(heavy, "cold");
            assert_eq!(stats[2], 0, "nothing in an empty cache: {stats:?}");
            // its record is held back until a call installs the code: code nobody ran gets no
            // cache entry (a later launch would take the slot for one that ran)
            assert!(x.u.fns[heavy as usize].meta().spec.as_ref().is_some_and(|s| s.held.is_some()), "the record waits for a call");
            assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
            x.tier("heavy", "go_into", [500, 0, 0], 1);
            let up = x.up();
            assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { jit::test_write_cache(up) }) > 0, "the run's builds are cache entries");
        } else {
            // the cold run's O3 build from counts, not the stand-in built before it
            // linked ahead, and nothing more: the slot is one nobody has called
            assert!(stats[2] >= 1 && x.standin(heavy).is_none(), "linked from the cache: {stats:?}");
            let f = &x.u.fns[heavy as usize];
            assert!(f.meta().spec.as_ref().is_some_and(|s| s.deferred.as_ref().is_some_and(|d| d.tier1.is_some())), "the cold run's O3 build from counts waits");
            assert!(!f.is_compiled() && !f.is_o3(std::sync::atomic::Ordering::Relaxed) && f.meta().rir.is_none(), "not installed, not O3, never lowered");
            let up = x.up();
            assert!(!unsafe { jit::registered_for_rebuild(up, heavy) }, "nothing is built again for it, nor it for another");
            let (hits, linked) = (x.cache_hits(), x.u.stats.tier1_cached);
            assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
            assert!(x.o3(heavy), "the first call runs it");
            assert!(x.u.fns[heavy as usize].meta().spec.is_none() && x.u.fns[heavy as usize].meta().rir.is_none(), "installed as linked, nothing compiled");
            assert_eq!(x.cache_hits(), hits, "without another lookup");
            assert!(x.u.stats.tier1_cached > linked, "and it takes its part as linked O3 code then");
        }
        std::mem::forget(x.u);
    }

    #[test]
    fn ahead_o3_preserves_sp1_devirt_retier_on_indirect_sites() {
        isolated_test!(ahead_o3_preserves_sp1_devirt_retier_on_indirect_sites);
        let source = format!("{SHAPES}{}", r#"
pub fn some_into(io: *mut [u64; 3]) { if unsafe { (*io)[0] } != 0 { total_into(io) } }
"#);
        let dir = std::env::temp_dir().join(format!("relax-harness-ahead-devirt-{}", std::process::id()));
        let mut x = Fixture::open(dir, &source, &["some_into"], false);
        x.call("some_into", [0, 0, 0]);
        x.run_ahead();
        let total = x.slot("total");
        x.ready_uncalled(total, "`total`");
        assert_eq!(jit::devirt_stats(), [0; 5], "with nothing to guard by yet");
        assert_eq!(x.call("some_into", [3, 0, 0])[1], shapes_total(3));
        // hot: its counted build records what it calls, its O3 build guards that
        x.tier("total", "some_into", [3, 0, 0], 2);
        let stats = jit::devirt_stats();
        assert_eq!((stats[1], stats[2]), (2, 6), "both calls guarded, three types each: {stats:?}");
        assert_eq!(x.took(total, &TYPES, "area"), 3, "{:?}", x.inlined_into(total));
        assert_eq!(x.call("some_into", [3, 0, 0])[1], shapes_total(3));
        assert_eq!(x.call("some_into", [4, 0, 0])[1], shapes_total(4));
        x.end();
    }

    // ---- O3-only (optimize.rs o3_always)

    /// O3-only: every fn's first call builds its O3 code (no O1 install first), and a live edit's
    /// rebuilds run their O3 builds before the edit is said applied.
    #[test]
    fn o3_only_first_calls_and_live_edits_install_o3() {
        isolated_test!(o3_only_first_calls_and_live_edits_install_o3);
        assert!(!crate::Session::default().runtime.o3_only, "a session asks for it");
        jit::set_o3_only(true);
        let dir = std::env::temp_dir().join(format!("relax-harness-o3-only-{}", std::process::id()));
        let mut x = Fixture::open(dir, AHEAD, &["go_into"], false);
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0), "as rustc");
        for name in ["go_into", "root", "heavy"] {
            let id = x.slot(name);
            assert!(x.o3(id), "`{name}` runs O3 code from its first call");
        }
        let heavy = x.slot("heavy");
        let edited = AHEAD.replace("t.wrapping_mul(31).wrapping_add(inner(i));", "t.wrapping_mul(31).wrapping_add(inner(i)).wrapping_add(5);");
        assert_ne!(edited, AHEAD);
        let path = x.dir.join("lib.rs");
        std::fs::write(&path, &edited).unwrap();
        let outcome = unsafe { crate::reload::apply(x.up(), vec![crate::reload::Edit { file: x.file, path: path.to_string_lossy().into_owned(), src: edited.into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        let rebuilt: Vec<u32> = x.u.patch_log.iter().filter(|&&(_, g)| g == outcome.group).map(|&(id, _)| id).collect();
        assert!(rebuilt.contains(&heavy), "the edit rebuilt `heavy` ({:?})", outcome.names);
        for id in rebuilt {
            assert!(x.o3(id), "`{}` runs its O3 build of the edit", x.u.fns[id as usize].name());
        }
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 5), "the first call after the edit runs the edit");
        x.end();
    }

    #[test]
    fn ahead_o3_off_by_default_zero_change_mode1() {
        isolated_test!(ahead_o3_off_by_default_zero_change_mode1);
        assert!(!crate::Session::default().runtime.ahead_o3, "a session asks for it");
        let dir = std::env::temp_dir().join(format!("relax-harness-ahead-off-{}", std::process::id()));
        let mut x = Fixture::open(dir, AHEAD, &["go_into"], false);
        assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
        assert_eq!(x.call("go_into", [0, 0, 0])[1], 1);
        let heavy = x.slot("heavy");
        // (long enough for the first worker's polls, which would start it)
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(jit::ahead_o3_stats(), [0; 6], "nothing queued, built or waited for");
        assert!(!x.u.fns[heavy as usize].is_compiled() && x.standin(heavy).is_none(), "what never ran has no code");
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
        assert!(!x.o3(heavy), "one call does not make it hot");
        x.end();
    }

    #[test]
    fn monomorphic_dyn_trait_devirtualizes_and_inlines() {
        isolated_test!(monomorphic_dyn_trait_devirtualizes_and_inlines);
        let mut x = Fixture::new("mono", SHAPES, &["total_into"]);
        assert_eq!(x.call("total_into", [1, 0, 0])[1], shapes_total(1));
        let root = x.tier("total", "total_into", [1, 0, 0], 2);
        // two calls, `area` and `grow`, one target each
        assert_eq!(jit::devirt_stats(), [2, 2, 2, 0, 0], "inlined: {:?}", x.inlined_into(root));
        assert_eq!((x.took(root, &["Sq"], "area"), x.took(root, &["Sq"], "grow")), (1, 1), "{:?}", x.inlined_into(root));
        assert_eq!(x.call("total_into", [1, 0, 0])[1], shapes_total(1), "as rustc");
        assert_eq!(x.call("total_into", [4, 0, 0])[1], shapes_total(4), "types it never saw take the call as before");
        x.end();
    }

    #[test]
    fn trimorphic_dyn_trait_cascade_and_4th_type_fallback() {
        isolated_test!(trimorphic_dyn_trait_cascade_and_4th_type_fallback);
        let mut x = Fixture::new("tri", SHAPES, &["total_into"]);
        assert_eq!(x.call("total_into", [3, 0, 0])[1], shapes_total(3));
        let root = x.tier("total", "total_into", [3, 0, 0], 2);
        assert_eq!(jit::devirt_stats(), [2, 2, 6, 0, 0], "three arms a call: {:?}", x.inlined_into(root));
        assert_eq!((x.took(root, &TYPES, "area"), x.took(root, &TYPES, "grow")), (3, 3), "{:?}", x.inlined_into(root));
        assert_eq!(x.call("total_into", [3, 0, 0])[1], shapes_total(3));
        assert_eq!(x.call("total_into", [4, 0, 0])[1], shapes_total(4), "the fourth type goes through the call");
        x.end();
    }

    #[test]
    fn fn_pointer_table_devirtualization() {
        isolated_test!(fn_pointer_table_devirtualization);
        let mut x = Fixture::new("fnptr", r#"
fn half(x: f64) -> f64 { x * 0.5 + 1.0 }
fn square(x: f64) -> f64 { (x * x) % 97.0 }
fn minus(x: f64) -> f64 { x - 0.25 }
#[inline(never)] pub fn apply(t: &[fn(f64) -> f64], n: u64) -> f64 {
    let mut x = 3.0;
    for i in 0..n { x = t[(i % t.len() as u64) as usize](x); }
    x
}
pub fn apply_into(io: *mut [u64; 3]) {
    let io = unsafe { &mut *io };
    let t: Vec<fn(f64) -> f64> = if io[0] == 0 { vec![half, square] } else { vec![minus, square, half] };
    io[1] = apply(&t, 301).to_bits();
}
"#, &["apply_into"]);
        let want = |t: &[fn(f64) -> f64]| (0..301).fold(3.0, |x, i| t[i % t.len()](x)).to_bits();
        fn half(x: f64) -> f64 { x * 0.5 + 1.0 }
        fn square(x: f64) -> f64 { (x * x) % 97.0 }
        fn minus(x: f64) -> f64 { x - 0.25 }
        assert_eq!(x.call("apply_into", [0, 0, 0])[1], want(&[half, square]));
        let root = x.tier("apply", "apply_into", [0, 0, 0], 2);
        assert_eq!(jit::devirt_stats(), [1, 1, 2, 0, 0], "{:?}", x.inlined_into(root));
        assert_eq!(x.took(root, &["half", "square"], ""), 2, "{:?}", x.inlined_into(root));
        assert_eq!(x.call("apply_into", [0, 0, 0])[1], want(&[half, square]));
        assert_eq!(x.call("apply_into", [1, 0, 0])[1], want(&[minus, square, half]), "a pointer it never saw");
        x.end();
    }

    #[test]
    fn unwind_through_devirtualized_and_fallback_arms() {
        isolated_test!(unwind_through_devirtualized_and_fallback_arms);
        let source = format!("{SHAPES}{}", r#"
pub struct Boom(pub u64);
impl Shape for Boom { fn area(&self) -> u64 { if self.0 == 13 { panic!("boom 13"); } self.0 } fn grow(&mut self, _: u64) {} }
struct Count<'a>(&'a mut u64);
impl Drop for Count<'_> { fn drop(&mut self) { *self.0 += 1; } }
#[inline(never)] pub fn guarded(v: &[Box<dyn Shape>], drops: &mut u64) -> u64 {
    let mut t = 0u64;
    for s in v.iter() { let _each = Count(drops); t = t.wrapping_add(s.area()); }
    t
}
// io[0]: 0 no panic, 1 the trained type panics, 2 an untrained one does
pub fn guarded_into(io: *mut [u64; 3]) {
    std::panic::set_hook(Box::new(|_| {}));
    let io = unsafe { &mut *io };
    let mut v: Vec<Box<dyn Shape>> = (0..40u64).map(|i| Box::new(Boom(if i == 13 { 0 } else { i })) as Box<dyn Shape>).collect();
    if io[0] == 1 { v[20] = Box::new(Boom(13)); }
    if io[0] == 2 { v[20] = Box::new(Late(13)); }
    let mut drops = 0;
    io[1] = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| guarded(&v, &mut drops))).unwrap_or(u64::MAX);
    io[2] = drops;
}
"#);
        let mut x = Fixture::new("unwind", &source, &["guarded_into"]);
        let sum: u64 = (0..40).sum::<u64>() - 13;
        assert_eq!(x.call("guarded_into", [0, 0, 0]), [0, sum, 40]);
        let root = x.tier("guarded", "guarded_into", [0, 0, 0], 2);
        let stats = jit::devirt_stats();
        assert_eq!((stats[1], stats[2]), (1, 1), "{stats:?} {:?}", x.inlined_into(root));
        assert_eq!(x.took(root, &["Boom"], "area"), 1, "{:?}", x.inlined_into(root));
        assert_eq!(x.call("guarded_into", [0, 0, 0]), [0, sum, 40]);
        assert_eq!(x.call("guarded_into", [1, 0, 0]), [1, u64::MAX, 21], "a panic in the inlined arm unwinds through the loop's value");
        assert_eq!(x.call("guarded_into", [2, 0, 0]), [2, u64::MAX, 21], "and one behind the call");
        x.end();
    }

    #[test]
    fn hot_reload_invalidates_devirtualized_caller() {
        isolated_test!(hot_reload_invalidates_devirtualized_caller);
        let mut x = Fixture::new("reload", SHAPES, &["total_into"]);
        assert_eq!(x.call("total_into", [1, 0, 0])[1], shapes_total(1));
        let root = x.tier("total", "total_into", [1, 0, 0], 2);
        let path = x.dir.join("lib.rs");
        let mut src = SHAPES.to_string();
        // twice: what the first edit left behind the guard (the new body inlined, or a call) runs the
        // second edit too
        for extra in [7u64, 11] {
            let from = if extra == 7 { "self.0 * self.0 }" } else { "self.0 * self.0 + 7 }" };
            assert!(src.contains(from));
            src = src.replace(from, &format!("self.0 * self.0 + {extra} }}"));
            std::fs::write(&path, &src).unwrap();
            let before = x.u.fns[root as usize].code;
            if extra == 7 {
                let held = x.took(root, &["Sq"], "area") == 1;
                assert!(held, "the caller took the body in: {:?}", x.inlined_into(root));
            }
            let outcome = unsafe { crate::reload::apply(x.up(), vec![crate::reload::Edit { file: x.file, path: path.to_string_lossy().into_owned(), src: src.clone().into_bytes() }]) };
            assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
            let want = (0..90u64).fold(0u64, |t, i| t.wrapping_mul(31).wrapping_add(i * i + extra));
            assert_eq!(x.call("total_into", [1, 0, 0])[1], want, "edit +{extra} runs through the caller that had inlined the old body");
            // (a caller that only calls it keeps its code: the call goes through the slot)
            if extra == 7 {
                assert!(x.u.fns[root as usize].code != before, "the caller that had inlined the old body has new code");
            }
            // (the patch may build the caller at O3 itself, or leave that to its tier-up)
            let up = x.up();
            if !x.u.fns[root as usize].is_o3(std::sync::atomic::Ordering::Relaxed) {
                assert!(unsafe { jit::compile_tier1(up, root) }, "edit +{extra}: the caller tiers up again");
            }
            assert_eq!(x.call("total_into", [1, 0, 0])[1], want, "edit +{extra}: the O3 code computes the new body");
            assert_eq!(x.call("total_into", [3, 0, 0])[1], (0..90u64).fold(0u64, |t, i| t.wrapping_mul(31).wrapping_add(match i % 3 { 0 => i * i + extra, 1 => i * 2, _ => i * 3 / 2 })), "edit +{extra}: other types through the call");
        }
        x.end();
    }

    #[test]
    fn a_fn_hot_before_its_verdict_records_in_its_o3_build_for_the_verified_one() {
        isolated_test!(a_fn_hot_before_its_verdict_records_in_its_o3_build_for_the_verified_one);
        use std::sync::atomic::Ordering;
        crate::jit::CHECK_FIRST.store(false, Ordering::Relaxed);
        crate::jit::set_ahead_level(crate::options::AheadLevel::AotMax);
        crate::jit::SPECV_HOLD.store(1, Ordering::Relaxed);
        std::env::set_var("RELAX_GANDALF_ALL", "0");
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let dir = std::env::temp_dir().join(format!("relax-harness-devirt-specv-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("app/src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        std::fs::write(dir.join("app/Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        let src = "fn one(x: u32) -> u32 { x + 1 }\n\
            pub fn through(out: &mut u32) { let f: fn(u32) -> u32 = std::hint::black_box(one); let mut x = 0; let mut i = 0; while i < 100 { x = f(x); i += 1; } *out = x; }\n";
        std::fs::write(dir.join("app/src/lib.rs"), src).unwrap();
        let app = dir.join("app/src/lib.rs").to_string_lossy().into_owned();
        let session = std::sync::Arc::new(crate::Session::default());
        let (prog, core, app_crate) = crate::load_with_std(&session, &app, "devirt_specv", false).unwrap();
        let graph = format!(r#"{{"units":[{{"pkg_id":"path+file://{}/app#app@0.1.0","target":{{"name":"app","src_path":{}}}}}]}}"#, dir.display().to_string().replace('\\', "\\\\"), crate::diag::quote(&app));
        let roots = crate::reload::gandalf_app_roots(&crate::unitgraph::Units::from_json(graph.as_bytes()).unwrap(), dir.join("app").to_str().unwrap());
        let find = |name: &str| prog.defs.iter().enumerate().find_map(|(i, d)| {
            let id = DefId(i as u32);
            (d.krate == app_crate && prog.name(id) == name).then_some(id)
        }).unwrap();
        let (through_def, one_def) = (find("through"), find("one"));
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        crate::borrowck::event::set_app_scope(roots);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        crate::syms::set_unit(up);
        let (through, one, entry) = crate::owner::call(crate::owner::Class::Program, || {
            let (t, one) = (u.fn_id(FnKey::Inst(through_def, Vec::new())), u.fn_id(FnKey::Inst(one_def, Vec::new())));
            (t, one, u.entry(t))
        });
        let run = || {
            let mut out = 0u32;
            unsafe { jit::call_jit(up, entry, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            assert_eq!(out, 100);
        };
        run();
        assert!(u.fns[through as usize].is_unverified(Ordering::Relaxed), "held verdicts: `through` runs unverified");
        assert!(unsafe { jit::compile_tier1(up, through) }, "its unverified O3 build");
        assert_eq!(jit::devirt_stats(), [0; 5], "which has no record to guard by");
        run();
        jit::specv_release();
        let t0 = std::time::Instant::now();
        while !u.verdict_clean(through) {
            crate::borrowck::settle().recv().unwrap();
            assert!(t0.elapsed().as_secs() < 20, "no clean verdict");
        }
        assert!(u.refresh_verified(through));
        // (the target is verified too, so the verified build may take it in)
        while !u.verdict_clean(one) {
            crate::borrowck::settle().recv().unwrap();
            assert!(t0.elapsed().as_secs() < 20, "no clean verdict for the target");
        }
        u.refresh_verified(one);
        assert!(unsafe { jit::compile_tier1(up, through) }, "the verified rebuild");
        assert_eq!(jit::devirt_stats(), [1, 1, 1, 0, 0], "guards the target the unverified build recorded (its twin's: the verified slot)");
        assert!((0..u.fns.len()).any(|c| u.copies_of(c as u32).contains(&through) && u.fns[c].name().ends_with("::one")), "and inlines it");
        run();
        std::mem::forget(u);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn megamorphic_site_stays_indirect() {
        isolated_test!(megamorphic_site_stays_indirect);
        let mut x = Fixture::new("mega", r#"
pub trait Op { fn run(&self, x: u64) -> u64; }
macro_rules! ops { ($($name:ident $k:literal),*) => {
    $(pub struct $name; impl Op for $name { fn run(&self, x: u64) -> u64 { x.wrapping_mul($k) ^ $k } })*
    fn all() -> Vec<Box<dyn Op>> { vec![$(Box::new($name)),*] }
} }
ops!(A 3, B 5, C 7, D 11, E 13, F 17, G 19, H 23, I 29, J 31, K 37, L 41);
#[inline(never)] pub fn run(v: &[Box<dyn Op>]) -> u64 {
    let mut x = 1u64;
    for i in 0..240 { x = v[i % v.len()].run(x); }
    x
}
pub fn run_into(io: *mut [u64; 3]) { unsafe { (*io)[1] = run(&all()) } }
"#, &["run_into"]);
        let first = x.call("run_into", [0, 0, 0])[1];
        let want = (0..240).fold(1u64, |x, i| { let k = [3u64, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41][i % 12]; x.wrapping_mul(k) ^ k });
        assert_eq!(first, want);
        let root = x.tier("run", "run_into", [0, 0, 0], 2);
        assert_eq!(jit::devirt_stats(), [1, 0, 0, 0, 1], "no guard: {:?}", x.inlined_into(root));
        assert!(!x.inlined_into(root).iter().any(|n| n.ends_with("::run") && n.contains(" as ")), "{:?}", x.inlined_into(root));
        assert_eq!(x.call("run_into", [0, 0, 0])[1], want);
        x.end();
    }

    #[test]
    fn the_devirt_hint_lowers_the_calls_a_site_must_show() {
        isolated_test!(the_devirt_hint_lowers_the_calls_a_site_must_show);
        let mut x = Fixture::new("hint", r#"
fn one(x: u64) -> u64 { x + 1 }
#[inline(never)] pub fn plain(f: fn(u64) -> u64) -> u64 { let mut x = 0; for _ in 0..10 { x = f(x); } x }
#[inline(never)] pub fn hinted(f: fn(u64) -> u64) -> u64 { let mut x = 100; for _ in 0..10 { x = f(x); } x }
pub fn plain_into(io: *mut [u64; 3]) { unsafe { (*io)[1] = plain(one) } }
pub fn hinted_into(io: *mut [u64; 3]) { unsafe { (*io)[1] = hinted(one) } }
"#, &["plain_into", "hinted_into"]);
        assert_eq!((x.call("plain_into", [0, 0, 0])[1], x.call("hinted_into", [0, 0, 0])[1]), (10, 110));
        // one counted run: ten calls a site, under the 32 an unmarked fn needs, over the hint's 8
        x.tier("plain", "plain_into", [0, 0, 0], 1);
        assert_eq!(jit::devirt_stats(), [1, 0, 0, 0, 0], "ten calls say nothing about an unmarked fn");
        // (the attribute reaches Func::hints with relax-api as a dependency: lower.rs item_hint_tests;
        // this program has no packages, so its body gets the hint here)
        let hinted = x.slot("hinted");
        let up = x.up();
        unsafe { jit::build_normal(up, hinted) }.unwrap();
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            std::sync::Arc::make_mut((&mut *up).fns[hinted as usize].meta_mut().rir.as_mut().expect("hinted's RIR")).hints = crate::hints::RelaxHints::DEVIRT;
        });
        x.tier("hinted", "hinted_into", [0, 0, 0], 1);
        assert_eq!(jit::devirt_stats(), [2, 1, 1, 0, 0], "the hint takes them");
        assert_eq!((x.call("plain_into", [0, 0, 0])[1], x.call("hinted_into", [0, 0, 0])[1]), (10, 110));
        x.end();
    }
}
