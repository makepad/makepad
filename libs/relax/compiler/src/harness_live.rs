//! The live harness rendezvous: tests finish before the watcher applies another edit.

use crate::inspect::json_str;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

#[derive(Clone)]
pub(crate) struct Edit {
    pub paths: Vec<String>,
    pub group: u32,
    pub compile_ms: Option<f64>,
    pub restarted: bool,
    pub changed: Option<Vec<crate::program::DefId>>,
    /// a patch: the items it changed and the fns it installed (the verdict's reader sees both)
    pub patch: Option<(usize, usize)>,
    /// the patch groups undone before this run (a fault in their code): it runs the code from
    /// before them, so its verdict is none on the saved source
    pub reverted: Vec<u32>,
}

impl Edit {
    fn fields(&self) -> String {
        let edit = if self.paths.is_empty() { json_str("initial") }
            else { format!("[{}]", self.paths.iter().map(|p| json_str(p)).collect::<Vec<_>>().join(",")) };
        let patch = self.patch.map_or(String::new(), |(items, fns)| format!(",\"items_changed\":{items},\"fns_installed\":{fns}"));
        let reverted = if self.reverted.is_empty() { String::new() } else { format!(",\"reverted\":{:?}", self.reverted) };
        format!("\"edit\":{edit},\"group\":{},\"compile_ms\":{},\"restarted\":{}{patch}{reverted}",
            self.group, self.compile_ms.map_or("null".to_string(), |ms| ms.to_string()), self.restarted)
    }
}

struct State {
    edit: Edit,
    waiting: bool,
    faults: Vec<u32>,
    runs: u64,
    /// the latest completed run's results, its edit group and the groups undone before it
    /// (`test-results`)
    results: Option<(u32, Vec<u32>, Arc<[TestResult]>)>,
    /// the OS id of the thread the harness runs on (it parks in `complete`)
    harness_thread: u64,
    /// what `fresh_statics` did before this run, for its verdict: how many of the program's
    /// statics held an earlier run's values, and whether they went back
    statics: Option<(usize, bool)>,
    /// the borrow check's errors of the bodies live saves changed, by body owner, as the latest
    /// save of each found them (check.rs live_lints): a verdict is red while one is left. The
    /// session's first run had none: its crates' check (run.rs check_test_subjects) and its path
    /// dependencies' (check.rs finish_test_deps) passed before a test ran.
    borrows: std::collections::BTreeMap<u32, Vec<String>>,
}

static LIVE: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();

pub(crate) fn enabled() -> bool { LIVE.get().is_some() }

// Only the thread holding a run for a save starts its replacement.
static HELD_BY: OnceLock<std::thread::ThreadId> = OnceLock::new();

struct PlainTest {
    name: String,
    started: std::time::Instant,
    save: crate::reload::host::TestSave,
}

static PLAIN_TEST: OnceLock<PlainTest> = OnceLock::new();

pub(crate) fn start_plain(name: String, save: crate::reload::host::TestSave) {
    assert!(PLAIN_TEST.set(PlainTest { name, started: std::time::Instant::now(), save }).is_ok());
}

pub(crate) fn held() -> bool { HELD_BY.get().is_some() }

pub(crate) fn another_waits() -> bool {
    HELD_BY.get().is_some_and(|owner| *owner != std::thread::current().id())
}

pub(crate) fn hold(dirs: Vec<std::path::PathBuf>, save: &crate::reload::host::TestSave, errors: &[String]) {
    HELD_BY.set(std::thread::current().id()).expect("one held boot per harness process");
    crate::reload::inputs_wake();
    crate::hot_failure::check_refused("the tests did not compile", errors);
    eprintln!("relax test: held: the tests did not compile; the next save starts the next run");
    if let Err(e) = save.wait(dirs) {
        eprintln!("relax test: watching for a save: {e}");
        return;
    }
    let edit = LIVE.get().unwrap().0.lock().unwrap().edit.clone();
    restart(edit, "source saved after the tests did not compile");
}

