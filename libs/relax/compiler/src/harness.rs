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

/// The harness's own code, built before its call. Not the tests: only its `main` knows which of
/// them its filters select, and it has those built itself (std::relax::test::run).
fn precompile_main(u: &mut Unit, up: *mut Unit) {
    let id = crate::owner::call(crate::owner::Class::Program, || find_fn(u, "std::relax::test::main").map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))));
    let Some(id) = id else { return };
    // SAFETY: `up` is the run's live unit. The constants its workers' builds need are evaluated in
    // the runtime's unit, which the harness's call would name only later. Where a constructor ran,
    // its call named `up` already, and nothing is written under the threads it started.
    unsafe {
        jit::set_runtime_unit(up);
        jit::precompile_all(up, &[id]);
    }
}

/// The program's exit status and whether its filters ran no test (`Tests::unmatched`).
fn run_crate(u: &mut Unit, up: *mut Unit, krate: u32) -> Result<(i32, bool), String> {
    let mut prepared = prepare_entry(u, krate, live::enabled())?;
    precompile_main(u, up);
    let (main_entry, tests) = prepared.entry();
    let _program = crate::os::program_thread();
    match unsafe { jit::call_jit(up, main_entry, tests) } {
        Ok(_) => Ok(prepared.result()),
        Err(p) => Err(format!("the test harness {}: {}", p.kind, p.message)),
    }
}

/// What one served run does with a test of the table.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Row {
    /// the filters leave it out (counted as filtered out)
    Out,
    /// no edit since its last pass reached it
    Unaffected,
    Run,
    /// reported as ignored
    Ignored,
}

/// A served harness's argv skips the tests renamed to this, which no path can be: std reads its
/// argv once in a process, and the requests' filters differ (test_serve.rs).
#[cfg(unix)]
pub(crate) const LEFT_OUT: &str = "<left out>";

/// The tests of a warm test server's crate: one table, run again for each request.
#[cfg(unix)]
pub(crate) struct Served {
    up: *mut Unit,
    prepared: Box<Prepared>,
    /// per test: it has not passed since the last edit that may reach it
    need: Vec<bool>,
    /// what each test reached when it last ran, and what no test's capture holds (None: a run came since)
    reach: Option<reach::Reach>,
}

/// Ends the harness's `main` after one run of the table.
#[cfg(unix)]
extern "C" fn one_run(_: *mut Tests, _: f64) -> u32 { 0 }

#[cfg(unix)]
impl Served {
    pub(crate) fn new(u: &mut Unit, up: *mut Unit, krate: u32) -> Result<Self, String> {
        let mut prepared = prepare_entry(u, krate, true)?;
        prepared.tests.next = one_run as *const () as usize;
        live::serve_begin();
        precompile_main(u, up);
        let need = vec![true; prepared.run.found.len()];
        Ok(Self { up, prepared, need, reach: None })
    }

    /// Each test's name and whether it is `#[ignore]`d.
    pub(crate) fn tests(&self) -> impl Iterator<Item = (&str, bool)> {
        self.prepared.run.found.iter().map(|f| (f.name.as_str(), f.ignore))
    }

    /// The recorded reach: taken now, so the next request need not wait for it.
    pub(crate) fn read_reach(&mut self) {
        if self.reach.is_none() {
            self.reach = Some(crate::owner::call(crate::owner::Class::Program, || reach::snapshot(unsafe { &*self.up })));
        }
    }

    /// Every test may see what changed.
    pub(crate) fn all_changed(&mut self) { self.need.fill(true); }

    /// A patch changed the bodies of `defs`: every test where one of them ran outside the captures.
    pub(crate) fn changed(&mut self, defs: &[DefId]) {
        self.read_reach();
        let runs = self.reach.as_ref().unwrap().of(defs);
        if runs.unattributed { self.need.fill(true); return; }
        for (need, reached) in self.need.iter_mut().zip(runs.tests) { *need |= reached; }
    }

    /// The tests `--affected` runs. One whose capture did not complete, or that started a process
    /// (what that runs is in no capture here), always is.
    pub(crate) fn affected(&mut self) -> Vec<bool> {
        self.read_reach();
        self.need.iter().zip(&self.reach.as_ref().unwrap().open).map(|(need, open)| *need || *open).collect()
    }