/// Exec carries the triggering edit in argv; no switch or scratch file is inherited by tests.
pub(crate) fn start(restart: Option<&str>) -> Result<(), String> {
    let _k = crate::zone_alloc::kept();
    let edit = match restart {
        None => Edit { paths: Vec::new(), group: 0, compile_ms: None, restarted: false, changed: None, patch: None, reverted: Vec::new() },
        Some(s) => {
            use crate::json::Json;
            let j = crate::json::parse(s.as_bytes())?;
            // The replacement may fail resolution before the new graph can name its package.
            if let Some(Json::Str(dir)) = j.get("package_dir") { crate::run::watch_test_package(dir); }
            let group = match j.get("group") {
                Some(Json::Num(n)) if *n >= 0.0 && *n <= u32::MAX as f64 && n.fract() == 0.0 => *n as u32,
                _ => return Err("invalid harness restart group".into()),
            };
            let paths = match j.get("edit") {
                Some(Json::Arr(v)) if v.iter().all(|p| matches!(p, Json::Str(_))) => v.iter().map(|p| p.str().to_string()).collect(),
                Some(Json::Str(s)) if s == "initial" => Vec::new(),
                _ => return Err("invalid harness restart edit".into()),
            };
            let compile_ms = match j.get("compile_ms") {
                Some(Json::Num(n)) if n.is_finite() && *n >= 0.0 => Some(*n),
                Some(Json::Null) => None,
                _ => return Err("invalid harness restart compile time".into()),
            };
            Edit { paths, group, compile_ms, restarted: true, changed: None, patch: None, reverted: Vec::new() }
        }
    };
    let _ = LIVE.set((Mutex::new(State { edit, waiting: false, faults: Vec::new(), runs: 0, results: None, harness_thread: 0, statics: None, borrows: Default::default() }), Condvar::new()));
    Ok(())
}

/// A live save's borrow check (reload.rs test_edit): `owners` are the body owners it checked, and
/// `errors` what it found in them; an owner checked clean has none left.
pub(crate) fn note_borrows(owners: &[u32], errors: Vec<(u32, String)>) {
    let Some((state, _)) = LIVE.get() else { return };
    let mut s = state.lock().unwrap();
    for o in owners { s.borrows.remove(o); }
    for (o, e) in errors { s.borrows.entry(o).or_default().push(e); }
}

pub(crate) fn group() -> u32 {
    LIVE.get().map_or(0, |(state, _)| state.lock().unwrap().edit.group)
}

pub(super) enum TestStatus { Passed, Failed, Ignored, Filtered }

/// One test's outcome in a completed run.
pub(super) struct TestResult {
    pub name: String,
    pub status: TestStatus,
    /// it executed for this edit; a passed or failed result an earlier run left is kept with false
    pub ran: bool,
}

impl TestResult {
    fn json(&self) -> String {
        let status = match self.status {
            TestStatus::Passed => "passed",
            TestStatus::Failed => "failed",
            TestStatus::Ignored => "ignored",
            TestStatus::Filtered => "filtered",
        };
        format!("{{\"name\":{},\"status\":\"{status}\",\"ran\":{}}}", json_str(&self.name), self.ran)
    }
}

/// `test-results [group=<n>]`: the latest completed run's group and test count, then one line per
/// test with its name, status and whether it ran for that edit. A group other than that run's is
/// refused rather than answered with another edit's results. The rows are formatted after the
/// lock is released (the harness takes it at every verdict; a target's tests can be thousands).
pub(crate) fn cmd_results(req: &crate::inspect::Req, out: &mut crate::inspect::Out) {
    let Some((state, _)) = LIVE.get() else { out.err("not a live test session"); return };
    let asked = match req.get("group").map(str::parse::<u32>).transpose() {
        Ok(group) => group,
        Err(_) => { out.err("group must be an unsigned 32-bit integer"); return; }
    };
    let Some((group, reverted, tests)) = state.lock().unwrap().results.clone() else { out.err("no completed test run yet"); return };
    if asked.is_some_and(|asked| asked != group) {
        out.err(&format!("test results are for group {group}; read its testverdict event"));
        return;
    }
    let reverted = if reverted.is_empty() { String::new() } else { format!(",\"reverted\":{reverted:?}") };
    out.line(&format!("{{\"group\":{group},\"test_count\":{}{reverted}}}", tests.len()));
    for t in tests.iter() { out.line(&t.json()); }
}