    /// Runs the table once with `rows`: the harness's exit status (not 0 with no test run when it
    /// refused its arguments or environment), and per test, Some(whether it passed) where it ran.
    pub(crate) fn run(&mut self, rows: &[Row]) -> Result<(i32, Vec<Option<bool>>), String> {
        self.reach = None;
        let run = &mut self.prepared.run;
        for (i, ((test, found), row)) in run.table.iter_mut().zip(&run.found).zip(rows).enumerate() {
            let name = if *row == Row::Out { LEFT_OUT } else { found.name.as_str() };
            (test.name, test.name_len) = (name.as_ptr(), name.len());
            (test.result, test.eligible) = (0, 0);
            test.selected = (*row != Row::Unaffected) as u32;
            test.ignore = (*row == Row::Ignored) as u32;
            if *row == Row::Run { reach::pending(i); }
        }
        let (main, tests) = self.prepared.entry();
        let ended = {
            let _program = crate::os::program_thread();
            unsafe { jit::call_jit(self.up, main, tests) }
        };
        live::serve_ran();
        if let Err(p) = ended { return Err(format!("the test harness {}: {}", p.kind, p.message)); }
        let results: Vec<_> = self.prepared.run.table.iter().zip(rows).map(|(t, row)| (*row == Row::Run).then_some(t.result == 1)).collect();
        for (need, passed) in self.need.iter_mut().zip(&results) {
            if let Some(passed) = passed { *need = !passed; }
        }
        Ok((self.prepared.result().0, results))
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
                    let reach = reach::snapshot(u);
                    let runs: Vec<_> = changed.iter().map(|d| reach.of(&[*d])).collect();
                    let first = |is: &dyn Fn(&reach::Runs) -> bool| changed.iter().zip(&runs).find(|(_, r)| is(r)).map(|(d, _)| u.prog.def_path(*d));
                    let why = first(&|r| r.unattributed).map(|d| format!("unattributed: {d}"))
                        .or_else(|| first(&|r| !r.tests.contains(&true)).map(|d| format!("reached by no test here: {d}")));
                    for (i, test) in run.table.iter_mut().enumerate() {
                        let unknown = reach.open.get(i).is_none_or(|open| *open);
                        test.selected = (test.eligible != 0 && (why.is_some() || unknown ||
                            test.result != 3 && runs.iter().any(|r| r.tests[i]))) as u32;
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
    // (their addresses come in as argv[0]): the harness built them, with all they call, before
    // the first test started, so nothing is left to build.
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
        jit::set_program_args(vec![roots.into_bytes(), b"chosen".to_vec(), b"--test-threads=1".to_vec()]);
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

    // `chosen_broken` fails to compile: its siblings still get their code.
    const SELECTED: &str = r#"
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
static RAN: AtomicU32 = AtomicU32::new(0);
#[inline(never)] fn mixed(x: u32) -> u32 { x.rotate_left(3) ^ 5 }
fn leaf_a(x: u32) -> u32 { x + 1 }
fn leaf_b(x: u32) -> u32 { x + 2 }
#[inline(never)] fn through_b(x: u32) -> u32 { leaf_b(x) * 2 }
#[test] fn chosen_a() { assert_eq!(leaf_a(std::hint::black_box(1)), 2); RAN.fetch_add(1, SeqCst); }
#[test] fn chosen_b() -> Result<(), String> { assert_eq!(through_b(std::hint::black_box(1)), 6); RAN.fetch_add(10, SeqCst); Ok(()) }
#[test] fn chosen_c() { assert_eq!(mixed(std::hint::black_box(1)), 13); RAN.fetch_add(100, SeqCst); }
#[test] #[ignore] fn chosen_ignored() { panic!("an ignored test ran"); }
#[test] fn other() { panic!("a filtered-out test ran"); }
#[test] fn chosen_broken() { let x: u32 = "no number"; RAN.fetch_add(x, SeqCst); }
pub fn ran(out: *mut u32) { unsafe { *out = RAN.load(SeqCst) }; }
"#;

    /// SELECTED's unit, with an O3 backend or without, for a harness run with `args`, and its crate.
    fn selected_unit(tag: &str, tier1: bool, args: &[&str]) -> (Box<Unit>, u32) {
        crate::borrowck::lazy::disable_gandalf();
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let dir = std::env::temp_dir().join(format!("relax-harness-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, SELECTED).unwrap();
        let mut session = crate::Session::default();
        session.options.tier1 = tier1;
        session.options.tyck_ahead = false;
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(session), path.to_str().unwrap(), "selected", true).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        crate::layout::set_root_crate(krate);
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let mut u = Unit::new(prog, tcx, core);
        unsafe { jit::UNIT = &mut *u };
        jit::set_program_args(std::iter::once("selected").chain(args.iter().copied()).map(|a| a.as_bytes().to_vec()).collect());
        (u, krate)
    }

    fn selected_slot(u: &mut Unit, name: &str) -> u32 {
        crate::owner::call(crate::owner::Class::Program, || {
            let d = find_fn(u, &format!("selected::{name}")).unwrap_or_else(|| panic!("no {name}"));
            u.fn_id(FnKey::Inst(d, Vec::new()))
        })
    }

    /// What SELECTED's tests that ran to their end added up.
    fn selected_ran(u: &mut Unit, up: *mut Unit) -> u32 {
        let ran = selected_slot(u, "ran");
        let entry = crate::owner::call(crate::owner::Class::Program, || u.entry(ran));
        let mut count = 0u32;
        unsafe { jit::call_jit(up, entry, &mut count as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        count
    }

    /// Every build of `mixed` panics the compiler: `chosen_c`, which calls it, fails, and its
    /// siblings had their code before the first test started, and pass.
    fn a_panicking_build_fails_only_its_test(tag: &str, tier1: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        std::env::set_var("RELAX_TEST_COMPILE_PANIC", "selected::mixed");
        let (mut u, krate) = selected_unit(tag, tier1, &["chosen", "--skip", "broken", "--test-threads=1"]);
        let up = &mut *u as *mut Unit;
        assert_eq!(u.tier1.is_some(), tier1);
        // as in a real run: a lazy compile splits off its back end, whose panic leaves `compile_slot`
        // (the unsplit path turns one into the fn's compile error)
        jit::enable_pipelining(&u.session.options);
        assert_eq!(run(&mut u, up, &[("selected".into(), krate)]), 101, "chosen_c fails");
        assert_eq!(selected_ran(&mut u, up), 11, "chosen_a and chosen_b pass");
        let built: Vec<u32> = ["chosen_a", "chosen_b", "chosen_c", "through_b"].map(|name| selected_slot(&mut u, name)).into();
        for &id in &built {
            let f = &u.fns[id as usize];
            assert!(f.is_compiled() && !f.is_first_by_call(Relaxed), "{} was built ahead", f.name());
        }
        let mixed = selected_slot(&mut u, "mixed");
        assert!(!u.fns[mixed as usize].is_compiled(), "mixed never got code");
        // SAFETY: the run's live unit, and no unit.
        unsafe {
            assert_eq!(jit::precompile_all(up, &[built[0], built[1]]), 0, "all they reach has code");
            let other = selected_slot(&mut u, "other");
            assert!(jit::precompile_all(up, &[mixed, other]) > 0, "what was built beside a panic counts");
            assert_eq!(jit::precompile_all(std::ptr::null_mut(), &built), 0);
        }
        Box::leak(u);
    }

    #[test]
    fn a_panicking_o3_build_fails_only_its_test() {
        isolated_test!(a_panicking_o3_build_fails_only_its_test, cores = 4);
        a_panicking_build_fails_only_its_test("panic-o3", true);
    }

    /// As in a leased test domain, whose unit has no O3 backend.
    #[test]
    fn a_panicking_build_without_o3_fails_only_its_test() {
        isolated_test!(a_panicking_build_without_o3_fails_only_its_test, cores = 4);
        a_panicking_build_fails_only_its_test("panic-lazy", false);
    }

    /// Without any flag the selected tests have their O3 code before the first starts: no call of
    /// the run finds a fn of the crate or of the harness unbuilt. The ignored and the filtered-out
    /// test get no code, and a test that does not compile fails alone.
    #[test]
    fn selected_tests_get_o3_code_before_the_first_starts() {
        isolated_test!(selected_tests_get_o3_code_before_the_first_starts, cores = 4);
        use std::sync::atomic::Ordering::Relaxed;
        let (mut u, krate) = selected_unit("selected", true, &["chosen", "--test-threads=1"]);
        let up = &mut *u as *mut Unit;
        assert_eq!(run(&mut u, up, &[("selected".into(), krate)]), 101, "chosen_broken fails");
        for name in ["chosen_a", "chosen_b", "chosen_c", "mixed"] {
            let id = selected_slot(&mut u, name);
            assert!(u.fns[id as usize].is_compiled() && u.fns[id as usize].is_o3(Relaxed), "{name} runs O3 code");
        }
        for name in ["chosen_ignored", "other"] {
            let id = selected_slot(&mut u, name);
            assert!(!u.fns[id as usize].is_compiled(), "{name} stays unbuilt");
        }
        let lazy: Vec<String> = crate::owner::call(crate::owner::Class::Program, || {
            u.fns.iter().filter(|f| f.is_first_by_call(Relaxed)).map(|f| f.name().to_string()).collect()
        });
        eprintln!("built at their first call: {lazy:?}");
        assert!(!lazy.iter().any(|n| n.contains("selected::") || n.contains("relax::test::")), "{lazy:?}");
        assert_eq!(selected_ran(&mut u, up), 111, "each test that compiles ran once");
        Box::leak(u);
    }

    /// `--list` names the tests and builds none.
    #[test]
    fn a_list_builds_no_test() {
        isolated_test!(a_list_builds_no_test, cores = 4);
        let (mut u, krate) = selected_unit("list", true, &["--list"]);
        let up = &mut *u as *mut Unit;
        assert_eq!(run(&mut u, up, &[("selected".into(), krate)]), 0);
        for name in ["chosen_a", "chosen_b", "chosen_c", "chosen_ignored", "other", "chosen_broken", "mixed", "through_b"] {
            let id = selected_slot(&mut u, name);
            assert!(!u.fns[id as usize].is_compiled(), "{name} stays unbuilt");
        }
        Box::leak(u);
    }

    /// Code built at O3 ahead keeps `--affected` exact: every slot is entered through its marking
    /// thunk, and a fn that O3 took into its callers still counts as reached by their tests.
    #[cfg(unix)]
    #[test]
    fn affected_tests_stay_exact_with_o3_code_built_ahead() {
        isolated_test!(affected_tests_stay_exact_with_o3_code_built_ahead, cores = 4);
        use std::sync::atomic::Ordering::Relaxed;
        live::start(None).unwrap();
        let (mut u, krate) = selected_unit("affected", true, &["--skip", LEFT_OUT, "--test-threads=1"]);
        let up = &mut *u as *mut Unit;
        let mut served = Served::new(&mut u, up, krate).unwrap();
        let names: Vec<String> = served.tests().map(|(name, _)| name.to_string()).collect();
        let is_run = |n: &str| ["chosen_a", "chosen_b", "chosen_c"].contains(&n);
        let rows: Vec<Row> = names.iter().map(|n| if is_run(n) { Row::Run } else { Row::Out }).collect();
        let (code, results) = served.run(&rows).unwrap();
        assert_eq!(code, 0);
        assert_eq!(results.iter().filter(|r| **r == Some(true)).count(), 3, "{results:?}");
        for name in ["chosen_a", "chosen_b", "chosen_c", "through_b", "mixed"] {
            let id = selected_slot(&mut u, name);
            assert!(u.fns[id as usize].is_o3(Relaxed), "{name} runs O3 code");
            // SAFETY: the call table's word of a live slot.
            let word = unsafe { *(u.slots.table(id) as *const u64) };
            assert!(u.entry_thunk_at(word).is_some_and(|(slot, _, marked)| slot == id && marked), "calls of {name} pass its entry mark");
        }
        let chosen = |served: &mut Served| -> Vec<String> {
            served.affected().into_iter().zip(&names).filter(|(hit, n)| *hit && is_run(n)).map(|(_, n)| n.clone()).collect()
        };
        assert!(chosen(&mut served).is_empty(), "nothing changed since they passed");
        for (leaf, test) in [("leaf_a", "chosen_a"), ("leaf_b", "chosen_b"), ("mixed", "chosen_c")] {
            let def = find_fn(&u, &format!("selected::{leaf}")).unwrap();
            served.changed(&[def]);
            assert_eq!(chosen(&mut served), [test], "only {test} reaches {leaf}");
            // it passes again, so the next edit starts from no affected test
            let rows: Vec<Row> = names.iter().map(|n| if n == test { Row::Run } else if is_run(n) { Row::Unaffected } else { Row::Out }).collect();
            assert_eq!(served.run(&rows).unwrap().0, 0);
            assert!(chosen(&mut served).is_empty());
        }
        Box::leak(u);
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

        /// `root`'s recording O3 build, the calls it records, its O3 build with their targets.
        fn tier(&mut self, root: &str, entry: &str, io: [u64; 3], calls: usize) -> u32 {
            let id = self.slot(root);
            let up = self.up();
            jit::DEVIRT_RECORDS.store(id, std::sync::atomic::Ordering::Relaxed);
            let recording = unsafe { jit::compile_tier1(up, id) };
            jit::DEVIRT_RECORDS.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
            assert!(recording, "{root} gets its recording build");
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

    }

    // ---- O3-only (optimize.rs o3_always)

    /// O3-only: every fn's first call builds its O3 code (no O1 install first), and a live edit
    /// installs each slot once, with its O3 build. Taking the edit back brings the O3 code before it.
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
        let before: Vec<u32> = x.u.fns.iter().map(|f| f.version).collect();
        let outcome = unsafe { crate::reload::apply(x.up(), vec![crate::reload::Edit { file: x.file, path: path.to_string_lossy().into_owned(), src: edited.into_bytes() }]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        let mut rebuilt: Vec<u32> = x.u.patch_log.iter().filter(|&&(_, g)| g == outcome.group).map(|&(id, _)| id).collect();
        rebuilt.dedup();
        assert!(rebuilt.contains(&heavy), "the edit rebuilt `heavy` ({:?})", outcome.names);
        for &id in rebuilt.iter().filter(|&&id| (id as usize) < before.len()) {
            assert_eq!(x.u.fns[id as usize].version, before[id as usize] + 1, "`{}` is installed once", x.u.fns[id as usize].name());
        }
        for &id in &rebuilt {
            assert!(x.o3(id), "`{}` runs its O3 build of the edit", x.u.fns[id as usize].name());
        }
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 5), "the first call after the edit runs the edit");
        let up = x.up();
        let back = crate::owner::call(crate::owner::Class::Program, || unsafe { (&mut *up).rollback_gen(outcome.group) });
        assert!(back.contains(&heavy));
        assert!(x.o3(heavy) && x.u.fns[heavy as usize].is_o3(std::sync::atomic::Ordering::Relaxed), "the O3 code before the edit is back");
        assert_eq!(x.call("go_into", [500, 0, 0])[1], ahead_want(500, 0));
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
        // one recorded run: ten calls a site, under the 32 an unmarked fn needs, over the hint's 8
        x.tier("plain", "plain_into", [0, 0, 0], 1);
        assert_eq!(jit::devirt_stats(), [1, 0, 0, 0, 0], "ten calls say nothing about an unmarked fn");
        // (the attribute reaches Func::hints with relax-api as a dependency: lower.rs item_hint_tests;
        // this program has no packages, so its body gets the hint here)
        let hinted = x.slot("hinted");
        let up = x.up();
        unsafe { jit::build_normal(up, hinted) }.unwrap();
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            std::sync::Arc::make_mut((&mut *up).fns[hinted as usize].meta_mut().rir.as_mut().expect("hinted's RIR")).aux_mut().hints = crate::hints::RelaxHints::DEVIRT;
        });
        x.tier("hinted", "hinted_into", [0, 0, 0], 1);
        assert_eq!(jit::devirt_stats(), [2, 1, 1, 0, 0], "the hint takes them");
        assert_eq!((x.call("plain_into", [0, 0, 0])[1], x.call("hinted_into", [0, 0, 0])[1]), (10, 110));
        x.end();
    }
}