/// Whole-target results, with counts for this run's selection.
pub(super) struct Verdict {
    pub ran: usize,
    pub passed: usize,
    pub ignored: usize,
    pub failures: Vec<String>,
    pub stale: Vec<String>,
    pub why: Option<String>,
    pub skipped: usize,
    /// every test's outcome, in the table's order
    pub tests: Vec<TestResult>,
}

impl Verdict {
    fn plain(name: &str, code: i32) -> Self {
        let passed = code == 0;
        let failures = if passed { Vec::new() } else { vec![format!("{name} (exit status {code})")] };
        let status = if passed { TestStatus::Passed } else { TestStatus::Failed };
        Self {
            ran: 1, passed: usize::from(passed), ignored: 0, failures, stale: Vec::new(), skipped: 0,
            why: Some("a harness = false target: its exit status is its verdict".into()),
            tests: vec![TestResult { name: name.to_string(), status, ran: true }],
        }
    }

    fn summary(&self, edit: &Edit, ms: f64, borrow_errors: usize) -> (String, String) {
        let Self { ran, passed, ignored, failures, stale, why, skipped, .. } = self;
        let failed = failures.len() + usize::from(borrow_errors > 0);
        let selected = if why.is_none() { "affected" } else { "all" };
        let why_field = why.as_ref().map_or(String::new(), |s| format!(",\"why\":{}", json_str(s)));
        let fields = format!("{},\"ran\":{ran},\"passed\":{passed},\"failed\":{failed},\"ignored\":{ignored},\"failures\":[{}],\"ms\":{ms},\"selected\":\"{selected}\",\"skipped\":{skipped},\"stale\":[{}]{why_field}",
            edit.fields(), failures.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","),
            stale.iter().map(|n| json_str(n)).collect::<Vec<_>>().join(","));
        let line = format!("testverdict group={} ran={ran} passed={passed} failed={failed} ms={ms:.1} selected={selected} skipped={skipped}", edit.group);
        (fields, line)
    }
}

fn publish(v: Verdict, ms: f64) -> std::sync::MutexGuard<'static, State> {
    crate::hot_failure::pump();
    if crate::hot_failure::has_error() { std::process::exit(crate::hot_failure::verdict(101).code()); }
    let (state, _) = LIVE.get().unwrap();
    let mut s = state.lock().unwrap();
    s.runs += 1;
    s.harness_thread = crate::inspect::threads::self_os_id();
    // a test session presents no frame: each run's end is its present, the settle and its rebuild
    // follow it as they follow a domain's first frame (run.rs)
    crate::run::domain_present(format!("live test run {}", s.runs));
    // (its boot's deferred records: written now, not at an exit a signal never lets it reach)
    if s.runs == 1 { crate::jit::first_test_pass_done(); }
    // a green needs the borrow check of what the tests ran: an error a save left makes the run red
    // with its first one (the tests ran its code, as a lazy build runs a body before its check)
    let borrow_errors: usize = s.borrows.values().map(Vec::len).sum();
    let borrow_first = s.borrows.values().flatten().next().map(|e| e.lines().take(2).map(str::trim).collect::<Vec<_>>().join(" "));
    let (mut fields, line) = v.summary(&s.edit, ms, borrow_errors);
    // a run whose patched code faulted is no pass of the edit whatever its tests say (the fault
    // can be a thread no test waits for): the JIT undoes those groups and runs the tests again,
    // and that run's verdict names them as `reverted`
    let faulted = if s.faults.is_empty() { String::new() } else { format!(",\"faulted\":{:?}", s.faults) };
    let (statics, statics_note) = match s.statics.take() {
        Some((n, true)) if n > 0 => (format!(",\"statics_reset\":{n}"), format!(" statics_reset={n}")),
        Some((n, false)) => (format!(",\"statics_carried\":{n}"),
            format!(" statics_carried={n} (they hold an earlier run's values: the restart that gives a fresh run failed)")),
        _ => (String::new(), String::new()),
    };
    let borrowck_field = match &borrow_first {
        None => ",\"borrowck\":\"clean\"".to_string(),
        Some(first) => format!(",\"borrowck\":\"failed\",\"borrowck_errors\":{borrow_errors},\"borrowck_first\":{}", json_str(first)),
    };
    // the verdict stays small at any test count: each test's outcome is the `results` query's
    fields += &format!("{borrowck_field}{faulted}{statics},\"results\":\"test-results group={}\"", s.edit.group);
    s.results = Some((s.edit.group, s.edit.reverted.clone(), v.tests.into()));
    crate::inspect::events::emit("testverdict", &s.runs.to_string(), &fields);
    let mut note = v.why.as_ref().map_or(String::new(), |s| format!(" why={s:?}"));
    if !s.faults.is_empty() {
        note += &format!(" faulted={:?} (a fault in the patched code: no pass of the edit; the JIT undoes it and runs the tests again)", s.faults);
    }
    if !s.edit.reverted.is_empty() {
        note += &format!(" reverted={:?} (these tests ran the code from before the edit, not the saved source)", s.edit.reverted);
    }
    if s.edit.restarted { note += " restarted=true"; }
    note += &statics_note;
    note += &match &borrow_first {
        None => " borrowck=clean".to_string(),
        Some(first) => format!(" borrowck=failed errors={borrow_errors} first={first:?} (the borrow check of a body a save changed: no pass of the edit)"),
    };
    println!("{line}{note}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    s
}

/// A warm test server's session (test_serve.rs): its runs start on this thread.
#[cfg(unix)]
pub(super) fn serve_begin() {
    LIVE.get().unwrap().0.lock().unwrap().harness_thread = crate::inspect::threads::self_os_id();
}

/// The session loaded and answers requests.
#[cfg(unix)]
pub(crate) fn serving() -> bool {
    LIVE.get().is_some_and(|(state, _)| state.lock().unwrap().harness_thread != 0)
}

/// One of its runs ended: what `publish` does for the session besides its verdict.
#[cfg(unix)]
pub(super) fn serve_ran() {
    let runs = {
        let mut s = LIVE.get().unwrap().0.lock().unwrap();
        s.runs += 1;
        s.runs
    };
    crate::run::domain_present(format!("served test run {runs}"));
    if runs == 1 { crate::jit::first_test_pass_done(); }
}

/// The program's threads besides the harness's own.
#[cfg(unix)]
pub(crate) fn leftover_threads(up: *mut crate::jit::Unit) -> Vec<String> {
    let harness = LIVE.get().unwrap().0.lock().unwrap().harness_thread;
    crate::owner::call(crate::owner::Class::Program, || unsafe { crate::domain::threads_besides((&*up).syms.dom0(), harness) })
}

/// Park outside the compiler owner until the next verified edit.
pub(super) fn complete(v: Verdict, ms: f64) -> Edit {
    let ready = &LIVE.get().unwrap().1;
    let mut s = publish(v, ms);
    s.waiting = true;
    ready.notify_all();
    while s.waiting { s = ready.wait(s).unwrap(); }
    s.edit.clone()
}

/// A return from main or an exit from any program thread ends one plain test run.
pub(crate) fn plain_ended(code: i32) {
    crate::test_serve::exited(code);
    if let Some(run) = PLAIN_TEST.get() {
        if crate::owner::in_fork_child() { return; }
        // A detached thread may exit as main returns. Only the first thread runs exit handlers,
        // including one that calls exit again, and waits for the save.
        let thread = std::thread::current().id();
        if *HELD_BY.get_or_init(|| thread) != thread {
            loop { std::thread::park(); }
        }
        crate::os::proc::run_program_atexit();
        let _k = crate::zone_alloc::kept();
        plain_verdict(&run.name, code, run.started.elapsed().as_secs_f64() * 1000.0, &run.save);
    }
}

fn plain_verdict(name: &str, code: i32, ms: f64, save: &crate::reload::host::TestSave) -> ! {
    crate::reload::inputs_wake();
    // The program's last write may have ended without a newline.
    println!();
    let edit = publish(Verdict::plain(name, code), ms).edit.clone();
    // Leave the patch watcher at wait_initial: the next run starts with fresh statics and threads.
    if let Err(e) = save.wait(crate::run::app_dirs()) {
        eprintln!("relax test: watching for a save: {e}");
    } else {
        restart(edit, "source saved: the harness = false target runs again from its start");
    }
    std::process::exit(1);
}

/// Watcher startup waits for the initial verdict, including the test threads' cleanup.
pub(crate) fn wait_initial() {
    let Some((state, ready)) = LIVE.get() else { return };
    let mut s = state.lock().unwrap();
    while !s.waiting { s = ready.wait(s).unwrap(); }
    s.faults.clear();
}

/// Before a rerun (reload.rs `test_edit`): the statics of the program's own crates go back to their
/// initial images, as a fresh run of the test binary starts with them. Without it a counter, a
/// filled `OnceLock` or a table built by the code from before the edit carried over, and a test
/// that passes on a fresh run failed on the rerun, or passed on what an earlier run left. Std's
/// crates keep theirs: the harness runs in them, between runs as within one cargo run. Their
/// run state is the exception (`std_run_state`): it goes back with the program's statics, so a
/// rerun starts std as a fresh process does. They go back only while nothing else runs in the
/// program: a thread an earlier test started (it may read them) or the program's own
/// `#[global_allocator]` (its state is the heap's) is Err(why), and the tests restart into a
/// fresh process instead. The verdict counts them (`statics_reset`, or `statics_carried` when
/// that restart failed). Nothing changed: Ok.
pub(crate) fn fresh_statics(up: *mut crate::jit::Unit) -> Result<(), String> {
    let (state, _) = LIVE.get().unwrap();
    let harness = state.lock().unwrap().harness_thread;
    let started = std::time::Instant::now();
    let (changed, blocked) = crate::owner::call(crate::owner::Class::Program, || unsafe {
        let u = &*up;
        let std = crate::check::std_crates(&u.prog);
        let run_state = std_run_state(&u.prog, &std);
        let ours = |d: crate::program::DefId| !std.contains(&u.prog.def(d).krate) || run_state.contains(&d);
        let (changed, syms) = crate::domain::changed_statics(u, ours);
        let threads = if changed == 0 { Vec::new() } else { crate::domain::threads_besides(u.syms.dom0(), harness) };
        let blocked = if changed == 0 {
            None
        } else if !threads.is_empty() {
            let more = if threads.len() > 3 { format!(" and {} more", threads.len() - 3) } else { String::new() };
            Some(format!("{changed} static(s) of the program hold an earlier run's values, and {} thread(s) an earlier test started still run ({}{more})",
                threads.len(), threads[..threads.len().min(3)].join(", ")))
        } else if let Some(d) = u.global_allocator_static().filter(|d| ours(*d)) {
            Some(format!("{changed} static(s) of the program hold an earlier run's values, and its own #[global_allocator] `{}` keeps its state with the heap",
                u.prog.def_path(d)))
        } else {
            crate::domain::restore_initial(u, &syms);
            None
        };
        if u.session.options.verbose {
            eprintln!("relax test timing: statics_ms={:.3} changed={changed} symbols={} (of {} with initial images) std_run_state={}",
                started.elapsed().as_secs_f64() * 1000.0, syms.len(), u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).len(), run_state.len());
        }
        (changed, blocked)
    });
    state.lock().unwrap().statics = Some((changed, blocked.is_none()));
    blocked.map_or(Ok(()), Err)
}

/// Std's statics that a run leaves its mark in and a fresh process starts without: they go back
/// with the program's (`fresh_statics`). The harness reads neither between runs.
/// - `std::panic::HOOK`, the hook a test set. A test that chained one behind a `Once` (a program
///   static, so fresh again) found the earlier run's hook in front of it, itself, and its next panic
///   called it forever. The earlier hook is left where it is, not dropped: its drop glue may reach
///   state of the run whose statics just went back, and a hook per rerun is small (code only grows).
/// - `std::panic::FIRST_PANIC`: the backtrace note goes with each fresh process's first panic.
/// A path std no longer has is left out (the live:test-results case of a chained hook fails then).
fn std_run_state(prog: &crate::program::Program, std: &[u32]) -> Vec<crate::program::DefId> {
    let Some(&k) = std.iter().find(|&&k| prog.syms.str(prog.crates[k as usize].name) == "std") else { return Vec::new() };
    let root = prog.mods[prog.crates[k as usize].root_mod as usize].def;
    // (a module is in the type namespace, a static in the value namespace)
    let item = |module: &str, name: &str| {
        let m = prog.lookup_in_container(root, prog.syms.get(module)?, true)?;
        prog.lookup_in_container(m, prog.syms.get(name)?, false)
    };
    [("panic", "HOOK"), ("panic", "FIRST_PANIC")].into_iter().filter_map(|(m, n)| item(m, n)).collect()
}

/// Wake the program after verification and wait for its verdict before another patch can land.
pub(crate) fn rerun(edit: &Edit) -> Vec<u32> {
    let _k = crate::zone_alloc::kept();
    let (state, ready) = LIVE.get().unwrap();
    let mut s = state.lock().unwrap();
    s.edit = edit.clone();
    s.waiting = false;
    ready.notify_all();
    while !s.waiting { s = ready.wait(s).unwrap(); }
    std::mem::take(&mut s.faults)
}

thread_local! {
    static FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A hardware fault was contained in this process: what it left half-done is no fresh run's state.
static FAULTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
pub(crate) fn faulted() -> bool { FAULTED.load(std::sync::atomic::Ordering::Acquire) }

/// Contained hardware faults fail even `should_panic` tests; normal panics remain libtest's.
pub(crate) fn fault(up: *mut crate::jit::Unit, p: &crate::jit::PanicInfo) {
    let Some((state, _)) = LIVE.get() else { return };
    if up != crate::run::running_unit() { return; }
    FAULT.with(|f| f.set(true));
    FAULTED.store(true, std::sync::atomic::Ordering::Release);
    super::reach::fault();
    let group = crate::owner::call(crate::owner::Class::Program, || unsafe {
        let u = &*up;
        p.frames.iter().filter_map(|pc| u.find_fn(*pc)).map(|id| u.fns[id as usize].patch_gen()).max().unwrap_or(0)
    });
    if group > 0 {
        let _k = crate::zone_alloc::kept();
        let mut s = state.lock().unwrap();
        if !s.faults.contains(&group) { s.faults.push(group); }
    }
}

pub(super) extern "C" fn take_fault() -> u32 { FAULT.with(|f| f.replace(false)) as u32 }

pub(crate) fn restart(mut edit: Edit, why: &str) {
    edit.restarted = true;
    LIVE.get().unwrap().0.lock().unwrap().edit = edit;
    if let Err(e) = crate::reload::restart_run(why) {
        eprintln!("relax test: {e}");
        crate::hot_failure::restart_failed(&e);
        crate::hot_failure::pump();
        if crate::hot_failure::has_error() { std::process::exit(crate::hot_failure::verdict(101).code()); }
    }
}

/// Replace the previous exec marker before the package, preserving the libtest argv verbatim.
#[cfg(any(unix, windows))]
pub(crate) fn restart_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((state, _)) = LIVE.get() else { return args };
    let mut out = Vec::new();
    let mut words = args.into_iter();
    if let Some(command) = words.next() { out.push(command); }
    out.push("--harness-restart".into());
    let package = crate::run::app_dirs().first().map(|d| format!(",\"package_dir\":{}", json_str(&d.to_string_lossy()))).unwrap_or_default();
    out.push(format!("{{{}{package}}}", state.lock().unwrap().edit.fields()).into());
    while let Some(w) = words.next() {
        if w == "--" { out.push(w); out.extend(words); break; }
        if w == "--harness-restart" { words.next(); } else { out.push(w); }
    }
    out
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&HELD_BY, OnceLock::new());
    reset(&PLAIN_TEST, OnceLock::new());
    reset(&LIVE, OnceLock::new());
    reset(&FAULTED, std::sync::atomic::AtomicBool::new(false));
}

#[cfg(test)]
mod tests {
    use super::{Edit, Verdict};
    use crate::json::Json;

    #[cfg(any(unix, windows))]
    #[test]
    fn restart_preserves_the_edit_and_drops_the_old_sessions_verdict() {
        isolated_test!(restart_preserves_the_edit_and_drops_the_old_sessions_verdict);
        super::start(None).unwrap();
        let args = ["run", "--harness", "--profile", "release-checks", "--live", "pkg", "--", "--harness-restart", "filter"];
        {
            let mut s = super::LIVE.get().unwrap().0.lock().unwrap();
            s.edit.group = 7;
            s.edit.paths.push("src/lib.rs".into());
            s.edit.patch = Some((1, 2));
            s.results = Some((7, vec![], Verdict::plain("previous", 101).tests.into()));
        }
        let once = super::restart_args(args.map(Into::into).to_vec());
        assert_eq!(super::restart_args(once.clone()), once);
        assert_eq!(&once[3..], &args[1..]);
        // SAFETY: this isolated process has no harness or watcher thread.
        unsafe { super::reset_statics(); }
        super::start(once[2].to_str()).unwrap();
        let s = super::LIVE.get().unwrap().0.lock().unwrap();
        assert!(s.edit.restarted && s.results.is_none() && s.edit.patch.is_none());
        assert_eq!((s.edit.group, s.runs), (7, 0));
        assert_eq!(s.edit.paths, ["src/lib.rs"]);
    }

    #[test]
    fn plain_exit_status_is_the_live_verdict() {
        for (code, passed, failed, failures, restarted) in [
            (0, 1.0, 0.0, vec![], false),
            (3, 0.0, 1.0, vec!["plain (exit status 3)"], true),
        ] {
            let edit = Edit { paths: Vec::new(), group: 0, compile_ms: None, restarted, changed: None, patch: None, reverted: Vec::new() };
            let (fields, _) = Verdict::plain("plain", code).summary(&edit, 12.0, 0);
            let event = crate::json::parse(format!("{{{fields}}}").as_bytes()).expect("verdict fields are JSON");
            assert!(matches!(event.get("ran"), Some(Json::Num(n)) if *n == 1.0), "ran counts one invocation for exit {code}");
            assert!(matches!(event.get("passed"), Some(Json::Num(n)) if *n == passed), "passed counts exit zero for exit {code}");
            assert!(matches!(event.get("failed"), Some(Json::Num(n)) if *n == failed), "failed counts a nonzero exit for exit {code}");
            assert!(matches!(event.get("failures"), Some(Json::Arr(v)) if v.iter().map(Json::str).eq(failures)), "failures names the target and exit status for exit {code}");
            assert!(matches!(event.get("restarted"), Some(Json::Bool(b)) if *b == restarted), "restarted describes this edit for exit {code}");
        }
    }
}
