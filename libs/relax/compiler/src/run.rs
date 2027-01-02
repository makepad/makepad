//! `makepad run <package> [cargo flags] [-- app args]`: boots a whole cargo package from source
//! inside Relax and runs its `fn main`.
//!
//! Boot: cargo's unit graph for the package (host target, release, features as given), crate
//! substitution (std/substitutes.txt), build scripts (cfgs, link libraries, OUT_DIR,
//! rustc-env), then core/alloc/std (std unless RELAX_STD says otherwise) and every crate in
//! dependency order, import resolution, signatures/layouts, the libraries the build scripts
//! link, and finally `main` through its lazy stub: every function compiles on its first call.
//! A program and its tests run O3 code alone, precompiled where a program's cache is stale
//! (runner); a build script runs once, on the code its first calls build. RELAX_AHEAD (jit::AheadPolicy) sets how much is compiled ahead of the
//! program's calls: `minimal`, `balanced` (default) or `aot`.
//!
//! Options (before the package): `--units <json>` uses a saved unit graph instead of cargo;
//! `--quiet` (no progress display; compile errors still print); `--verbose`
//! (phase timings and info).
//! Env: RELAX_VERBOSE=1, RELAX_STD, RELAX_ERRORS=N (resolve /
//! signature errors printed, default 20), RELAX_REPORT=<path> (JSON boot report).
//! `--report-to <path>`: progress for a launcher (the runner app), see `report` below.
//! Errors stay on stderr; verbose adds phases and the exit summary. The program's first-present
//! hook prints its startup line from the RELAX_* metadata published before main.

macro_rules! eprintln {
    ($($arg:tt)*) => { if !crate::diag::enabled() { stderr_line!($($arg)*); } };
}

// Callbacks without a session use the verbosity frozen by cmd_run_inner, never the environment.
macro_rules! verbose {
    ($($arg:tt)*) => { if VERBOSE.load(Ordering::Relaxed) { eprintln!($($arg)*); } };
}

use crate::jit::{self, FnKey, Unit};
use crate::program::{DefId, DefKind};
use crate::unitgraph;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

static mut RUN_UNIT: *mut Unit = std::ptr::null_mut();

/// The unit of the program `makepad run` booted (null before it did).
pub(crate) fn running_unit() -> *mut Unit {
    unsafe { RUN_UNIT }
}

/// Registers the resident `Unit` for bare-metal hosts (`makepad-relax`) so `domain::start_prepared_in_run`
/// can load child app domains into the running window manager's program unit.
///
/// # Safety
/// `up` must point to a leaked/live `Unit` valid for the remainder of the process.
pub unsafe fn set_running_unit(up: *mut Unit) {
    RUN_UNIT = up;
}
static PHASES: relax_session::sync::Mutex<Vec<(String, f64)>> = relax_session::sync::Mutex::new(Vec::new());
static MAIN_START_MS: AtomicU64 = AtomicU64::new(0);
static ERRORS_SEEN: AtomicU64 = AtomicU64::new(0);
pub(crate) static QUIET: AtomicBool = AtomicBool::new(false);
/// `--quit-after-present`: the run quits once its startup went quiet after the first present (a
/// warm-up run: its cache is committed by the quit write as for any quit)
static QUIT_AFTER_PRESENT: AtomicBool = AtomicBool::new(false);

/// `--silent`: nothing of Relax's own on stderr but errors (a program re-running itself, a
/// binary's wrapper script). The switch is relax-base's (`progress::silent`), which every layer
/// reads.
pub(crate) fn silent() -> bool {
    crate::progress::silent()
}
/// This run is a live session (watcher and hot reload: a failed build is fixed by an edit).
pub(crate) static LIVE_SESSION: AtomicBool = AtomicBool::new(false);

/// Whether this run is a live session: one that takes edits while it runs (a run window can wait
/// for one after a failed build). A run without (`--no-live`, a store's sources, a program a test
/// spawns through `CARGO_BIN_EXE_*`) ends with its code instead.
pub fn live_session() -> bool {
    LIVE_SESSION.load(Ordering::Acquire)
}
/// This live session's edits are written into its store's edits folder by a client
/// (RELAX_STORE_LIVE): the client sends the fix of a build that failed and asks for the run that
/// takes it (`session relaunch`), whether or not anyone sees the run's window.
static EDITS_PUSHED: AtomicBool = AtomicBool::new(false);

/// Whether a client pushes this live session's edits ([`EDITS_PUSHED`]).
pub fn edits_pushed() -> bool {
    EDITS_PUSHED.load(Ordering::Acquire)
}
pub(crate) static VERBOSE: AtomicBool = AtomicBool::new(false);
static REPORT_PATH: relax_session::sync::Mutex<String> = relax_session::sync::Mutex::new(String::new());
/// The package's root crate and manifest dir (RELAX_MAIN_COMPILE_LOG's header).
static ROOT_DIR: relax_session::sync::Mutex<String> = relax_session::sync::Mutex::new(String::new());

/// The running program's root crate name and package dir (makepad inspect `asm`'s native build).
pub(crate) fn root_package() -> Option<(String, String)> {
    let g = ROOT_DIR.lock().unwrap();
    let (n, d) = g.split_once(' ')?;
    Some((n.to_string(), d.to_string()))
}

fn phase(name: &str, t: Instant) {
    phase_ms(name, t.elapsed().as_secs_f64() * 1e3);
}

/// The boot's phase once the boot phase `name` is done (a `phase` line of the report, its counts
/// in parentheses or not), as the run's window shows it; None: the phase stays.
pub fn boot_phase_after(name: &str) -> Option<crate::run_state::Phase> {
    use crate::run_state::Phase;
    match name.split(" (").next().unwrap_or(name) {
        "build scripts" => Some(Phase::Parse),
        "load+parse" => Some(Phase::Resolve),
        "resolve" => Some(Phase::Typecheck),
        "signatures" => Some(Phase::Link),
        "image" => Some(Phase::Codegen),
        _ => None,
    }
}

fn phase_ms(name: &str, ms: f64) {
    if !silent() {
        verbose!("relax: {:<28} {:>9.1} ms   (t={:.0} ms)", name, ms, crate::clock::ms_since_start());
    }
    // the phase's name without its counts: "build scripts (12)" -> "build scripts"
    report("phase", name.split(" (").next().unwrap_or(name));
    { let _k = crate::zone_alloc::kept(); PHASES.lock().unwrap().push((name.to_string(), ms)); }
    crate::tui::phase_done(name);
    if let Some(next) = boot_phase_after(name) { crate::run_state::progress(None, next, None, None, ""); }
    // makepad inspect's memory timeline: the boot phase that just ended
    crate::inspect::mem::mark(&format!("{} done", name.split(" (").next().unwrap_or(name)));
}

// ---- `--report-to <path>`: progress lines for a launcher (the runner app)
//
// Appended to <path> (a file or a FIFO), one event per line, tab-separated, each with the
// milliseconds since Relax started:
//   phase <name> <ms>      a boot phase finished (unit graph, build scripts, load+parse,
//                          resolve, signatures, link libraries, image, app check, desktop CodeDB);
//                          `makepad precompile` also says when it starts Compiling O3
//   prep <stage> <done> <total> <ms>   how far a boot phase that takes a while has come
//                          (`load`: the crates load+parse has loaded), at most every 100 ms
//   main <ms>              boot done, `main` called
//   fns <n> <ms>           functions compiled so far (every 100 ms while it changes)
//   error <text> <ms>      a compile error (newlines and tabs as spaces)
//   panic <text> <ms>      main panicked: kind, message and Relax's crash report
//   exit <code> <ms>       main returned
//   progress <done> <total|-> <label> <ms>   a git store fetch of the launch (progress.rs),
//                          throttled to whole percents
// The program gets RELAX_REPORT_TO=<path>: the makepad platform appends `present` (no time:
// the launcher times every line on receipt) at its first frame on glass. Writes are whole lines with O_APPEND, so the
// writers never interleave within a line.
static REPORT_FILE: relax_session::sync::Mutex<Option<std::fs::File>> = relax_session::sync::Mutex::new(None);

pub fn report_open(path: &str) -> Result<(), String> {
    let f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| format!("--report-to {}: {}", path, e))?;
    *REPORT_FILE.lock().unwrap() = Some(f);
    crate::progress::set_report(report);
    unsafe { std::env::set_var("RELAX_REPORT_TO", path) };
    Ok(())
}

pub(crate) fn report(kind: &str, text: &str) {
    if kind == "error" && crate::run_state::observed() {
        crate::run_state::diagnostic(app_domain(), crate::diag::from_legacy(text, "codegen"));
    }
    use std::io::Write;
    let mut g = REPORT_FILE.lock().unwrap();
    if let Some(f) = g.as_mut() {
        let text: String = text.chars().map(|c| if c == '\n' || c == '\t' || c == '\r' { ' ' } else { c }).collect();
        let _ = f.write_all(format!("{}\t{}\t{:.0}\n", kind, text, crate::clock::ms_since_start()).as_bytes());
    }
}

/// The `prep` lines of a run: a stage's first line at once, then one each 100 ms.
struct PrepLines {
    last: Option<(&'static str, u64)>,
}

impl PrepLines {
    fn line(&mut self, stage: &'static str, done: u64, total: u64, ms: u64) -> Option<String> {
        if self.last.is_some_and(|(last, at)| last == stage && ms < at + 100) { return None; }
        self.last = Some((stage, ms));
        Some(format!("prep\t{stage}\t{done}\t{total}\t{ms}\n"))
    }
}

static PREP_LINES: relax_session::sync::Mutex<PrepLines> = relax_session::sync::Mutex::new(PrepLines { last: None });

/// `prep <stage> <done> <total> <ms>` for a launcher following the run (`--report-to`).
fn report_prep(stage: &'static str, done: u64, total: u64) {
    use std::io::Write;
    let mut report = REPORT_FILE.lock().unwrap();
    let Some(f) = report.as_mut() else { return };
    if let Some(line) = PREP_LINES.lock().unwrap().line(stage, done, total, crate::clock::ms_since_start().round() as u64) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A start that ends before `main` (an unreachable store, a resolve error): its reason and exit
/// code for the launcher following it.
pub fn report_failed(error: &str, code: i32) {
    report("error", error);
    report("exit", &code.to_string());
}

/// A failed run discovered off the main thread (the first-frame watchdog): the launcher hears why,
/// the exit work every exit does runs (exit report, cache write, the session log's tee drained to
/// the terminal: _exit alone lost the watchdog's last lines in the pipe), then the process ends.
/// exit() would run the process's static destructors on this thread while main and the GPU
/// driver's threads still run (a segfault in the driver on a node).
pub(crate) fn failed_run(why: &str) -> ! {
    use std::io::Write;
    report("error", why);
    crate::tui::exit_code(1);
    finish_run("failed run", Some(1));
    // finish_run stopped the background checks (preempt::is_stopped holds from there on): the
    // session log is finished here whether or not the exit worker got to it (finish is once only)
    crate::tui::finish(false);
    let _ = std::io::stdout().flush();
    crate::os::thread::exit_now(1)
}

pub(crate) fn reporting() -> bool {
    REPORT_FILE.lock().unwrap().is_some()
}

/// The program's first frame is on glass (`relax_report_present`, called by the platform at its
/// first present): the launcher's lines `pid <pid> 0` and `present`, as the platform writes them
/// (its `report_first_present`), in one write, by the loader itself. No code of the program runs
/// for it, and the launcher does not wait for the monitor's next look at the platform's own
/// report (up to MONITOR_TICK later). False with no report file, or once it was reported this run
/// (here, or by the monitor forwarding the platform's): the caller then reports as it always did.
/// FIRST_PRESENT_WALL is the once-mark, the one the monitor sets when it sees the platform's
/// report, so its watch ends either way.
pub(crate) fn report_present() -> bool {
    let mut g = REPORT_FILE.lock().unwrap();
    write_present(g.as_mut(), &FIRST_PRESENT_WALL, jit::wall_ns(), std::process::id())
}

/// `report_present` on its parts: the report (None: no launcher follows this run), the run's
/// once-mark (0: not reported yet; set to `now`) and the process to name.
fn write_present<W: std::io::Write>(report: Option<&mut W>, reported_at: &AtomicU64, now: u64, pid: u32) -> bool {
    let Some(report) = report else { return false };
    if reported_at.compare_exchange(0, now.max(1), Ordering::AcqRel, Ordering::Acquire).is_err() {
        return false;
    }
    let _ = report.write_all(format!("pid\t{}\t0\npresent\n", pid).as_bytes());
    true
}

fn usage() -> i32 {
    eprintln!("usage: {tool} run [--units <unit-graph.json>] [--quiet] [--verbose] [--no-asm] [--allow-c] [--no-live] [--unattended] <package> [cargo flags] [-- program args]", tool = crate::tool_name());
    2
}

static GANDALF_CONSOLE: relax_session::sync::Mutex<Option<crate::gandalf_out::Console>> = relax_session::sync::Mutex::new(None);

/// Whether `flag` is among a run's own words: what follows `--` is the program's.
fn run_flag(args: &[String], flag: &str) -> bool {
    args.iter().take_while(|a| a.as_str() != "--").any(|a| a == flag)
}

/// The borrow checker's printer, for each run (a run's end in place ends it: `end_console`).
fn start_console(args: &[String]) {
    if run_flag(args, "--check") {
        return;
    }
    let _k = crate::zone_alloc::kept();
    let mut console = GANDALF_CONSOLE.lock().unwrap();
    if console.is_none() {
        *console = Some(crate::gandalf_out::Console::start(crate::diag::enabled(), run_flag(args, "--quiet") || run_flag(args, "--silent")));
    }
}

/// The printer stops taking events and ends.
pub(crate) fn end_console() {
    if let Some(console) = GANDALF_CONSOLE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        console.detach();
    }
}

/// The unit of the run, which goes now (`run_end`): nothing finds it here any more.
pub(crate) fn take_run_unit() -> *mut Unit {
    unsafe { std::mem::replace(&mut *std::ptr::addr_of_mut!(RUN_UNIT), std::ptr::null_mut()) }
}

/// The host lets the ended app's session go (`run_end`).
pub(crate) fn host_end_app() {
    if let Some(host) = MAIN_HOST.get().filter(|_| HOSTED_RUN.load(Ordering::Acquire)) {
        (host.end_app)();
    }
}

/// A test harness or the app host ([`MainHost::held`]) waits for a source fix.
pub(crate) fn host_held() -> bool {
    crate::harness::live::held() || MAIN_HOST.get().filter(|_| HOSTED_RUN.load(Ordering::Acquire)).is_some_and(|host| (host.held)())
}

/// The host starts the next run in this process (`run_end`), whose boot is due (`boot_begins`):
/// a host that starts none ends the gate.
pub(crate) fn host_next_run() -> bool {
    let started = MAIN_HOST.get().filter(|_| HOSTED_RUN.load(Ordering::Acquire)).is_some_and(|host| (host.next_run)());
    if !started {
        boot_over();
    }
    started
}

/// A hosted run's boot is on: its program has not started, and the boot may still be building
/// the unit a run's end takes away. From the moment a boot is due (`cmd_run`, a restart's next
/// run, the run window's retry of a failed build) until the boot hands the run to its program
/// (the app's domain started, or its main called on the compile thread) or returns without one.
/// A restart in place waits it out (`run_end::restart`): a `session relaunch` 3 s into a
/// restarted run ended it with no unit in yet, and the restart's thread faulted on it (11-07).
static BOOTING: AtomicBool = AtomicBool::new(false);

/// A hosted run's boot is due ([`BOOTING`]): the host's retry of a failed build says so as it
/// decides it, before its compile thread wakes.
pub fn boot_begins() {
    BOOTING.store(true, Ordering::SeqCst);
}

/// The boot handed the run to its program, or ended without one ([`BOOTING`]).
pub(crate) fn boot_over() {
    debug_assert!(crate::jit::link_code_flushed());
    BOOTING.store(false, Ordering::SeqCst);
}

/// A hosted run's boot is on ([`BOOTING`]).
pub(crate) fn booting() -> bool {
    BOOTING.load(Ordering::SeqCst)
}

/// The hosted run's boot was handed to its app domain's load ([`BOOTING`]): the compile closure
/// returns once that load is started on a thread of its own (the host's `domain-load`), and the
/// load goes on with the program's crates, the state the run was started with and the domain's
/// main thread. The load's end is the boot's ([`domain_boot_over`]): a restart that waited only
/// for the closure ended the run while the load went on, the load read and removed the state file
/// that restart had just handed to the next run, and the next run came up without the app's state
/// (restart_in_place.py's boot stage, 1 relaunch in about 20 on a loaded Linux box; CI 11-21).
/// From the hand-off until the next boot's closure starts: a closure that returns late, after a
/// restart already ended its run and the next boot is due, leaves that boot's gate alone.
static BOOT_IN_DOMAIN: AtomicBool = AtomicBool::new(false);

/// The boot goes on in the app domain's load (true), or the closure ends it after all: the domain
/// could not be started ([`BOOT_IN_DOMAIN`]).
pub(crate) fn boot_to_domain(handed: bool) {
    BOOT_IN_DOMAIN.store(handed, Ordering::SeqCst);
}

/// The app domain's load is over, its program started or not: so is the boot it was handed, if it
/// was ([`BOOT_IN_DOMAIN`]).
pub(crate) fn domain_boot_over() {
    if BOOT_IN_DOMAIN.load(Ordering::SeqCst) {
        boot_over();
    }
}

/// One boot of the host's compile closure: the gate is on while it runs and off however it
/// returns, a panic included, unless the boot went on in the app domain's load ([`BOOTING`],
/// [`BOOT_IN_DOMAIN`]).
pub(crate) struct Boot;

impl Boot {
    pub(crate) fn on() -> Self {
        BOOT_IN_DOMAIN.store(false, Ordering::SeqCst);
        boot_begins();
        Boot
    }
}

impl Drop for Boot {
    fn drop(&mut self) {
        if !BOOT_IN_DOMAIN.load(Ordering::SeqCst) {
            boot_over();
        }
    }
}

/// The run is an app domain's, on the host's main loop: a restart keeps the process and its window.
pub(crate) fn hosted_run() -> bool {
    HOSTED_RUN.load(Ordering::Acquire)
}

/// What a hosted run does before a compile, on its compile thread with its window showing the boot:
/// an app's run readies its O3 cache, which the edit that restarted it left stale. The first compile
/// has it when its window opens for it ([`prepare_in_window`]), else the runner prepared it before
/// the run. Told whether the cache is known to be stale (the look that opened the window first).
/// Set once.
static PREPARE_COMPILE: std::sync::OnceLock<fn(&std::sync::Arc<crate::Session>, bool)> = std::sync::OnceLock::new();

/// The runner's preparation of a hosted run's compiles ([`PREPARE_COMPILE`]), set once.
pub fn set_prepare_compile(prepare: fn(&std::sync::Arc<crate::Session>, bool)) {
    let _ = PREPARE_COMPILE.set(prepare);
}

/// The run whose window opens before its first compile is prepared: its package and that package's
/// folder ([`prepare_in_window`]). `cmd_run` takes it.
static WINDOW_FIRST: relax_session::sync::Mutex<Option<(String, String)>> = relax_session::sync::Mutex::new(None);

/// The first compile of `run <package>` (`args`: the words after `run`) needs a preparation that
/// takes a while: a program that presents frames opens its window first and prepares in it
/// ([`PREPARE_COMPILE`]), as a relaunch does. Returns the package's folder then. None: the program
/// has no such window (a terminal tool, one that only uses the HAL's codecs), and the caller
/// prepares before the run.
pub fn prepare_in_window(sess: &std::sync::Arc<crate::Session>, args: &[String], package: &str) -> Option<String> {
    let dir = preflight_hosted(sess, args).filter(|_| {
        // (a stale cache's seal still says what kind of program it is)
        if let Some(boot) = BOOT_CANDIDATE.lock().unwrap().as_ref() {
            let window = desktop::WINDOW_HOST | desktop::PRESENTS;
            return boot.seal.profile_flags & window == window;
        }
        BOOT_UNITS.lock().unwrap().as_ref().is_some_and(|(_, _, _, units, hal)| {
            *hal && units.units.iter().any(|u| unitgraph::presents(&unitgraph::manifest_dir_of(&u.src_path)))
        })
    });
    match &dir {
        Some(dir) => {
            // the window need not wait for the crate folders to know that it shows
            PRESENTS_HINT.store(2, Ordering::Release);
            *WINDOW_FIRST.lock().unwrap() = Some((package.to_string(), dir.clone()));
        }
        None => forget_preflight(),
    }
    dir
}

/// What the preflight found is from before the preparation: the run looks again, and links from
/// the cache the preparation left.
fn forget_preflight() {
    BOOT_UNITS.lock().unwrap().take();
    BOOT_CANDIDATE.lock().unwrap().take();
}

/// The compile being prepared is called off ([`PREPARE_COMPILE`]): a restart takes the run (a
/// relaunch while it boots), or the run ends (its window closed, a quit signal). What the
/// preparation started ends now: the restart and the quit wait for the boot.
pub fn compile_called_off() -> bool {
    crate::run_end::restarting() || jit::QUIT_SEEN.load(Ordering::Acquire)
}

pub fn cmd_run(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> i32 {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    crate::run_end::leftovers::mark();
    let json = run_flag(args, "--json") && run_flag(args, "--check");
    let start = std::time::Instant::now();
    if json { crate::diag::enable(); }
    if run_flag(args, "--watch") {
        session_cache_off();
    }
    start_console(args);
    let host = run_host(sess.runtime.boot_only, args).filter(|_| hosted_program(sess, args));
    let code = if let Some(host) = host {
        HOSTED_RUN.store(true, Ordering::Release);
        HOST_THREAD.store(crate::inspect::threads::self_os_id(), Ordering::Release);
        let sess = sess.clone();
        let args = args.to_vec();
        // the runner prepared the first compile before the run, unless the window opens for it
        let mut first = true;
        let mut window_first = WINDOW_FIRST.lock().unwrap().take();
        // (due from here: the inspect endpoint takes a relaunch before the compile thread runs)
        boot_begins();
        (host.run)(Box::new(move || {
            let _boot = Boot::on();
            start_console(&args);
            let mut prepares = !std::mem::replace(&mut first, false);
            let window_first = window_first.take();
            let stale = window_first.is_some();
            if let Some((package, dir)) = window_first {
                prepares = true;
                forget_preflight();
                // (one that cannot open says so again at the start, which needs it)
                if let Err(e) = (host.open)(&package, &dir) { eprintln!("relax: {e}"); }
            }
            if let Some(prepare) = PREPARE_COMPILE.get().filter(|_| prepares) {
                prepare(&sess, stale);
                if compile_called_off() { return 1; }
            }
            cmd_run_inner(&sess, &args, None, Invocation::Run)
        }))
    } else {
        cmd_run_inner(sess, args, None, Invocation::Run)
    };
    run_ended(code, json, args, start)
}

/// The host a run may go on (the HAL's main loop: its window, the boot screen): none for a
/// boot-only run, a build script's child, a check, a watch, an entry or exports query, a test
/// harness or a plain test.
fn run_host(boot_only: bool, args: &[String]) -> Option<&'static MainHost> {
    MAIN_HOST.get().filter(|_| {
        !boot_only && std::env::var_os("RELAX_SCRIPT_DEPTH").is_none()
            && !args.iter().take_while(|a| a.as_str() != "--").any(|a| matches!(a.as_str(), "--check" | "--watch" | "--entry" | "--exports" | "--harness" | "--plain-test"))
    })
}

/// An app's start from its launch record (`makepad app <id>`: its OS entry, the Runner): its
/// window opens first, before the app's source is fetched and mounted, so the start shows at once
/// with what it does (`MainHost::status`), a source it cannot get included. `prepare` gets the
/// source and makes the run's session: on the compile thread, again at the window's Restart after
/// it failed, never again once it succeeded. `args` are the run's words. None: no host takes this
/// run, and the caller runs it as `cmd_run` does.
pub fn cmd_run_app(package: &str, args: Vec<String>, mut prepare: Box<dyn FnMut() -> Result<std::sync::Arc<crate::Session>, String> + Send>) -> Option<i32> {
    let host = run_host(std::env::var_os("RELAX_BOOT_ONLY").is_some(), &args)?;
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    crate::run_end::leftovers::mark();
    let start = std::time::Instant::now();
    HOSTED_RUN.store(true, Ordering::Release);
    HOST_THREAD.store(crate::inspect::threads::self_os_id(), Ordering::Release);
    APP_START.store(true, Ordering::Release);
    let package = package.to_string();
    let words = args.clone();
    let mut sess = None;
    boot_begins();
    let code = (host.run)(Box::new(move || {
        // (an app's start gets its source and compiles: it never links from the pool)
        let _compiler = crate::zone_alloc::compiler();
        let _boot = Boot::on();
        if sess.is_none() {
            *SOURCE_FAILURE.lock().unwrap() = None;
            if let Err(e) = (host.open)(&package, "") {
                eprintln!("relax: {e}");
            }
            (host.status)("Getting the source");
            match prepare() {
                Ok(s) => {
                    sess = Some(s);
                    (host.status)("Compiling");
                }
                Err(e) => {
                    eprintln!("relax: {e}");
                    report_failed(&e, 1);
                    *SOURCE_FAILURE.lock().unwrap() = Some(e);
                    return 1;
                }
            }
        }
        let sess = sess.as_ref().expect("the prepared session");
        start_console(&words);
        cmd_run_inner(sess, &words, None, Invocation::Run)
    }));
    Some(run_ended(code, false, &args, start))
}

/// The run is an app's start whose window opened before its graph (`cmd_run_app`).
static APP_START: AtomicBool = AtomicBool::new(false);

/// Why an app start's source could not be had (`cmd_run_app`): its window shows it and stays for
/// the Restart (the source can come meanwhile: the Runner downloads it, the network is back).
static SOURCE_FAILURE: relax_session::sync::Mutex<Option<String>> = relax_session::sync::Mutex::new(None);

/// Why this app start's source could not be had, when it could not (`SOURCE_FAILURE`).
pub fn source_failure() -> Option<String> {
    SOURCE_FAILURE.lock().unwrap().clone()
}

/// What every run does at its end, hosted or not: the verdict, the exit summary and code.
fn run_ended(code: i32, json: bool, args: &[String], start: Instant) -> i32 {
    if crate::harness::live::enabled() && crate::hot_failure::recovering() {
        crate::hot_failure::restart_failed(&format!("the replacement test harness ended before it started (exit {code})"));
        crate::hot_failure::pump();
    }
    let code = crate::check::finish_app_check(code);
    crate::harness::live::plain_ended(code);
    let code = crate::hot_failure::verdict(code).code();
    crate::tui::exit_code(code);
    if let Some(exit) = EXIT_SUMMARY.get() {
        // atexit runs after application TLS destructors. Do not quiesce earlier:
        // those destructors may still call JIT code on the returning main thread.
        let _ = exit.code.set(code);
    } else {
        if let Some(console) = GANDALF_CONSOLE.lock().unwrap().take() { console.detach(); }
        crate::why::event("boundary", "run-exit", 0, "", Some(crate::why::Cause::new("", 0, "exit", &code.to_string())));
    }
    if json && (code != 0 || !run_flag(args, "--watch")) {
        if code != 0 && crate::diag::emitted_errors() == 0 {
            crate::diag::emit(&crate::diag::Diagnostic::new("run", "", 0, 0, "check could not load or initialize the package"));
        }
        println!("{{\"type\":\"summary\",\"errors\":{},\"warnings\":{},\"ms\":{}}}", crate::diag::emitted_errors(), crate::diag::emitted_warnings(), start.elapsed().as_millis());
    }
    code
}

/// Whether the program is a HAL program: its crate graph links a window host (a package marked
/// `[package.metadata.relax] window-host = true`), or the run starts `--domain` packages into it.
/// Only such a program gets the main-thread host (the HAL's main
/// loop, the window, the boot screen); any other program -- a terminal tool, a pure-Rust crate --
/// runs on the process's main thread with its output on the terminal, as its rustc build does.
/// The graph resolved here is the boot's (BOOT_UNITS): the resolve does not run twice.
fn hosted_program(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> bool {
    let (package, flags, workspace, run_dir, profile) = match hosted_args(sess, args) {
        HostedArgs::Decided(hosted) => return hosted,
        HostedArgs::Resolve { package, flags, workspace, run_dir, profile } => (package, flags, workspace, run_dir, profile),
    };
    if let Some((_, hal)) = pool_preflight(&profile, &workspace, &package, &flags) { return hal; }
    // resolved already by the runner's preflight (preflight_hosted), for the boot to take
    if let Some((p, f, w, _, hal)) = BOOT_UNITS.lock().unwrap().as_ref() {
        if *p == package && *f == flags && *w == workspace {
            return *hal;
        }
    }
    resolve_hosted(sess, package, flags, workspace, run_dir).unwrap_or(false)
}

/// What `hosted_program` reads of a run's words: a decision they make alone, or the package to
/// resolve, with its flags, workspace and run dir.
pub(crate) enum HostedArgs {
    Decided(bool),
    Resolve { package: String, flags: Vec<String>, workspace: String, run_dir: Option<std::path::PathBuf>, profile: std::sync::Arc<crate::Session> },
}

pub(crate) fn hosted_args(sess: &crate::Session, args: &[String]) -> HostedArgs {
    let mut options = sess.options.clone();
    let mut no_live = false;
    let mut i = 0;
    let mut flags = Vec::new();
    let mut workspace = workspace_dir();
    let mut run_dir = None;
    while i < args.len() && args[i].starts_with("--") {
        match args[i].as_str() {
            // a build script's child (a saved graph) or a re-run: not a host decision made here
            "--units" => return HostedArgs::Decided(true),
            "--offline" | "--frozen" => { flags.push(args[i].clone()); i += 1; }
            "--workspace-dir" => { let Some(dir) = args.get(i + 1) else { return HostedArgs::Decided(false) }; workspace = dir.clone(); i += 2; }
            "--run-dir" => { run_dir = args.get(i + 1).map(std::path::PathBuf::from); i += 2; }
            "--report-to" | "--boundary" | "--known-refused" => i += 2,
            "--cfg" => {
                let Some(cfg) = args.get(i + 1) else { return HostedArgs::Decided(false) };
                options.cfgs.push(crate::options::Options::cfg_entry(cfg));
                i += 2;
            }
            "--no-live" | "--unattended" | "--silent" | "--json" => { no_live = true; i += 1; }
            "--relaxed" => { options.relaxed = Some("all".into()); i += 1; }
            a if a.starts_with("--relaxed=") => { options.relaxed = Some(a[10..].into()); i += 1; }
            _ => i += 1,
        }
    }
    let Some(package) = args.get(i).cloned() else { return HostedArgs::Decided(false) };
    let mut words = args[i + 1..].iter().take_while(|a| a.as_str() != "--");
    while let Some(w) = words.next() {
        match w.as_str() {
            "--domain" => return HostedArgs::Decided(true),
            "--cfg" => {
                let Some(cfg) = words.next() else { return HostedArgs::Decided(false) };
                options.cfgs.push(crate::options::Options::cfg_entry(cfg));
            }
            _ if w.starts_with("--cfg=") => options.cfgs.push(crate::options::Options::cfg_entry(&w[6..])),
            _ => flags.push(w.clone()),
        }
    }
    // A desktop probe must select the profile the driver will bind, including
    // cfgs that are not Cargo flags. Virtual stores use a different backend.
    options.live |= !no_live && live_sources(&workspace, false);
    options.source_eager = eager_sources(false, sess.runtime.lazy_verify);
    let profile = std::sync::Arc::new(crate::Session { options, runtime: sess.runtime.clone() });
    HostedArgs::Resolve { package, flags, workspace, run_dir, profile }
}

/// Resolves the boot's unit graph (into BOOT_UNITS) and whether it links a window host. None:
/// it did not resolve.
fn resolve_hosted(sess: &std::sync::Arc<crate::Session>, package: String, flags: Vec<String>, workspace: String, run_dir: Option<std::path::PathBuf>) -> Option<bool> {
    // The host can resolve before cmd_run_inner selects the run's backend.
    select_code_backend(&[], &workspace, false).ok()?;
    let dir = run_dir.unwrap_or_else(|| if workspace == workspace_dir() { crate::dirs::relax_dir() }
        else { crate::dirs::override_dir().unwrap_or_else(|| crate::dirs::relax_dir_for(&workspace)) });
    let cache = (legacy_stores() && !crate::vfs::is_virtual(&workspace))
        .then(|| crate::pack::unit_graph_cache(&dir))
        .flatten();
    let units = unitgraph::unit_graph_cached(
        sess, &workspace, &package, &flags, false, &unify_for(sess, &package, false), cache, unitgraph::test_profile(),
    ).ok()?;
    let hal = units.units.iter().any(|u| unitgraph::window_host(&unitgraph::manifest_dir_of(&u.src_path)));
    *BOOT_UNITS.lock().unwrap() = Some((package, flags, workspace, units, hal));
    Some(hal)
}

/// The runner's preflight for `run <package>` (`args`: the words after `run`), on the main thread
/// once the provided crates are registered: resolves the unit graph `hosted_program` would (only
/// when the run may go on the main-thread host, as cmd_run asks it then), so the boot takes it,
/// and returns the package's manifest folder when the workspace is the current folder -- what
/// `resolve::package_dir` finds there for the run-env, without reading every manifest of the
/// workspace. None: the runner looks the package up itself.
pub fn preflight_hosted(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Option<String> {
    run_host(sess.runtime.boot_only, args)?;
    let HostedArgs::Resolve { package, flags, workspace, run_dir, profile } = hosted_args(sess, args) else { return None };
    // Both the pool's build environment and the file probes name std. A loader
    // outside this checkout must make the same choice here as at publication.
    if !crate::vfs::is_virtual(&workspace) { checkout_std_env(&workspace); }
    let cwd = std::env::current_dir().ok()?.display().to_string();
    let here = workspace == cwd;
    if here {
        if let Some((dir, _)) = pool_preflight(&profile, &workspace, &package, &flags) { return Some(dir); }
    }
    resolve_hosted(sess, package, flags, workspace, run_dir)?;
    if !here { return None; }
    let boot = BOOT_UNITS.lock().unwrap();
    let (_, _, _, units, _) = boot.as_ref()?;
    let dir = units.roots.first().and_then(|&idx| units.units.get(idx)).map(|u| unitgraph::manifest_dir_of(&u.src_path))?;
    (!dir.is_empty()).then_some(dir)
}

/// The manifest folders of the app's crates as the last build of this run knew them (the app scope's
/// crates and the launched package's): empty until a build has its unit graph.
static APP_DIRS: relax_session::sync::Mutex<Vec<std::path::PathBuf>> = relax_session::sync::Mutex::new(Vec::new());

/// The folders in which a save can fix this run's build or app check: the held host watches them.
pub fn app_dirs() -> Vec<std::path::PathBuf> {
    APP_DIRS.lock().unwrap().clone()
}

/// Before this live test boot has a graph, the selected package alone can wake it.
pub(crate) fn watch_test_package(dir: &str) {
    *APP_DIRS.lock().unwrap() = vec![dir.into()];
}

/// The unit graph `hosted_program` resolved for the boot, taken by the boot's resolve.
/// (package, flags, workspace, the graph, whether it links a window host)
static BOOT_UNITS: relax_session::sync::Mutex<Option<(String, Vec<String>, String, unitgraph::Units, bool)>> = relax_session::sync::Mutex::new(None);

/// A warm check session runs with the disk cache off (unless RELAX_CACHE says otherwise): with
/// cached code installed, constant evaluation in a session crashed (makepad-platform's
/// font_policy consts, 2026-10-07) -- to be fixed, then the cache can serve the cold start.
fn session_cache_off() {
    if std::env::var_os("RELAX_CACHE").is_none() {
        unsafe { std::env::set_var("RELAX_CACHE", "off") };
    }
}

/// Load the same front end as `makepad check`, transferring ownership to a warm caller.
/// It loads with the disk cache as one-shot `makepad check` does (the collected image restores the
/// crates before its own; the front images are shared), but installs no cached code: the session
/// returns before the check's cache opens (`u.cache` stays `None`).
pub fn load_check_session(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> Result<crate::serve::Session, String> {
    load_check_session_for(sess, args, CheckSession::Reloadable)
}

pub(crate) enum CheckSession { Reloadable, TargetCache, Inspect }

pub(crate) fn load_check_session_for(sess: &std::sync::Arc<crate::Session>, args: &[String], mode: CheckSession) -> Result<crate::serve::Session, String> {
    let mut a = vec!["--check".to_string()]; a.extend_from_slice(args);
    let mut session = None;
    let code = cmd_run_inner(sess, &a, Some((&mut session, mode)), Invocation::Run);
    session.ok_or_else(|| format!("check could not load or initialize the package (status {})", code))
}

/// Who asks for a package's crate list: the boot of a run, or a domain started into a running
/// unit (domain.rs `start`). The domain's graph is registered with the macro host additively and
/// binds no provided crate (the unit's are bound).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveFor<'a> {
    Boot { session: bool, subject: Option<&'a str> },
    Domain(crate::domain::DomainId),
    /// Offline/background O3 cache pre-warming into a live unit (additive like `Domain`, without
    /// mutating any live domain's state or observer callbacks).
    Prewarm,
}

/// A package resolved to the crates that make it up: cargo's unit graph (or a saved one), the
/// substitutions of provided crates, the build scripts run (their cfgs, env and link libraries),
/// and each crate's cfg set. `makepad run` and `domain::start` build exactly this, then load.
/// The host window's opening (boot of a hosted run), started by `resolve_package` and joined by
/// `finish_window`.
static PENDING_WINDOW: relax_session::sync::Mutex<Option<std::io::Result<std::thread::JoinHandle<Result<(), String>>>>> = relax_session::sync::Mutex::new(None);

/// The run's app will be hosted by the HAL (HAL_RUN, known once finish_window joins): its host
/// window is opening and the host is not domain zero.
fn hal_window_pending() -> bool {
    PENDING_WINDOW.lock().unwrap().is_some() && MAIN_HOST.get().is_some_and(|h| !h.domain_zero)
}

/// The load is done and the run's start waits for its host window to open: its first present
/// (`finish_window`).
static WINDOW_AWAITED: AtomicBool = AtomicBool::new(false);
/// The boot window's first present while it has not happened (`boot_window_waits`).
static WINDOW_WAIT: relax_session::sync::Mutex<Option<WindowWait>> = relax_session::sync::Mutex::new(None);

#[derive(Clone, Copy)]
struct WindowWait {
    /// what the present waits for, as the window's pump says it, and since when
    waits: &'static str,
    since: Instant,
    /// since when the run's start waits for it (its load is done)
    awaited: Option<Instant>,
    /// the console was told of this state; any state (the console hears the end too)
    told: bool,
    told_any: bool,
}

/// How long the start waits in one state before the console hears of it: a normal boot's
/// window presents within a few frames of its load and the console hears nothing.
const WINDOW_NOTICE: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the run's load is done and its start waits for the host window's first present.
fn window_awaited() -> bool {
    WINDOW_AWAITED.load(Ordering::Acquire)
}

/// The host window's pump, each turn until the window's first present: what that present waits
/// for (`None` once it presented). While the run's start waits for it, the session log has each
/// state, the console a state the start still waits in a second later, and `why-hung` and a
/// first-frame capture lead with it: a start held by its window never waits silently.
pub fn boot_window_waits(waits: Option<&'static str>) {
    let awaited = window_awaited();
    let mut held = WINDOW_WAIT.lock().unwrap();
    let Some(waits) = waits else {
        if let Some(w) = held.take() {
            if let Some(at) = w.awaited {
                let line = format!("relax: the boot window presented {:.0} ms after the app's load; the app starts", at.elapsed().as_secs_f64() * 1e3);
                if w.told_any && !silent() { eprintln!("{line}") } else { crate::tui::log_only(&line) }
            }
        }
        return;
    };
    let now = Instant::now();
    let w = held.get_or_insert(WindowWait { waits, since: now, awaited: None, told: false, told_any: false });
    let changed = w.waits != waits;
    if changed {
        *w = WindowWait { waits, since: now, told: false, ..*w };
    }
    if !awaited {
        return;
    }
    let line = || format!("relax: the app's start waits for its boot window's first present: {waits}");
    if w.awaited.is_none() || changed {
        w.awaited.get_or_insert(now);
        crate::tui::log_only(&line());
    }
    let in_state = w.since.max(w.awaited.unwrap_or(now));
    if !w.told && now.duration_since(in_state) >= WINDOW_NOTICE {
        w.told = true;
        w.told_any = true;
        if !silent() {
            eprintln!("{} (for {:.1} s)", line(), now.duration_since(in_state).as_secs_f64());
        }
    }
}

/// The boot window's first present while it has not happened, in words (`why-hung`), and whether
/// the app's start waits for it (its load is done: a first-frame capture's cause).
pub(crate) fn boot_window_note() -> Option<(bool, String)> {
    let w = (*WINDOW_WAIT.lock().unwrap())?;
    Some(match w.awaited {
        Some(at) => (true, format!("the app has not started: its load finished {:.1} s ago and its start waits for the boot window's first present: {}", at.elapsed().as_secs_f64(), w.waits)),
        None => (false, format!("the boot window has not presented ({}); the load goes on beside it", w.waits)),
    })
}

fn open_window(package: &str, dir: &str) {
    if HOSTED_RUN.load(Ordering::Acquire) {
        let (package, dir) = (package.to_string(), dir.to_string());
        let _k = crate::zone_alloc::kept();
        // the start waits for the window's first present: it has the first frame's deadline
        if !HARNESS_RUN.load(Ordering::Acquire) { crate::first_frame::arm_window(&package); }
        // a linked launch compiles nothing: its window opens outside the compiler's arena
        let linked = is_warm_boot();
        let window = crate::run_threads::spawn("run-open-window", move || {
            let _z = (!linked).then(crate::zone_alloc::compiler_thread);
            let opened = (MAIN_HOST.get().expect("run host").open)(&package, &dir);
            crate::first_frame::window_opened();
            opened
        });
        *PENDING_WINDOW.lock().unwrap() = Some(window);
    }
}

/// Waits for the host window the resolve started to open (it opens beside the load, which does not
/// need it), and says whether the run is hosted (HAL_RUN).
fn finish_window() -> Result<(), String> {
    let Some(window) = PENDING_WINDOW.lock().unwrap().take() else { return Ok(()) };
    let t_window = Instant::now();
    WINDOW_AWAITED.store(true, Ordering::Release);
    let opened = window.map_err(|e| format!("opening the host window: {e}"))?.join().map_err(|_| "opening the host window: the thread panicked".to_string())?;
    opened?;
    if crate::preload::trace() { eprintln!("boot-trace: host window open, waited {:.1} ms for it after the load", t_window.elapsed().as_secs_f64() * 1e3); }
    HAL_RUN.store(!MAIN_HOST.get().expect("run host").domain_zero, Ordering::Release);
    Ok(())
}

pub(crate) struct Resolved {
    pub units: unitgraph::Units,
    pub g: unitgraph::Graph,
    /// crate indices of `g`, every crate after its dependencies
    pub order: Vec<usize>,
    /// per crate: its cfg set (features, relax, the build script's cfgs)
    pub cfgs: Vec<crate::cfg::CfgSet>,
    /// the files a live session watches (boot only)
    pub live_inputs: Option<crate::reload::PendingInputs>,
    scripts: Option<unitgraph::ScriptStream>,
    pending_script_crates: Vec<bool>,
    profile_checks: Vec<Option<crate::resolve::ProfileChecks>>,
    host_checks: Vec<Vec<String>>,
    /// the app scope's crate roots (`gandalf_app_roots`, which canonicalizes every path unit and
    /// reads its manifest): taken once per resolve, for the load order, the host's app folders
    /// and the run's app-crate rule
    pub app_roots: Vec<String>,
}

pub(crate) enum ResolveError {
    Failed(String),
    ProvidedChanged(crate::provided::ProvidedChange),
}

impl From<String> for ResolveError {
    fn from(message: String) -> Self { Self::Failed(message) }
}

impl From<crate::provided::SourceCheckError> for ResolveError {
    fn from(error: crate::provided::SourceCheckError) -> Self {
        match error {
            crate::provided::SourceCheckError::Changed(change) => Self::ProvidedChanged(change),
            crate::provided::SourceCheckError::Invalid(message) => Self::Failed(message),
        }
    }
}

/// A boot that cannot bind its provided libraries keeps the run window when someone sees it: a
/// visible window of a live session. The loader then rebuilds itself at the boot field and the
/// run goes on in it (`boot_auto_update`; the update offer when it cannot). Else the update is
/// applied before the program runs (`apply_at_boot`): a run that ran nothing never ends with 0.
fn offer_boot_update(package: &str, change: crate::provided::ProvidedChange) -> i32 {
    if let Err(e) = finish_window() {
        report_failed(&e, 1);
        eprintln!("relax: {e}");
        crate::first_frame::no_window(package, &e);
        return 1;
    }
    let seen = HAL_RUN.load(Ordering::Acquire) && live_session() && !crate::progenv::unseen_run();
    if !seen {
        return crate::reload::host::apply_at_boot(&change);
    }
    // nothing runs yet and nothing can before the loader is current: it builds by itself, at
    // the boot field (the offer and its click are for a running app: reload_host.rs)
    crate::reload::host::boot_auto_update(change);
    0
}

/// Only the primary domain's first launch consumes the boot's work.
pub(crate) enum Handoff {
    Resolved(Resolved, Option<desktop::DesktopWrite>),
    Linked { root: u32, slots: jit::BootSlots, allocator: Option<[usize; 2]> },
}

static HANDOFF: relax_session::sync::Mutex<Option<Handoff>> = relax_session::sync::Mutex::new(None);

pub(crate) fn take_handoff() -> Option<Handoff> {
    HANDOFF.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn start_hosted(spec: crate::domain::AppSpec, handoff: Handoff) -> Result<(), String> {
    *HANDOFF.lock().unwrap() = Some(handoff);
    boot_to_domain(true);
    (MAIN_HOST.get().expect("run host").start)(spec).inspect_err(|_| {
        take_handoff();
        boot_to_domain(false);
    })
}

/// What a pool link says to enter, in the order a launch enters it (`PoolLinkOutcome`).
pub struct LinkedEntry {
    pub ctors: Vec<u32>,
    pub main: u32,
    pub lang: Option<u32>,
}

/// Runs a pool-linked program as the run's app, in the app domain `id` that `spec` was prepared
/// under (`domain::prepare`). A bare-metal host restarts its app this way without ending the run:
/// it stops the old domain, links the app again and starts it here under a new id.
///
/// # Safety
/// `unit` came whole from a pool link with `entry`, and nothing has entered it. The caller holds
/// it until the next app started here.
pub unsafe fn start_linked_app(unit: &std::sync::Arc<crate::domain::AppUnit>, entry: LinkedEntry, spec: crate::domain::AppSpec, id: u32) -> Result<(), Vec<String>> {
    let up = unit.up();
    crate::domain::hold_unit(id, unit);
    let slots = jit::BootSlots { main: entry.main, lang: entry.lang, ctors: entry.ctors };
    jit::set_runtime_unit(up);
    set_running_unit(up);
    set_app_domain(id);
    *HANDOFF.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handoff::Linked { root: 0, slots, allocator: None });
    crate::domain::start_prepared_in_run(spec, id).map(|_| ())
}

fn legacy_stores() -> bool {
    crate::cache::PoolBackendMode::selected() == crate::cache::PoolBackendMode::LegacyV1
}

/// cargo's run-time environment of crate `ci`'s target (cargo Compilation::fill_env, the same for
/// `cargo run` and `cargo test`): its package's CARGO_MANIFEST_DIR, CARGO_MANIFEST_PATH and
/// CARGO_PKG_* variables, its build script's OUT_DIR and rustc-env and an integration test's
/// CARGO_BIN_EXE_<bin> (its compile-time environment less what cargo hands rustc alone), then the
/// `[env]` configuration where none of those names it (cargo apply_env_config). A package's
/// variables are what its crates were compiled with: a member of a virtual workspace run from the
/// workspace root reads its own folder in CARGO_MANIFEST_DIR at run time too.
fn program_env(g: &unitgraph::Graph, ci: usize) -> Vec<(String, String)> {
    runtime_env(&g.env[ci])
}

fn runtime_env(vars: &[(String, String)]) -> Vec<(String, String)> {
    const RUSTC_ONLY: [&str; 6] = ["CARGO_CRATE_NAME", "CARGO_BIN_NAME", "CARGO_PRIMARY_PACKAGE", "CARGO_TARGET_TMPDIR", "CARGO_RUSTC_CURRENT_DIR", "CARGO_SBOM_PATH"];
    let mut env: Vec<(String, String)> = vars.iter().filter(|(k, _)| !RUSTC_ONLY.contains(&k.as_str())).cloned().collect();
    for (k, v) in crate::crates::config_env() {
        if !env.iter().any(|(n, _)| *n == k) { env.push((k, v)); }
    }
    env
}

/// rustc's crate locator finds `extern crate proc_macro;` in the sysroot for any crate, of any
/// crate type (rustc_metadata locator.rs / creader.rs `resolve_crate` on an `extern crate` item:
/// sysroot crates need no `--extern`). Relax's sysroot is its std dir, whose `proc_macro` the app
/// graph otherwise never loads (proc-macro crates run in the macro host with their own copy): every
/// other unit that declares the crate gets it as a dependency unit, in check and run alike. That is
/// how proc-macro2 is a plain library in a build script (string_cache_codegen in web_atoms'): there
/// `proc_macro::is_available()` is false (no macro call on the thread) and it takes its fallback.
pub(crate) fn with_sysroot_proc_macro(mut units: unitgraph::Units, std_dir: &str) -> unitgraph::Units {
    let pm_root = format!("{}/proc_macro/lib.rs", std_dir);
    if units.units.iter().any(|u| u.sysroot) || !crate::vfs::exists(&pm_root) { return units; }
    let wants = |u: &unitgraph::GraphUnit| crate::vfs::read_shared(&u.src_path).is_ok_and(|src| {
        // the crate root's `extern crate proc_macro` (not `proc_macro2`): a cheap byte scan, where
        // the item is in practice; a declaration in a submodule is not seen
        const NEEDLE: &[u8] = b"extern crate proc_macro";
        src.windows(NEEDLE.len()).enumerate().any(|(i, w)| w == NEEDLE && !src.get(i + NEEDLE.len()).is_some_and(|&c| c == b'_' || c.is_ascii_alphanumeric()))
    });
    let roots: Vec<usize> = (0..units.units.len()).filter(|&r| !units.units[r].kind.iter().any(|k| k == "proc-macro") && wants(&units.units[r])).collect();
    if roots.is_empty() { return units; }
    let pm = units.units.len();
    units.units.push(unitgraph::GraphUnit {
        pkg_id: format!("path+file://{}/proc_macro#proc_macro@0.0.0", std_dir),
        kind: vec!["lib".to_string()], name: "proc_macro".to_string(), src_path: pm_root, edition: "2021".to_string(),
        host: false, checks: None, mode: "build".to_string(), harness: false, sysroot: true, features: Vec::new(), deps: Vec::new(),
    });
    for r in roots { units.units[r].deps.push((pm, "proc_macro".to_string())); }
    units
}

/// Whether a resolve of `package` binds the provided crates (host code built for the machine),
/// and the one crate a test harness binds (Some: provided::HARNESS_BINDS). Only a program read
/// for the machine binds: one read for another target (RELAX_CHECK_TARGET) has a different crate
/// graph (makepad-script-std reaches makepad-windows-sys on Windows) and only type-checks, so
/// every provided crate is read from source. `makepad check` runs none of the crates' code
/// either, whatever source the loader was built from (an identity mismatch refused to check);
/// its boundary audit (`check --boundary`) binds as a run does, since what it reports is what
/// JIT-compiled code reaches past the bound ops. A test harness (`makepad test`) binds only the CPU budget: its crates are the tests'
/// subject, built from their source as `cargo test` builds them, internals and all; the budget's
/// own tests build it from source too.
fn binds(sess: &std::sync::Arc<crate::Session>, package: &str, check_only: bool) -> (bool, Option<&'static str>) {
    let machine = crate::cfg::CfgSet::machine(sess, &[]).triple();
    let only = HARNESS_RUN.load(Ordering::Acquire).then_some(crate::provided::HARNESS_BINDS);
    let bind = crate::cfg::CfgSet::host(sess, &[]).triple() == machine && (!check_only || crate::boundary::requested())
        && only.is_none_or(|o| package.replace('-', "_") != o);
    (bind, only)
}

/// The provided crates' closures whose features a resolve of `package` unifies with the loader's
/// build: those it binds (`binds`), none for a resolve that binds nothing.
pub(crate) fn unify_for(sess: &std::sync::Arc<crate::Session>, package: &str, check_only: bool) -> Vec<unitgraph::Unify> {
    match binds(sess, package, check_only) {
        (true, only) => crate::provided::unify_groups(only),
        (false, _) => Vec::new(),
    }
}

fn can_stream_build_scripts(who: ResolveFor<'_>, sess: &crate::Session, g: &unitgraph::Graph) -> bool {
    let ResolveFor::Boot { session: false, subject } = who else { return false };
    if sess.options.no_codegen || g.build_scripts.is_empty()
        || std::env::var("RELAX_STREAM_BUILD_SCRIPTS").is_ok_and(|v| v == "0")
        || std::env::var("RELAX_COLLECTED_VERIFY").is_ok_and(|v| v == "1") { return false; }
    let ci = match subject {
        Some(path) => {
            let Some(ci) = g.bins.iter().copied().find(|&ci| crate::vfs::canonical(&g.crates[ci].src_path) == crate::vfs::canonical(path)) else { return false };
            ci
        }
        None => g.root,
    };
    let c = &g.crates[ci];
    let key = (c.name.clone(), c.src_path.clone(), g.cfgs[ci].iter().any(|cfg| cfg == "test"));
    let script_can_set_test = !key.2 && g.build_scripts.iter().any(|bs| !bs.host && (bs.krate == ci || bs.also.contains(&ci)));
    let t = Instant::now();
    let cold = !legacy_stores() || crate::cache::FrontImages::has_no_stored_graph_for(&crate::dirs::relax_dir().join("cache"), &key, script_can_set_test);
    if sess.options.verbose { verbose!("relax: build-script graph probe {:.3} ms, cold={cold}", t.elapsed().as_secs_f64() * 1e3); }
    cold
}

fn build_crate_cfg(sess: &std::sync::Arc<crate::Session>, features: &[String], script_cfgs: &[String],
    checks: Option<crate::resolve::ProfileChecks>) -> crate::cfg::CfgSet {
    let mut cfg = crate::program_cfg(sess, features);
    cfg.set.extend(script_cfgs.iter().map(|x| x.replace('"', "")));
    for check in checks.into_iter().flat_map(|p| p.cfgs()) {
        if !cfg.set.iter().any(|x| x == check) { cfg.set.push(check.to_owned()); }
    }
    cfg
}

pub(crate) fn resolve_package(
    sess: &std::sync::Arc<crate::Session>,
    workspace: &str,
    package: &str,
    cargo_flags: &[String],
    units_json: &str,
    target_dir: &str,
    std_dir: &str,
    who: ResolveFor<'_>,
    check_only: bool,
    test_profile: Option<&str>,
) -> Result<Resolved, ResolveError> {
    let boot = matches!(who, ResolveFor::Boot { .. });
    let checkpoint = |name: &str| match who {
        ResolveFor::Domain(id) => crate::domain::compile_phase(id, name),
        ResolveFor::Boot { .. } | ResolveFor::Prewarm => Ok(()),
    };
    checkpoint("resolve")?;
    let options = &sess.options;
    let _mem = crate::memstat::tag(crate::memstat::Tag::Boot);
    // ---- crate graph
    let t = Instant::now();
    // the resolver's graph in memory; a build script's child reads its units from JSON
    let pre = if boot {
        BOOT_UNITS.lock().unwrap().take()
    } else { None };
    let unify = unify_for(sess, package, check_only);
    let units = if let Some((_, _, _, units, _)) = pre.filter(|(p, f, ..)| units_json.is_empty() && p == package && f == cargo_flags) {
        Ok(units)
    } else if units_json.is_empty() {
        unitgraph::unit_graph_cached(
            sess, workspace, package, cargo_flags, check_only, &unify,
            (boot && legacy_stores() && !crate::vfs::is_virtual(workspace))
                .then(|| crate::pack::unit_graph_cache(std::path::Path::new(target_dir)))
                .flatten(),
            test_profile,
        )
    } else {
        std::fs::read(units_json).map_err(|e| format!("{}: {}", units_json, e)).and_then(|d| unitgraph::Units::from_json(&d))
    }?;
    // what the loader's features add to the program's own packages only adds code, as
    // cargo's feature unification assumes of every feature
    if let Some((u, f, why)) = crate::provided::non_additive_unified(&units.unified) {
        return Err(format!("{} {} is built into this JIT with its feature `{f}`, which the program's own build leaves off: the program would be built with it on, but `{f}` changes code that builds without it ({why}). Turn `{f}` on in the program's build, or build the JIT without it (tools/run/Cargo.toml)", u.name, u.version).into());
    }
    // The graph builder strips non-crate edges. A dangling unit index must never
    // disappear with them or start naming a sysroot unit appended later.
    if units.roots.iter().any(|&r| r >= units.units.len()) {
        return Err("unresolved unit graph root".to_string().into());
    }
    for u in &units.units {
        if let Some((dep, _)) = u.deps.iter().find(|(d, _)| *d >= units.units.len()) {
            return Err(format!("unit `{}` has an unresolved dependency {dep}", u.name).into());
        }
    }
    let resolved_units = units.clone();
    let units = with_sysroot_proc_macro(units, std_dir);
    let t_load = Instant::now();
    let mut g = unitgraph::load_with_profile(&units, check_only, options.allow_c, test_profile)?;
    let t_graph = Instant::now();
    // the launched package's manifest folder (the graph's, else the walk up from its source)
    let root_dir = match g.pkg[g.root].0.as_str() {
        "" => unitgraph::manifest_dir_of(&g.crates[g.root].src_path),
        d => d.to_string(),
    };
    // (the sysroot's proc_macro unit added above is never an app root)
    let app_roots = crate::reload::gandalf_app_roots(&units, &root_dir);
    let t_roots = Instant::now();
    // the app crates' folders, for the host that waits for a fix after a failed build or check
    // (`app_dirs`), recorded before anything is parsed or compiled: the same crates as the app
    // scope (`gandalf_app_roots`), each by its manifest folder, and the launched package's
    if boot {
        let root_dir = root_dir.clone();
        let mut dirs: Vec<std::path::PathBuf> = app_roots.iter()
            .map(|r| unitgraph::manifest_dir_of(r)).chain(std::iter::once(root_dir)).filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from).collect();
        dirs.sort_unstable();
        dirs.dedup();
        if crate::harness::live::enabled() {
            // The manifest may lie outside the source root. Keep the package first for the next exec.
            let package = std::path::PathBuf::from(&g.pkg[g.root].0);
            dirs.retain(|dir| dir != &package);
            dirs.insert(0, package);
        }
        *APP_DIRS.lock().unwrap() = dirs;
    }
    // cargo's `[env]` configuration of the workspace, for every crate's compile-time environment
    // and every build script (a build script's own run has it in its process environment)
    if std::env::var_os("RELAX_SCRIPT_DEPTH").is_none() {
        let (env, ignored) = crate::resolve::cargo_env(workspace)?;
        for entry in ignored {
            eprintln!("{}: {entry} is ignored: RELAX_* names are Relax's own settings, never a cargo configuration's", crate::tool_name());
        }
        crate::crates::set_config_env(env);
    }
    let t_loaded = Instant::now();
    // The graph is enough to choose the host. Its window opens now, beside the rest of the
    // resolve (the watch inputs, the substitutions, the hash and the build scripts); the process
    // main thread is already serving the HAL. The resolve ends when the window is open.
    if boot && hosted_run() {
        if g.pkg.iter().any(|(dir, _, _)| unitgraph::window_host(dir)) {
            open_window(package, &g.pkg[g.root].0);
        } else if APP_START.load(Ordering::Acquire) {
            // cmd_run_app opened the window before the graph was known. A
            // program that links no HAL draws nothing in it.
            batch_program();
        }
    }
    // provided crates bind only to their own source (before substitution rewrites deps); the
    // sysroot proc_macro (with_sysroot_proc_macro) is part of Relax's std, not of their identity
    let pm_root = crate::vfs::normalize_path(&format!("{}/proc_macro/lib.rs", std_dir));
    let sysroot_pm: Vec<bool> = g.crates.iter().map(|c| c.name == "proc_macro" && crate::vfs::normalize_path(&c.src_path) == pm_root).collect();
    let pkgs: Vec<crate::srchash::SrcPkg> = g
        .crates
        .iter()
        .zip(g.pkg.iter())
        .map(|(c, (dir, name, ver))| crate::srchash::SrcPkg { name: name.clone(), version: ver.clone(), dir: dir.clone(), features: c.features.clone(), deps: c.deps.iter().map(|d| d.0).filter(|&d| !sysroot_pm.get(d).copied().unwrap_or(false)).collect(), proc_macro: c.proc_macro })
        .collect();
    let watches = boot || matches!(who, ResolveFor::Domain(id) if app_domain() == Some(id));
    let t_inputs = Instant::now();
    let (bind, only) = binds(sess, package, check_only);
    let pkgs = std::sync::Arc::new(pkgs);
    let live_inputs = (watches && options.live).then(|| {
        crate::reload::PendingInputs::start(&g, std_dir, workspace, package, cargo_flags, &resolved_units, unify, bind.then(|| (pkgs.clone(), only)))
    });
    let t_subst = Instant::now();
    // Validate native macros before any overlapping provided-crate identity error.
    // On a local target-dir boot, hand off to a fresher `target/host` sibling or rebuild in place
    // instead of failing with RR0002; remote/non-rebuildable boxes keep the raw mismatch message.
    if let Err(e) = crate::crates::apply_substitutes(sess, &mut g.crates, std_dir, !boot) {
        if boot && !check_only {
            if let Some(change) = crate::native_macros::boot_change().filter(|c| crate::reload::host::can_recover_at_boot(c)) {
                return Err(ResolveError::ProvidedChanged(change));
            }
        }
        return Err(ResolveError::Failed(format!("crate substitution: {e}")));
    }
    let t_subst_done = Instant::now();
    // a test's cargo profile (relax issue 141): each package's debug assertions and overflow
    // checks as cargo test builds it, its host units (build scripts, proc macros and what they use)
    // with the profile's build-override. Relax's std crates (the sysroot's proc_macro too) keep
    // their own.
    let profile = test_profile.map(|p| crate::resolve::profile(workspace, p)).transpose()?;
    // A run's crates build as `cargo build --release` builds them: the release profile's checks
    // (cargo's default, `[profile.release]` with its `inherits`, CARGO_PROFILE_RELEASE_*), so a
    // workspace that turns on overflow checks or debug assertions in release has them. Its host
    // units keep what a run gives them (no profile: their scripts' rerun keys stay as they are).
    let run_profile = if profile.is_none() { Some(crate::resolve::profile(workspace, "release")?) } else { None };
    let ours = |dir: &str| crate::vfs::relative_path(dir, std_dir).is_none();
    let host_checks: Vec<Vec<String>> = g.pkg.iter().zip(&g.crates).map(|((dir, name, version), c)| match &profile {
        Some(p) if ours(dir) => p.checks(dir, name, version, c.registry, true).cfgs().map(str::to_string).collect(),
        _ => Vec::new(),
    }).collect();
    if let Some(p) = &profile {
        // what a build script's run builds them with (unitgraph.rs script_units)
        for u in g.raw.iter_mut().filter(|u| ours(&u.pkg.0)) {
            u.host_checks = Some(p.checks(&u.pkg.0, &u.pkg.1, &u.pkg.2, !u.path_source, true));
        }
        // and what each script is told of the profile its package builds for (PROFILE, OPT_LEVEL,
        // DEBUG; a host-only package's, and a host side's run: the build-override's)
        for bs in g.build_scripts.iter_mut() {
            let ((dir, name, version), c) = (&g.pkg[bs.krate], &g.crates[bs.krate]);
            bs.profile = p.script(dir, name, version, c.registry, bs.host || c.host_only || c.proc_macro);
        }
    }
    #[cfg(feature = "cross-backends")]
    crate::aot_resident::answer_script(&mut g, target_dir)?;
    let stream;
    {
        // The loader's provided crates are host code built for the machine: their shims bind
        // where `binds` says, and their sources must be what the loader was built from.
        // The sources are hashed while the build scripts run (and, for a run's boot, while the
        // program loads): they share nothing (the hash reads the provided packages, the scripts
        // write the graph's cfgs and env).
        if boot { phase("unit graph", t); }
        checkpoint("build scripts")?;
        let t_scripts = Instant::now();
        // The boot of a run does not wait for the hash at all: the load goes on and the unit is not
        // built before the hash has passed (`finish_sources` below). A check, a domain's own
        // resolve and a failing hash all end here.
        let later = bind && boot && !check_only;
        // a run that does not bind them all reads the identity files only for the read log (`pack-src`):
        // a test harness or a check would hash every provided crate's closure for nothing
        if (!bind || only.is_some()) && crate::vfs::recording() { crate::provided::read_identity_files(&pkgs); }
        if later { crate::provided::check_sources_later(pkgs.clone(), only); }
        let (sources, scripts, scripts_ms, wait_ms) = std::thread::scope(|scope| {
            let sources = (bind && !later).then(|| scope.spawn(|| {
                let _z = crate::zone_alloc::compiler_thread();
                let t = Instant::now();
                (crate::provided::check_sources(&pkgs, only), t.elapsed())
            }));
            // `--allow-c`: cargo builds the native dependencies (front native.rs); a build
            // script's own child run never builds them again. A check without the flag reads the
            // script outputs of a native build already in the cache: same key, same cfgs/env/OUT_DIR.
            let triple = crate::cfg::CfgSet::host(sess, &[]).triple();
            let native_request = std::env::var_os("RELAX_SCRIPT_DEPTH").is_none().then(|| crate::native::Request { workspace, package, cargo_flags, relax_dir: target_dir, triple, resolvable: native_resolvable, quiet: QUIET.load(Ordering::Relaxed) });
            let native_mode = native_request.as_ref().and_then(|req| {
                if options.allow_c {
                    Some(crate::native::Mode::Build(req))
                } else if check_only {
                    Some(crate::native::Mode::Cached(req))
                } else {
                    None
                }
            });
            // a cold `--allow-c` boot: while cargo still compiles the C code, the proc-macro world
            // (built from the other crates' outputs) starts beside it, unless a macro crate needs
            // a native package's output
            // (its core/alloc/std: parsed by the world itself until cargo is done -- the program's
            // std load, which it otherwise takes them from, starts after the build scripts)
            let early_world = |g: &unitgraph::Graph, native: &[usize], cfgs: &[Vec<String>], env: &[Vec<(String, String)>]| -> Option<Box<dyn std::any::Any>> {
                let names: Vec<&str> = native.iter().map(|&k| g.crates[k].name.as_str()).collect();
                if crate::macro_reg::macro_closure_reaches(&names) { return None; }
                crate::macro_reg::set_build_outputs(sess, &g.crates, cfgs, env, &host_checks);
                let alone = crate::program::WorldWait::begin();
                crate::macro_reg::prewarm(sess).ok()?;
                verbose!("relax: proc-macro world started beside the native build");
                Some(Box::new(alone))
            };
            let hook: Option<&unitgraph::ScriptsDone<'_>> = (boot && !check_only).then_some(&early_world);
            // a build script's own child run (no native request of its own) compiles the native
            // packages its parent built, from the receipt the parent handed it; a binary its test
            // started, those its test's run built (the run's own package: a domain's is another)
            let receipt = native_request.is_none().then(|| std::env::var(unitgraph::NATIVE_RECEIPT).ok()).flatten();
            let inherit = match (&receipt, TESTS_NATIVE.get()) {
                (Some(r), _) => Some(unitgraph::Inherit::Script(r)),
                (None, Some(r)) if boot && native_request.is_some() => Some(unitgraph::Inherit::Binary(r)),
                _ => None,
            };
            // (what runs the scripts: read only when there are any, its std walk is a millisecond)
            let tool = if g.build_scripts.is_empty() { 0 } else { crate::std_source::script_tool() };
            let scripts = if can_stream_build_scripts(who, sess, &g) {
                let checks = host_checks.clone();
                let session = sess.clone();
                let world: unitgraph::MacroClosureDone = Box::new(move |g| {
                    crate::macro_reg::set_build_outputs(&session, &g.crates, &g.cfgs, &g.env, &checks);
                    crate::macro_reg::prewarm(&session)
                });
                unitgraph::start_build_scripts_streaming(sess, &mut g, target_dir, tool, native_mode, check_only, inherit, hook, Some(world))
            } else {
                unitgraph::run_build_scripts(sess, &mut g, target_dir, tool, native_mode, check_only, inherit, hook).map(|r| (r, None))
            };
            let scripts_ms = t_scripts.elapsed().as_secs_f64() * 1e3;
            let t_wait = Instant::now();
            (sources.map(|h| h.join().expect("provided source check")), scripts, scripts_ms, t_wait.elapsed().as_secs_f64() * 1e3)
        });
        if boot {
            phase_ms(&format!("build scripts ({})", g.build_scripts.len()), scripts_ms);
            if !later { phase_ms("provided sources", wait_ms); }
        }
        if crate::preload::trace() {
            if let Some((_, took)) = &sources { eprintln!("boot-trace: provided sources hashed in {:.1} ms (beside the build scripts)", took.as_secs_f64() * 1e3); }
        }
        if let Some((checked, _)) = sources { checked?; }
        // the package binaries the tests start take this run's native build: named in the tests'
        // environment, and beside the binaries' wrappers for a test that clears it. And a run of
        // this program again takes it (a program or a test harness that starts its own
        // executable), as cargo's child is the binary built: it compiled and linked the native
        // packages again, with a C compiler the built program need not have (relax issue 177)
        let (receipt, running) = scripts?;
        stream = running;
        if let Some(r) = receipt {
            // (the run's own package: a domain's build is not the program's)
            if boot {
                crate::progenv::set_run_fact("RELAX_RUN_NATIVE", &r);
            }
            let mut bins = g.env.iter().flatten().filter_map(|(k, _)| k.strip_prefix("CARGO_BIN_EXE_")).peekable();
            let launches = bins.peek().is_some();
            for bin in bins {
                let file = unitgraph::bin_native(&crate::dirs::relax_dir(), bin);
                if std::fs::read_to_string(&file).ok().as_deref() != Some(r.as_str()) {
                    let tmp = file.with_extension(format!("native.tmp{}", std::process::id()));
                    if std::fs::write(&tmp, &r).is_err() || std::fs::rename(&tmp, &file).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                        eprintln!("relax test: {}: could not name this run's native build for its package binaries; one started with a cleared environment builds its own", file.display());
                    }
                }
            }
            if launches {
                std::env::set_var(unitgraph::BIN_NATIVE_RECEIPT, r);
            }
        }
        if stream.is_none() { crate::macro_reg::set_build_outputs(sess, &g.crates, &g.cfgs, &g.env, &host_checks); }
    }
    if crate::preload::trace() {
        eprintln!("boot-trace: unit graph (resolve) {:.1} ms, graph {:.1} ms (load {:.1}: graph {:.1}, app roots {:.1}, the rest {:.1}; watch inputs {:.1}, substitutes {:.1})", (t_load - t).as_secs_f64() * 1e3, t_load.elapsed().as_secs_f64() * 1e3,
            (t_loaded - t_load).as_secs_f64() * 1e3, (t_graph - t_load).as_secs_f64() * 1e3, (t_roots - t_graph).as_secs_f64() * 1e3, (t_loaded - t_roots).as_secs_f64() * 1e3,
            (t_subst - t_inputs).as_secs_f64() * 1e3, t_subst_done.duration_since(t_subst).as_secs_f64() * 1e3);
    }
    checkpoint("loading crates")?;
    if boot {
        // the scripts that still run (as Relax programs) that the source is to lose (unitgraph::script_role)
        let mut l = unitgraph::TO_REMOVE.lock().unwrap().clone();
        if !l.is_empty() && !silent() {
            l.sort_unstable();
            let names: Vec<String> = l.iter().map(|(p, src)| format!("{} ({})", p, src)).collect();
            verbose!("relax: build scripts to remove ({}; a package keeps its script with `[package.metadata.relax] build-script = \"keep\"`): {}", l.len(), names.join(", "));
        }
    }
    if boot {
        let _k = crate::zone_alloc::kept();
        *CRATE_DIRS.lock().unwrap() = g.crates.iter().zip(g.pkg.iter()).map(|(c, (dir, _, _))| (c.name.clone(), dir.clone())).collect();
    }
    // every crate's cfg set (completed with its node environment when its script finishes)
    // the crates load by how often they change (tiered_order), std ahead of them all: the
    // published crates (1: never), the path crates outside the app (2: the framework), the app's
    // own crates and the ones a check checks with them (3), the root package's crates (4), each
    // with whatever depends on it. The crates an edit reaches are a suffix from the first start
    // on, and the ones no edit reaches lead the collected image (FrontImages::load_order keeps
    // that for the crates edited later)
    let order = tiered_order(&crate::crates::topo_order(&g.crates), &graph_deps(&g), load_tiers(&g, &app_roots, &[]));
    let profile_checks: Vec<_> = g.crates.iter().zip(&g.pkg).map(|(c, (dir, name, version))| {
        profile.as_ref().or(run_profile.as_ref()).filter(|_| ours(dir))
            .map(|p| p.checks(dir, name, version, c.registry, c.host_only || c.proc_macro))
    }).collect();
    let cfgs = g.crates.iter().enumerate().map(|(ci, c)| build_crate_cfg(sess, &c.features, &g.cfgs[ci], profile_checks[ci])).collect();
    let pending_script_crates = stream.as_ref().map(|s| s.pending_crates().to_vec()).unwrap_or_else(|| vec![false; g.crates.len()]);
    // The window is still opening: the load goes on beside it and `finish_window` joins it where
    // the run needs the host (before the program starts).
    Ok(Resolved { units, g, order, cfgs, live_inputs, scripts: stream, pending_script_crates, host_checks, profile_checks, app_roots })
}

/// A pending build script changes the identity of every crate that reaches it. Count the
/// unfinished inputs of each such crate so independent branches can still parse in parallel.
struct PendingNode {
    unit: crate::crates::CrateUnit,
    cfgs: Vec<String>,
    checks: Option<crate::resolve::ProfileChecks>,
    vars: Vec<(String, String)>,
    delta: std::sync::OnceLock<unitgraph::CrateScriptDelta>,
    users: Vec<usize>,
    remaining: std::sync::atomic::AtomicUsize,
}

fn pending_nodes(g: &unitgraph::Graph, order: &[usize], scripts: &[bool], checks: &[Option<crate::resolve::ProfileChecks>])
    -> Vec<Option<PendingNode>> {
    let mut nodes: Vec<Option<PendingNode>> = (0..g.crates.len()).map(|_| None).collect();
    for &ci in order {
        let c = &g.crates[ci];
        let mut remaining = usize::from(scripts[ci]);
        for &(d, _) in &c.deps {
            if let Some(dep) = &mut nodes[d] {
                dep.users.push(ci);
                remaining += 1;
            }
        }
        if remaining == 0 { continue; }
        let unit = crate::crates::CrateUnit {
            name: c.name.clone(), src_path: c.src_path.clone(), edition: c.edition, features: c.features.clone(),
            deps: c.deps.clone(), proc_macro: c.proc_macro, bin: c.bin, harness: c.harness, version: c.version.clone(),
            registry: c.registry, build_script: c.build_script, host_only: c.host_only, host: None,
        };
        nodes[ci] = Some(PendingNode { unit, cfgs: g.cfgs[ci].clone(), checks: checks[ci], vars: g.env[ci].clone(),
            delta: Default::default(), users: Vec::new(), remaining: remaining.into() });
    }
    nodes
}

fn script_completed(nodes: &[Option<PendingNode>], ci: usize, delta: &unitgraph::CrateScriptDelta,
    mut publish: impl FnMut(usize, &PendingNode, Vec<String>, Vec<(String, String)>) -> Result<(), String>) -> Result<(), String> {
    let Some(node) = &nodes[ci] else { return Err("unexpected build-script output".into()) };
    if node.delta.set(delta.clone()).is_err() { return Err("duplicate build-script output".into()); }
    let mut ready = vec![ci];
    while let Some(k) = ready.pop() {
        let node = nodes[k].as_ref().unwrap();
        // The last script or dependency to arrive publishes exactly once.
        if node.remaining.fetch_sub(1, Ordering::AcqRel) != 1 { continue; }
        let mut vars = node.vars.clone();
        let mut cfgs = node.cfgs.clone();
        if let Some(delta) = node.delta.get() {
            vars.extend_from_slice(&delta.env);
            cfgs.extend_from_slice(&delta.cfgs);
        }
        publish(k, node, cfgs, vars)?;
        ready.extend_from_slice(&node.users);
    }
    Ok(())
}

fn unlock_node(pool: &crate::preload::Pool, slots: &[usize], ci: usize, unit: &crate::crates::CrateUnit,
    cfg: crate::cfg::CfgSet, vars: &[(String, String)], config: &[(String, String)]) -> Result<(), String> {
    let node = crate::crates::CrateNode::target(unit, &cfg.set, vars);
    let deps = unit.deps.iter().map(|(d, _)| pool.crate_env(slots[*d]).map(|e| e.node()))
        .collect::<Option<Vec<_>>>().ok_or_else(|| format!("unresolved dependencies of `{}`", unit.name))?;
    let env = std::sync::Arc::new(crate::crates::CrateEnv::new(&node, &deps, config)?);
    pool.unlock_crate_with_env(slots[ci], cfg, Some(env));
    Ok(())
}

/// The legacy image verifier and live-edit parser can still ask by name. Give them only
/// unambiguous values. In particular a host unit must never replace a target's environment.
fn legacy_boot_env(g: &unitgraph::Graph, envs: &[std::sync::Arc<crate::crates::CrateEnv>], pending: &[bool]) -> (Vec<bool>, bool) {
    let mut by_name = std::collections::HashMap::new();
    let mut unique = vec![true; g.crates.len()];
    for (ci, c) in g.crates.iter().enumerate() {
        let (first, shared) = by_name.entry(c.name.as_str()).or_insert((ci, true));
        if ci != *first {
            unique[ci] = false;
            unique[*first] = false;
            *shared &= envs[*first].vars().eq(envs[ci].vars());
        }
        *shared &= !pending.get(ci).copied().unwrap_or(false);
    }
    let mut ambiguous = false;
    for (name, (first, shared)) in by_name {
        ambiguous |= !unique[first] && !shared;
        crate::crates::set_crate_env(name, if shared { g.env[first].clone() } else { Vec::new() });
    }
    (unique, ambiguous)
}

/// The preload recipe in load order, and the recipe index of each application crate.
/// `pre` starts with std's recipe. `cfgs` is indexed by crate, and `order` is topological.
pub fn boot_crate_recipe(
    mut pre: Vec<crate::preload::PreCrate>, crates: &[crate::crates::CrateUnit],
    cfgs: &[crate::cfg::CfgSet], order: &[usize],
) -> (Vec<crate::preload::PreCrate>, Vec<usize>) {
    let std_count = pre.len();
    let std_names: Vec<_> = pre.iter().map(|c| (c.name.clone(), c.name.clone())).collect();
    let mut index = vec![usize::MAX; crates.len()];
    for &ci in order {
        let c = &crates[ci];
        let deps: Vec<_> = c.deps.iter().map(|(d, alias)| (alias.clone(), crates[*d].name.clone())).collect();
        let mut image_dep_names = std_names.clone();
        image_dep_names.extend(deps.iter().cloned());
        let mut image_deps: Vec<_> = (0..std_count).collect();
        image_deps.extend(c.deps.iter().map(|(d, _)| index[*d]));
        index[ci] = pre.len();
        pre.push(crate::preload::PreCrate {
            name: c.name.clone(), root: c.src_path.clone(), edition: c.edition, cfg: cfgs[ci].clone(),
            is_bin: c.bin, harness: c.harness, proc_macro: c.proc_macro, deps, image_dep_names, image_deps,
        });
    }
    (pre, index)
}

/// Restore a complete, current front end for an embedded boot. Open a fresh handle so the
/// graph, its files and late inputs are validated for this boot. A miss returns to the host
/// before any suffix preload or source parse starts.
pub fn restore_boot_front(
    sess: &std::sync::Arc<crate::Session>, root: &std::path::Path, pre: &[crate::preload::PreCrate],
) -> Result<(crate::program::Program, crate::tcx::Tcx, crate::cache::CollectedCache), String> {
    restore_boot_front_with_tree(sess, root, pre, None, false)
}

pub fn restore_boot_front_with_tree(
    sess: &std::sync::Arc<crate::Session>, root: &std::path::Path, pre: &[crate::preload::PreCrate],
    tree: Option<crate::unit_cache::TreeCertificate<'_>>, require_tree_match: bool,
) -> Result<(crate::program::Program, crate::tcx::Tcx, crate::cache::CollectedCache), String> {
    restore_boot_front_with_progress(sess, root, pre, tree, require_tree_match, &|_| {})
}

pub fn restore_boot_front_with_progress(
    sess: &std::sync::Arc<crate::Session>, root: &std::path::Path, pre: &[crate::preload::PreCrate],
    tree: Option<crate::unit_cache::TreeCertificate<'_>>, require_tree_match: bool, on_phase: &(dyn Fn(&str) + Sync),
) -> Result<(crate::program::Program, crate::tcx::Tcx, crate::cache::CollectedCache), String> {
    let images = crate::cache::FrontImages::open_in_with_tree(root, false, tree).ok_or("front cache unavailable")?;
    if !images.certified_for_boot(pre, require_tree_match) {
        return Err("front graph missing or its source inputs changed".into());
    }
    let (prog, tcx, proof) = images.restore_collected_with_progress(sess, pre, on_phase)?;
    if prog.crates.len() != pre.len() {
        return Err("incomplete collected image".into());
    }
    Ok((prog, tcx, proof.ok_or("missing collected cache proof")?))
}

/// The warm front end: the program and type context restored from this launch's collected
/// image, and the proof the cache opens with. None: no usable image (the caller loads the sources;
/// restore_collected's trace names the check that refused it).
/// `flight`: a `makepad check` (it records its stores as its last step, then ends): when no graph
/// of these crates is stored and another check is making their first load, this one waits for
/// that load's stores and restores from them (FrontImages::follow_first_load).
/// The collected image of these crates, or why it did not restore (restore_collected's check).
fn warm_front(images: &crate::cache::FrontImages, sess: &std::sync::Arc<crate::Session>, pre: &[crate::preload::PreCrate], flight: bool)
    -> Result<(crate::program::Program, crate::tcx::Tcx, Option<crate::cache::CollectedCache>), String> {
    match images.restore_collected(sess, pre) {
        Err(_) if flight && images.follow_first_load(pre) => {
            verbose!("relax: another check made the first load of these crates: restoring from its stores");
            images.restore_collected(sess, pre)
        }
        restored => restored,
    }
}


use crate::cache::pool_runtime::desktop;

// The runner's preflight finds and verifies the candidate once. The host
// decision and the launch take the same one, with its pin, probe and stamps.
static BOOT_CANDIDATE: relax_session::sync::Mutex<Option<desktop::Candidate>> = relax_session::sync::Mutex::new(None);

/// The first present and a batch program's settle release this handoff.
struct PendingPresentation {
    boot: std::sync::Arc<desktop::Candidate>,
    live: bool,
    /// The launched Unit: its restored bodies count from the present on.
    unit: usize,
    pool_root: std::path::PathBuf,
}

static POOL_PRESENTED: relax_session::sync::Mutex<Option<PendingPresentation>> = relax_session::sync::Mutex::new(None);

/// The launch links its program from the pool: the app presents within a few
/// frames, and its host window opens without a load screen.
static WARM_BOOT: AtomicBool = AtomicBool::new(false);
/// Whether the linked program presents, as its seal says: 0 unknown, 1 no, 2 yes.
static PRESENTS_HINT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn is_warm_boot() -> bool {
    WARM_BOOT.load(Ordering::Acquire)
}

/// What a linked launch knows of `unitgraph::presents` before any crate folder is read.
pub fn presents_hint() -> Option<bool> {
    match PRESENTS_HINT.load(Ordering::Acquire) {
        0 => None,
        hint => Some(hint == 2),
    }
}

/// A precompile must produce the exact profile the driver will bind. A
/// different profile answers hosting questions but cannot satisfy this probe.
pub(crate) fn o3_pool_preflight(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str, flags: &[String]) -> bool {
    let _kept = crate::zone_alloc::kept();
    let start = Instant::now();
    let Ok(Some(mut boot)) = desktop::Candidate::find(workspace, package, flags, sess, false, None) else { return false };
    if !matches!(boot.is_complete_o3(), Ok(Some(_))) { return false; }
    boot.probe_ms = start.elapsed().as_secs_f64() * 1e3;
    *BOOT_CANDIDATE.lock().unwrap() = Some(boot);
    true
}

/// The package's manifest folder and whether the program is hosted, from the
/// pool. The candidate found stays for the next caller of the same launch.
pub(crate) fn pool_preflight(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str, flags: &[String]) -> Option<(String, bool)> {
    // the candidate serves the whole run, past every compiler generation
    let _kept = crate::zone_alloc::kept();
    if std::env::var_os("RELAX_POOL_BACKEND").is_some_and(|v| v == "v1")
        || !matches!(crate::cache::mode_from_env(&sess.options), Some(crate::cache::Mode::On)) { return None; }
    let mut held = BOOT_CANDIDATE.lock().unwrap();
    if !held.as_ref().is_some_and(|boot| boot.found_for(workspace, package, flags)) {
        held.take();
        *held = desktop::Candidate::find(workspace, package, flags, sess, true, None).inspect_err(|e| {
            if sess.options.verbose { eprintln!("relax pool: {package} preflight failed ({e})"); }
        }).ok()?;
    }
    let found = held.as_ref().and_then(|boot| {
        let dir = boot.facts.crate_dirs.get(boot.facts.root as usize).map(|(_, dir)| dir.clone()).filter(|dir| !dir.is_empty())?;
        let hal = boot.seal.profile_flags & desktop::WINDOW_HOST != 0;
        if hal && MAIN_HOST.get().is_none() { return None; }
        select_code_backend(&[], workspace, false).ok()?;
        Some((dir, hal))
    });
    if found.is_none() { held.take(); }
    found
}

/// The launch's part of the candidate handoff: the preflight's candidate when
/// it is this session's, else one found now. With what its probe took.
pub(crate) fn boot_candidate(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str, flags: &[String])
    -> Result<Option<desktop::Candidate>, String> {
    let _kept = crate::zone_alloc::kept();
    let probe = Instant::now();
    let held = BOOT_CANDIDATE.lock().unwrap().take();
    let preflight_ms = held.as_ref().map_or(0.0, |boot| boot.probe_ms);
    let found = match held.and_then(|boot| boot.bind(workspace, package, flags, sess)) {
        Some(boot) => Ok(Some(boot)),
        None => desktop::Candidate::find(workspace, package, flags, sess, false, None),
    };
    jit::jit_obs().record_timing_ms(jit::ObsTiming::Probe, preflight_ms + probe.elapsed().as_secs_f64() * 1e3);
    found
}

/// The linked launch gave way to a compile after its window began to open:
/// the window is the compile's now, with its load screen.
fn linked_window_to_compile() {
    WARM_BOOT.store(false, Ordering::Release);
    PRESENTS_HINT.store(0, Ordering::Release);
    // (the compile's own open finds the window there)
    if let Some(Ok(window)) = PENDING_WINDOW.lock().unwrap().take() { let _ = window.join(); }
}

/// The run presented, or settled without presenting: off its start, the
/// launch's probe is stored, a live run's sources are snapshotted for their
/// first edit, and the heaps are trimmed. Once the startup image is taken,
/// its slots join the page's startup cohort.
fn pool_presented() {
    let Some(PendingPresentation { boot, live, unit, pool_root }) = POOL_PRESENTED.lock().unwrap().take() else { return };
    let _ = crate::run_threads::spawn("run-pool-pin", move || {
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        // SAFETY: the run pins its Unit until all run threads exit.
        unsafe { Unit::arm_restored_pool_counters(unit as *mut Unit); }
        if let Err(e) = boot.release_probe() { verbose!("relax pool: {e}"); }
        if live {
            boot.pin_sources(None);
            // SAFETY: the run pins its Unit until all run threads exit.
            unsafe { (*(unit as *const Unit)).hydrate.set_sources_pinned(); }
        }
        crate::pack::release_resident();
        crate::memstat::release_unused_heap_pages();
        crate::memstat::print("pool source pins", &[]);
        // SAFETY: run threads finish before the pinned unit is released.
        unsafe { jit::pool_demand::startup_image_taken(RUN_UNIT) };
        if jit::slab_load::wanted() {
            use relax_pool_wire::PoolLease;
            let pin = &*boot.lease;
            crate::cache::pool_publish::slab_build::rebuild(pin, pin, pin.selector().current, &pool_root, &boot.seal, boot.source.sequence);
        }
    });
}

fn desktop_obs(barrier: &str) {
    if std::env::var_os("RELAX_JIT_OBS").is_none() { return; }
    let obs = jit::jit_obs();
    let snapshot = obs.snapshot();
    if snapshot.boot_path.is_none() { return; }
    let (resolve, scripts, load) = {
        let phases = PHASES.lock().unwrap();
        let count = |prefix: &str| phases.iter().filter(|(phase, _)| phase.starts_with(prefix)).count();
        (count("unit graph"), count("build scripts"), count("load+parse"))
    };
    eprintln!("[jit-obs] desktop barrier={barrier} resolve={resolve} build_scripts={scripts} loading_crates={load} frontend_hydrations={}", snapshot.counters.frontend_starts);
    obs.emit(barrier);
}

/// An error is a cold miss up to the linker's commit. After that the unit
/// owns live TLS and entry must succeed or end this run.
fn launch_desktop(sess: &std::sync::Arc<crate::Session>, workspace: &str, package: &str,
    flags: &[String], args: &[Vec<u8>], register_run_exit: impl FnOnce(&Unit)) -> Result<Option<i32>, String> {
    let ms = crate::clock::ms_since_process_start;
    let driver = ms();
    let Some(boot) = boot_candidate(sess, workspace, package, flags)? else { return Ok(None) };
    crate::tui::linking_cache(true);
    let hal = boot.seal.profile_flags & desktop::WINDOW_HOST != 0;
    if hal && MAIN_HOST.get().is_some() && !HOSTED_RUN.load(Ordering::Acquire) { return Ok(None); }
    let candidate = ms();
    let facts = &boot.facts;
    let root = facts.root;
    let (name, dir) = facts.crate_dirs.get(root as usize).ok_or("missing root crate")?;
    let platform = boot.seal.profile_flags & desktop::PRESENTS != 0;
    if hal {
        // Opening the GPU device overlaps arming the watch and linking. On a
        // changed input the window becomes the cold compile's, as on a link miss.
        PRESENTS_HINT.store(1 + platform as u8, Ordering::Release);
        WARM_BOOT.store(true, Ordering::Release);
        open_window(package, dir);
    }
    let opened = ms();
    let pool_root = desktop_pool_root(workspace, false).map_err(|e| e.to_string())?;
    let slabs = jit::slab_load::enabled().then(|| jit::SlabOffer::of_pool(&pool_root, &boot.seal)).flatten();
    if !jit::slab_load::enabled() { verbose!("relax slab: off (RELAX_SLAB=0)"); }
    let linked = boot.launch_with(sess, slabs.as_ref(), || {
        let arming = ms();
        let watch = if sess.options.live {
            Some(crate::reload::watch_events::PoolWatch::for_startup(&boot.files)?)
        } else { None };
        let armed = ms();
        // Always recheck before committing the launch. A deferred native
        // stream also reconciles against these inputs as soon as it starts.
        let recheck = Instant::now();
        let current = boot.recheck();
        jit::jit_obs().record_timing_ms(jit::ObsTiming::Probe, recheck.elapsed().as_secs_f64() * 1e3);
        current.map_err(|e| format!("inputs changed after preflight: {e:?}"))?;
        let verified = ms();
        let native = match native_receipt() {
            None => None,
            Some(path) => {
                let lib = crate::native::read_receipt(path).ok_or("missing native receipt")?.lib;
                if lib.as_ref().is_some_and(|lib| !sess.options.allow_c || !boot.files.iter().any(|w| w.path == lib.path)) {
                    return Err("unproved native library".into());
                }
                lib
            }
        };
        let mut pointers = Vec::new();
        let (_, missing, _) = link_libraries(&facts.link_libs, &facts.link_search, native.as_ref(), Vec::new(), |_, handle| {
            if let Some((slots, names, _)) = native_stubs(handle) {
                pointers.extend((0..names.len()).map(|i| slots + i * 8));
            }
            Ok(NativeCallbacks::default())
        })?;
        if pointers.len() != boot.native_callback_count() { return Err("changed native callback table".into()); }
        if !missing.is_empty() { return Err(format!("missing link libraries: {missing:?}")); }
        verbose!("relax pool: launch at ms driver={driver:.1} candidate={candidate:.1} opened={opened:.1} arming={arming:.1} watch={armed:.1} verified={verified:.1} link={:.1}", ms());
        Ok((pointers, watch))
    });
    let (out, (pointers, watch)) = match linked {
        Ok(linked) => linked,
        Err(e) => {
            if hal { linked_window_to_compile(); }
            return Err(e);
        }
    };
    let linked = ms();
    let allocator = boot.allocator_entries(&out);
    drop(out.order);
    crate::provided::adopt_verdicts(&facts.provided);
    crate::crates::set_config_env(facts.config.clone());
    let vars = facts.env.clone();
    *ROOT_DIR.lock().unwrap() = format!("{name} {dir}");
    *APP_DIRS.lock().unwrap() = vec![dir.into()];
    let own_dir = std::path::PathBuf::from(dir);
    *CRATE_DIRS.lock().unwrap() = facts.crate_dirs.clone();
    let u = Box::leak(out.unit);
    // SAFETY: snapshot the private unit before publishing any callback or
    // global pointer. The run pins it until all run threads exit.
    let mut prelink = unsafe { jit::pool_demand::prepare_startup_prelink(u, &out.callbacks) };
    // Slabs have the bodies, and keep them. What they lack links where the front end attaches.
    let later = relax_session::sync::Mutex::new(prelink.take_if(|_| jit::slab_load::runs_slabs(u)));
    if !pointers.is_empty() {
        let mut owners = SLOT_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
        for (ptr, &slot) in pointers.into_iter().zip(&out.callbacks) {
            // SAFETY: this is a slot of the checked library's live table.
            // Every callback is a compulsory root validated before commit.
            unsafe { (*(ptr as *const AtomicU64)).store(u.entry(slot), Ordering::Release) };
            owners.push((ptr, None, crate::program::NO_DEF));
        }
    }
    let up = u as *mut Unit;
    crate::syms::set_unit(up);
    jit::set_program_args(args.to_vec());
    crate::layout::set_root_crate(root);
    crate::layout::LIVE_SESSION.store(sess.options.live, Ordering::Release);
    // SAFETY: this run owns the leaked Unit until all of its threads exit.
    unsafe {
        RUN_UNIT = up;
        jit::set_runtime_unit(up);
        std::env::set_var("RELAX_CACHE_STATE", "warm");
    }
    let files = boot.files.clone();
    let gate = std::sync::Arc::downgrade(&u.hydrate);
    let addr = up as usize;
    let session = sess.clone();
    let boot = std::sync::Arc::new(boot);
    *POOL_PRESENTED.lock().unwrap() = Some(PendingPresentation { boot: boot.clone(), live: sess.options.live, unit: addr, pool_root });
    // The launched package's own files are the likeliest first edit: a save of one before the
    // first present, which pins the rest, patches too.
    if sess.options.live {
        let boot = boot.clone();
        let _ = crate::run_threads::spawn("run-pool-pin-own", move || boot.pin_sources(Some(&own_dir)));
    }
    u.hydrate.on_restore(std::sync::Arc::new(move || {
        let Some(gate) = gate.upgrade() else { return };
        let (boot, session, worker) = (boot.clone(), session.clone(), gate.clone());
        let later = later.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Err(e) = crate::run_threads::spawn("run-pool-restore", move || {
            let _z = crate::zone_alloc::compiler_thread();
            let start = Instant::now();
            // Both before the front end attaches: once an edit moved the sources, a slot without a
            // record has no body in the pool to bind.
            // SAFETY: the run pins its Unit.
            let rest = match unsafe { jit::slab_load::adopt(addr as *mut Unit) } {
                Ok((n, rest)) => {
                    if n != 0 { verbose!("relax slab: {n} bodies adopted in {:.2} ms", start.elapsed().as_secs_f64() * 1e3); }
                    rest
                }
                Err(e) => {
                    eprintln!("relax: the records of the slabs: {e}");
                    return worker.mark_failed(e);
                }
            };
            if let Some(task) = later.filter(|_| rest) {
                let linked = crate::run_threads::spawn("run-pool-prelink", task).is_ok_and(|w| w.join().is_ok());
                if !linked { eprintln!("relax pool: the whole-pool prelink failed; the rest links on demand"); }
            }
            let restored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: run threads finish before the pinned unit is released.
                unsafe { boot.hydrate(&session, addr as *mut Unit, &worker) }
            })).unwrap_or_else(|p| Err(format!("CodeDB restore panicked: {}", jit::panic_diagnostic(&*p))));
            match restored {
                Ok(live) => {
                    *POOL_SESSION.lock().unwrap() = Some(live);
                    verbose!("relax pool: hydrated for {:?}", worker.first_demand());
                    // The later event owns counter installation. A demand
                    // before first present must not arm the entire image.
                    if POOL_PRESENTED.lock().unwrap().is_some() { return; }
                    // SAFETY: this restore worker still pins the running Unit.
                    unsafe { Unit::arm_restored_pool_counters(addr as *mut Unit); }
                }
                Err(e) => {
                    eprintln!("relax: CodeDB restore failed: {e}");
                    worker.mark_failed(e);
                }
            }
        }) { gate.mark_failed(e.to_string()); }
    }));
    register_run_exit(u);
    let hydrate = u.hydrate.clone();
    if let Some(watch) = watch {
        // SAFETY: the run pins its Unit until all run threads exit.
        if let Err(e) = unsafe { watch.start_live(files, hydrate.clone(), addr) } {
            eprintln!("relax: {e}");
            return Ok(Some(1));
        }
    }
    relax_codegen::warm::classify(true);
    crate::run_state::emit(crate::run_state::Event::Warm { domain: None, warm: true });
    crate::first_frame::classified(true);
    jit::prelinked_start();
    jit::live_needs_present(platform);
    jit::startup_main(platform);
    crate::mainprof::start();
    MAIN_START_WALL.store(jit::wall_ns(), Ordering::Relaxed);
    start_monitor(&sess.runtime, &sess.options, hydrate);
    jit::start_cpu_budget();
    // Link startup calls while the window finishes opening. Keep the
    // immutable index resident through this pass. The worker and first
    // present both return its pages after their last startup reads.
    let prelinking = prelink.and_then(|task| crate::run_threads::spawn("run-pool-prelink", task)
        .inspect_err(|e| eprintln!("relax pool: startup bodies remain on demand ({e})")).ok());
    let started = ms();
    if hal {
        // (it opened beside the link)
        if let Err(e) = finish_window() {
            eprintln!("relax: {e}");
            crate::first_frame::no_window(package, &e);
            return Ok(Some(1));
        }
    }
    // `--prelink=all`: the whole pool links before main, while the window shows its progress.
    if let Some(worker) = prelinking.filter(|_| jit::pool_demand::prelink_all()) {
        if worker.join().is_err() { eprintln!("relax pool: the whole-pool prelink panicked; the rest links on demand"); }
    }
    enter_program(package, workspace, &runtime_env(&vars), None, false);
    crate::zone_alloc::compiler_hand_back_idle();
    desktop_obs("entry");
    crate::memstat::print("pool entry", &[]);
    verbose!("relax pool: launch at ms linked={linked:.1} monitors={started:.1} handoff={:.1}", ms());
    if hal && HAL_RUN.load(Ordering::Acquire) {
        if platform { crate::first_frame::arm(package); }
        let slots = jit::BootSlots { main: out.main, lang: out.lang, ctors: out.ctors };
        let spec = crate::domain::AppSpec { package: package.into(), cargo_flags: flags.to_vec(), argv: Some(args.to_vec()), ..Default::default() };
        return Ok(Some(match start_hosted(spec, Handoff::Linked { root, slots, allocator }) {
            Ok(()) => 0,
            Err(e) => { eprintln!("relax: {e}"); 1 }
        }));
    }
    crate::hot_failure::restored();
    boot_over();
    // SAFETY: the receiver checked every slot against the pinned image.
    Ok(Some(match unsafe { crate::domain::run_boot_entry_slots(up, package, root, &out.ctors, out.main, out.lang) } {
        Ok(()) => 0,
        Err(e) => { eprintln!("relax: {e}"); 101 }
    }))
}

/// The program's main starts now. A hosted app's domain says so again at its entry
/// (`first_frame::main_entered`): the host's hand-off before it is the run's time, not main's.
pub(crate) fn note_main_start() {
    MAIN_START_MS.store(crate::clock::ms_since_start() as u64, Ordering::Relaxed);
    crate::boot_stats::main_called();
    // SAFETY: as in enter_program, the run's own variable; Rust's readers take the env lock.
    unsafe { std::env::set_var("RELAX_MAIN_MS", crate::clock::ms_since_process_start().to_string()) };
}

fn enter_program(package: &str, workspace: &str, program_env: &[(String, String)], program_dir: Option<&str>, live_tests: bool) {
    let main_ms = crate::clock::ms_since_start();
    note_main_start();
    crate::tui::compiling();
    // cargo's run-time environment of the target (program_env), and a test's folder; a test's
    // later look for its workspace still finds the one it was started in
    if program_dir.is_some() { crate::dirs::set_workspace_dir(workspace.to_owned()); }
    // a run whose host built with a handed build environment (a test's package binary, this
    // program again): the program gets the environment it was started with, in this process's
    // environment, so a C library's getenv and a shell it starts read that one (relax-base
    // progenv.rs BUILD_ENV, relax issue 168)
    if let Some(start) = crate::progenv::program_start() {
        crate::crates::set_program_start_env(start);
    }
    crate::crates::set_program_env(program_env, program_dir);
    unsafe {
        std::env::set_var("RELAX_STARTUP_T0", crate::clock::process_start_epoch().to_string());
        if silent() && !live_tests {
            std::env::remove_var("RELAX_PACKAGE");
        } else {
            std::env::set_var("RELAX_PACKAGE", package);
        }
    }
    if !silent() {
        verbose!("relax: boot done, calling main (t={:.0} ms)", main_ms);
    }
    report("main", "");
}

/// Only a physical checkout can own executable code. A folder mount has a
/// physical owner, but a store label does not identify a trusted checkout.
pub(crate) fn desktop_pool_root(workspace: &str, create: bool) -> std::io::Result<std::path::PathBuf> {
    crate::dirs::pool_root(&crate::dirs::cache_dir(), &desktop_checkout(workspace)?, create)
}

/// The folder on disk of the checkout a run in `workspace` builds.
fn desktop_checkout(workspace: &str) -> std::io::Result<std::path::PathBuf> {
    if crate::vfs::in_store(workspace) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "no physical checkout for the JIT pool"));
    }
    let folder = crate::vfs::folder_path(workspace).unwrap_or_else(|| workspace.into());
    // (a run from a folder of the checkout is the checkout's)
    Ok(folder.to_str().and_then(|f| crate::resolve::find_root(f).ok()).map_or(folder, std::path::PathBuf::from))
}

/// Selects the code backend of a run of `args`: the pool of the checkout it builds, unless the pool
/// refuses that checkout. Not for a check or a query, which run no program. Err: usage.
fn select_code_backend(args: &[String], workspace: &str, verbose: bool) -> Result<(), String> {
    if args.iter().take_while(|a| a.starts_with("--")).any(|a| matches!(a.as_str(), "--check" | "--watch" | "--entry" | "--exports")) { return Ok(()); }
    crate::cache::PoolBackendMode::select_for_run(|| match desktop_pool_root(workspace, false) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            if verbose { eprintln!("relax pool: refused for this checkout ({e}): this run uses the cache of v1"); }
            Err(e)
        }
        _ => Ok(()),
    }).map(|_| ())
}

/// A program's caches as its boot opens them.
struct BootCache {
    cache: Result<crate::cache::Cache, String>,
    /// the run's publications in its checkout's pool; None: it runs on v1, or stores nothing
    pool: Option<std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>>,
    /// the #[global_allocator] the open resolved
    global_allocator: Option<DefId>,
}

/// The program's disk cache, from what it reads of the program and its types only. `pool`: the
/// workspace and launch of a run whose code is in its checkout's pool.
fn open_boot_cache(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, provided: &[(u32, crate::provided::ProvidedCrate)],
    collected: Option<&crate::cache::CollectedCache>, mode: crate::cache::Mode, root_crate: u32,
    pool: Option<(&str, crate::cache::pool_runtime::DesktopLaunch<'_>)>, pending: Option<crate::cache::PendingDigests>) -> BootCache {
    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    let from = crate::cache::OpenFrom::from_boot(prog, tcx, provided, collected);
    let mut run = None;
    let global_allocator = from.global_allocator;
    let cache = if pool.is_some() {
        crate::cache::Cache::open_pool_from(from, mode, pending)
    } else {
        crate::cache::Cache::open_from(&from, mode, crate::dirs::relax_dir(), collected)
    }.map(|mut c| {
        if let Some((workspace, launch)) = pool {
            let t = Instant::now();
            match desktop_checkout(workspace).map_err(|e| e.to_string())
                .and_then(|checkout| crate::cache::pool_runtime::attach_desktop(&mut c, &checkout, prog, &launch)) {
                Ok(attached) => run = attached,
                Err(e) => verbose!("relax pool: off ({e})"),
            }
            verbose!("relax pool: {} in {:.1} ms", c.stores_line(), t.elapsed().as_secs_f64() * 1e3);
        } else {
            c.load_manifest(root_crate);
        }
        c
    });
    BootCache { cache, pool: run, global_allocator }
}

/// BootCache::pool, once the cache is the unit's.
static POOL_SESSION: relax_session::sync::Mutex<Option<std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>>> = relax_session::sync::Mutex::new(None);

fn pool_session() -> Option<std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>> {
    POOL_SESSION.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolWrite {
    Periodic,
    /// An early desktop record or its one settled promotion. A quit can
    /// take over until the owner actually begins the snapshot.
    Startup,
    /// A quit or self-spawn must wait for any active publication.
    Required,
}

/// Stores in the checkout's pool what this run compiled since its last write. The owner only takes the
/// snapshot, and the store as it was written; at the run's end it is the caller, and the write
/// runs on it.
fn store_in_pool(kind: PoolWrite) {
    let Some(session) = pool_session() else { return };
    if let Some(r) = session.recording.get() {
        if kind == PoolWrite::Required { r.wait(); }
        if r.pending() { return; }
    }
    let recording = session.recording.get().is_some();
    let canceled = || kind == PoolWrite::Startup && (jit::QUIT_SEEN.load(Ordering::Acquire) || crate::run_threads::ending());
    if canceled() { return; }
    if kind == PoolWrite::Periodic && (!jit::manifest_window_closed() || if recording { session.published() } else { !session.due() }) { return; }
    let up = unsafe { RUN_UNIT };
    if up.is_null() { return; }
    // Drain in small turns while the program can still need the owner.
    // The final on-owner flush picks up only the concurrent installs.
    if !crate::owner::is_owner() { jit::drain_queued_records(); }
    if canceled() { return; }
    let t = Instant::now();
    let write = session.snapshot_on_owner(kind == PoolWrite::Required, || {
        if canceled() || !pool_session().is_some_and(|s| std::sync::Arc::ptr_eq(&s, &session)) { return Ok(None); }
        // SAFETY: the owner serializes the whole capture, including at exit.
        // No borrow of the unit survives a busy writer or an idle wait.
        let u = unsafe { &mut *up };
        if recording {
            session.prepare_callbacks(u);
            session.write_progress.fetch_add(1, Ordering::Relaxed);
        }
        u.flush_cache_records();
        let Some(cache) = u.cache.as_mut() else { return Ok(None) };
        let Some(guard) = session.try_snapshot(cache)? else { return Ok(None) };
        Ok(Some((guard, (recording || session.upgrading()).then(|| session.prepare_desktop(u)))))
    });
    let held = t.elapsed().as_secs_f64() * 1e3;
    let Some((mut write, image)) = write else { return };
    session.write_progress.fetch_add(1, Ordering::Relaxed);
    let t = Instant::now();
    let stored = match image {
        Some(image) => image.and_then(|pending| pending.finish()).and_then(|image| session.publish_desktop(image)),
        None => write.store(),
    };
    let wrote = t.elapsed().as_secs_f64() * 1e3;
    session.write_progress.fetch_add(1, Ordering::Relaxed);
    match &stored {
        Ok(n) => verbose!("relax pool: stored, {n} bodies (snapshot {held:.1} ms, write {wrote:.1} ms)"),
        Err(e) => verbose!("relax pool: not stored ({e}); the next write has it again (snapshot {held:.1} ms, write {wrote:.1} ms)"),
    }
    if recording || session.upgrading() || kind != PoolWrite::Periodic || stored.is_err() { return; }
    if let Some((stores, batch)) = write.reopened() {
        crate::owner::call(crate::owner::Class::Program, || {
            if let Some(c) = unsafe { &*up }.cache.as_ref() { unsafe { &mut *c.get() }.reopen_stores(stores, batch); }
        });
    }
}

/// The files this run's writes replaced in its checkout's pool, and what killed runs left in it,
/// go with the run.
fn sweep_pool() {
    let Some(session) = pool_session().filter(|s| s.published()) else { return };
    let t = Instant::now();
    match session.sweep() {
        Ok(bytes) => verbose!("relax pool: swept {bytes} bytes in {:.1} ms", t.elapsed().as_secs_f64() * 1e3),
        Err(e) => verbose!("relax pool: not swept ({e})"),
    }
}

#[cfg(all(test, unix))]
pub(crate) mod desktop_pool_tests {
    use super::*;
    use crate::cache::{PoolBackendMode, pool_gc::GcPolicy, pool_pack::{MergeBatch, digest, tests::*},
        pool_publish::{PublishRequest, PublishOutcome}};
    use relax_pool_wire::{NeverCancel, PoolFile, PoolFileKind, PoolReader, SourceFence, TierRank};

    pub(crate) struct Checkout(pub std::path::PathBuf);

    impl Checkout {
        pub(crate) fn new() -> Self {
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-desktop-{:x}", crate::pack::nonce()));
            crate::pack::ensure_private_dir(&path).unwrap();
            std::env::set_var("MAKEPAD_JIT_CACHE_DIR", path.join("isolated"));
            Self(path)
        }

        pub(crate) fn path(&self) -> &str { self.0.to_str().unwrap() }
    }

    impl Drop for Checkout {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn precompile_publishes_beside_only_with_known_room() {
        for (resident, room, beside) in [(0, 0, false), (0, 8, false), (7, 8, true), (8, 8, false), (9, 8, false)] {
            assert_eq!(publishes_beside(resident, room), beside, "{resident} resident, room {room}");
        }
    }

    #[test]
    fn desktop_pool_preflight_keeps_launch_features_separate_from_runtime_flags() {
        for option in ["--ahead", "--quiet"] {
            let args = ["--report-to", "sample.report", option, "--cfg", "first", "--no-live", "--offline", "sample",
                "--no-default-features", "--features", "standalone", "--cfg", "second", "--cfg=third", "--", "--remote", "--cfg", "skip"].map(str::to_owned);
            let HostedArgs::Resolve { package, flags, profile, .. } = hosted_args(&crate::Session::default(), &args) else { panic!("no package to probe") };
            assert!(!profile.options.live);
            assert_eq!(profile.options.cfgs, ["first", "second", "third"]);
            assert_eq!(package, "sample");
            assert_eq!(flags, ["--offline", "--no-default-features", "--features", "standalone"]);
        }
    }

    #[test]
    fn desktop_pool_preflight_prefers_the_workspace_std_unless_given_one() {
        isolated_test!(desktop_pool_preflight_prefers_the_workspace_std_unless_given_one);
        let checkout = Checkout::new();
        let workspace = checkout.0.join("apps");
        let std = checkout.0.join("libs/relax/compiler/std");
        std::fs::create_dir_all(std.join("std")).unwrap();
        std::fs::write(std.join("std/lib.rs"), "").unwrap();
        std::env::remove_var("RELAX_STD");
        checkout_std_env(workspace.to_str().unwrap());
        assert_eq!(crate::std_dir(), std.to_str().unwrap());
        std::env::set_var("RELAX_STD", checkout.path());
        checkout_std_env(workspace.to_str().unwrap());
        assert_eq!(crate::std_dir(), checkout.path());
    }

    #[test]
    fn a_runs_flags_end_where_the_programs_arguments_begin() {
        let args = ["--json", "app", "--features", "x", "--", "--watch", "--check"].map(String::from);
        assert!(super::run_flag(&args, "--json"));
        assert!(!super::run_flag(&args, "--watch") && !super::run_flag(&args, "--check"));
    }

    #[test]
    fn desktop_runs_select_the_pool_of_a_checkout_it_trusts() {
        isolated_test!(desktop_runs_select_the_pool_of_a_checkout_it_trusts);
        let checkout = Checkout::new();
        let selected = |args: &[&str]| {
            PoolBackendMode::select_for_tests(PoolBackendMode::LegacyV1);
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            select_code_backend(&args, checkout.path(), false).map(|()| PoolBackendMode::selected())
        };
        std::env::remove_var("RELAX_POOL_BACKEND");
        for args in [&["app"][..], &["--ahead=balanced", "app"], &["--harness", "app"], &["app", "--", "--check"]] {
            assert_eq!(selected(args), Ok(PoolBackendMode::PoolV2), "{args:?}");
        }
        for args in [&["--check", "app"][..], &["--entry", "app::f", "app"]] {
            assert_eq!(selected(args), Ok(PoolBackendMode::LegacyV1), "{args:?}");
        }
        for (backend, mode) in [("v1", PoolBackendMode::LegacyV1), ("v2", PoolBackendMode::PoolV2), ("", PoolBackendMode::PoolV2)] {
            std::env::set_var("RELAX_POOL_BACKEND", backend);
            assert_eq!(selected(&["app"]), Ok(mode), "{backend}");
        }
        std::env::set_var("RELAX_POOL_BACKEND", "v3");
        assert!(selected(&["app"]).is_err_and(|e| e.contains("v3")));
        std::env::remove_var("RELAX_POOL_BACKEND");
        assert!(!checkout.0.join("isolated").exists(), "a selection writes nothing");
        // a checkout others can write owns no executable code, whether the pool is asked for or not
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&checkout.0, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(selected(&["app"]), Ok(PoolBackendMode::LegacyV1));
        std::env::set_var("RELAX_POOL_BACKEND", "v2");
        assert_eq!(selected(&["app"]), Ok(PoolBackendMode::LegacyV1));
        std::env::remove_var("RELAX_POOL_BACKEND");
        std::fs::set_permissions(&checkout.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        // coverage counts in bodies no pool holds
        assert_eq!(selected(&["app"]), Ok(PoolBackendMode::PoolV2));
        let prog = crate::program::Program::new(&std::sync::Arc::new(crate::Session::default()));
        assert_eq!(PoolBackendMode::of(&prog), PoolBackendMode::PoolV2);
        crate::coverage::enable();
        assert_eq!(PoolBackendMode::of(&prog), PoolBackendMode::LegacyV1);
    }

    #[test]
    fn desktop_pool_two_writers_and_scoped_clear_with_a_cold_reader() {
        isolated_test!(desktop_pool_two_writers_and_scoped_clear_with_a_cold_reader);
        fn committed<T: std::fmt::Debug>(outcome: PublishOutcome<T>) -> T {
            match outcome {
                PublishOutcome::Committed(value) => value,
                other => panic!("pool operation failed: {other:?}"),
            }
        }
        let checkout = Checkout::new();
        let root = desktop_pool_root(checkout.path(), true).unwrap();
        assert!(root.starts_with(checkout.0.join("isolated/code")));
        assert_eq!(desktop_pool_root(checkout.path(), false).unwrap(), root);
        let other = checkout.0.join("other");
        crate::pack::ensure_private_dir(&other).unwrap();
        for create in [false, true] {
            assert_eq!(desktop_pool_root(other.to_str().unwrap(), create).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        }
        let pool = crate::store::desktop_pool(&root).unwrap();
        let request = || PublishRequest { source: SourceFence::default(), overlay_gen: 0, attempts: 4, cancel: &NeverCancel };
        let writers = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for app in [1, 2] {
                let pool = crate::store::desktop_pool(&root).unwrap();
                let writers = &writers;
                scope.spawn(move || {
                    let mut bodies = Bodies::default();
                    bodies.add(app, shared_cert(app, 1), TierRank::O1, 900);
                    let batch = MergeBatch { apps: vec![install(app, &[app], 1, &[])], functions: bodies.candidates(), data: vec![] };
                    writers.wait();
                    committed(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()));
                });
            }
        });
        let (_, model) = check_closure(&*pool);
        assert_eq!(model.apps.len(), 2);
        let id = model.functions[&(family(1), shared_cert(1, 1))].locator.pack_id;
        let file = PoolFile { kind: PoolFileKind::Pack, id };
        let lease = pool.pin_generation().unwrap().unwrap();
        committed(pool.retire_app(request(), key(1)));
        committed(pool.retire_previous(request()));
        let sweep = || committed(pool.run_gc_and_compact(request(), &GcPolicy { sweep: true, measure_dead: false }, None));
        assert!(sweep().files.leased_pinned_bytes >= model.packs[&id].file_len);
        let mut bytes = vec![0; model.packs[&id].file_len as usize];
        lease.read_at(file, 0, &mut bytes).unwrap();
        assert_eq!(digest(&bytes), model.packs[&id].sha256);
        drop(lease);
        assert!(sweep().files.removed.contains(&file));
        let (_, retained) = check_closure(&*pool);
        assert_eq!(retained.apps.keys().copied().collect::<Vec<_>>(), [key(2)]);
    }
}

/// The cold start's one line: why the disk cache did not give a warm start, by level -- the
/// front (the resolved program: `restore_collected`'s refusal), the crates' code stores (each
/// store's name holds its crate's key: a missing one is a key that changed) and the startup
/// manifest (its key: the worktree, the codegen configuration and the root crate's view).
fn cold_start_line(c: &crate::cache::Cache, crates: usize, restored: usize, front_why: Option<&str>) -> String {
    let mut why = Vec::new();
    match front_why {
        Some(w) => why.push(format!("front: not restored ({w})")),
        None if restored < crates => why.push(format!("front: {restored} of {crates} crates restored")),
        None => {}
    }
    if (c.stats.packs as usize) < crates {
        why.push(format!("code: {} of {} crates have a store under their current key", c.stats.packs, crates));
    }
    if c.stats.packs_rejected > 0 {
        why.push(format!("code: {} stores rejected (their inputs changed, or their crate's front did not restore)", c.stats.packs_rejected));
    }
    if !c.has_startup_manifest() {
        why.push("startup manifest: none under this key (a first run, or the worktree, the codegen configuration or the root crate's view changed)".to_string());
    } else if c.manifest_missing > 0 {
        why.push(format!("startup manifest: stale ({} of its {} slots' entries are gone)", c.manifest_missing, c.manifest.len()));
    }
    if why.is_empty() {
        why.push("the front records were not all restored".to_string());
    }
    format!("relax cache: cold start: {}", why.join("; "))
}

/// Select once, before a checkout's first pool probe. Build scripts and their
/// children inherit the same source tree even with a separate target dir.
pub(crate) fn checkout_std_env(workspace: &str) {
    if std::env::var_os("RELAX_STD").is_some() { return; }
    if let Some(dir) = crate::std_candidates(Some(workspace)).into_iter().find(|c| std::path::Path::new(c).join("std/lib.rs").exists()) {
        std::env::set_var("RELAX_STD", dir);
    }
}

/// std's folder in one spelling, its canonical one, set back at the loader's start, after the
/// inherited mounts are installed and before any thread runs (a set_var races every thread that
/// reads the environment; a run's compile thread runs beside its host's). std's source paths --
/// what its panic locations and file!() hold -- are spelled from it, and a RELAX_STD through the
/// workspace's own folder (`<workspace>/../../std`) put that folder's text in them, so the record
/// of std's code refused each data object holding one (the checkout's path: cache data_entry) and
/// every warm start built that code again. (Not lexically: past a symbolic link `..` names the
/// link target's parent.) The canonical spelling is the VFS's: a std in a repository's mount
/// (std_source::select's choice for a mounted workspace, which a build script's child inherits)
/// is on no disk. One that is no folder stays as written: a run refuses it (cmd_run_inner).
pub fn canonical_std_env() {
    let Some(v) = std::env::var_os("RELAX_STD").filter(|v| !v.is_empty()) else { return };
    let Ok(c) = crate::vfs::canonicalize(&v) else { return };
    let c = c.to_string_lossy().into_owned();
    // (Windows: the plain spelling of a drive path, not its \\?\ form)
    let c = match c.strip_prefix(r"\\?\") { Some(p) if p.as_bytes().get(1) == Some(&b':') => p.to_string(), _ => c };
    if v.as_os_str() != std::ffi::OsStr::new(&c) {
        // (an automatic choice stays marked as one: std_source::select)
        if std::env::var_os("RELAX_STD_AUTO").as_deref() == Some(v.as_os_str()) {
            std::env::set_var("RELAX_STD_AUTO", &c);
        }
        std::env::set_var("RELAX_STD", &c);
    }
}

/// The run and the runner's early O3 lookup must choose the same profile.
fn live_sources(workspace: &str, store_live: bool) -> bool {
    std::env::var_os("RELAX_SCRIPT_DEPTH").is_none() && !silent() && (store_live || !crate::vfs::in_store(workspace))
}

fn eager_sources(watch: bool, lazy_verify: bool) -> bool {
    loads_eagerly(
        watch,
        std::env::var("RELAX_CHECK_EAGER").ok().as_deref(),
        lazy_verify,
        std::env::var("RELAX_LAZY_DEFER").is_ok_and(|v| !v.trim().is_empty()),
    )
}

/// Whether this load parses every file of its crates (`Options::source_eager`) instead of building
/// a demand plan, so `makepad check` and `makepad run` share one set of `front_run` images and one
/// `collected_graph` instead of writing two ~1.4 GB copies. A watch session (`watch`),
/// `RELAX_LAZY_VERIFY=1` (`lazy_verify`), an explicit `RELAX_LAZY_DEFER` list (`lazy_defer`), or
/// `RELAX_CHECK_EAGER=0` keeps the demand plan. `RELAX_CHECK_EAGER=1` loads a watch session eagerly
/// too unless `lazy_verify` or `lazy_defer` is active.
fn loads_eagerly(watch: bool, env: Option<&str>, lazy_verify: bool, lazy_defer: bool) -> bool {
    if lazy_verify || lazy_defer {
        return false;
    }
    match env {
        Some("0") => false,
        Some("1") => true,
        _ => !watch,
    }
}

/// The derive expansions that failed so far, said on stderr (and to an observer): a failed derive
/// leaves its generated items out of the program.
fn report_derive_failures() -> Vec<String> {
    let derive_failures = crate::macro_reg::derive_failures();
    if !derive_failures.is_empty() {
        if crate::run_state::observed() {
            for m in &derive_failures { crate::run_state::diagnostic(None, crate::diag::from_legacy(m, "macro")); }
        }
        eprintln!("relax: derive failures: {} (their generated items are missing)", derive_failures.len());
        for m in derive_failures.iter().take(std::env::var("RELAX_ERRORS").ok().and_then(|v| v.parse().ok()).unwrap_or(20)) {
            eprintln!("  {}", m);
        }
    }
    derive_failures
}

/// Whether a crate of `parsed` declares, inside a body (a block's module, or a module written in
/// one), something declaration collection lowers and can refuse: a struct, enum, union, trait,
/// associated type or type alias, or a `#[lang]` item. Such an item is in a hole of its crate's
/// interface (cache/items.rs), so an unchanged interface does not say its signature is sound.
/// `first`: the first definition the load added to the collected image's.
fn body_local_declarations(prog: &crate::program::Program, first: usize, parsed: &[u32]) -> bool {
    prog.defs.iter().skip(first).any(|def| {
        if !parsed.contains(&def.krate) { return false; }
        let mut module = prog.mods.get(def.scope as usize);
        let in_body = loop {
            let Some(m) = module else { break false };
            if m.lexical_parent.is_some() { break true; }
            module = m.parent_mod.and_then(|p| prog.mods.get(p as usize));
        };
        if !in_body { return false; }
        if matches!(def.kind, DefKind::Struct | DefKind::Enum | DefKind::Union | DefKind::Trait | DefKind::AssocTy | DefKind::TypeAlias) { return true; }
        // (lang_items collect: the definitions that have an item's attributes)
        if def.parent == crate::program::NO_DEF || matches!(def.kind, DefKind::Prim(_) | DefKind::AnonConst | DefKind::OpaqueTy | DefKind::Closure | DefKind::Field) { return false; }
        let ast = &prog.files[def.file as usize].ast;
        let attrs = if def.kind == DefKind::Variant {
            let Some(en) = ast.as_enum(&ast.item(prog.def(def.parent).item).kind) else { return false };
            ast.list(ast.list(en.variants)[def.sub as usize].attrs)
        } else { ast.list(ast.item(def.item).attrs) };
        crate::lang_items::has_attr(prog, def.file, attrs, "lang")
    })
}

/// The load order's stability tiers made monotonic over the dependencies (a crate's tier is at
/// least each dependency's) and `topo` (dependencies first) stably ordered by them: still a
/// dependency order, with every crate of a lower tier before every crate of a higher one. Tiers
/// that follow how often a crate changes (cmd_run_inner) put the crates no edit reaches at the
/// front of the collected image from the first load on, where a restore keeps them.
pub(crate) fn tiered_order(topo: &[usize], deps: &[Vec<usize>], mut tier: Vec<u8>) -> Vec<usize> {
    for &ci in topo {
        let below = deps[ci].iter().filter_map(|&d| tier.get(d).copied()).max().unwrap_or(0);
        tier[ci] = tier[ci].max(below);
    }
    let mut order = topo.to_vec();
    order.sort_by_key(|&ci| tier[ci]);
    order
}

/// The crates' stability tiers for the load order (tiered_order, where resolve_package names
/// them). `also`: the crates a check checks beside the app's (`--also`).
fn load_tiers(g: &unitgraph::Graph, app_roots: &[String], also: &[usize]) -> Vec<u8> {
    let root_dir = &g.pkg[g.root].0;
    g.crates.iter().enumerate().map(|(ci, c)| {
        if g.pkg[ci].0 == *root_dir { 4 }
        else if c.registry { 1 }
        else if also.contains(&ci) || app_roots.contains(&crate::vfs::normalize_path(&c.src_path)) { 3 }
        else { 2 }
    }).collect()
}

/// Each crate's dependencies in the graph, by index.
fn graph_deps(g: &unitgraph::Graph) -> Vec<Vec<usize>> {
    g.crates.iter().map(|c| c.deps.iter().map(|(d, _)| *d).collect()).collect()
}

/// `makepad test`'s single harness target in its own process (test_pkg.rs), as `cmd_run` runs
/// it in a child: `args` are the run's words after `run`, `argv` the command line the child
/// would have had (argv[0] first, the grants among its words): the program's self-spawns run that
/// again (RELAX_SELF_EXEC), never `makepad test`'s line. Returns the run's exit status.
pub fn cmd_run_harness_in_process(sess: &std::sync::Arc<crate::Session>, args: &[String], argv: Vec<Vec<u8>>) -> i32 {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    crate::run_end::leftovers::mark();
    let start = std::time::Instant::now();
    start_console(args);
    let code = cmd_run_inner(sess, args, None, Invocation::Harness(&argv));
    run_ended(code, false, args, start)
}

/// The run's command line, argv[0] first: an in-process harness run's own `argv` (never
/// `makepad test`'s line, which a self-spawn could not run), else this process's `process`.
pub(crate) fn run_line(argv: Option<&[Vec<u8>]>, process: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    argv.map_or(process, <[Vec<u8>]>::to_vec)
}

/// The program's words, after the `--` of this process's command line `process` (bytes as given;
/// an in-process harness run's are `makepad test`'s, the same words), else after the `--` of the
/// run's `argv`.
pub(crate) fn program_words(argv: Option<&[Vec<u8>]>, process: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let line = match argv {
        Some(argv) if !process.iter().any(|a| a == b"--") => argv.to_vec(),
        _ => process,
    };
    line.iter().position(|a| a == b"--").map_or_else(Vec::new, |d| line[d + 1..].to_vec())
}

/// Whether this process's program runs O3 code alone (`makepad run`, `makepad test`). A build script and a binary a
/// test starts run once and briefly, so their first code ends them sooner; RELAX_O3=0 asks for code
/// below O3.
pub fn always_o3(options: &crate::options::Options) -> bool {
    options.tier1 && ["RELAX_BUILD_SCRIPT", "RELAX_ARG0"].iter().all(|k| std::env::var_os(k).is_none())
}

enum Invocation<'a> {
    Run,
    Harness(&'a [Vec<u8>]),
    Precompile,
}

/// Share resolution, options and the desktop seal with a live boot. Never
/// enter the main-thread host or the running program's shutdown sequence.
/// A pass the sources moved under (a land, an edit) ends as a restart in place ends a run, and
/// the next pass builds the edited sources: it adopts every checkpointed body that still verifies,
/// so only the changed crates compile again.
pub(crate) fn cmd_precompile(sess: &std::sync::Arc<crate::Session>, args: &[String]) -> i32 {
    *O3_LINES.lock().unwrap() = O3Lines { retries: SOURCE_RETRIES, ..O3Lines::new() };
    let code = loop {
        let code = cmd_run_inner(sess, args, None, Invocation::Precompile);
        let Some(why) = O3_LINES.lock().unwrap().next_pass(crate::clock::ms_since_start().round() as u64) else { break code };
        if !QUIET.load(Ordering::Relaxed) {
            eprintln!("makepad precompile: sources updated ({why}): incrementally recompiling changed crates");
        }
        report("phase", "Sources updated — incrementally recompiling changed crates...");
        // SAFETY: the pass retired its own unit (DesktopCompiler) and no program code ran. Its
        // threads and statics end as a restart in place ends them; the next pass boots afresh.
        let ended = unsafe { crate::run_end::end(std::ptr::null_mut(), std::time::Duration::ZERO) };
        if !ended.stayed.is_empty() { eprintln!("makepad precompile: threads of the last pass stayed: {:?}", ended.stayed); }
    };
    relax_codegen::fncost::flush();
    code
}

/// How often one `makepad precompile` starts again over sources that moved under a pass.
const SOURCE_RETRIES: u32 = 3;

/// The O3 lines of one `makepad precompile` across its passes (cmd_precompile): a reader of the
/// report (the Runner) sees counts and times that never go back, and after `o3_publish` only the
/// `o3_done` of the same counts. A run's end leaves it, as it leaves REPORT_FILE.
static O3_LINES: relax_session::sync::Mutex<O3Lines> = relax_session::sync::Mutex::new(O3Lines::new());

#[derive(Clone, Copy, Debug, PartialEq)]
struct O3Line {
    built: u64,
    reached: u64,
    lower: u64,
    /// of `built`, the bodies linked from the cache (an earlier pass or run compiled them)
    reused: u64,
    publishing: bool,
}

struct O3Lines {
    last: Option<O3Line>,
    /// When the last pass handed over, and the command's elapsed ms then: one clock for all passes.
    carried: Option<(Instant, u64)>,
    retries: u32,
    /// Why the pass that just failed starts again.
    moved: Option<String>,
}

impl O3Lines {
    const fn new() -> Self { Self { last: None, carried: None, retries: 0, moved: None } }

    fn elapsed(&self, pass_ms: u64) -> u64 {
        self.carried.map_or(pass_ms, |(at, ms)| ms + at.elapsed().as_millis() as u64)
    }

    /// The line for `kind`, or None for one that would take back a count already reported. The
    /// counts of a pass after a move start low again; its lines resume once they pass the last
    /// ones. Publication is never held back.
    fn line(&mut self, kind: &str, built: u64, reached: u64, lower: u64, pass_ms: u64, workers: usize, reused: u64) -> Option<String> {
        let next = O3Line { built, reached, lower, reused, publishing: kind == "o3_publish" };
        let resumes = match self.last {
            None => true,
            Some(last) if last.publishing => kind == "o3_done" && (built, reached, lower, reused) == (last.built, last.reached, last.lower, last.reused),
            Some(last) => built >= last.built && reached >= last.reached && lower >= last.lower && reused >= last.reused,
        };
        if !resumes && kind != "o3_done" { return None; }
        self.last = Some(next);
        Some(format!("{kind}\t{built}\t{reached}\t{lower}\t{}\t{workers}\t{reused}\n", self.elapsed(pass_ms)))
    }

    /// The failed pass starts again when it has a retry left.
    fn retry(&mut self, why: &str) -> bool {
        if self.retries == 0 { return false; }
        self.retries -= 1;
        self.moved = Some(why.into());
        true
    }

    /// Why the pass that ended at `pass_ms` starts again, if it does.
    fn next_pass(&mut self, pass_ms: u64) -> Option<String> {
        let why = self.moved.take()?;
        self.carried = Some((Instant::now(), self.elapsed(pass_ms)));
        Some(why)
    }
}

/// The precompiler owns its unit, including on an early compiler error.
struct DesktopCompiler(Box<Unit>);

impl Drop for DesktopCompiler {
    fn drop(&mut self) {
        // SAFETY: the scoped workers have joined. No program code ever ran.
        unsafe { jit::retire_unit(self.0.as_mut()); }
    }
}

/// `{kind}\t{built}\t{reached}\t{lower}\t{ms}\t{workers}\t{reused}`: `built` counts the O3 bodies
/// compiled and those linked from the cache, `reused` the latter.
fn report_precompile(kind: &str, built: u64, reached: u64, lower: u64, ms: u64, workers: usize, reused: u64) {
    use std::io::Write;
    let Some(line) = O3_LINES.lock().unwrap().line(kind, built, reached, lower, ms, workers, reused) else { return };
    if let Some(file) = REPORT_FILE.lock().unwrap().as_mut() {
        let _ = file.write_all(line.as_bytes());
    }
}

/// The whole coherence check while `writing` measures the program, and the first error either of
/// them met.
pub(crate) fn coherence_beside(u: &mut Unit, writing: &desktop::MeasuringWrite) -> Result<(), String> {
    // Until `wait` returns, both this and the writer only read the program and its types.
    u.tcx.check_coherence_shared(&u.prog);
    writing.wait();
    // The writer states declarations nothing else has: their errors wait in the type context
    // beside the orphan ones. Overlap queries report through the session. None can be deferred
    // past sibling adoption.
    u.tcx.flush_errs();
    u.flush_query_errors(false);
    u.tcx.errors.first().or_else(|| u.errors.first()).map_or(Ok(()), |error| Err(error.clone()))
}

/// Whether the image is published beside the compiler's end: not where the resident memory is
/// unknown (0) or the process could not get as much again.
fn publishes_beside(resident: u64, room: u64) -> bool { resident > 0 && resident < room }

fn precompile_desktop(mut unit: DesktopCompiler, pool: &std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>,
    write: desktop::DesktopWrite, settled: Option<crate::check::Settled>, force: bool) -> Result<(), String> {
    // The standalone compiler can finish the current immutable pack on
    // SIGINT or SIGTERM. A forced exit leaves the last durable checkpoint.
    crate::serve_os::signals();
    let interrupted = || if crate::serve_os::STOP.load(Ordering::Acquire) { Err("precompile interrupted") } else { Ok(false) };
    let u = unit.0.as_mut();
    let workers = u.session.runtime.parse_jobs.min(makepad_cpu_budget::cores() as usize).max(1);
    let t = Instant::now();
    let retires = settled.is_some();
    let writing = write.measure(settled);
    coherence_beside(u, &writing)?;
    if retires {
        u.tcx.queries.retire_resolutions();
        u.tcx.retain_precompile_checks(&u.prog);
    }
    let (recorder, mut roots, recording) = writing.finish()?;
    let mut recording = Some(recording);
    phase("desktop CodeDB inputs", t);
    pool.begin_precompile(&recorder, u, &roots, force)?;
    // SAFETY: the boot owns the pinned unit until all workers join. Name it for
    // the owner drain of constants requested by off-owner lowering.
    unsafe { jit::set_runtime_unit(u); }
    let walk = jit::cache_target::DesktopWalk::new(u, &recorder);
    let mut o3 = 0;
    let mut reused = 0;
    let mut fallback = 0;
    let last = std::sync::Mutex::new((0, 0, 0, 0));
    let emit = |kind: &str, built: u64, reached: u64, lower: u64, reused: u64| {
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        let ms = crate::clock::ms_since_start().round() as u64;
        // The callbacks can complete out of order on different workers.
        if kind == "o3" && last.1 + last.2 > 0 && (built < last.1 || lower < last.2 || reused < last.3 || ms.saturating_sub(last.0) < 100) { return; }
        *last = (ms, built, lower, reused);
        report_precompile(kind, built, reached, lower, ms, workers, reused);
    };
    report("phase", "Compiling O3");
    let t = Instant::now();
    let mut pending = loop {
        // SAFETY: the boot owns the pinned unit and joins all workers before
        // freezing the image. No runtime was entered and no live edits exist.
        let (built, _) = unsafe {
            jit::try_precompile_o3_parallel_into(u, &roots, workers, &interrupted, &|p| {
                emit("o3", o3 + p.compiled_o3 + p.linked_from_cache, o3 + fallback + p.total, fallback + p.compiled_fallback, reused + p.linked_from_cache);
            }, Some(&walk))?
        };
        if let Some(recording) = recording.take() { recording.finish()?; }
        if built.visited == 0 || built.compiled_o3 + built.compiled_fallback + built.linked_from_cache != built.visited {
            return Err("unresolved desktop pool bindings".into());
        }
        o3 += built.compiled_o3 + built.linked_from_cache;
        reused += built.linked_from_cache;
        fallback += built.compiled_fallback;
        // SAFETY: this wave has joined. A proof-only extension of the
        // graph can refill the same caches as a live run after settle.
        unsafe { drop_program_memos(u); }
        crate::memstat::release_unused_heap_pages();
        let mut pending = crate::owner::call(crate::owner::Class::Program, || {
            if crate::memstat::enabled() { crate::memstat::print("precompile reached", &crate::memreport::unit_sizes(u)); }
            u.flush_query_errors(false);
            if let Some(e) = u.errors.first().or_else(|| u.tcx.errors.first()) { return Err(e.clone()); }
            if let Some((id, f)) = u.fns.iter().enumerate().find(|(_, f)| f.is_compiled() || f.code_len != 0) {
                return Err(format!("precompile installed executable code for slot {id} {} ({} bytes, compiled {})",
                    f.name(), f.code_len, f.is_compiled()));
            }
            pool.prepare_desktop(u)
        })?;
        // A dependency certificate or initializer can require a body even
        // when optimization removed its last instruction-level reference.
        roots = pending.take_unbuilt();
        if roots.is_empty() { break pending; }
        verbose!("relax precompile: {} additional bindings", roots.len());
    };
    // Certification is the last reader of the front. Retire the inline
    // cache beside it, then drop the independent inputs and compiler in
    // parallel.
    let retire_inline = walk.finish();
    let publication = Instant::now();
    let total = o3 + fallback;
    let _slabs = pool.slabs_end();
    let (t, retired, encoded, published, installed) = crate::pool::scope(|scope| {
        let inline = scope.spawn(retire_inline);
        let retire_inputs = pending.certify_precompile()?;
        // A pass that ends on moved sources before certification starts
        // again under the same progress report.
        emit("o3_publish", o3, total, fallback, reused);
        phase("O3 bodies", t);
        verbose!("relax precompile: owner {}", crate::owner::sites_summary(8));
        report("phase", "Publishing FastPage");
        let t = Instant::now();
        let inputs = scope.spawn(retire_inputs);
        let publish = move || {
            if inputs.join().is_err() { return Err("retiring the desktop inputs panicked".to_string()); }
            let mut image = pending.finish()?;
            use jit::pool_demand::cohort;
            let observed = cohort::load_symbols(&cohort::path(&crate::dirs::relax_dir(), &image.recipe.seal.key));
            if !observed.is_empty() { image.set_startup_cohort(&observed)?; }
            if (image.functions.len() + image.checked.packed_count()) as u64 != total {
                return Err("desktop body count changed".to_string());
            }
            crate::memstat::print("precompile dictionary", &[]);
            verbose!("relax precompile: {} slots in the direct launch graph", image.recipe.order.len());
            let encoded = t.elapsed();
            let installed = pool.publish_desktop(image)?;
            Ok((encoded, t.elapsed(), installed))
        };
        // The certified image holds nothing of the compiler, so it is published beside the
        // compiler's end where the process can still get as much memory as it has. Elsewhere the
        // compiler's pages go back before the launch dictionary is allocated.
        let room = jit::available_ram().unwrap_or(0).min(crate::unit_cache::worker_headroom());
        let publish = if publishes_beside(crate::memstat::resident(), room) { Ok(scope.spawn(publish)) } else { Err(publish) };
        drop(unit);
        jit::drop_compile_memos();
        relax_types::tcx::drop_process_memos();
        crate::program::drop_shared_std();
        crate::pack::release_resident();
        if inline.join().is_err() { return Err("retiring the inline cache panicked".to_string()); }
        crate::zone_alloc::compiler_hand_back_idle();
        crate::memstat::print("precompile frozen", &[]);
        let retired = t.elapsed();
        scope.spawn(crate::memstat::trim);
        let (encoded, published, installed) = match publish {
            Ok(job) => job.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Err(publish) => publish(),
        }?;
        Ok::<_, String>((t, retired, encoded, published, installed))
    })?;
    if recorder.has_pending() { return Err("desktop pool refused precompiled bodies".into()); }
    phase("FastPage", t);
    let collecting = Instant::now();
    let reclaimed = pool.collect_precompile()?;
    verbose!("relax precompile: publication ms certify {}, retire {}, encode {}, install {}, collect {}",
        t.duration_since(publication).as_millis(), retired.as_millis(), encoded.as_millis(), (published - encoded).as_millis(), collecting.elapsed().as_millis());
    verbose!("relax precompile: reclaimed {reclaimed} bytes");
    emit("o3_done", o3, total, fallback, reused);
    if !QUIET.load(Ordering::Relaxed) {
        eprintln!("makepad precompile: {o3}/{total} at O3 ({:.1}%), {fallback} fallback, {workers} workers, {reused} reused, {installed} installed in {:.2}s",
            o3 as f64 * 100.0 / total as f64, crate::clock::ms_since_start() / 1000.0);
    }
    Ok(())
}

fn precompile_failed(why: &str) -> i32 {
    // The sources moved under this pass: the next one (cmd_precompile) reports for both.
    if pool_session().is_some_and(|p| p.sources_moved().is_some()) && O3_LINES.lock().unwrap().retry(why) { return 1; }
    eprintln!("makepad precompile: {why}");
    report_failed(why, 1);
    1
}

fn cmd_run_inner(sess: &std::sync::Arc<crate::Session>, args: &[String], session: Option<(&mut Option<crate::serve::Session>, CheckSession)>, invocation: Invocation<'_>) -> i32 {
    let precompile = matches!(invocation, Invocation::Precompile);
    let mut force_precompile = precompile && std::env::var_os("MAKEPAD_FORCE_PRECOMPILE").is_some_and(|v| v == "1");
    let argv = if let Invocation::Harness(args) = invocation { Some(args) } else { None };
    let boot_start = std::time::SystemTime::now();
    // Restore before resolution so a failed replacement compile is a JIT verdict too. A precompile
    // pass before the program's run leaves the record to that run.
    if !precompile && crate::run_end::run_input("RELAX_JIT_RECOVERY").is_some() {
        crate::hot_failure::enable();
        crate::hot_failure::restore();
    }
    PHASES.lock().unwrap().clear();
    ERRORS_SEEN.store(0, Ordering::Relaxed);
    crate::clock::mark_process_start();
    if !precompile { jit::begin_startup_phase(); }
    if session.is_none() {
        if let Err(e) = select_code_backend(args, &workspace_dir(), sess.options.verbose) {
            eprintln!("relax: {e}");
            return 2;
        }
    }
    // the code a user's checkouts share (Target B, cache.rs shared_code)
    let legacy = legacy_stores();
    crate::cache::set_shared_code(crate::cache::shared_code(crate::sandbox::policy(), !legacy || crate::dirs::override_dir().is_some(), || {
        let dir = crate::cache::shared_code_root();
        let made = crate::pack::ensure_private_dir(&dir).and_then(|_| crate::pack::ensure_private_dir(&dir.join("cache")));
        if let Err(e) = &made {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                eprintln!("relax: the shared code folder {} is refused ({e}): this run shares no code with other checkouts", dir.display());
            }
        }
        made.map(|_| dir)
    }));
    let mut driver_options = sess.options.clone();
    crate::registry_net::install();
    crate::pmhost::install();
    jit::COMPILE_ERRORS_FATAL.store(!precompile, Ordering::Relaxed);
    jit::FAULTS_FATAL.store(true, Ordering::Relaxed);
    crate::clock::mark_start();
    let _ = jit::wall_ns();
    let mut units_json = String::new();
    if let Some(v) = std::env::var_os("RELAX_AHEAD") {
        if v.to_str().and_then(crate::options::AheadLevel::parse).is_none() {
            eprintln!("relax: RELAX_AHEAD={} is not a level: minimal, balanced, aot-max or aot-min", v.to_string_lossy());
            return 2;
        }
    }
    // (canonical_std_env spelled it at the loader's start)
    if let Some(v) = std::env::var_os("RELAX_STD").filter(|v| !v.is_empty()) {
        if let Err(e) = crate::vfs::canonicalize(&v) {
            eprintln!("relax: RELAX_STD={} is no folder ({e}): point it at std's sources (<checkout>/libs/relax/compiler/std)", v.to_string_lossy());
            return 2;
        }
    }
    jit::set_ahead_level(sess.runtime.ahead);
    jit::pool_demand::set_prelink_all(std::env::var_os("RELAX_PRELINK_ALL").is_some_and(|v| v == "1"));
    let mut entries: Vec<String> = Vec::new();
    // `--exports a,b`: compile (and publish the addresses of) the `#[no_mangle]` / `#[export_name]`
    // fns whose names start with one of these, then return to the caller instead of running `main`
    // (the Android host: the Activity's JNI natives are these fns, `exports()`)
    let mut export_names: Vec<String> = Vec::new();
    // `--no-live`: a working tree's run that is no live session (a trace host: what it runs must
    // be the sources it started with, never a hot reload of an edit made meanwhile)
    let mut no_live = false;
    let mut check = false;
    // a warm check session (serve, `load_check_session`): it loads as `makepad check` does (eager,
    // from the collected image), keeps editable parse failures, the proc-macro world and every
    // file, and returns its unit before the check runs. `watch` is `--watch` alone.
    let session_load = session.is_some();
    let target_cache = matches!(&session, Some((_, CheckSession::TargetCache)));
    let mut watch = false;
    let mut deep = false;
    let mut boundary: Option<Vec<String>> = None;
    // `--boundary statics`: the statics the runtime refuses on purpose (boundary::read_allowed)
    let mut known_refused: Option<String> = None;
    let mut root_only = false;
    let mut selftest = false;
    // `makepad check --workspace`: every workspace crate the package reaches, not only its app crates
    let mut workspace_check = false;
    let mut also: Vec<String> = Vec::new();
    let mut also_requested = false;
    // `makepad test <package>` (lib.rs): the program is the package's test harness, not its main
    let mut harness = false;
    let mut self_exec = false;
    let mut live_tests = false;
    let mut serve_tests = false;
    let mut test_restart = None;
    let mut plain_test = false;
    let mut subject: Option<String> = None;
    let mut cargo_flags = Vec::new();
    let mut i = 0;
    while i < args.len() && args[i].starts_with("--") {
        match args[i].as_str() {
            "--units" if i + 1 < args.len() => {
                units_json = args[i + 1].clone();
                i += 1;
            }
            "--offline" | "--frozen" => cargo_flags.push(args[i].clone()),
            "--force" if precompile => force_precompile = true,
            // what every program's run does (always_o3)
            a if a == "--ahead" || a == "--o3-only" || a.starts_with("--ahead=") => {}
            // a warm launch links its whole precompiled pool before entry, under the boot
            // progress: nothing links on demand after the first frame (pool_demand::prelink_all)
            a if a.starts_with("--prelink=") => {
                if &a[10..] != "all" {
                    eprintln!("relax: --prelink=<set> wants all");
                    return 2;
                }
                jit::pool_demand::set_prelink_all(true);
                std::env::set_var("RELAX_PRELINK_ALL", "1");
            }
            "--harness" => {
                harness = true;
                HARNESS_RUN.store(true, Ordering::Release);
                // a test whose code Relax cannot compile fails as that test; the others still run
                jit::COMPILE_ERRORS_FATAL.store(false, Ordering::Relaxed);
            }
            "--self-exec" => self_exec = true,
            "--profile" if i + 1 < args.len() => {
                unitgraph::set_test_profile(args[i + 1].clone());
                i += 1;
            }
            "--live" => live_tests = true,
            // `makepad test --serve`'s resident run (test_serve.rs): a live test session whose
            // edits come with its requests
            a if a.starts_with(crate::test_serve::FLAG) => {
                if let Err(e) = crate::test_serve::start(&a[crate::test_serve::FLAG.len()..]) {
                    eprintln!("relax test: {e}");
                    return 2;
                }
                (live_tests, serve_tests) = (true, true);
            }
            "--harness-restart" if i + 1 < args.len() => {
                i += 1;
                test_restart = Some(args[i].as_str());
            }
            "--no-fail-fast" => {}
            // `makepad test`'s run of one `harness = false` target (test_pkg.rs, its --subject):
            // cargo builds it with `--cfg test` but no `--test` and runs it as a plain program,
            // its exit status the verdict
            "--plain-test" => {
                plain_test = true;
                HARNESS_RUN.store(true, Ordering::Release);
            }
            // `makepad test`: the one target this process runs out of the package's test graph
            // (its bins' unit tests and integration tests are one program, test_pkg.rs), by its
            // source path
            "--subject" if i + 1 < args.len() => {
                subject = Some(args[i + 1].clone());
                i += 1;
            }
            // `makepad selftest --root-only`: the root crate's fns and what they reach
            "--root-only" => root_only = true,
            // `makepad selftest` (lib.rs): the check, then every fn compiled (check.rs)
            "--selftest" => selftest = true,
            "--workspace" => workspace_check = true,
            a if a.starts_with("--also=") => {
                also_requested = true;
                also.extend(a[7..].split(',').filter(|n| !n.is_empty()).map(str::to_string));
            }
            "--verbose" => driver_options.verbose = true,
            // read into the session (session_from_env)
            a if a == "--no-asm" || crate::options::is_grant_word(a) => {}
            "--report-to" if i + 1 < args.len() => {
                if let Err(e) = report_open(&args[i + 1]) {
                    eprintln!("relax: {}", e);
                    return 2;
                }
                i += 1;
            }
            // run these fns (no-argument, by def path) one after another instead of `main`
            "--entry" if i + 1 < args.len() => {
                entries.push(args[i + 1].clone());
                i += 1;
            }
            "--cfg" if i + 1 < args.len() => {
                driver_options.cfgs.push(crate::options::Options::cfg_entry(&args[i + 1]));
                i += 1;
            }
            "--exports" if i + 1 < args.len() => {
                export_names.extend(args[i + 1].split(',').filter(|n| !n.is_empty()).map(str::to_string));
                i += 1;
            }
            "--quiet" => QUIET.store(true, Ordering::Relaxed),
            "--no-live" => no_live = true,
            // unix: the run sends itself SIGTERM, which takes the platform's termination path;
            // Windows has no signal for that path, so the run goes on there
            "--quit-after-present" => {
                if cfg!(windows) { eprintln!("makepad: --quit-after-present is not supported on Windows; the run goes on") }
                else { QUIT_AFTER_PRESENT.store(true, Ordering::Relaxed) }
            }
            // a run no one attends (an app a test starts, makepad_test launch_package): no live
            // session, and nothing parks -- a compile error is its call's panic, a panic unwinds at
            // once, a crash ends the run -- so the test fails with the text instead of waiting
            // for a resume that never comes (test apps parked at a compile error for an hour)
            "--unattended" => {
                no_live = true;
                crate::inspect::events::unattended();
            }
            // non-lazy Gandalf: no body runs before the borrow checker accepted it (jit::CHECK_FIRST)
            "--check-first" => jit::CHECK_FIRST.store(true, Ordering::Relaxed),
            // the parent run's relax dir (dirs.rs): a build script it runs shares it
            "--run-dir" if i + 1 < args.len() => {
                crate::dirs::set_relax_dir(std::path::PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--workspace-dir" if i + 1 < args.len() => {
                crate::dirs::set_workspace_dir(args[i + 1].clone());
                i += 1;
            }
            // nothing of Relax's own on stderr but errors (a program re-running itself)
            "--silent" => {
                QUIET.store(true, Ordering::Relaxed);
                crate::progress::set_silent();
            }
            // type/borrow check (`--deep` also compiles), run nothing
            "--check" => check = true,
            "--watch" => watch = true,
            // makepad inspect: panics park for an agent and events are printed on stderr
            // `--agent` also tracks the heap from the start (sampled, the default rate) unless
            // `--heap=<rate>` set it
            "--agent" => {
                crate::inspect::AGENT.store(true, Ordering::Relaxed);
                let _ = crate::inspect::heap::AT_LOAD.compare_exchange(0, 64 << 10, Ordering::Relaxed, Ordering::Relaxed);
            }
            // makepad inspect: sampled heap tracking (program + Relax's own) from the first
            // allocation, one sample per <rate> bytes (default 64 KB)
            "--heap" => crate::inspect::heap::AT_LOAD.store(64 << 10, Ordering::Relaxed),
            a if a.starts_with("--heap=") => match a[7..].parse::<u64>() {
                Ok(r) if r > 0 => crate::inspect::heap::AT_LOAD.store(r, Ordering::Relaxed),
                _ => {
                    eprintln!("relax: --heap=<bytes per sample> wants a positive number");
                    return 2;
                }
            },
            "--deep" => deep = true,
            "--json" if crate::diag::enabled() => {
                QUIET.store(true, Ordering::Relaxed);
                crate::progress::set_silent();
            },
            // relaxed Rust for every crate of this session (relaxed.rs): all features, or a list
            "--relaxed" => driver_options.relaxed = Some("all".to_string()),
            a if a.starts_with("--relaxed=") => driver_options.relaxed = Some(a[10..].to_string()),
            // with --check: list every site only relaxed mode accepts (what rustc would reject)
            "--strict-report" => crate::relaxed::STRICT_REPORT.store(true, Ordering::Relaxed),
            // with --check: list every #[makepad::allow_effect] site with path, span, effects and reason
            "--audit-effects" => {}
            // with --check: list every value contract with its proof, digest and use by O3
            "--audit-contracts" => {}
            // `--boundary a,b`: with --check, audit what JIT-compiled code reaches inside
            // crates a, b (boundary.rs); `options`: the declaration-only Option guard.
            "--boundary" => {
                crate::boundary::REQUESTED.store(true, Ordering::Relaxed);
                i += 1;
                boundary = args.get(i).map(|s| s.split(',').map(|x| x.to_string()).collect());
            }
            "--known-refused" => {
                i += 1;
                known_refused = args.get(i).cloned();
            }
            _ => return usage(),
        }
        i += 1;
    }
    // the level in effect, for the program's first-frame line and the processes it starts
    std::env::set_var("RELAX_AHEAD", jit::ahead_level().name());
    if i >= args.len() {
        return usage();
    }
    if precompile && (check || watch || harness || plain_test || live_tests || selftest || !entries.is_empty() || !export_names.is_empty()) {
        return precompile_failed("expected a desktop package and its Cargo flags");
    }
    let o3_only = sess.runtime.o3_only && always_o3(&driver_options)
        && !(precompile || check || watch || selftest || self_exec) && export_names.is_empty();
    jit::set_o3_only(o3_only);
    let boundary_options = boundary.as_ref().is_some_and(|b| b.len() == 1 && b[0] == "options");
    let boundary_target = (boundary_options && crate::cfg::CfgSet::host(sess, &[]).triple() != crate::cfg::CfgSet::machine(sess, &[]).triple())
        .then(|| crate::cfg::CfgSet::host(sess, &[]).triple());
    if boundary.is_some() && !check { return usage(); }
    let boundary_statics = boundary.as_ref().is_some_and(|b| b.len() == 1 && b[0] == "statics");
    if known_refused.is_some() && !boundary_statics { return usage(); }
    if also_requested && (!check || watch || root_only || selftest || session.is_some()) { return usage(); }
    // a profile is a test's: `makepad run` builds as the release profile does. A test's start of
    // its package's binary (CARGO_BIN_EXE_<name>, which names it in RELAX_ARG0) has the test's, as
    // cargo builds the binary with the test (relax issue 207), and so has that binary's run of
    // itself again (from its run's link), and the check `makepad test` makes of the package's bins
    // (test_pkg.rs start_bin_check)
    let test_binary = || std::env::var_os("RELAX_ARG0").is_some() || std::env::current_exe().and_then(|e| e.canonicalize()).is_ok_and(|e| crate::selfexe::is_link(&e));
    if unitgraph::test_profile().is_some() && !harness && !plain_test && !check && !test_binary() { return usage(); }
    driver_options.verbose &= !silent();
    VERBOSE.store(driver_options.verbose, Ordering::Relaxed);
    if driver_options.verbose { crate::tui::track_for_verbose(); }
    // the boot progress line (tui.rs): a terminal run of a program, with nothing asking for plain output
    unsafe { std::env::remove_var("RELAX_PROGRESS") };
    if (live_tests && ((!harness && !plain_test) || no_live || check)) || (test_restart.is_some() && !live_tests) { return usage(); }
    let oneshot_test = HARNESS_RUN.load(Ordering::Acquire) && !live_tests;
    let test_startup = oneshot_test && std::env::var_os("RELAX_TEST_O3").is_none_or(|v| v != "1");
    // Checks and warm prelinking can install code before the harness enters main.
    TEST_HARNESS_MODE.store(test_startup, Ordering::Relaxed);
    let test_save = (live_tests && !serve_tests).then(|| crate::reload::host::TestSave::at_boot(boot_start));
    if live_tests {
        if let Err(e) = crate::harness::live::start(test_restart) {
            eprintln!("relax test: {e}");
            return 2;
        }
        jit::FAULTS_FATAL.store(false, Ordering::Relaxed);
    }
    // a test harness is a terminal program: no progress line
    let hosted = !entries.is_empty() || !export_names.is_empty() || harness || plain_test;
    // the `unused_macros` lints need the macro uses of the whole load (and `unused_imports` the
    // import uses): a check's, and `makepad test`'s check of the crates under test (not a test's
    // run of its own binary: it checks nothing again, check_test_subjects)
    let test_lints = (harness || plain_test) && !check && !self_exec;
    if check || test_lints { relax_types::macros::uses::record(true); relax_front::program::set_record_import_uses(true); }
    // Android: stderr is the embedder's pipe into logcat, line by line; the session-log tee in
    // front of it held lines back for up to a minute and lost a crashing run's last lines
    if !precompile && !check && !watch && session.is_none() && !hosted && !cfg!(target_os = "android") {
        crate::tui::start(!driver_options.verbose && !QUIET.load(Ordering::Relaxed) && !crate::diag::enabled());
        // a line of the layers below for the session log alone (progress::say in a silent run)
        crate::progress::set_log_only(crate::tui::log_only);
    }
    // what the package's run-env gave its program (the runner's apply_run_env)
    if let Some(line) = crate::progenv::take_run_env_note() {
        crate::progress::say(&line);
    }
    crate::memstat::start_sampler();
    // `makepad run` of a working tree is a live session (watcher + hot reload); sources served from
    // a store (`makepad run <git url>`, mounted bundles) are not, and neither are checks and the
    // build scripts / self re-runs a program starts.
    // A store run whose embedder writes pushed sources into its edits folder (the Android host's
    // devhub store applier) asks for a live session with RELAX_STORE_LIVE=1.
    let store_live = std::env::var_os("RELAX_STORE_LIVE").is_some_and(|v| v == "1") && crate::vfs::edits_enabled();
    if live_tests || !check && !harness && !plain_test && !no_live && live_sources(&workspace_dir(), store_live) {
        driver_options.live = true;
    }
    LIVE_SESSION.store(driver_options.live, Ordering::Release);
    jit::set_promotes(driver_options.live && !live_tests && !precompile && !crate::coverage::on() && !cfg!(feature = "makepados")
        && driver_options.tier1 && driver_options.bounded_straight().is_some() && !relax_backend::stats::opt_off(&driver_options, "-hotpromote"));
    EDITS_PUSHED.store(driver_options.live && store_live, Ordering::Release);
    // a live run parks a call of code that does not compile until a live edit fixes it (jit.rs
    // PARK_COMPILE_ERRORS); a test, a check and a run nothing can patch keep the error fatal
    jit::PARK_COMPILE_ERRORS.store(!precompile && driver_options.live && !live_tests && !check && !harness && !plain_test, Ordering::Relaxed);
    // `--cfg <name>` / `--cfg=<name>` among the cargo flags (`makepad run <pkg> --cfg custom`) or
    // before the package: extra cfgs for the program's crates, not cargo flags
    let mut cargo_flags_in: Vec<String> = Vec::new();
    // `--domain <package>` (a test vehicle, any number): once the program has presented its first
    // frame, start each of these packages as a domain of this process (domain.rs)
    let mut domain_packages: Vec<String> = Vec::new();
    {
        let mut words = args[i..].iter().cloned();
        let mut in_prog = false;
        while let Some(w) = words.next() {
            if in_prog || w == "--" {
                in_prog = true;
                cargo_flags_in.push(w);
            } else if precompile && w == "--force" {
                force_precompile = true;
            } else if w == "--domain" {
                match words.next() {
                    Some(v) => domain_packages.push(v),
                    None => {
                        eprintln!("relax: --domain wants a package");
                        return 2;
                    }
                }
            } else if w == "--cfg" {
                match words.next() {
                    Some(v) => driver_options.cfgs.push(crate::options::Options::cfg_entry(&v)),
                    None => {
                        eprintln!("relax: --cfg wants a value");
                        return 2;
                    }
                }
            } else if let Some(v) = w.strip_prefix("--cfg=") {
                driver_options.cfgs.push(crate::options::Options::cfg_entry(v));
            } else {
                cargo_flags_in.push(w);
            }
        }
    }
    let args: &[String] = &{
        let mut a = args[..i].to_vec();
        a.extend(cargo_flags_in);
        a
    };
    // a check runs code only to evaluate constants: their loops count iterations (long_running_const_eval)
    driver_options.const_fuel = check;
    // RELAX_CHECK_BUILD=1 (check only, internal): the check of a build, with rustc's
    // post-monomorphization errors (the UI suite's build-fail cases); `makepad check` is cargo check's
    driver_options.post_mono = check && std::env::var("RELAX_CHECK_BUILD").is_ok_and(|v| v == "1");
    driver_options.source_eager = target_cache || eager_sources(watch, sess.runtime.lazy_verify);
    // kept: the session is process state (the program's threads hold it)
    let runtime = crate::options::RuntimeOptions { o3_only, ..sess.runtime.clone() };
    let frozen = crate::zone_alloc::kept_with(|| std::sync::Arc::new(crate::Session { options: driver_options.clone(), runtime }));
    let sess = &frozen;
    let options = &sess.options;
    let runtime = &sess.runtime;
    // edits made in the virtual folders (RELAX_EDITS) against the release this run is: carried
    // over, or kept aside and reported (never dropped); not again inside a build script
    if std::env::var_os("RELAX_SCRIPT_DEPTH").is_none() {
        for c in crate::vfs::reconcile_edits() {
            eprintln!("relax: edit conflict: {c}");
            report("note", &c);
        }
        // the app's own folders written out for tools outside the run (vfs.rs SEED)
        if let Some(seed) = std::env::var("RELAX_EDITS_SEED").ok().filter(|s| !s.is_empty()) {
            let folders: Vec<String> = seed.split(',').map(str::to_string).collect();
            if let Err(e) = crate::vfs::seed_edits(&folders) {
                eprintln!("relax: writing the app's source into its edits folder: {e}");
            }
        }
    }
    let package = args[i].clone();
    // makepad inspect: the program answers questions from now on (compiles included)
    if !precompile && !check && session.is_none() && std::env::var_os("RELAX_SCRIPT_DEPTH").is_none() {
        if harness || plain_test {
            // a run that hangs answers `devhub inspect <node>/<pid> why-hung`
            crate::inspect::start_for_test(&package);
        } else if !hosted && crate::inspect::remote_request() != makepad_remote::ask::Request::Off {
            // (as the app built natively: off unless `--remote`, MAKEPAD_REMOTE or the per-user
            // setting asks; a refused form is the app's to say, at its start)
            crate::inspect::start(&package);
        }
    }
    // a check answers too when asked (RELAX_INSPECT=1): `makepad inspect <pid> prof
    // threads=run-check` profiles its body checks, host frames walked by their CFI; a check
    // otherwise starts no listener (an unchanged one ends in a second)
    if check && session.is_none() && std::env::var("RELAX_INSPECT").is_ok_and(|v| v == "1") {
        crate::inspect::start(&package);
    }
    let mut prog_args: Vec<Vec<u8>> = vec![package.clone().into_bytes()];
    let mut k = i + 1;
    while k < args.len() && args[k] != "--" {
        cargo_flags.push(args[k].clone());
        k += 1;
    }
    if (harness || plain_test) && cargo_flags.iter().any(|f| f == "--bin" || f.starts_with("--bin=")) && !cargo_flags.iter().any(|f| f == "--bins") {
        cargo_flags.push("--bins".to_string());
    }
    if k < args.len() {
        // the program's arguments as given (bytes; `args` is Relax's lossy view): this process's
        // own after its `--` (an in-process harness run's are `makepad test`'s, the same words),
        // else the run's
        prog_args.extend(program_words(argv, crate::os::proc::args_bytes()));
    }
    // the program's argv[0] / current_exe() is its own executable, a hard link of the Relax binary
    // in this run's folder (selfexe.rs); spawning it (`Command::new(env::current_exe()?)`,
    // `Command::new(&args[0])`) runs this program again with the new arguments (std
    // process_unix.rs: RELAX_SELF_EXEC holds this command line up to `--`), while a spawn of the
    // loader by its own name (RELAX_LOADER) runs the loader's command line as written. A check runs
    // no program, and an embedder's process (the Android host) is not the loader's executable.
    let embedded = crate::os::proc::EMBEDDED.load(std::sync::atomic::Ordering::Acquire);
    // the run dir is made private before anything writes into it, this folder's exe/ first: the
    // build scripts' out dirs (and the host's window state) made it with create_dir_all, so under
    // umask 002 it was group-writable and on Windows it inherited the checkout's ACL, and the
    // cache's own check then turned the cache off for good ("writable by NT SERVICE\MakepadTunnel"
    // on a tunnel box). Another user's run dir is refused (own_run_dir).
    let target_dir = crate::dirs::relax_dir().display().to_string();
    if let Err(e) = crate::pack::own_run_dir(std::path::Path::new(&target_dir)) {
        eprintln!("relax run: {e}");
        return 2;
    }
    let own = (!precompile && !check && !embedded).then(|| std::env::current_exe().and_then(|e| e.canonicalize()).map_err(|e| e.to_string()).and_then(|exe| {
        // a test's links' folder is its launchers' words' (selfexe test_key: unitgraph.rs writes them)
        let test = (harness || plain_test).then(|| {
            let (profile, grants, ws) = (unitgraph::test_profile().unwrap_or(""), crate::options::grant_words(&sess.options, &sess.runtime).join(" "), workspace_dir());
            let words: Vec<&str> = [package.as_str(), profile, grants.as_str(), ws.as_str()].into_iter().chain(cargo_flags.iter().map(String::as_str)).collect();
            crate::selfexe::test_key(&words)
        });
        crate::selfexe::link(&exe, &crate::selfexe::program_name(&cargo_flags, &package), test.as_deref())
    }));
    if let Some(Err(why)) = &own {
        eprintln!("relax run: the program's own executable could not be made ({why}): a spawn of it runs the loader, not the program");
    }
    if let Some(Ok(exe)) = own {
        crate::selfexe::name_process(&exe);
        // the run's command line: this process's, or the one an in-process harness run was given
        let mut pre: Vec<String> = run_line(argv, crate::os::proc::args_bytes()).iter().map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        if let Some(d) = pre.iter().position(|a| a == "--") {
            pre.truncate(d);
        }
        // A test spawning its own binary needs a one-shot child; only this harness watches edits.
        if live_tests {
            let mut words = pre.into_iter();
            pre = Vec::new();
            while let Some(w) = words.next() {
                if w == "--harness-restart" { words.next(); }
                else if w != "--live" && !w.starts_with(crate::test_serve::FLAG) { pre.push(w); }
            }
        }
        pre[0] = exe.display().to_string();
        // the re-run is silent: its stderr is the program's (rustc's binary prints nothing else)
        if pre.len() > 1 && !pre.iter().any(|a| a == "--silent") {
            pre.insert(2, "--silent".to_string());
            // an exec replacing this process (the program exec'ing its own executable) is this
            // session going on, not a re-run: it drops the added flag and stays live
            crate::progenv::set_run_fact("RELAX_SELF_EXEC_SILENT_ADDED", "1");
        }
        // the re-run is this workspace's program wherever the spawn puts its working folder
        // (a test that runs itself in a scratch folder); after the added `--silent`, which an
        // exec finds at index 2 (std process.rs)
        if pre.len() > 1 && !pre.iter().any(|a| a == "--workspace-dir") {
            let ws = workspace_dir();
            let ws = std::path::absolute(&ws).map(|p| p.display().to_string()).unwrap_or(ws);
            let at = if pre.get(2).is_some_and(|a| a == "--silent") { 3 } else { 2 };
            pre.insert(at, ws);
            pre.insert(at, "--workspace-dir".to_string());
        }
        for j in 1..pre.len() {
            if pre[j - 1] == "--units" && !std::path::Path::new(&pre[j]).is_absolute() {
                pre[j] = format!("{}/{}", workspace_dir(), pre[j]);
            }
        }
        // Re-runs made by std::process share the parent's dependency check.
        if (harness || plain_test) && !pre.iter().any(|a| a == "--self-exec") {
            let at = if pre.get(2).is_some_and(|a| a == "--silent") { 3 } else { 2 };
            pre.insert(at, "--self-exec".to_string());
        }
        pre.push("--".to_string());
        // (a launch of the link by another way than std's spawn finds the line there)
        if let Err(why) = crate::selfexe::set_line(&pre) {
            eprintln!("relax run: the program's command line could not be kept beside its executable ({why}): a launch of it by a shell runs the loader");
        }
        crate::progenv::set_run_fact("RELAX_SELF_EXEC", pre.join("\u{1f}"));
        prog_args[0] = exe.display().to_string().into_bytes();
    }
    // started through an integration test's CARGO_BIN_EXE_<bin> (unitgraph.rs writes that wrapper):
    // argv[0] is the path the test started, as cargo's binary's is (clap names a command by it);
    // a spawn of that path runs the wrapper again. Not passed on to the program's own children.
    if let Some(arg0) = std::env::var_os("RELAX_ARG0") {
        prog_args[0] = arg0.into_encoded_bytes();
        unsafe { std::env::remove_var("RELAX_ARG0") };
        // and the native build of the test's run, which the binary compiles and links with: the
        // one its environment names (empty: none), else the one beside its wrapper (a test that
        // cleared its environment, relax issue 157)
        let receipt = std::env::var(unitgraph::BIN_NATIVE_RECEIPT).ok().or_else(|| {
            let bin = crate::selfexe::program_name(&cargo_flags, &package);
            std::fs::read_to_string(unitgraph::bin_native(&crate::dirs::relax_dir(), &bin)).ok()
        });
        if let Some(r) = receipt.filter(|r| !r.is_empty()).and_then(|r| run_dir_receipt("RELAX_BIN_NATIVE_RECEIPT", r, &target_dir)) {
            // and a run of the binary again (it starts its own executable) takes it too
            crate::progenv::set_run_fact("RELAX_RUN_NATIVE", &r);
            let _ = TESTS_NATIVE.set(r);
        }
        unsafe { std::env::remove_var(unitgraph::BIN_NATIVE_RECEIPT) };
    } else if let Some(r) = crate::run_end::run_input("RELAX_RUN_NATIVE").and_then(|r| r.into_string().ok()).filter(|r| !r.is_empty()).and_then(|r| run_dir_receipt("RELAX_RUN_NATIVE", r, &target_dir)) {
        // this program again, of a run that took its native build from its test's run (relax
        // issue 168: it built its own then, without the test's inputs)
        let _ = TESTS_NATIVE.set(r);
    }
    let workspace = workspace_dir();
    // everything this run writes: the workspace's <target>/relax (dirs.rs), made private above
    crate::source_context::set_output_dir(&target_dir);
    // std is the std the program runs on, unless RELAX_STD says otherwise
    if crate::vfs::in_store(&workspace) {
        crate::std_source::select(&workspace, std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/std")));
    }
    checkout_std_env(&workspace);
    let std_dir = crate::std_dir();
    if !silent() {
        verbose!("relax: package {} ({}), std {}", package, if cargo_flags.is_empty() { "default features".to_string() } else { cargo_flags.join(" ") }, std_dir);
    }

    if live_tests && app_dirs().is_empty() {
        if let Ok(dir) = crate::resolve::package_dir(sess, &workspace, &package) { watch_test_package(&dir); }
    }
    let compile_failure = |code, errors: &[String]| {
        if let Some(save) = &test_save {
            let dirs = app_dirs();
            if dirs.is_empty() && matches!(save, crate::reload::host::TestSave::Tree(_)) { return code; }
            crate::harness::live::hold(dirs, save, errors);
        }
        code
    };
    let register_run_exit = |u: &Unit| {
        start_exit_summary();
        *RUN_DIAGNOSTICS.lock().unwrap() = Some(u.tcx.dcx.clone());
        {
            // (once in a process, whatever number of runs it has)
            static AT_EXIT: std::sync::Once = std::sync::Once::new();
            AT_EXIT.call_once(|| makepad_core_util::process_end::at_exit(at_exit));
        }
    };
    // CodeDB must replay expansions with the same body selection as a cold load.
    let lazy_bodies_explicit = std::env::var("RELAX_LAZY_BODIES").ok().as_deref() == Some("1");
    if !check && options.lazy_bodies && (lazy_bodies_explicit || !options.source_eager) {
        crate::parser::LAZY_AUTO.store(true, Ordering::Relaxed);
    }
    let desktop_boot = !legacy && !crate::why::enabled() && unitgraph::test_profile().is_none() && !check && !hosted && !watch && session.is_none() && units_json.is_empty()
        && domain_packages.is_empty() && !options.no_codegen && !runtime.boot_only
        && !crate::vfs::is_virtual(&workspace) && !crate::vfs::recording()
        && !["RELAX_SCRIPT_DEPTH", "RELAX_BUILD_SCRIPT", "RELAX_WASM_EXPORT"].iter().any(|k| std::env::var_os(k).is_some())
        && matches!(crate::cache::mode_from_env(options), Some(crate::cache::Mode::On));
    if precompile && options.allow_c {
        return precompile_failed("--allow-c can run native library initializers and is unavailable for offline installation");
    }
    if precompile && (!desktop_boot || options.check_target != crate::options::CheckTarget::Host || !options.tier1) {
        return precompile_failed("a host checkout with the desktop PoolV2 cache and tiering enabled is required");
    }
    if precompile && !force_precompile {
        let complete = desktop::Candidate::find(&workspace, &package, &cargo_flags, sess, false, None).and_then(|candidate| {
            let Some(boot) = candidate else { return Ok(None) };
            let Some(total) = boot.is_complete_o3().map_err(|e| e.to_string())? else { return Ok(None) };
            if let Err(e) = boot.release_probe() { verbose!("relax pool: {e}"); }
            verbose!("relax precompile: up_to_date=true, {total} bodies, probe {:.1} ms", boot.probe_ms);
            Ok(Some(total))
        });
        match complete {
            Ok(Some(total)) => {
                let workers = runtime.parse_jobs.min(makepad_cpu_budget::cores() as usize).max(1);
                let ms = crate::clock::ms_since_start().round() as u64;
                // up to date: this pass compiled nothing, every body is the cache's
                report_precompile("o3_done", total, total, 0, ms, workers, total);
                if !QUIET.load(Ordering::Relaxed) {
                    eprintln!("makepad precompile: {total}/{total} at O3 (100.0%), up to date in {ms} ms");
                }
                return 0;
            }
            Ok(None) => {}
            Err(e) => verbose!("relax precompile: desktop miss ({e})"),
        }
    }
    if desktop_boot && !precompile {
        let obs = jit::jit_obs();
        obs.set_identity(jit::ObsIdentity { run_id: crate::pack::nonce(), app: package.clone(), target: crate::codegen_id::target_tag(),
            fixture_id: std::env::var("RELAX_FIXTURE_ID").unwrap_or_default(), ..Default::default() });
        if !APP_START.load(Ordering::Acquire) && BOOT_UNITS.lock().unwrap().is_none() {
            match launch_desktop(sess, &workspace, &package, &cargo_flags, &prog_args, register_run_exit) {
                Ok(Some(code)) => return code,
                Ok(None) => {}
                Err(e) => verbose!("relax pool: desktop miss ({e})"),
            }
            crate::tui::linking_cache(false);
        }
        obs.set_boot_path(jit::BootPath::ColdCompile);
    }
    BOOT_CANDIDATE.lock().unwrap().take();
    // A linked launch returned above and never touched the compiler's arena. From here the run compiles.
    let _compiler = crate::zone_alloc::compiler();
    // Opening the progress report or creating the cache can change a
    // package directory. The offline graph starts reading inputs here.
    let resolving = (precompile && BOOT_UNITS.lock().unwrap().is_none()).then(std::time::SystemTime::now);
    let Resolved { units, mut g, order, mut cfgs, live_inputs, mut scripts, pending_script_crates, profile_checks, host_checks, app_roots: resolved_app_roots } = match resolve_package(sess, &workspace, &package, &cargo_flags, &units_json, &target_dir, &std_dir, ResolveFor::Boot { session: session_load || watch, subject: subject.as_deref().filter(|_| harness || plain_test) }, check, unitgraph::test_profile()) {
        Ok(r) => r,
        Err(ResolveError::ProvidedChanged(change)) => return offer_boot_update(&package, change),
        Err(ResolveError::Failed(e)) => {
            if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "resolve")); }
            eprintln!("relax: {e}");
            // a launcher following the start (--report-to) learns why it ended
            report_failed(&e, 1);
            return compile_failure(1, &[e]);
        }
    };
    let mut graph_start = desktop::GraphStart::new(boot_start);
    if let Some(resolving) = resolving {
        for (dir, _, _) in &g.pkg { graph_start.observe_package(dir, resolving); }
    }
    if crate::preload::trace() { eprintln!("boot-trace: package resolved at t={:.1} ms", crate::clock::ms_since_start()); }
    // a test's package binaries where cargo puts them, above its own executable's `deps/`
    if harness || plain_test {
        let mut launchers: Vec<String> = g.env.iter().flatten().filter(|(k, _)| k.starts_with("CARGO_BIN_EXE_")).map(|(_, v)| v.clone()).collect();
        launchers.sort_unstable();
        launchers.dedup();
        let mut prepared: Vec<std::path::PathBuf> = launchers.iter().map(std::path::PathBuf::from).collect();
        prepared.extend(crate::selfexe::add_bins(&launchers));
        // a run of one the test starts builds as this run did (relax-base progenv.rs BUILD_ENV)
        crate::progenv::set_prepared(&prepared);
    }
    // a test process's target (test_subjects): its --subject in a graph of several test targets
    // (test_pkg.rs), else the graph's one (the lib's unit tests); the graph's other targets are
    // loaded with it (one program, one collected image) and never run here
    let subject_ci = if harness || plain_test {
        match &subject {
            Some(path) => match g.bins.iter().copied().find(|&ci| crate::vfs::canonical(&g.crates[ci].src_path) == crate::vfs::canonical(path)) {
                Some(ci) => ci,
                None => {
                    // both spellings, as compared: a mismatch on one OS only (a Windows node) is
                    // read off this line
                    let targets: Vec<String> = g.bins.iter().map(|&ci| crate::vfs::canonical(&g.crates[ci].src_path)).collect();
                    let error = format!("--subject {path}: no test target of {package}'s graph has that source (compared as {}; the graph's targets: {})",
                        crate::vfs::canonical(path), if targets.is_empty() { "none".to_string() } else { targets.join(", ") });
                    eprintln!("relax: {error}");
                    return compile_failure(101, &[error]);
                }
            },
            None if g.bins.len() > 1 => {
                eprintln!("relax: {package}'s test graph has {} targets: name the one to run with --subject <its source path> (`{tool} test` runs each)", g.bins.len(), tool = crate::tool_name());
                return 2;
            }
            None => g.root,
        }
    } else {
        g.root
    };
    let program_dir = (harness || plain_test).then(|| g.pkg[subject_ci].0.clone()).filter(|d| !crate::vfs::in_store(d)).map(|d| crate::vfs::on_disk(&d).into_owned());
    let mut also_graph = Vec::new();
    for name in &also {
        // The original units distinguish target libs from host-only deps, even after substitution.
        let crates: Vec<usize> = g.crates.iter().enumerate().filter_map(|(ci, c)| {
            if g.pkg[ci].1 != *name || c.proc_macro || c.bin { return None; }
            units.units.iter().zip(&g.raw).any(|(u, raw)| {
                !u.host && u.kind.iter().any(|k| matches!(k.as_str(), "lib" | "rlib" | "dylib"))
                    && raw.pkg == g.pkg[ci] && raw.name == crate::crates::base_crate_name(&c.name)
            }).then_some(ci)
        }).collect();
        if crates.is_empty() {
            eprintln!("relax check: --also {name}: not in {package}'s build");
            return 2;
        }
        also_graph.extend(crates);
    }
    // (the crates checked beside the app's load with them: tiered_order, tier 3)
    let base_order = if also_graph.is_empty() { order } else { tiered_order(&order, &graph_deps(&g), load_tiers(&g, &resolved_app_roots, &also_graph)) };
    // A one-shot app check's loads. Its first keeps the unchanged checked crates from the
    // collected image when the verdict store is warm (check_reuse::store_warm_for_env): a crate
    // whose verdict is reused runs no lint, so nothing reads the import and macro uses only a load
    // records. A kept crate whose verdict turns out not to be reused (a late input one of its
    // bodies reads changed, its last check failed) has no such uses: the load starts again and
    // loads `load_again` (name, root) again too (`pass` 1), and should another kept crate miss
    // then, every checked crate (`pass` 2, the load of a cold store). No lint runs over a crate
    // whose load did not record its uses. Every pass starts from `base_order`, with nothing of
    // the pass before it: the package is resolved once, above.
    let mut pass = 0u8;
    let mut load_again: Vec<(String, String)> = Vec::new();
    let (mut prog, core, order, crate_of, _front_images, _cold_front, early, early_next, restored_crates, collected_restored, collected_suffix, mut collected_tcx, collected_definitions,
        verification_graph, front_why, watch_load_errors, root_dir, root, max_err, checked, mut reuse, parsed_crates, pending_digests, mem_g) = loop {
        let streaming = scripts.is_some();
        let order = base_order.clone();
        let mem_g = crate::memstat::tag(crate::memstat::Tag::Load);
        // ---- load + parse + collect items, crate by crate in dependency order
        let t = Instant::now();
        if crate::preload::trace() { eprintln!("boot-trace: load starts at t={:.1} ms", crate::clock::ms_since_start()); }
        let load_profile = crate::load_profile::span(sess.runtime.profile, "load-parse", "main");
        let mut prog = crate::program::Program::new(sess);
        if sess.runtime.parse_verify { let _ = crate::preload::VERIFY.set(crate::front::verify_file); }
        let script_failure = |e: String| {
            if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "resolve")); }
            eprintln!("relax: {e}");
            report_failed(&e, 1);
            compile_failure(1, &[e])
        };
        let config = crate::crates::config_env();
        let envs = match g.crate_envs(&cfgs, &config) {
            Ok(envs) => envs,
            Err(e) => return script_failure(e),
        };
        let (legacy, ambiguous) = legacy_boot_env(&g, &envs, if streaming { &pending_script_crates } else { &[] });
        prog.std_simd = crate::std_simd_wanted(g.crates.iter().map(|c| c.src_path.as_str()));
        // the program's checks are its root crate's (its profile's, above): std is compiled for them
        prog.std_overflow_checks = cfgs.get(subject_ci).is_some_and(|c| c.holds("overflow_checks"));
        let std = crate::std_pre_crates(sess, prog.std_simd, prog.std_overflow_checks);
        let std_count = std.len();
        let (mut pre, mut pre_index) = boot_crate_recipe(std, &g.crates, &cfgs, &order);
        // Program::ahead and replay still have a single slot per (name, root, test).
        // Refuse an ambiguous recipe before any crate can claim another node's slot.
        let mut keys = std::collections::HashSet::with_capacity(pre.len());
        for c in &pre {
            if !keys.insert(c.key()) {
                return script_failure(format!("ambiguous preload key for crate `{}`", c.name));
            }
        }
        // A name-only late-input ledger cannot establish which of two environments
        // supplied a value. Load sources without reading or writing those images.
        let front_images = if ambiguous { None } else {
            match crate::cache::FrontImages::try_open(options) {
                Ok(images) => images,
                Err(e) => {
                    // Runs report the refusal when opening the code cache. A check
                    // may never get that far, or have any front records to write.
                    if check && pass == 0 { cache_unavailable(&e); }
                    None
                }
            }
        };
        if check && pass == 0 && front_images.is_some() {
            if let Some(mode) = crate::cache::mode_from_env(options) {
                verbose!("relax cache: {:?}, front images", mode);
            }
        }
        // `makepad check` of an app or `--root-only` target (not a watch, selftest, or workspace
        // check): the checked crates load again, every crate before them comes from the collected
        // image as a run's does -- their resolution and expansion record what the check's lints
        // read (import and macro uses). The others parse every crate.
        let check_restore = check && !watch && !selftest && !workspace_check;
        // Each test process needs fresh import and macro uses for its subject. Keep all targets
        // last so the processes share one load order and collected prefix. A warm one-shot run
        // can take the other targets from their crate images after that (prepare_test_suffix).
        // A check over a warm verdict store keeps the unchanged checked crates too (the retry loop):
        // it loads again only the ones an earlier pass kept without a verdict to reuse.
        let mut conditional = false;
        if check_restore || test_lints {
            let mut roots = std::collections::HashSet::from([crate::vfs::normalize_path(&g.crates[subject_ci].src_path)]);
            // (a check of a package with several bins checks each of them: app_roots below)
            if !root_only {
                roots.extend(g.bins.iter().map(|&ci| crate::vfs::normalize_path(&g.crates[ci].src_path)));
            }
            if check_restore {
                if !root_only {
                    roots.extend(resolved_app_roots.iter().cloned());
                    let own_dir = &g.pkg[g.root].0;
                    roots.extend((0..g.crates.len()).filter(|&c| g.pkg[c].0 == *own_dir).map(|c| crate::vfs::normalize_path(&g.crates[c].src_path)));
                }
                // These crates' lints need fresh import and macro uses too.
                roots.extend(also_graph.iter().map(|&c| crate::vfs::normalize_path(&g.crates[c].src_path)));
            }
            let checked: Vec<(String, String)> = pre.iter().filter(|c| roots.contains(&crate::vfs::normalize_path(&c.root))).map(|c| (c.name.clone(), c.root.clone())).collect();
            // (a warm session reuses no verdict: its checked crates always load again, for their uses)
            if !streaming && check_restore && !session_load && pass < 2 && boundary.is_none() && crate::check::reuse_allowed(options)
                && crate::cache::mode_from_env(options).is_some_and(|m| m != crate::cache::Mode::Verify) {
                conditional = pass != 0 || {
                    let set = crate::check_reuse::pre_set(&pre[pre_index[subject_ci]], pre.iter().filter(|c| roots.contains(&crate::vfs::normalize_path(&c.root))));
                    crate::check_reuse::store_warm_for_env(&crate::dirs::relax_dir().join("cache"), set, crate::check_reuse::env_key(&prog))
                };
            }
            if let Some(images) = front_images.as_ref() { images.reload_crates(if conditional { load_again.clone() } else { checked.clone() }); }
        }
        // the load order the stored image was recorded in, with the changed crates and their
        // dependents last (FrontImages::load_order): the restore keeps every crate before them
        let order = match front_images.as_ref().filter(|_| !check || check_restore).and_then(|images| {
            if streaming { images.cold_reload_order(&pre, std_count) } else { images.load_order(&pre, std_count) }
        }) {
            Some(perm) => match crate::preload::reorder(&pre, &perm) {
                Some(reordered) => {
                    let order: Vec<usize> = perm[std_count..].iter().map(|&k| order[k - std_count]).collect();
                    for (k, &ci) in order.iter().enumerate() { pre_index[ci] = std_count + k; }
                    pre = reordered;
                    order
                }
                None => order,
            },
            None => order,
        };
        // a one-shot check whose load's graph certificate is current, as a check of the same command
        // line found it that printed only stored verdicts: what that check printed, with no load
        // (check_reuse.rs Early). Otherwise the certificate is validated for the load here.
        // (a pass that starts again found no current record at its first load)
        let early = if !streaming && pass == 0 && check && crate::check::audit_dir().is_none() && !watch && session.is_none() && !selftest && boundary.is_none() && crate::check::reuse_allowed(options) {
            front_images.as_ref().and_then(|images| crate::check_reuse::Early::open(&prog, images, &pre, crate::check_reuse::graph_key(&g), args))
        } else { None };
        if let Some(code) = early.as_ref().and_then(|e| e.replay(&envs)) {
            phase("early check record", t);
            // (a graph store the last check's load replaced: that check held it open to its end)
            if front_recordable() && crate::cache::mode_from_env(options) == Some(crate::cache::Mode::On) {
                crate::cache::retire_idle_graphs(&crate::dirs::relax_dir().join("cache"));
            }
            crate::relaxed::finish_check();
            return code;
        }
        // a check that checks some crates (cold, after an edit) and stores the verdicts of all of them
        // stores its output as the early record of the next check too, under the certificate of the
        // graph its load writes (record_early): the next check of the same inputs needs no load
        let record_next = !ambiguous && check && !watch && session.is_none() && !selftest && boundary.is_none() && crate::check::reuse_allowed(options);
        let mut early_next = (!streaming && record_next)
            .then(|| (pre.clone(), crate::check_reuse::graph_key(&g)));
        let tp = Instant::now();
        let root_dir = crate::unitgraph::manifest_dir_of(&g.crates[g.root].src_path);
        // the one app-crate rule (borrowck::event): check, serve and run share it
        let mut app_roots = resolved_app_roots.clone();
        // a check of a package with several bins checks each of them
        app_roots.extend(g.bins.iter().map(|&b| crate::vfs::normalize_path(&g.crates[b].src_path)));
        // a check of a package checks its lib too, wherever the package lives: the root of a package
        // with bins is a bin, and a lib under libs/ is no app crate of its own
        if check {
            let own_dir = &g.pkg[g.root].0;
            app_roots.extend((0..g.crates.len()).filter(|&c| g.pkg[c].0 == *own_dir).map(|c| crate::vfs::normalize_path(&g.crates[c].src_path)));
        }
        // A resolved app root may also be one of the explicitly selected targets.
        app_roots.sort_unstable();
        app_roots.dedup();
        if crate::borrowck::lazy::gandalf_enabled(options) {
            verbose!("relax: gandalf app scope ({} crates): {}", app_roots.len(), app_roots.join(" "));
        }
        crate::borrowck::event::set_app_scope(app_roots);
        // `makepad check` and `makepad test`'s up-front check borrow-check crates outside the app
        // scope (a package under libs/): they keep their user-written types
        if check || harness || plain_test { crate::borrowck::event::set_check_scope(); }
        if !streaming && legacy_stores() { jit::settle_rebuild::remember_boot(&pre); }
        prog.record_front = front_images.is_some();
        prog.front_sink = front_images.as_ref().and_then(|images| images.sink());
        if front_images.is_none() && (crate::preload::trace() || crate::memstat::enabled()) {
            verbose!("relax front: 0 crates from crate images (0 files, no parse), {} crates parsed", pre.len());
        }
        if crate::preload::trace() { eprintln!("boot-trace: front images open, restore starts at t={:.1} ms", crate::clock::ms_since_start()); }
        let verify_collected = std::env::var("RELAX_COLLECTED_VERIFY").is_ok_and(|v| v == "1");
        let mut verification_graph = None;
        let mut collected_tcx = None;
        let mut collected_definitions = None;
        let mut restored = match &front_images {
            _ if streaming => Err("cold build-script streaming".to_owned()),
            _ if check && !check_restore => Err("a check of these crates parses them all".to_string()),
            Some(images) => match warm_front(images, sess, &pre, check_restore) {
                // nothing changed since the last load's graph, which the image was not recorded of
                // (a check that restored a prefix writes its graph alone): the image's crates before
                // the first one it holds in an older version, as a check that loads the checked
                // crates again restores them. A run after such a check too: it loaded every crate
                // again (a cold load of a large app) although only the edited ones had moved on.
                Err(why) if !verify_collected && why.starts_with(crate::cache::GRAPH_MOVED_ON) => {
                    images.restore_by_records();
                    warm_front(images, sess, &pre, check_restore)
                }
                restored => restored,
            },
            None => Err("this run keeps no front images".to_string()),
        };
        // A collected image deliberately stores no environment. Bind the live graph both to
        // its restored prefix (also in verify mode) and to the recipe for any suffix preload.
        let bind = |p: &mut crate::program::Program| {
            for &ci in &order { p.set_crate_env(pre[pre_index[ci]].key(), envs[ci].clone()); }
        };
        if let Ok((saved, _, _)) = &mut restored {
            bind(saved);
            if order.iter().any(|&ci| saved.crates.get(pre_index[ci]).is_some_and(|c| c.node() != Some(envs[ci].node()))) {
                restored = Err("collected graph has different crate nodes".to_string());
            }
        }
        if verify_collected || restored.is_err() { bind(&mut prog); }
        // why the front image did not restore (the cold start's line names it)
        let front_why = restored.as_ref().err().cloned();
        let restored = if verify_collected {
            // (why there is none: the check that refused it, said on every run)
            let why = match &restored {
                Ok((p, _, _)) if p.crates.len() == pre.len() => None,
                Ok((p, _, _)) => Some(format!("{} of its {} crates are current", p.crates.len(), pre.len())),
                Err(why) => Some(why.clone()),
            };
            if let Some(why) = why {
                eprintln!("relax collected: verification requires a current complete image (not restored: {why}); run once without RELAX_COLLECTED_VERIFY first");
                return 1;
            }
            verification_graph = restored.ok();
            if let Some((saved, _, _)) = &verification_graph { prog.seed_collected_symbols(saved); }
            None
        } else { restored.ok() };
        let restored_crates = restored.as_ref().map_or(0, |(p, _, _)| p.crates.len());
        // std came from the collected image, so this load makes no std parses for the proc-macro
        // world: it parses its own instead of waiting for them (share_std_begin at the graph's
        // registration; load_std_crates_with ends the sharing only when it runs). An app-edit
        // relaunch built the world for the suffix's derives and waited 10 s for every std file.
        if restored_crates != 0 { crate::program::share_std_end(); }
        let collected_restored = restored_crates == pre.len();
        // A stale loader is found before a cold load's parse and link it could not use (the check
        // began in resolve_package and takes tens of ms). A warm restore loads nothing more: its
        // check runs beside the restore, and its verdicts are answered where the unit binds
        // (`finish_sources` again, below: the same verdict).
        if !collected_restored {
            if let Err(crate::provided::SourceCheckError::Changed(change)) = crate::provided::finish_sources() {
                return offer_boot_update(&package, change);
            }
        }
        // a check records the collected image again when nothing restored from it, when its load
        // order is a new one (FrontImages::load_order moved the changed crates last), or when the
        // image holds an older version of a crate whose record is current (the restore stopped
        // before the first crate that changed). Not for the crates that changed now: an edit of the
        // same crate again restores the same prefix, and the image was written whole (seconds, a
        // gigabyte) at every one.
        if check_restore {
            let records = front_images.as_ref().is_some_and(|images| restored_crates == 0 || images.last_load_reordered() || restored_crates < images.clean_prefix());
            CHECK_RECORDS_COLLECTED.store(records, Ordering::Relaxed);
        }
        // a load that parses crates expands their macros: the proc-macro world starts building on
        // its own thread now. A warm restore of the whole program expands nothing: no world (the
        // first live edit that expands builds it).
        if !streaming && !collected_restored {
            if let Err(e) = crate::macro_reg::prewarm(sess) {
                if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "macro")); }
                eprintln!("relax: {e}");
                return compile_failure(1, &[e]);
            }
        }
        // the whole program came from the collected store: it holds this program already. So it does
        // for a test whose subject loaded again for its lints (test_lints) while every crate before
        // it restored, of the graph its image was recorded of (FrontImages::reload_current): what
        // loaded again is what the image holds. The exit encoded and summed the image again (0.5 s of
        // a 7.2 s warm scenario test of a large app) and rewrote it whole (1.3 GB) when the run's interner had grown.
        let image_current = collected_restored || test_lints && restored_crates != 0
            && front_images.as_ref().is_some_and(|images| {
                let only = (!live_tests && subject.is_some() && g.bins.len() > 1).then_some(pre_index[subject_ci]);
                images.prepare_test_suffix(&pre, restored_crates, only)
            });
        COLLECTED_CURRENT.store(image_current, Ordering::Relaxed);
        COLLECTED_RESTORED.store(collected_restored, Ordering::Relaxed);
        if test_lints && crate::preload::trace() {
            eprintln!("relax collected: test boot restored {restored_crates}/{} crates, current={image_current}", pre.len());
        }
        let collected_suffix = restored.as_ref().filter(|_| !collected_restored)
            .map(|(p, _, _)| (p.defs.len(), p.imports.len()));
        let mut parsed_crates: Vec<u32> = Vec::new();
        let mut crate_of = vec![u32::MAX; g.crates.len()];
        let mut load_errors = 0;
        let mut watch_load_errors = Vec::new();
        let core;
        if let Some((restored_prog, restored_tcx, definitions)) = restored {
            if collected_restored { jit::settle_rebuild::remember_restored(&restored_prog, &restored_tcx); }
            prog = restored_prog;
            for &ci in &order { if pre_index[ci] < restored_crates { crate_of[ci] = pre_index[ci] as u32; } }
            collected_tcx = Some(restored_tcx);
            collected_definitions = definitions;
        }
        let mut cold_front = crate::cache::ColdFront::after_restore(collected_definitions.as_ref());
        if collected_restored {
            core = prog.prelude_crate.expect("collected graph prelude");
        } else {
            let images = front_images.as_ref().map(|x| x as &dyn crate::crate_image::CrateImages);
            let bounded = crate::cache::ColdFront::enabled(options) && mem_budget_mode();
            let mut stream_pool = None;
            let mut final_pre = if let Some(stream) = &scripts {
                let nodes = pending_nodes(&g, &order, &pending_script_crates, &profile_checks);
                let mut pending = vec![false; pre.len()];
                for &ci in &order { pending[pre_index[ci]] = nodes[ci].is_some(); }
                let pool = prog.preload_images_streaming(pre.clone(), pending, images, bounded);
                stream_pool = Some(pool.clone());
                let failed = std::sync::Arc::downgrade(&pool);
                let macros = pool.clone();
                let session = sess.clone();
                let slots = pre_index.clone();
                let config = config.clone();
                stream.set_callbacks(std::sync::Arc::new(move |ci, delta| {
                    let result = script_completed(&nodes, ci, delta, |k, node, cfgs, vars| {
                        if legacy[k] && node.delta.get().is_some() { crate::crates::set_crate_env(&node.unit.name, vars.clone()); }
                        let cfg = build_crate_cfg(&session, &node.unit.features, &cfgs, node.checks);
                        unlock_node(&pool, &slots, k, &node.unit, cfg, &vars, &config)
                    });
                    if let Err(e) = result { pool.fail_external(&e); }
                }), Some(Box::new(move |r| macros.macro_closure_done(r))), std::sync::Arc::new(move |e| if let Some(pool) = failed.upgrade() { pool.fail_external(e); }));
                Some(pre)
            } else {
                // (a reordered load's base graph: the restore's)
                let recipe = crate::crate_image::GraphRecipe { base: prog.front_graph.as_ref().and_then(|r| r.base), ..crate::crate_image::GraphRecipe::new(&pre) };
                let replay = (restored_crates != 0).then(|| pre.clone());
                let mut remaining: Vec<_> = pre.into_iter().skip(restored_crates).collect();
                for c in &mut remaining {
                    c.image_deps = c.image_deps.iter().filter_map(|d| d.checked_sub(restored_crates)).collect();
                }
                // A partial restore has already checked selection against the complete
                // graph. Continue that plan and its contexts, not a new suffix closure.
                let plan = prog.demand_plan.take();
                prog.preload_images_bounded(remaining, images, bounded, plan);
                if let Some(replay) = replay {
                    prog.front_graph = Some(recipe);
                    // Replay uses the full graph, not the suffix's rebased image indices.
                    prog.load_recipe = replay;
                }
                None
            };
            let (loaded_core, std_deps) = if restored_crates == 0 {
                match crate::load_std_crates_with(sess, &mut prog, |p, k| cold_front.loaded(p, k)) {
                    Ok(x) => x,
                    Err(e) => {
                        if let Some(error) = scripts.as_ref().and_then(unitgraph::ScriptStream::error) { return script_failure(error); }
                        if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "parse")); }
                        // (Relax's own std: no save of the program's sources fixes it, so no hold)
                        eprintln!("relax: std: {}", e); return 1;
                    }
                }
            } else {
                (prog.prelude_crate.expect("collected graph prelude"),
                    (0..std_count).map(|k| (prog.crates[k].name, k as u32)).collect())
            };
            if let Some(stream) = &scripts {
                if let Err(e) = stream.wait_macro_closure() { return script_failure(e); }
            }
            core = loaded_core;
            crate::tui::LOAD_TOTAL.store(order.len() as u32, Ordering::Relaxed);
            for (done, &ci) in order.iter().enumerate() {
                crate::run_state::progress(None, crate::run_state::Phase::Parse, Some(done as u64), Some(order.len() as u64), &g.crates[ci].name);
                report_prep("load", done as u64, order.len() as u64);
                crate::tui::LOAD_DONE.fetch_add(1, Ordering::Relaxed);
                if pre_index[ci] < restored_crates { continue; }
                if let Some(stream) = scripts.as_ref().filter(|_| pending_script_crates[ci]) {
                    if let Err(e) = stream.wait_crate(&mut g, ci) { return script_failure(e); }
                    cfgs[ci] = build_crate_cfg(sess, &g.crates[ci].features, &g.cfgs[ci], profile_checks[ci]);
                    let slot = pre_index[ci];
                    let c = &mut final_pre.as_mut().unwrap()[slot];
                    let old_key = c.key();
                    c.cfg = cfgs[ci].clone();
                    if old_key != c.key() && !keys.insert(c.key()) {
                        return script_failure(format!("ambiguous streamed preload key for crate `{}`", c.name));
                    }
                    prog.update_preload_key(slot as u32, old_key, c.key());
                }
                let c = &g.crates[ci];
                if let Some(pool) = &stream_pool {
                    // wait_crate is signalled before the completion callback runs. The loader
                    // takes the env before waiting for a scan, so help publish it if we won
                    // that race. Its dependencies have all loaded. Pool publication is idempotent.
                    let slot = pre_index[ci];
                    if pool.crate_env(slot).is_none() {
                        if let Err(e) = unlock_node(pool, &pre_index, ci, c, cfgs[ci].clone(), &g.env[ci], &config) {
                            return script_failure(e);
                        }
                    }
                    let env = pool.crate_env(slot).unwrap();
                    if env.node() != envs[ci].node() {
                        prog.set_crate_env(final_pre.as_ref().unwrap()[slot].key(), env);
                    }
                }
                crate::tui::crate_begin(&c.name);
                let mut deps = std_deps.clone();
                for (d, n) in &c.deps {
                    if crate_of[*d] != u32::MAX {
                        deps.push((prog.syms.intern(n), crate_of[*d]));
                    }
                }
                match prog.load_crate_deferred(&c.name, &c.src_path, c.edition, cfgs[ci].clone(), deps) {
                    Ok(kk) => {
                        // parsed now, not taken from a crate image whose record is current (before
                        // ColdFront::finish marks the crates it queued a record for)
                        if !prog.front_restored.get(kk as usize).copied().unwrap_or(false) || prog.front_ahead.get(kk as usize).is_some_and(|a| !a.is_empty()) {
                            parsed_crates.push(kk);
                        }
                        prog.crates[kk as usize].proc_macro = c.proc_macro;
                        prog.crates[kk as usize].is_bin = c.bin;
                        prog.crates[kk as usize].harness = c.harness;
                        crate_of[ci] = kk;
                        cold_front.loaded(&mut prog, kk);
                        if crate::preload::trace() {
                            // one line per crate loaded: what its files hold, and the process after it
                            let (mut nf, mut src, mut ext, mut toks) = (0usize, 0usize, 0usize, 0usize);
                            for (fi, f) in prog.files.iter().enumerate() {
                                if prog.file_crate.get(fi).copied() == Some(kk) { nf += 1; src += f.src_len as usize; ext += f.src.len() - f.src_len as usize; toks += f.toks.len(); }
                            }
                            eprintln!("boot-trace-loaded: {} files={} src={}KB expansion={}KB toks={}k rss={}MB live={}MB t={:.0}ms", c.name, nf, src >> 10, ext >> 10, toks >> 10,
                                crate::memstat::resident() >> 20, crate::memstat::live_total() >> 20, crate::clock::ms_since_start());
                        }
                        crate::boot_stats::FILES_PARSED.store(prog.files.len() as u32, Ordering::Relaxed);
                        crate::boot_stats::LINES_PARSED.store(prog.lines_loaded as u64, Ordering::Relaxed);

                    }
                    Err(e) => {
                        if let Some(error) = scripts.as_ref().and_then(unitgraph::ScriptStream::error) { return script_failure(error); }
                        if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "parse")); }
                        if watch || session_load {
                            // A syntax error at startup must still leave an editable session. The
                            // loader has already allocated this crate's root module. Give an
                            // unparsed root an empty AST until its first valid editor version.
                            let krate = prog.crates.len() as u32 - 1;
                            crate_of[ci] = krate;
                            let module = prog.crates[krate as usize].root_mod;
                            if !prog.file_paths.iter().any(|p| crate::vfs::normalize_path(p) == crate::vfs::normalize_path(&c.src_path)) {
                                if let Ok(pf) = crate::parser::parse_owned(sess, Vec::new(), c.edition) {
                                    if let Ok(file) = prog.add_generated_file(&c.src_path, pf, krate, module) {
                                        prog.set_mod_file(module, file);
                                        let d = prog.mods[module as usize].def;
                                        prog.set_def_file(d, file);
                                    }
                                }
                            }
                            let d = crate::diag::from_legacy(&e, "parse");
                            watch_load_errors.push(crate::diag::record(e.clone(), d));
                        } else if crate::diag::enabled() { crate::diag::emit(&crate::diag::from_legacy(&e, "parse")); }
                        eprintln!("relax: load error {}: {}", c.name, e);
                        // (a held live test reports them; `--watch` recorded them above)
                        if live_tests && !watch { watch_load_errors.push(format!("{}: {e}", c.name)); }
                        load_errors += 1;
                    }
                }
            }
            if let Some(stream) = scripts.take() {
                if let Err(e) = stream.finish(&mut g) { return script_failure(e); }
                drop(stream_pool);
                crate::macro_reg::set_build_outputs(sess, &g.crates, &g.cfgs, &g.env, &host_checks);
                if prog.std_overflow_checks != cfgs[subject_ci].holds("overflow_checks") {
                    // A script explicitly configured the target's overflow checks.
                    // Reload std with its final cfg before recording a graph.
                    continue;
                }
                let pre = final_pre.take().unwrap();
                if legacy_stores() { jit::settle_rebuild::remember_boot(&pre); }
                if record_next { early_next = Some((pre.clone(), crate::check_reuse::graph_key(&g))); }
                prog.finalize_streaming_recipe(pre);
            }
            if options.verbose {
                if let Some(recipe) = &prog.front_graph {
                    verbose!("relax front: recipe {:032x}, set {:032x}, build scripts {}", recipe.identity, recipe.set,
                        if streaming { "streamed" } else { "synchronous" });
                }
            }
            if load_errors == 0 { cold_front.finish(&mut prog); }
            cold_front.report(&prog);
            if load_errors == 0 {
                // All preload workers have joined. Each crate now owns its lowering
                // context exclusively; retain its source identities and validation ledger,
                // not the compiler's already-consumed lowering intermediates.
                // A context still shared (another owner kept a clone) keeps its state.
                let _release = crate::load_profile::span(sess.runtime.profile, "front-context-release", "main");
                for c in &mut prog.crates {
                    if let Some(cx) = std::sync::Arc::get_mut(&mut c.context) { cx.finish_load(); }
                }
            }
        }
        if precompile {
            let t = Instant::now();
            if let Err(e) = crate::front::spill_precompile_files(&mut prog, &crate::dirs::cache_dir()) {
                eprintln!("relax precompile: retaining parsed files in memory: {e}");
            }
            phase("pageable parse", t);
        }
        let preload_ms = tp.elapsed().as_secs_f64() * 1e3;
        prog.prelude_crate = Some(core);
        let lines = prog.lines_loaded;
        let again = crate::program::PARSE_AGAIN.load(std::sync::atomic::Ordering::Relaxed);
        let again = if again > 0 { format!(", {} parsed again", again) } else { String::new() };
        crate::tui::crate_end();
        phase(&format!("load+parse ({} crates, {} files, {}k lines{})", g.crates.len(), prog.files.len(), lines / 1000, again), t);
        drop(load_profile);
        if sess.runtime.profile { crate::load_profile::flush(); }
        if crate::preload::trace() {
            let ext: usize = prog.files.iter().map(|f| f.src.len() - f.src_len as usize).sum();
            let toks: usize = prog.files.iter().map(|f| f.toks.len()).sum();
            eprintln!("boot-trace: expansion text {} KB, tokens {}k", ext >> 10, toks >> 10);
        }
        let tf = Instant::now();
        crate::pmhost::flush_cache();
        if crate::preload::trace() {
            eprintln!("boot-trace: proc-macro world cache flush {:.1} ms; {}", tf.elapsed().as_secs_f64() * 1e3, crate::pmhost::cache_line());
        }
        // the program's files are loaded: the macro world goes (hot reload or a run-time module
        // builds it again from its disk cache). A live test session whose own crates can reach a
        // hosted macro keeps a world that exists: the reload of an edited file of theirs runs those
        // macros again, and the first edit would build the world again (CPU several times a later
        // edit's; relax issues 144 and 223). It reads the registered graph, the same however the load
        // went: a load that restored those crates ran no hosted macro of theirs. No world: nothing to
        // keep, and none is built for it. The session holds it from then on either way.
        let keep_world = (live_tests || session_load) && crate_of[subject_ci] != u32::MAX && {
            let own: Vec<&str> = crate::check::workspace_crates(&prog, crate_of[subject_ci]).into_iter().map(|k| prog.syms.str(prog.crates[k as usize].name)).collect();
            crate::macro_reg::hosted_reachable(&own)
        };
        if keep_world && crate::preload::trace() && crate::pmhost::world_alive() {
            eprintln!("boot-trace: macro world kept: the live session's own crates can reach hosted macros");
        }
        let pm0 = crate::memstat::live_of(crate::memstat::Tag::PmHost);
        let freed = !keep_world && crate::pmhost::free_world();
        crate::native_macros::report(sess.runtime.profile);
        if crate::preload::trace() && crate::memstat::enabled() {
            eprintln!("boot-trace: pmhost heap {} KB before the free, {} KB after", pm0 >> 10, crate::memstat::live_of(crate::memstat::Tag::PmHost) >> 10);
        }
        // (freed or not: the loader's worker threads have finished, and glibc keeps what they freed in
        // their own arenas, where the compile threads cannot reuse it)
        let _ = freed;
        {
            // its heap goes back to the system (freed chunks otherwise stay resident, scattered
            // between the program's allocations: ~70 MB on counter), off the boot path
            let trace = crate::preload::trace();
            { let _k = crate::zone_alloc::kept();
            let _ = crate::run_threads::spawn("run-trim", move || {
                let (r0, t) = (if trace { crate::memstat::resident() } else { 0 }, Instant::now());
                crate::memstat::trim();
                if trace {
                    eprintln!("boot-trace: macro world heap trimmed: rss {} -> {} MB in {:.1} ms", r0 >> 20, crate::memstat::resident() >> 20, t.elapsed().as_secs_f64() * 1e3);
                }
            });
            }
        }
        if crate::preload::trace() {
            eprintln!("boot-trace: preload (scan) {:.1} ms; loader waited {:.1} ms for parses; parse cpu {:.1} ms; publish (under the pool lock) {:.1} ms", preload_ms, crate::preload::WAIT_NS.load(Ordering::Relaxed) as f64 / 1e6, crate::preload::PARSE_NS.load(Ordering::Relaxed) as f64 / 1e6, crate::preload::PUBLISH_NS.load(Ordering::Relaxed) as f64 / 1e6);
            eprintln!("boot-trace: macro scopes {:.1} ms; relaxed settings {:.1} ms", crate::macros::SCOPE_NS.load(Ordering::Relaxed) as f64 / 1e6, crate::relaxed::FEATURES_NS.load(Ordering::Relaxed) as f64 / 1e6);
            let ph: Vec<f64> = crate::preload::PHASE_NS.iter().map(|x| x.load(Ordering::Relaxed) as f64 / 1e6).collect();
            eprintln!("boot-trace: parse cpu split: fn bodies {:.0} ms, derives {:.0} ms, macro_rules transcription {:.0} ms, format family {:.0} ms, other built-in / hosted fn-like macros {:.0} ms", ph[0], ph[1], ph[2], ph[3], ph[4]);
            let hs = crate::macro_reg::stats();
            if hs.calls + hs.failed > 0 {
                eprintln!("boot-trace: proc-macro host: world {:.1} ms (built on its own thread), {} expansions {:.1} ms wall summed (JIT compile {} fns {:.1} ms CPU, encode {:.1} ms, decode {:.1} ms), {} failed", hs.world_ns as f64 / 1e6, hs.calls, hs.call_ns as f64 / 1e6, hs.compiled, hs.compile_ns as f64 / 1e6, hs.encode_ns as f64 / 1e6, hs.decode_ns as f64 / 1e6, hs.failed);
                let ph: Vec<f64> = crate::pmhost::PH.iter().map(|x| x.load(Ordering::Relaxed) as f64 / 1e6).collect();
                eprintln!("boot-trace: proc-macro host phases (summed): lookup {:.1} ms, call {:.1} ms, stats {:.1} ms", ph[0], ph[1], ph[2]);
                let tl = crate::pmhost::timeline();
                eprintln!("boot-trace: proc-macro host timeline: world build started t={:.0} ms, ready t={:.0} ms; first expansion asked t={:.0} ms; waits for the world {} ({:.0} ms summed); first call returned t={:.0} ms", tl[0], tl[1], tl[2], tl[4] as u64, tl[5], tl[3]);
            }
            let mut v = crate::preload::BY_NAME.lock().unwrap().clone();
            v.sort_unstable_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
            for e in v.iter().take(12) {
                eprintln!("boot-trace:   {}! {} calls {:.1} ms", e.0, e.1, e.2 as f64 / 1e6);
            }
        }
        if load_errors > 0 && !watch && !session_load {
            report_derive_failures();
            // the load errors end the run before `main` (a test program's before its tests): say so,
            // or the exit reads as the program's own
            let crates = if load_errors == 1 { "1 crate".to_string() } else { format!("{load_errors} crates") };
            if harness || plain_test {
                eprintln!("relax: {crates} did not load (the load errors above), so the tests do not run");
                // its other targets (test_pkg.rs) would end the same way
                return compile_failure(makepad_remote::hot::LOAD_ERROR_EXIT, &watch_load_errors);
            }
            eprintln!("relax: {crates} did not load (the load errors above), so the run stops before `main`; `--watch` runs it anyway");
            return 1;
        }
        let root = crate_of[subject_ci];
        if root == u32::MAX {
            report_derive_failures();
            eprintln!("relax: the package root did not load");
            return compile_failure(1, &["the package root did not load".into()]);
        }
        // Collected-image loading can reorder crates; use the loader's final mapping.
        let also: Vec<u32> = also_graph.iter().map(|&ci| crate_of[ci]).collect();

        drop(mem_g);
        let mem_g = crate::memstat::tag(crate::memstat::Tag::Resolve);
        let pending_digests = if desktop_boot && makepad_cpu_budget::cores() > 1
            && crate::cache::PoolBackendMode::of(&prog) == crate::cache::PoolBackendMode::PoolV2 {
            crate::cache::PendingDigests::start(&prog)
        } else { None };
        // ---- resolve
        let t = Instant::now();
        if let Some((first, imports)) = collected_suffix { prog.resolve_imports_added(imports, first); }
        else if !collected_restored { prog.resolve_imports(); }
        if runtime.lazy_verify {
            if let Err(error) = prog.verify_lazy(crate::front::verify_file) {
                report_derive_failures();
                eprintln!("{error}");
                return 1;
            }
        }
        phase("resolve", t);
        // C0 (relax-cache.md): crate fingerprints + codegen identity, computed and reported only
        if std::env::var_os("RELAX_CACHE_FP").is_some() {
            crate::stable::report_fingerprints(&prog, crate::codegen_id::id());
            if !precompile && std::env::var("RELAX_CACHE_FP").is_ok_and(|v| v == "features") {
                report_derive_failures();
                return 0;
            }
        }
        let max_err: usize = std::env::var("RELAX_ERRORS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
        // A check reports validation errors of its crates' impl headers and field types, which
        // declaration collection lowers: the crates are marked before it runs (a run marks its app's
        // crates below).
        let checked = if check && !boundary_options {
            crate::check::checked_crates(&prog, root, watch || root_only, selftest || workspace_check, &also)
        } else { Vec::new() };
        // a one-shot check reuses the verdicts of the crates whose inputs did not change since a
        // check that passed (check_reuse.rs); when none changed, that check's diagnostics are all
        // this one prints
        let reuse = if check && !watch && session.is_none() && !selftest && boundary.is_none() && crate::check::reuse_allowed(options) {
            let t = Instant::now();
            let reuse = crate::check_reuse::Reuse::open(&prog, root, &checked);
            phase("check reuse open", t);
            reuse
        } else { None };
        // A checked crate the load kept from the collected image whose verdict is not reused: its
        // check's lints would read import and macro uses no load recorded. The check starts again,
        // before it printed anything, and loads those crates again.
        if check_restore {
            let missed: Vec<u32> = checked.iter().copied().filter(|&k| (k as usize) < restored_crates && !reuse.as_ref().is_some_and(|r| r.is_hit(k))).collect();
            if !missed.is_empty() {
                let names: Vec<&str> = missed.iter().map(|&k| prog.syms.str(prog.crates[k as usize].name)).collect();
                if pass >= 2 {
                    report_derive_failures();
                    eprintln!("relax check: internal: checked crates restored by a load that loads them all again: {}", names.join(" "));
                    return 1;
                }
                if options.verbose || std::env::var_os("RELAX_CHECK_TIMES").is_some() {
                    eprintln!("relax check: {} kept crates have no verdict to reuse ({}): the check starts again and loads them", missed.len(), names.join(" "));
                }
                load_again.extend(missed.iter().map(|&k| { let c = &prog.crates[k as usize]; (prog.syms.str(c.name).to_string(), c.root_path().to_string()) }));
                pass += 1;
                // This load is abandoned, and what it left in the process with it. Its queued crate
                // records and graph are dropped unwritten: written, the next load would restore the
                // crates this one parsed from them, with none of the uses and failures a parse
                // records. The macro uses, derive failures and late inputs it noted are forgotten:
                // the next load notes its own, and the check reports those once.
                crate::cache::discard_deferred_front();
                relax_front::macros::uses::clear();
                crate::macro_reg::clear_all_derive_failures();
                relax_session::sip::reset_late();
                continue;
            }
        }
        break (prog, core, order, crate_of, front_images, cold_front, early, early_next, restored_crates, collected_restored, collected_suffix, collected_tcx, collected_definitions,
            verification_graph, front_why, watch_load_errors, root_dir, root, max_err, checked, reuse, parsed_crates, pending_digests, mem_g);
    };
    // what cargo gives the process of the target it runs (set at main): its package's variables,
    // and a test's folder (cargo test runs one in its package's folder, cargo run where it was
    // started); a virtual package (a git run) has no folder to go to, a shared workspace's goes to
    // its checkout's. A build script's run has its
    // environment from the run that started it (cargo's build-script variables of its package):
    // its own graph's package is the script's.
    // A run of a binary the run prepared (a test's CARGO_BIN_EXE) or of this program again: cargo
    // execs that binary and gives it nothing, so its program has the environment it was started
    // with (progenv program_start, relax issue 168), not the package's variables and `[env]`.
    let program_env = if std::env::var_os("RELAX_SCRIPT_DEPTH").is_some() || crate::progenv::program_start().is_some() { Vec::new() } else { program_env(&g, subject_ci) };
    // a failed derive leaves its generated items out of the program (rustc would reject it):
    // never silent; --check counts them as errors. Said once, of the load the check keeps.
    let derive_failures = report_derive_failures();
    match crate::domain::BootCrates::from_program(&prog, &g, &cfgs, &order, &crate_of) {
        Ok(records) => records.publish(),
        Err(e) => {
            eprintln!("relax: {e}");
            return compile_failure(1, &[e]);
        }
    }
    if !prog.errors.is_empty() {
        // Report this load's resolution diagnostics once, independently of stored check verdicts.
        for e in &prog.errors {
            crate::run::first_report(0, e);
            if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(e, "resolve")); }
        }
    }

    drop(mem_g);
    let mem_g = crate::memstat::tag(crate::memstat::Tag::Sigs);
    // A boundary guard reads every declaration of the audited crates, including modules
    // a run's demand selection left out. Cross-target options use registered names only;
    // on the machine resolve the same matched registry as Unit::new.
    let boundary_provided = if boundary.is_some() && boundary_target.is_none() { crate::provided::take_for(&prog) } else { Vec::new() };
    let boundary_crates = if let Some(names) = &boundary {
        match crate::boundary::crates(&prog, &boundary_provided, names, boundary_target.is_some()) {
            Ok(crates) => crates,
            Err(e) => { eprintln!("relax: {e}"); return 2; }
        }
    } else { Vec::new() };
    for (k, _) in &boundary_provided { prog.crates[*k as usize].rustc_laid = true; }
    // ---- signatures, layouts, impl tables
    let t = Instant::now();
    // the load's resolution errors, but a check's crates' own: the check prints those with its
    // other errors, each once (as cargo check does)
    let shown = crate::check::other_resolve_errors(&prog, &checked);
    if !shown.is_empty() {
        eprintln!("relax: {} name resolution errors (first {}):", shown.len(), max_err.min(shown.len()));
        for e in shown.iter().take(max_err) {
            eprintln!("  {}", e);
        }
    }
    if let Some(r) = &reuse {
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            eprintln!("relax check: verdict keys of {} crates in {:.1} ms ({} + {} files skipped): {} unchanged ({} against changed interfaces), run record {}", r.crates(), r.t_keys.as_secs_f64() * 1e3, r.skipped.0, r.skipped.1, r.hits(), r.restored(), r.full());
        }
        // Every verdict reused as it was stored: no interface a checked crate sees changed
        // (`restored`), so no declaration the crates this load parsed hold can have a new
        // signature error, and the load printed no error. The check ends here, before declaration
        // collection, the unit and the collected image's snapshot: the load's crate records (the
        // parsed crates' are queued, ColdFront: front_restored) and its graph are all it writes.
        // A cold load must still seed the first collected image.
        // Not after a derive failure (the check counts it as an error) or with files the load
        // skipped (their errors are deferred to the check). Collection alone reports signature
        // errors in body-local declarations, even in a front image saved by a failing check.
        let must_seed_collected = restored_crates == 0 && CHECK_RECORDS_COLLECTED.load(Ordering::Relaxed);
        let unverified: Vec<u32> = (restored_crates as u32..prog.crates.len() as u32)
            .filter(|&k| !r.text_covered(k)
                && (parsed_crates.contains(&k) || !collected_definitions.as_ref().is_some_and(|c| c.crate_clean(k as usize))))
            .collect();
        if r.full() && r.restored() == 0 && crate::check::audit_dir().is_none() && prog.errors.is_empty() && derive_failures.is_empty() && prog.skipped_files.is_empty()
            && prog.front_restored.iter().all(|x| *x) && !must_seed_collected
            && !body_local_declarations(&prog, collected_suffix.map_or(0, |(first, _)| first), &unverified) {
            let texts = r.reused_texts(&prog);
            let code = crate::check_reuse::print_reused_texts(&texts, r.crates());
            if let Some(e) = &early { e.record(r, &texts, options.verbose); }
            crate::relaxed::finish_check();
            verbose!("relax check: every verdict reused after a load that kept {} of {} crates: no collection, no check", restored_crates, prog.crates.len());
            if front_recordable() {
                let written = crate::cache::Cache::flush_front_graphs();
                verbose!("relax check: front graph {:?}", written.as_ref().err());
                // the load parsed (no certificate was current at its start): the early record
                // under the graph just written, as a check that checked stores it
                if let (true, 0, None, Some((pre, graph))) = (written.is_ok(), code, &early, early_next.as_ref()) {
                    record_early(&prog, r, pre, *graph, args);
                }
                // (the graph stores this load's graph replaced; a read-only cache keeps them)
                if crate::cache::mode_from_env(options) == Some(crate::cache::Mode::On) {
                    crate::cache::retire_idle_graphs(&crate::dirs::relax_dir().join("cache"));
                }
            }
            return code;
        }
    }
    // a check presents nothing: the boot's crate records and front graph (queued by a load that
    // parsed) are written now, on the writer's thread beside the check, as a run's are after its
    // first present -- not after the check, which then waited seconds for them at its end
    // (record_check_front)
    if check && !selftest && front_recordable() { crate::cache::start_deferred_front("the check's load"); }
    if check && !boundary_options {
        let mut own = vec![false; prog.crates.len()];
        for &k in &checked { prog.crates[k as usize].validate = true; own[k as usize] = true; }
        // rustc's import resolution replayed over the checked crates whose verdicts are not reused:
        // the glob ambiguities it finds answer the name lookups of the declarations collected next.
        // A crate whose verdict is reused is a finished crate, read as rustc reads one from its
        // metadata (rsim.rs ExtTable, privacy.rs glob_ambiguity_in): a crate's import resolution
        // rests only on its dependencies' bindings, so the replay of the others is the same
        prog.own_crates = own.clone();
        relax_types::lint::enable();
        let t = Instant::now();
        let replay: Vec<bool> = (0..own.len()).map(|k| own[k] && !reuse.as_ref().is_some_and(|r| r.is_hit(k as u32))).collect();
        prog.run_import_sim(&replay);
        if std::env::var_os("RELAX_CHECK_TIMES").is_some() {
            eprintln!("relax check: import resolution replayed over {} of {} crates in {:.1} ms", replay.iter().filter(|x| **x).count(), checked.len(), t.elapsed().as_secs_f64() * 1e3);
        }
    }
    // `makepad test`: the crates under test are checked as `cargo test` compiles them before any
    // test runs (test_subjects); marked before declaration collection, as a check marks its crates
    let test_subjects: Vec<u32> = if (harness || plain_test) && !check { vec![root] } else { Vec::new() };
    // and their path dependencies, which it checks whole beside the tests (check.rs
    // start_test_deps), with the validation-only checks a run gives the app's own crates: without
    // them a private field a dependency's struct update names (E0451) ran under `makepad test`
    // while `run` and `check` refused it
    let path_crates: Vec<u32> = g.crates.iter().enumerate().filter(|(ci, c)| !c.registry && crate_of[*ci] != u32::MAX).map(|(ci, _)| crate_of[ci]).collect();
    let test_deps: Vec<u32> = if test_subjects.is_empty() { Vec::new() } else { test_dep_crates(&prog, &path_crates, &test_subjects) };
    if !test_subjects.is_empty() {
        let mut own = vec![false; prog.crates.len()];
        for &k in &test_subjects { prog.crates[k as usize].validate = true; own[k as usize] = true; }
        for &k in &test_deps { prog.crates[k as usize].validate = true; }
        prog.own_crates = own.clone();
        relax_types::lint::enable();
        prog.run_import_sim(&own);
    }
    // A run refuses what rustc refuses in the app's own crates (their whole check before main), so
    // the validation-only checks run for them too: without them a body like
    // `Variant { a, ..base }` (E0436) compiled and ran, and the run said nothing. Neither the
    // import replay nor the lints: those are the check's.
    if !check && !harness && !plain_test {
        for k in crate::check::app_crates(&prog, root) { prog.crates[k as usize].validate = true; }
    }
    let mut tcx = collected_tcx.take().unwrap_or_else(|| {
        let mut t = crate::tcx::Tcx::new();
        t.tys.ptr_bytes = prog.ptr_bytes;
        t
    });
    if precompile { tcx.queries.disable_incremental(); }
    assert_eq!(tcx.tys.ptr_bytes, prog.ptr_bytes,
        "type context pointer width ({}) differs from program ({})", tcx.tys.ptr_bytes, prog.ptr_bytes);
    // RELAX_PERTURB: type ids shift (code must not depend on them; syms.rs reloc_sig)
    for i in 0..crate::syms::perturb(options) {
        let u8_ = tcx.tys.prim(crate::program::Prim::U8);
        let _ = tcx.tys.intern(crate::types::TyKind::Array(u8_, tcx.tys.const_usize(1000 + i)));
    }
    *ROOT_DIR.lock().unwrap() = crate::zone_alloc::kept_with(|| format!("{} {}", g.crates[g.root].name, root_dir));
    crate::program::collect_misses_begin();
    if let Some((first, _)) = collected_suffix { tcx.collect_collected_suffix(&prog, first); }
    else if !collected_restored { tcx.collect_declarations(&prog); }
    // A signature, field or impl header that names a type in a file the lazy selection skipped
    // (a closure miss): load those files and collect again, until nothing is missing.
    let mut deferred_errors: Vec<String> = Vec::new();
    loop {
        // These declarations are lazy queries. Force them before draining misses, so a
        // signature in an unreachable item can demand its dependency's skipped modules.
        for (i, def) in prog.defs.iter().enumerate().filter(|(_, d)| boundary_crates.contains(&d.krate)) {
            match def.kind {
                DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn => { tcx.fn_sig(&prog, DefId(i as u32)); }
                DefKind::Static | DefKind::ForeignStatic => { tcx.const_ty(&prog, DefId(i as u32)); }
                DefKind::Const if boundary_target.is_some() => { tcx.const_ty(&prog, DefId(i as u32)); }
                _ => {}
            }
        }
        let mut mods = prog.misses_to_load(&crate::program::collect_misses_take());
        mods.extend(prog.skipped_files.keys().copied().filter(|m| boundary_crates.contains(&prog.mods[*m as usize].krate)));
        mods.sort_unstable();
        mods.dedup();
        if mods.is_empty() { break; }
        if std::env::var_os("RELAX_DEFERRED_TRACE").is_some() {
            eprintln!("relax deferred: signatures name types in {} skipped file(s): loaded before main", mods.len());
        }
        let (f0, d0) = (prog.files.len() as u32, prog.defs.len());
        for m in mods {
            if let Err(e) = prog.load_deferred_module(m) {
                eprintln!("relax: loading a deferred module failed: {}", e);
                deferred_errors.push(format!("loading a deferred module failed: {}", e));
            }
        }
        prog.link_deferred_modules(f0, d0);
        tcx = crate::tcx::Tcx::new();
        if precompile { tcx.queries.disable_incremental(); }
        crate::program::collect_misses_begin();
        tcx.collect_declarations(&prog);
    }
    phase("signatures", t);
    // a check whose load printed an error -- an unresolved import, a signature error, a module
    // that failed to load, in any crate -- stores no run record (check_reuse.rs) and records no
    // collected image: a check restoring either would not load those crates again, and their
    // errors would go unprinted
    let load_clean = prog.errors.is_empty() && tcx.errors.is_empty() && deferred_errors.is_empty();
    if let Some(r) = reuse.as_mut() { r.sig_clean = load_clean; }
    if check && !load_clean { CHECK_RECORDS_COLLECTED.store(false, Ordering::Relaxed); }
    if !tcx.errors.is_empty() {
        for e in &tcx.errors {
            if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(e, "typeck")); }
        }
        eprintln!("relax: {} signature errors (first {}):", tcx.errors.len(), max_err.min(tcx.errors.len()));
        for e in tcx.errors.iter().take(max_err) {
            eprintln!("  {}", e);
        }
    }

    if boundary_options {
        let (report, missing) = crate::boundary::options(&prog, &tcx, &boundary_crates, boundary_target);
        // Signatures, statics and typed markers are lazy declaration queries. Do not let a failed query
        // turn an incomplete scan into a passing guard.
        let mut declaration_errors = Vec::new();
        for (i, def) in prog.defs.iter().enumerate().filter(|(_, d)| boundary_crates.contains(&d.krate)) {
            if matches!(def.kind, DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn | DefKind::Static | DefKind::ForeignStatic)
                || (boundary_target.is_some() && def.kind == DefKind::Const)
            {
                declaration_errors.extend_from_slice(tcx.signature_errors(&prog, DefId(i as u32)));
            }
        }
        for error in &declaration_errors { eprintln!("{error}"); }
        print!("{report}");
        return i32::from(missing > 0 || !load_clean || !declaration_errors.is_empty() || !watch_load_errors.is_empty() || !crate::macro_reg::derive_failures().is_empty());
    }
    if check {
        // a check runs no program: a constant that cannot be evaluated is a reported error
        // (E0080), as for `makepad test` / `live`, not the end of the process
        jit::COMPILE_ERRORS_FATAL.store(false, Ordering::Relaxed);
        crate::jit::compile_watch(Some(("check: own errors", 0)));
        let mut pre = crate::macro_reg::derive_failures();
        pre.extend(watch_load_errors);
        crate::jit::compile_watch(Some(("check: unit", 0)));
        let t = Instant::now();
        let mut u = Unit::new(prog, tcx, core);
        // Coherence can already evaluate target constants. Keep every such
        // evaluation in the interpreter, including during initial loading.
        u.cache_target_only = target_cache;
        // the program's unit names itself for the diagnostics that have no unit at hand (an
        // auxiliary unit -- the proc-macro world -- never takes it over)
        crate::syms::set_unit(&mut *u as *mut Unit);
        phase("unit", t);
        // Coherence evaluates the constants of impl headers, which needs the unit's evaluator (the
        // provider Unit::new registers). A run checks coherence in the background; a check needs its errors now: the app
        // check its own crates' impls (cargo check), every other check all of them.
        let t = Instant::now();
        if selftest || watch || session.is_some() { u.tcx.check_coherence(&u.prog); }
        else {
            // (a crate whose verdict is reused had no coherence error: the check that stored it
            // passed, and nothing its impls name changed since)
            let fresh: Vec<u32> = checked.iter().copied().filter(|&k| !reuse.as_ref().is_some_and(|r| r.is_hit(k))).collect();
            u.tcx.check_coherence_of(&u.prog, Some(&fresh));
        }
        phase("coherence", t);
        for &k in &checked {
            pre.extend(crate::check::own_errors(&u.prog, k, &u.prog.errors, "resolve"));
            pre.extend(crate::check::own_errors(&u.prog, k, &u.tcx.errors, "typeck"));
        }
        // the errors the load printed for crates this check does not check (a dependency's
        // unresolved import or signature error): cargo check fails compiling that crate, and so
        // does the check
        let mut foreign = crate::check::foreign_errors(&u.prog, &checked, u.prog.errors.iter().chain(&u.tcx.errors).chain(&deferred_errors));
        // every body is checked, so the files the selection skipped load first: all of them for
        // selftest or a watch session; the checked crates' for --root-only or the app check
        let t = Instant::now();
        if selftest || watch || session.is_some() {
            unsafe { jit::load_all_skipped(&mut *u) };
        } else {
            unsafe { jit::load_skipped_of(&mut *u, &checked) };
        }
        phase("load checked files", t);
        crate::jit::compile_watch(Some(("check: crate", 0)));
        if boundary_statics {
            let allowed = match known_refused.as_deref().map(crate::boundary::read_allowed).transpose() {
                Ok(a) => a.unwrap_or_default(),
                Err(e) => { eprintln!("relax: {e}"); return 2; }
            };
            let up: *mut Unit = &mut *u;
            let (rep, failed) = crate::owner::call(crate::owner::Class::Program, || crate::boundary::statics(unsafe { &*up }, &crate::provided::registered_names(), &allowed, known_refused.as_deref().unwrap_or("")));
            print!("{}", rep);
            std::mem::forget(u);
            if failed > 0 {
                eprintln!("relax check --boundary statics: {failed} failure(s): a static of a provided crate that JIT-compiled code can reach is refused when that code first runs");
                return 1;
            }
            return 0;
        }
        if let Some(b) = &boundary {
            if let Err(e) = crate::boundary::start(&u, b) {
                eprintln!("relax: {}", e);
                return 2;
            }
            // the audit lowers every fn of every crate: a constant that cannot be evaluated is one
            // failed row, not the end of the run
            jit::COMPILE_ERRORS_FATAL.store(false, Ordering::Relaxed);
            // on the owner thread, as every build of a run (check.rs compile_all): the unit is
            // the owner's, and the type checks ahead ask it for constants (const_addr_shared) while
            // the audit lowers; lowering on this thread raced them on the unit's tables (a
            // SIGSEGV rehashing `consts` under the gate, 2 of ~40 runs)
            let up: *mut Unit = &mut *u;
            let (rep, violations) = {
                let _job = jit::compile_job();
                crate::owner::call(crate::owner::Class::Program, || crate::boundary::run(up, root))
            };
            print!("{}", rep);
            std::mem::forget(u);
            if violations > 0 {
                eprintln!("relax check --boundary: {} provided-crate violation(s) (violation or option-entry rows)", violations);
                return 1;
            }
            return 0;
        }
        if let Some((out, kind)) = session {
            debug_assert!(u.cache.is_none(), "check sessions must not install JIT code cache");
            *out = Some(crate::serve::Session::from_load(u, root, pre, kind));
            return 0;
        }
        // the warm session (type + borrow check; --deep also compiles); a one-shot `relax
        // check` keeps compiling everything, as the gates that use it expect
        if watch {
            let mut session = crate::serve::Session::new(u, root, pre);
            return session.watch(deep);
        }
        // a selftest builds every fn as the run builds it: against the libraries the run links (the
        // --allow-c native library, the build scripts' libraries). Without them a fn that reads a C
        // static failed ("foreign static not found in the loaded libraries", relax#75) where the
        // run binds it.
        if selftest {
            match link_libraries_collected(&u.prog, &g.link_libs, &g.link_search, g.native.as_ref(), None, collected_definitions.as_ref()) {
                Ok((_, missing, _)) => if !missing.is_empty() { verbose!("relax: libraries not found: {:?}", missing); },
                Err(error) => {
                    eprintln!("relax: {error}");
                    return 1;
                }
            }
        }
        // the collected image is the program as its load left it, before the bodies make their
        // types (a run's boot snapshot): the record at the end encodes this snapshot
        // the cache's configuration names the program's #[global_allocator], which the root crate
        // links (jit global_allocator_static_of): name the root before the first cache opens, as
        // check_crate does. A cache opened without it keys std's verdicts under another
        // configuration than the one later checks open, which then check std again.
        crate::layout::set_root_crate(root);
        let check_times = std::env::var_os("RELAX_CHECK_TIMES").is_some();
        let t = Instant::now();
        let mut boot_cache = if selftest { None } else { check_boot_cache(&mut u, options, collected_definitions.as_ref()) };
        if check_times { phase("boot cache snapshot", t); }
        // A one-shot check that already opened a boot cache, or cannot reuse crate verdicts
        // (and will therefore evaluate constants and run the std check), lends the cache to the
        // unit up front so constant initializers reuse and record KIND_CONST entries instead of
        // re-evaluating every constant on each warm check, and std check reuses the open cache.
        let lent_for_check = !selftest && u.cache.is_none()
            && (boot_cache.is_some() || reuse.as_ref().is_none_or(|r| r.hits() < r.crates()))
            && match boot_cache.take().map(Ok).or_else(|| {
                crate::cache::mode_from_env(options)
                    .filter(|&m| m != crate::cache::Mode::Verify)
                    .map(|m| crate::cache::Cache::open_collected(&*u, m, collected_definitions.as_ref()))
            }) {
                Some(Ok(c)) => { u.set_cache(c); true }
                Some(Err(e)) => { verbose!("relax check: cache not attached for check: {e}"); false }
                None => false,
            };
        let t = Instant::now();
        let (code, check_foreign) = match reuse.as_mut() {
            Some(r) => {
                let r = crate::check::check_crate_reusing(&mut u, root, &checked, pre, r);
                if check_times { phase("check reuse", t); }
                r
            }
            None => crate::check::check_crate(&mut u, root, &checked, pre, selftest),
        };
        if lent_for_check {
            if let Some(c) = u.cache.as_ref() {
                // SAFETY: check_crate threads have joined; this thread owns the unit.
                unsafe { (*c.get()).flush_deferred_consts(&u); }
            }
        }
        for (name, n) in check_foreign {
            match foreign.iter_mut().find(|(old, _)| *old == name) {
                Some(x) => x.1 += n,
                None => foreign.push((name, n)),
            }
        }
        if !selftest {
            let t = Instant::now();
            let std_crates = crate::check::std_crates(&u.prog);
            let key = reuse.as_ref().and_then(|r| r.std_clean_key(&u.prog, root, &std_crates, collected_definitions.as_ref()));
            let hit = reuse.as_mut().is_some_and(|r| r.std_clean_hit(key));
            // Retire the app's queries before checking std, or measuring the retained heap at exit.
            if !hit || crate::memstat::enabled() {
                // SAFETY: the check's threads are joined, and this thread holds the unit.
                if let Some((values, entries)) = unsafe { crate::jit::retire_type_side(&mut *u) } {
                    crate::memstat::trim();
                    verbose!("relax check: released {values} type-side query values and {entries} solver entries");
                }
            }
            if hit {
                verbose!("relax check: std for the target: {} crates, 0 body owners checked, 0 errors (cached std check)", std_crates.len());
            } else {
                // std's clean verdicts are looked up and stored in the unit's cache, as a run's app
                // check keeps its own (check.rs prepare_check). A check's unit has none unless it
                // was lent above: open it here when needed, and flush right after.
                let lent = u.cache.is_none() && match boot_cache.take().map(Ok).or_else(|| crate::cache::mode_from_env(options).map(|m| crate::cache::Cache::open_collected(&*u, m, collected_definitions.as_ref()))) {
                    Some(Ok(c)) => { u.set_cache(c); true }
                    Some(Err(e)) => { verbose!("relax check: std's verdicts not looked up: {e}"); false }
                    None => false,
                };
                let errors = crate::check::run_check_crates(&mut *u, &std_crates, false);
                if let Some(c) = if lent { u.cache.take() } else { None } {
                    let mut c = (*c).into_inner();
                    if let Err(e) = c.flush() { verbose!("relax check: std's verdicts not written: {e}"); }
                    boot_cache = Some(c);
                }
                for e in &errors {
                    if crate::diag::enabled() { crate::diag::emit(&crate::diag::from_legacy(e, "typeck")); } else { eprintln!("{e}"); }
                }
                if !errors.is_empty() { foreign.push(("std".to_string(), errors.len())); }
                if errors.is_empty() {
                    if let (Some(r), Some(key)) = (reuse.as_mut(), key) { r.record_std_clean(key, &u.prog, &std_crates); }
                }
                verbose!("relax check: std for the target: {} crates, {} body owners checked, {} errors", std_crates.len(), crate::check::RUN_CHECK[1].load(Ordering::Relaxed), errors.len());
            }
            if lent_for_check {
                if let Some(c) = u.cache.take() {
                    let mut c = (*c).into_inner();
                    if let Err(e) = c.flush() { verbose!("relax check: check cache not written: {e}"); }
                    boot_cache = Some(c);
                }
            }
            phase("std check", t);
            if let Some(r) = &mut reuse { r.flush_after_std(options.verbose); }
        }
        for (name, n) in &foreign {
            eprintln!("error: could not compile `{name}` due to {n} previous error{}", if *n == 1 { "" } else { "s" });
            if crate::check::published_crate(&u.prog, name) {
                eprintln!("note: `{name}` is a published crate, and published crates build under rustc: this is most likely a Relax divergence, not an error in `{name}` -- report it");
            }
        }
        let code = if code == 0 && !foreign.is_empty() { 1 } else { code };
        // the parsed files go to the cache's front images as a run's do (one store shared with
        // `makepad run`): the next check (or run) of the package maps them instead of parsing
        // every file again (a large app: 6 s of a warm check was parsing)
        let t = Instant::now();
        if !selftest { record_check_front(&mut u, options, boot_cache, collected_definitions.as_ref()); }
        phase("record check front", t);
        // (a failed check records nothing for the next: its std errors, say, are no app crate's
        // verdict, and the next check would replay a pass)
        if let (0, Some(r), Some((pre, graph))) = (code, reuse.as_ref().filter(|r| r.complete()), early_next.as_ref()) {
            let t = Instant::now();
            record_early(&u.prog, r, pre, *graph, args);
            phase("record early", t);
        }
        if crate::memstat::enabled() {
            crate::memstat::print("check complete", &crate::memreport::unit_sizes(&u));
        }
        std::mem::forget(u);
        return code;
    }

    // ---- main
    let exports_mode = !export_names.is_empty();
    // the exported fns a host asked for (`--exports`): no `main` at all (an Android app has none)
    let mut export_defs: Vec<(String, DefId)> = Vec::new();
    if exports_mode {
        match exported_fns(&prog, &export_names) {
            Ok(v) => export_defs = v,
            Err(e) => {
                eprintln!("relax: --exports: {e}");
                return 1;
            }
        }
    }
    let main_def = if exports_mode || harness {
        None
    } else if plain_test {
        match find_main(&prog, root) {
            Some(d) => Some(d),
            None => {
                let error = format!("the `harness = false` target {} has no `fn main` at its root", g.crates[subject_ci].src_path);
                eprintln!("relax: {error}");
                return compile_failure(101, &[error]);
            }
        }
    } else {
        match find_main(&prog, root) {
            Some(d) => Some(d),
            None => {
                if crate::run_state::observed() {
                    crate::run_state::diagnostic(None, crate::diag::Diagnostic::new("resolve", "", 0, 0,
                        format!("no `fn main` at the root of {}", g.crates[g.root].name)));
                }
                eprintln!("relax: no `fn main` at the root of {}", g.crates[g.root].name);
                return 1;
            }
        }
    };
    let mut entry_defs = Vec::new();
    for e in &entries {
        let mut found = None;
        for (di, d) in prog.defs.iter().enumerate() {
            if matches!(d.kind, DefKind::Fn | DefKind::AssocFn) && prog.def_path(DefId(di as u32)) == *e {
                found = Some(DefId(di as u32));
            }
        }
        match found {
            Some(d) => entry_defs.push(d),
            None => {
                eprintln!("relax: --entry `{}`: no such fn", e);
                return 1;
            }
        }
    }

    // ---- the libraries the build scripts link (#[link] blocks load on the first miss)
    let t = Instant::now();
    // A headless producer emits symbolic imports. Loading even one framework
    // here could execute its initializers. The receiving host binds the imports.
    let linked = if precompile {
        if g.native.is_some() {
            return precompile_failed("a native callback bundle requires a verified callback table");
        }
        Ok((0, Vec::new(), NativeCallbacks::default()))
    } else {
        link_libraries_collected(&prog, &g.link_libs, &g.link_search, g.native.as_ref(), None, collected_definitions.as_ref())
    };
    let (n_link, missing, callbacks) = match linked {
        Ok(linked) => linked,
        Err(error) => {
            eprintln!("relax: {error}");
            return 1;
        }
    };
    phase(&format!("link libraries ({})", n_link), t);
    // Optional system libraries still report a miss when their symbols are used. A failed
    // --allow-c bundle has already stopped the run: all of its externs depend on that load.
    if !missing.is_empty() {
        verbose!("relax: libraries not found: {:?}", missing);
    }

    let t = Instant::now();
    // `main` lives at the root of the root crate (find_main)
    let root_crate = root;
    crate::layout::set_root_crate(root_crate);
    // A live session (hot reload of the program's own sources, reload.rs)
    if options.live {
        crate::layout::LIVE_SESSION.store(true, Ordering::Relaxed);
    }
    // The provided crates bind in Unit::new: their source check has passed before it.
    {
        let t = Instant::now();
        match crate::provided::finish_sources() {
            Err(crate::provided::SourceCheckError::Changed(change)) => return offer_boot_update(&package, change),
            Err(crate::provided::SourceCheckError::Invalid(e)) => {
                if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&e, "resolve")); }
                eprintln!("relax: {e}");
                // a launcher following the start (--report-to) learns why it ended, as from the resolve
                report_failed(&e, 1);
                return compile_failure(1, &[e]);
            }
            // (this loader is what the sources build: the boot's rebuild guard is spent)
            Ok(()) => crate::reload::host::boot_sources_current(),
        }
        phase("provided sources", t);
    }
    // the program's unit is named from here on (syms below, the workers that compile ahead,
    // RUN_UNIT once the window is up, the run's threads): no way out of this function frees it,
    // a return's or an unwinding panic's (the cache's quit write walked a unit an unwound boot
    // had freed: a fault at the run's end). A run's end frees it once no thread can reach it
    // (run_end::end, jit::end_unit); the process's exit leaves it.
    // the cache opens and reads its startup manifest (Cache::open_from, load_manifest: both read
    // the program and its types only) on a worker beside the unit's reservation and tables
    // (Unit::alloc_tables, read-only on the program too); the provided crates are bound first,
    // the program's one write before the unit takes it (Unit::prepare_provided)
    let mem_open = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    // Classify the disk cache before workers add newly compiled entries.
    unsafe { std::env::set_var("RELAX_CACHE_STATE", "off") };
    // a fully restored collected program keeps the boot file count it was recorded with
    if !collected_restored { prog.boot_files = prog.files.len(); }
    drop(mem_open);
    let provided = Unit::prepare_provided(&mut prog, core);
    let cache_mode = crate::cache::mode_from_env(options);
    let mut live_inputs = live_inputs;
    let desktop_facts = (desktop_boot && crate::cache::PoolBackendMode::of(&prog) == crate::cache::PoolBackendMode::PoolV2).then(|| {
        let inputs = live_inputs.take().map(crate::reload::PendingInputs::finish)
            .unwrap_or_else(|| crate::reload::Inputs::collect(&g, &std_dir, &workspace));
        let attrs = link_attr_libs_collected(&prog, None, collected_definitions.as_ref());
        let facts = desktop::graph_inputs(sess, &g, &crate_of, root_crate, &workspace, &inputs, attrs);
        if options.live { live_inputs = Some(crate::reload::PendingInputs::ready(inputs)); }
        facts
    });
    let launch = (crate::cache::PoolBackendMode::of(&prog) == crate::cache::PoolBackendMode::PoolV2).then(|| (&workspace[..], crate::cache::pool_runtime::DesktopLaunch { app: &package,
        mode: if harness || plain_test { "test" } else if std::env::var_os("RELAX_BUILD_SCRIPT").is_some() { "script" } else { "run" },
        root: root_crate, abi_flags: crate::cache::pool_runtime::host_abi_flags(options) }));
    let (tables, opened) = std::thread::scope(|scope| {
        let (prog, tcx, provided, collected) = (&prog, &tcx, &provided, collected_definitions.as_ref());
        let open = cache_mode.map(|mode| scope.spawn(move || {
            let _z = crate::zone_alloc::compiler_thread();
            open_boot_cache(prog, tcx, provided, collected, mode, root_crate, launch, pending_digests)
        }));
        let mut tables = Unit::alloc_tables(prog, core, provided);
        tables.cache_target_only = precompile;
        (tables, open.map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p))))
    });
    let unit = Unit::assemble(prog, tcx, core, provided, tables, false);
    let mut compiler = None;
    let u = if precompile { compiler.insert(DesktopCompiler(unit)).0.as_mut() } else { Box::leak(unit) };
    // the program's unit names itself for the diagnostics that have no unit at hand (an
    // auxiliary unit -- the proc-macro world -- never takes it over)
    if !precompile { crate::syms::set_unit(&mut *u as *mut Unit); }
    if let Some((saved_prog, saved_tcx, _)) = verification_graph {
        saved_prog.verify_collected(&u.prog);
        saved_tcx.verify_collected(&saved_prog, &u.prog, &u.tcx);
        verbose!("relax collected: verified restored graph against rebuilt graph");
    }
    let enum_errors = u.tcx.check_enum_discriminants(&u.prog, root_crate);
    // The test check reports a failed discriminant with its other item errors, as rustc carries on past it.
    if test_subjects.is_empty() && !enum_errors.is_empty() {
        for error in enum_errors {
            if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(&error, "typeck")); }
            eprintln!("error: {}", error);
        }
        return 1;
    }
    jit::set_program_args(prog_args.clone());
    drop(mem_g);
    let mem_g = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    // Classify the disk cache before workers add newly compiled entries.
    // a warm start: every crate's pack accepted, every front image restored, and the startup
    // slot manifest an earlier run recorded still names entries of this cache
    let mut warm_start = None;
    let mut desktop_write = None;
    if let Some(BootCache { cache, pool, global_allocator }) = opened {
        *POOL_SESSION.lock().unwrap_or_else(|e| e.into_inner()) = pool;
        // (the open resolved the program's #[global_allocator]: the unit's need not scan for it)
        u.seed_global_allocator(root_crate, global_allocator);
        let mode = cache_mode.expect("an opened cache has a mode");
        match cache {
            Ok(mut c) => {
                let warm = c.startup_manifest_valid() && c.stats.packs_rejected == 0 && c.stats.packs as usize == u.prog.crates.len() && (!u.prog.record_front || u.prog.front_restored.iter().all(|r| *r));
                relax_codegen::warm::classify(warm);
                crate::run_state::emit(crate::run_state::Event::Warm { domain: None, warm });
                // the startup links cached code (warm, or an edited start of a program that ran
                // before whose startup image still prelinks unchanged slots): no speculative body checks
                // ahead of the lazy compiles -- an edited start's slots link stored code but for the
                // few the edit reaches, and a build checks its own body (an edited app's start
                // checked 80k bodies ahead, 13 s cpu, for 31 its 8 builds took); until its lookups
                // show it links little (cache.rs cold_linked_start)
                u.front.linked_start.store(c.prelinkable_startup_image() && c.stats.packs_rejected == 0, Ordering::Relaxed);
                jit::CODE_CACHE_EMPTY.store(c.opened_empty(), Ordering::Relaxed);
                if warm {
                    warm_start = Some((c.manifest.len(), c.manifest_present, c.manifest_uncached));
                } else if c.has_startup_manifest() && c.manifest_missing > 0 {
                    verbose!("relax cache: startup manifest stale: {} of its {} slots' entries are gone", c.manifest_missing, c.manifest.len());
                }
                if !warm {
                    verbose!("{}", cold_start_line(&c, u.prog.crates.len(), restored_crates, front_why.as_deref()));
                }
                verbose!("relax cache: {:?}, {} packs ({} rejected), {} code stores, {} entries, opened in {:.1} ms (interfaces {:.1} ms)", mode, c.stats.packs, c.stats.packs_rejected, c.stats.code_stores, c.stats.index_entries, c.stats.open_ns as f64 / 1e6, c.stats.iface_ns as f64 / 1e6);
                // warm: this program ran with this cache before (its startup manifest, recorded
                // after an earlier run reached main); entries other processes of this launch wrote
                // (build scripts, the proc-macro host) do not make a first run warm
                let ran_before = c.has_startup_manifest();
                unsafe { std::env::set_var("RELAX_CACHE_STATE", if ran_before { "warm" } else { "cold" }) };
                crate::first_frame::classified(ran_before);
                if !COLLECTED_CURRENT.load(Ordering::Relaxed) && front_recordable() {
                    if test_subjects.is_empty() {
                        c.preserve_collected_boot_types(&u.prog, &u.tcx);
                    } else {
                        c.preserve_collected_boot(&u.prog, &u.tcx);
                    }
                }
                if let (Some(pool), Some(main), Some(facts)) = (pool_session(), main_def, desktop_facts) {
                    // Replaying C code requires the same caller-supplied receipt.
                    // A new native build still needs the resolver's toolchain proof.
                    let receipt = native_receipt().and_then(crate::native::read_receipt);
                    let native = g.native.as_ref().map(|n| &n.path);
                    let unproved = g.build_scripts.iter().find(|bs| !g.answered(bs)
                        && !receipt.as_ref().is_some_and(|r| r.scripts.iter().any(|s| s.path == bs.src_path && s.host == bs.host)));
                    let eligible = !APP_START.load(Ordering::Acquire) && missing.is_empty()
                        && callbacks.slots.len() == callbacks.stub_count && unproved.is_none()
                        && native == receipt.as_ref().and_then(|r| r.lib.as_ref()).map(|n| &n.path);
                    if !eligible {
                        if precompile {
                            return precompile_failed(&format!("unproved desktop inputs (script {:?}, callbacks {}/{})",
                                unproved.map(|bs| &bs.src_path), callbacks.slots.len(), callbacks.stub_count));
                        }
                        verbose!("relax pool: unproved script {:?}, missing libraries {}, callbacks {}/{}, native {:?}",
                            unproved.map(|bs| &bs.src_path), missing.len(),
                            callbacks.slots.len(), callbacks.stub_count, native);
                    } else {
                        let defs: Vec<_> = callbacks.slots.iter().map(|s| s.1).collect();
                        let mut profile = 0;
                        if g.pkg.iter().any(|(dir, _, _)| unitgraph::window_host(dir)) { profile |= desktop::WINDOW_HOST; }
                        if g.pkg.iter().any(|(dir, _, _)| unitgraph::presents(dir)) { profile |= desktop::PRESENTS; }
                        match pool.record_desktop(&mut c, u, &workspace, &cargo_flags, facts, main, profile, &defs, graph_start) {
                            Ok(write) => desktop_write = Some(write),
                            Err(e) if precompile => return precompile_failed(&e),
                            Err(e) => { verbose!("relax pool: desktop recording unavailable ({e})"); }
                        }
                    }
                }
                u.set_cache(c);
            }
            Err(e) if precompile => return precompile_failed(&e),
            Err(e) => cache_unavailable(&e),
        }
    }
    phase("image", t);
    drop(mem_g);
    // the files the boot's selection skipped, before any check or the post-boot loader loads them
    // (the type checks' verdict keys, check.rs BOOT_SKIPPED)
    let _ = crate::check::BOOT_SKIPPED.set(crate::check::boot_skipped(&u.prog));
    let mut app_check = None;
    let mut settled = None;
    if !test_subjects.is_empty() {
        let t_check = Instant::now();
        // after the cache is open: subjects whose check is stored are not checked again, nor
        // are a test's run of its own binary's (its parent checked them and printed the warnings)
        let errors = check_test_subjects(u, root, &test_subjects, harness, self_exec);
        let n = errors.len();
        // (what the tests' own code resolves and expands from now on is no lint's input)
        if test_lints { relax_types::macros::uses::record(false); relax_front::program::set_record_import_uses(false); }
        phase("test check", t_check);
        if n > 0 {
            let names: Vec<String> = test_subjects.iter().map(|&k| u.prog.syms.str(u.prog.crates[k as usize].name).to_string()).collect();
            eprintln!("error: could not compile {} (test) due to {} previous error{}: no test ran (`{tool} test` fails as `cargo test` does on code rustc rejects; if `cargo test` builds it, this is a Relax bug)",
                names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "), n, if n == 1 { "" } else { "s" }, tool = crate::tool_name());
            return compile_failure(101, &errors);
        }
        // A stored clean verdict skips the item checks, but the tests still need the discriminant values.
        if !enum_errors.is_empty() {
            for error in &enum_errors {
                if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(error, "typeck")); }
                eprintln!("error: {}", error);
            }
            return compile_failure(1, &enum_errors);
        }
        if !self_exec {
            let names = g.crates.iter().enumerate().filter(|(ci, c)| !c.registry && crate_of[*ci] != u32::MAX).map(|(ci, _)| (crate_of[ci], g.pkg[ci].1.clone())).collect();
            let deps = test_deps.clone();
            crate::check::start_test_deps(&mut *u, move |_| deps, names, runtime);
        }
        // a `harness = false` target is a program: a compile error it reaches ends it (rustc rejects it)
        if plain_test {
            jit::COMPILE_ERRORS_FATAL.store(true, Ordering::Relaxed);
        }
    } else if !harness && !exports_mode && hal_window_pending() {
        // an app the HAL hosts: its own crates are type-checked whole beside main (the lookups and
        // the skipped files' loads here). An error ends the run (check.rs start_app_check).
        // Every body is still checked before it
        // first runs: a lazy compile checks its body, and a compile error ends the run.
        let t_check = Instant::now();
        let app = crate::check::app_crates(&u.prog, root);
        app_check = crate::check::prepare_check(&mut *u, &app, true);
        phase("app check lookups", t_check);
        verbose!("relax: app check lookups: {} of {} app crates to check ({} body verdicts by their dependencies' interfaces, interface keys {:.0} ms, {} item file digests materialized)",
            crate::check::RUN_CHECK[0].load(Ordering::Relaxed), app.len(),
            crate::check::RUN_CHECK[5].load(Ordering::Relaxed), crate::check::RUN_CHECK[6].load(Ordering::Relaxed) as f64 / 1e6,
            u.cache.as_ref().map_or(0, |c| c.stats.item_file_digests));
        if app_check.is_some() && u.cache.as_ref().is_some_and(|c| !c.pool_only()) {
            // Only legacy code keys need an eager item graph.
            let t_graph = Instant::now();
            let upn: *const Unit = &*u;
            let upn = upn as usize;
            crate::owner::call(crate::owner::Class::Program, || {
                let u = unsafe { &*(upn as *const Unit) };
                if let Some(c) = u.cache.as_ref() { unsafe { &mut *c.get() }.build_item_graph(u); }
            });
            phase("item graph", t_graph);
        }
    } else if !harness {
        // the app's own crates -- the code being worked on -- are type-checked whole before they run
        // (a crate whose clean verdict is stored under its fingerprint is not): a type error there
        // refuses the run, as cargo's build would, and never meets the program at run time. The
        // dependencies are checked as their bodies are reached, and all of them in the background
        // after the first frame (typeck_bg.rs).
        let t_check = Instant::now();
        let app = crate::check::app_crates(&u.prog, root);
        let errors = if precompile {
            let (errors, epoch) = crate::check::check_desktop(u, &app);
            settled = epoch;
            errors
        } else { crate::check::run_check_crates(&mut *u, &app, true) };
        phase("app check", t_check);
        verbose!("relax: app check: {} of {} app crates checked ({} body owners, {} item defs), {} errors; verdict lookup {:.0} ms ({} by their dependencies' interfaces, those keys {:.0} ms), skipped files' load {:.0} ms",
            crate::check::RUN_CHECK[0].load(Ordering::Relaxed), app.len(), crate::check::RUN_CHECK[1].load(Ordering::Relaxed), crate::check::RUN_CHECK[7].load(Ordering::Relaxed), errors.len(),
            crate::check::RUN_CHECK[3].load(Ordering::Relaxed) as f64 / 1e6, crate::check::RUN_CHECK[5].load(Ordering::Relaxed),
            crate::check::RUN_CHECK[6].load(Ordering::Relaxed) as f64 / 1e6, crate::check::RUN_CHECK[4].load(Ordering::Relaxed) as f64 / 1e6);
        if !errors.is_empty() {
            for e in &errors {
                if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(e, "typeck")); }
                report("error", e);
                eprintln!("{}", e);
            }
            eprintln!("error: could not compile `{}` due to {} previous error{}: not started (`{tool} run` checks the app's own crates whole before they run, as cargo builds them)",
                u.prog.syms.str(u.prog.crates[root as usize].name), errors.len(), if errors.len() == 1 { "" } else { "s" }, tool = crate::tool_name());
            return 101;
        }
        // Release transient solver/query state from the synchronous app check before main starts.
        if !precompile && runtime.settle_drop && crate::check::RUN_CHECK[0].load(Ordering::Relaxed) > 0 {
            if let Some((values, entries)) = unsafe { jit::retire_type_side(&mut *u) } {
                if runtime.mem_trim { crate::memstat::trim(); }
                verbose!("relax mem: post-app-check retired {values} query values + {entries} solver entries");
            }
        }
    }
    if precompile {
        let (Some(pool), Some(write)) = (pool_session(), desktop_write) else {
            return precompile_failed("cannot record a desktop image for this checkout");
        };
        return match precompile_desktop(compiler.unwrap(), &pool, write, settled, force_precompile) {
            Ok(()) => 0,
            Err(e) => precompile_failed(&e),
        };
    }
    // after the cache is open: a validated warm start with the program's clean verdict stored skips the check
    crate::owner::call(crate::owner::Class::Program, || jit::start_background_coherence(&u));
    if let Ok(p) = crate::zone_alloc::kept_with(|| std::env::var("RELAX_REPORT")) {
        *REPORT_PATH.lock().unwrap() = p;
    }
    if crate::why::enabled() {
        let front = u.front.clone();
        let r = jit::front_read("boot declarations");
        let prog = r.of(&front).0;
        for (i, d) in prog.defs.iter().enumerate() {
            if prog.files.get(d.file as usize).and_then(|f| f.ast.items.get(d.item.0 as usize)).is_some() {
                let c = prog.why_def(crate::program::DefId(i as u32), "declaration");
                crate::why::event("item-decl", &c.file, c.line, &c.symbol, None);
            }
            if matches!(d.kind, crate::program::DefKind::Fn | crate::program::DefKind::AssocFn) {
                let c = prog.why_def(crate::program::DefId(i as u32), "declaration");
                crate::why::event("fn-decl", &c.file, c.line, &c.symbol, None);
            }
        }
    }
    let entry = crate::owner::call(crate::owner::Class::Program, || match main_def {
        Some(main_def) => {
            let id = {
                let _why = crate::why::enabled().then(|| {
                    let mut c = u.prog.why_def(main_def, "entry-point");
                    c.symbol = "run main stub before execution".into();
                    crate::why::enter(c)
                });
                u.fn_id(FnKey::Inst(main_def, Vec::new()))
            };
            crate::wasm_export::entry(u.wasm_export_id, id);
            u.entry(id)
        }
        None => 0,
    });
    // the native library's C code calls into the program: its stubs go to the unit's fns
    if let Err(error) = crate::owner::call(crate::owner::Class::Program, || bind_native_callbacks(&u, &callbacks, None)) {
        eprintln!("relax: {error}");
        return 1;
    }
    let up: *mut Unit = &mut *u;
    unsafe { RUN_UNIT = up };
    if let Err(e) = finish_window() {
        eprintln!("relax: {e}");
        crate::first_frame::no_window(&package, &e);
        return crate::check::finish_test_deps(1);
    }
    if !HAL_RUN.load(Ordering::Acquire) { crate::domain::register_boot(&package, u.syms.dom0()); }
    register_run_exit(u);
    // RELAX_TEST_BOOT_PANIC=1: the boot panics here, its unit published and the exit's
    // work registered (fixture/boot_panic.sh: the run's end and the exit's cache write meet the
    // unit an unwinding boot leaves, never a freed one)
    if std::env::var_os("RELAX_TEST_BOOT_PANIC").is_some() {
        panic!("RELAX_TEST_BOOT_PANIC: forced panic of the boot after its unit was published");
    }
    start_monitor(runtime, options, u.hydrate.clone());
    // RELAX_MEM_AT_MS=n[,m..]: the memory report (RELAX_MEM_REPORT=1) n ms after main starts,
    // without ending the run's summary (programs that never reach their exit summary: an app)
    if let Ok(v) = std::env::var("RELAX_MEM_AT_MS") {
        let mem_at_trim = runtime.mem_at_trim;
        let at: Vec<u64> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-mem-samples", move || {
            let t0 = std::time::Instant::now();
            for ms in at {
                let d = std::time::Duration::from_millis(ms).saturating_sub(t0.elapsed());
                if !crate::run_threads::sleep(d) {
                    return;
                }
                let up = unsafe { RUN_UNIT };
                if up.is_null() || !crate::memstat::enabled() {
                    continue;
                }
                crate::owner::call(crate::owner::Class::Program, || {
                    crate::memstat::print(&format!("at {} ms", ms), &crate::memreport::unit_sizes(unsafe { &*up }));
                });
                // RELAX_MEM_AT_TRIM=1: the allocator's free pages back to the system, then the report
                // again (how much of the footprint is freed-but-held memory a trim can return)
                if mem_at_trim {
                    let t = std::time::Instant::now();
                    crate::memstat::trim();
                    let ns = t.elapsed().as_secs_f64() * 1e3;
                    crate::owner::call(crate::owner::Class::Program, || {
                        crate::memstat::print(&format!("at {} ms after a {:.1} ms trim", ms, ns), &crate::memreport::unit_sizes(unsafe { &*up }));
                    });
                }
            }
        });
        }
    }
    // RELAX_STATS_AFTER_MS=n: print the compile totals and timeline n ms after boot (programs
    // that never exit: the counter's event loop)
    if let Some(ms) = std::env::var("RELAX_STATS_AFTER_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-stats-after", move || {
            if crate::run_threads::sleep(std::time::Duration::from_millis(ms)) {
                crate::owner::call(crate::owner::Class::Program, || summary("stats"));
            }
        });
        }
    }
    jit::enable_pipelining(options);
    jit::MAIN_TID.store(jit::current_thread_id(), Ordering::Relaxed);
    jit::open_manifest_window();
    // the manifest's slots before the first present: installed now, from its prelinked image
    let t_pre = Instant::now();
    // the main thread's owner waits are its program's (MAIN_ACC): the prelink and the seed walk
    // below wait on the owner for the start, not for a request of the program
    let acc_before: [u64; 12] = std::array::from_fn(|i| crate::owner::MAIN_ACC[i].load(Ordering::Relaxed));
    let prelink = if u.immutable_dispatch() { Default::default() } else { unsafe { jit::prelink_startup_report(up) } };
    if prelink.prelinked == 0 && warm_start.is_some() {
        if let Some(s) = prelink.stats.as_ref() {
            verbose!("relax cache: warm start without a prelinked startup image (image {}, {} stale, {} unresolved, {} had code)",
                if prelink.has_startup_image { "present" } else { "missing" }, s.prelink_changed, s.prelink_failed, s.prelink_had_code);
        }
    }
    if prelink.prelinked > 0 {
        // a warm start: the watcher (started below) takes edits once no demand compile runs
        jit::prelinked_start();
        if let Some(s) = prelink.stats.as_ref() {
            let ms = |ns: u64| ns as f64 / 1e6;
            verbose!("relax cache: prelinked {} startup slots and {} data objects in {:.1} ms (image read {:.1}, keys {:.1}, symbols {:.1}, placed+linked+installed {:.1}; {} naming a changed crate kept, checked in {:.1}; {} left lazy: {} stale, {} unresolved, {} had code)", s.prelinked, s.prelink_data, t_pre.elapsed().as_secs_f64() * 1e3,
                ms(s.prelink_parse_ns), ms(s.prelink_keys_ns), ms(s.prelink_syms_ns), ms(s.prelink_ns.saturating_sub(s.prelink_parse_ns + s.prelink_keys_ns + s.prelink_syms_ns + s.prelink_check_ns)),
                s.prelink_rekeyed, ms(s.prelink_check_ns), s.prelink_changed + s.prelink_failed + s.prelink_had_code, s.prelink_changed, s.prelink_failed, s.prelink_had_code);
        }
    }
    for (a, before) in crate::owner::MAIN_ACC.iter().zip(acc_before) {
        let now = a.load(Ordering::Relaxed);
        a.fetch_sub(now.saturating_sub(before).min(now), Ordering::Relaxed);
    }
    if let Some((n, present, uncached)) = warm_start {
        verbose!("relax: warm start, startup manifest of {} slots ({} before the first present, {} without cached code)", n, present, uncached);
    }
    crate::mainprof::start();
    MAIN_START_WALL.store(jit::wall_ns(), Ordering::Relaxed);
    let mut domain_inputs = None;
    #[cfg(unix)]
    let mut served_sources = None;
    // a live session: hot reload of the program's own sources (reload.rs); none for store sources
    if crate::layout::LIVE_SESSION.load(Ordering::Relaxed) {
        // the app domain this boot starts takes the same inputs (handoff below)
        let inputs = live_inputs.map(crate::reload::PendingInputs::finish);
        domain_inputs = if HAL_RUN.load(Ordering::Acquire) { inputs.as_ref().map(crate::zone_alloc::kept_clone) } else { None };
        #[cfg(unix)]
        if serve_tests {
            // (its requests look at the sources: no watcher)
            let scripts = g.script_inputs.iter().filter_map(|(krate, i)| match i {
                unitgraph::ScriptInput::Path { path, .. } | unitgraph::ScriptInput::Package { path, .. } => Some((path.clone(), g.env[*krate].iter().any(|(k, _)| k == "RELAX_SRC_STAMP"))),
                unitgraph::ScriptInput::Environment { .. } => None,
            }).filter(|(p, _)| !p.contains("/.cargo/registry/") && !p.contains("/.cargo/git/")).collect::<std::collections::BTreeSet<_>>();
            served_sources = Some(unsafe { crate::reload::TestSync::new(up, inputs.unwrap_or_default(), scripts.into_iter().collect(), boot_start) });
        } else {
            crate::reload::start_watcher(up, inputs.unwrap_or_default());
        }
        #[cfg(not(unix))]
        crate::reload::start_watcher(up, inputs.unwrap_or_default());
    }
    if !HARNESS_RUN.load(Ordering::Acquire) && std::env::var_os("RELAX_SCRIPT_DEPTH").is_none() {
        jit::start_cpu_budget();
    }
    jit::start_completion(up);
    // a one-shot `makepad test` run (not a live session): its tests are checked as they run, and
    // it ends in seconds -- no background check of its registry crates
    // the dependencies' bodies no build asked for are type-checked after the first frame; in a
    // live test session, the registry crates its tests see, from its tests on (never in a test's
    // child process)
    if !oneshot_test && !((harness || plain_test) && (self_exec || check)) {
        let mut registry = vec![None; u.prog.crates.len()];
        for (ci, c) in g.crates.iter().enumerate() {
            if c.registry && crate_of[ci] != u32::MAX {
                registry[crate_of[ci] as usize] = Some(format!("`{}` {}", g.pkg[ci].1, g.pkg[ci].2));
            }
        }
        let test_subjects = if harness || plain_test { test_subjects.clone() } else { Vec::new() };
        crate::typeck_bg::start(up, crate::typeck_bg::Scope { root, main: main_def, test_subjects, registry });
    }
    let platform = !test_startup && u.prog.crates.iter().any(|c| unitgraph::presents(&unitgraph::manifest_dir_of(c.root_path())));
    jit::live_needs_present(!live_tests && !test_startup && platform);
    jit::live_tests_session(live_tests);
    // a test harness never presents, nor does a program without the platform: no startup to wait out
    if test_startup { jit::startup_test(); } else { jit::startup_main(platform && !HARNESS_RUN.load(Ordering::Acquire)); }
    if HAL_RUN.load(Ordering::Acquire) && platform && !HARNESS_RUN.load(Ordering::Acquire) && !live_tests {
        crate::first_frame::arm(&package);
    }
    if let Some(p) = app_check.take() {
        let name = u.prog.syms.str(u.prog.crates[root as usize].name).to_string();
        crate::check::start_app_check(up, p, crate::zone_alloc::kept_clone(runtime), Box::new(move |errors: &[String]| {
            for e in errors {
                if crate::run_state::observed() { crate::run_state::diagnostic(None, crate::diag::from_legacy(e, "typeck")); }
                report("error", e);
                eprintln!("{}", e);
            }
            eprintln!("error: could not compile `{}` due to {} previous error{} (`{tool} run` checks the app's own crates whole beside main, as cargo builds them)",
                name, errors.len(), if errors.len() == 1 { "" } else { "s" }, tool = crate::tool_name());
        }));
    }
    relax_codegen::fncost::mark("boot done, calling main");
    // a restarted run's program is in and its main is called next: the restart completed (a hosted
    // app's, at its domain's load)
    if !live_tests && !HAL_RUN.load(Ordering::Acquire) { crate::hot_failure::restored(); }
    if desktop_boot { desktop_obs("entry"); }
    enter_program(&package, &workspace, &program_env, program_dir.as_deref(), live_tests);
    if crate::memstat::enabled() {
        crate::memstat::print("boot", &crate::memreport::unit_sizes(&u));
        let l: Vec<u64> = crate::parser::LAZY_STATS.iter().map(|x| x.load(Ordering::Relaxed)).collect();
        for (k, why) in crate::parser::LAZY_WHY.iter().enumerate() {
            if l[k * 2] > 0 {
                eprintln!("relax mem: fn bodies parsed at load, {}: {} bodies, {} MB parse working set", why, l[k * 2], l[k * 2 + 1] >> 20);
            }
        }
        let mut ms: Vec<(String, u64)> = crate::parser::LAZY_MACROS.lock().unwrap().iter().map(|(k, v)| (k.clone(), *v)).collect();
        ms.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if !ms.is_empty() {
            eprintln!("relax mem: macros keeping bodies eager: {}", ms.iter().take(15).map(|(k, v)| format!("{} {}", k, v)).collect::<Vec<_>>().join(", "));
        }
    }
    if runtime.profile {
        for extension in ["rs"] {
            let suffix = format!(".{extension}");
            let mut eager = 0usize;
            let mut deferred = 0usize;
            let mut parsed = 0usize;
            let mut body_files = 0usize;
            let mut files = std::collections::BTreeSet::new();
            for (path, file) in u.prog.file_paths.iter().zip(&u.prog.files) {
                if !path.ends_with(&suffix) { continue; }
                files.insert(path);
                for item in &file.ast.items {
                    if let crate::ast::ItemKind::Fn(sig, body, _) = item.kind {
                        eager += usize::from(body.is_some());
                        deferred += usize::from(file.ast.fn_sig(sig).lazy_body.is_some());
                    }
                }
                let bodies: usize = file.parts().map(|part| part.bodies.len()).sum();
                parsed += bodies;
                body_files += usize::from(bodies != 0);
            }
            eprintln!("source-file-demand: language={extension} unique_parsed={}", files.len());
            eprintln!("source-body-demand: language={extension} eager={eager} deferred={deferred} parsed_deferred={parsed} deferred_body_files={body_files}");
        }
    }
    // RELAX_BOOT_ONLY=1: stop here (boot timing / profiling)
    if runtime.boot_only && std::env::var_os("RELAX_BUILD_SCRIPT").is_none() {
        crate::why::event("boundary", "boot-done-before-main", 0, "", Some(crate::why::Cause::new("", 0, "boot-only", "application main has not run")));
        std::process::exit(0);
    }
    // cargo builds every path dependency before a test runs, so a dependency rustc rejects runs no
    // test. Its check ran beside the boot until here (check.rs start_test_deps); the tests wait for
    // its verdict. (They ran beside it: one met a compile error in its call and the others passed on
    // code that does not build, 11-08.)
    // (a run that is no test started no such check: 0) (Its wait is no quiet of the program's
    // start: jit::MainHeld.)
    let deps = {
        let _held = jit::MainHeld::new();
        crate::check::test_dep_errors()
    };
    if !deps.is_empty() {
        eprintln!("error: no test ran: a path dependency does not compile (`{tool} test` fails as `cargo test` does on code rustc rejects)", tool = crate::tool_name());
        return compile_failure(101, deps);
    }
    // A restarted harness can still refuse the edit until every path dependency passed.
    if live_tests { crate::hot_failure::restored(); }
    // a build script's run (relax-front unitgraph.rs run_one): confined when its parent and this
    // run, deciding over the same units (`script_confined`), both say so; a run where the two
    // differ is refused
    if std::env::var_os("RELAX_SCRIPT_DEPTH").is_some() || units.script.is_some() || crate::progenv::script_env_handed() {
        match (unitgraph::script_confined(&g.raw), &units.script) {
            (true, Some(folders)) => {
                let roots = match (main_def, crate::sandbox::script::roots_of(folders)) {
                    (Some(main_def), Ok(roots)) => (main_def, roots),
                    (None, _) => {
                        eprintln!("relax: a confined build script has no main: refused");
                        return 1;
                    }
                    (_, Err(e)) => {
                        eprintln!("relax: the confined build script cannot run: {e}");
                        return 1;
                    }
                };
                boot_over();
                let code = unsafe { crate::sandbox::script::run_main(up, root, roots.0, &roots.1) };
                flush_errors(true);
                return code;
            }
            (true, None) => {
                eprintln!("relax: this build script's run is confined (a registry or git package is among its units) and its parent named no folders for it: refused");
                return 1;
            }
            (false, Some(_)) => {
                eprintln!("relax: this build script's parent confined its run, and this run finds no registry or git package among its units under its policy: refused");
                return 1;
            }
            (false, None) if crate::progenv::script_env_handed() => {
                eprintln!("relax: this build script's run was handed a confined script's environment, and its units hold no registry or git package under its policy: refused");
                return 1;
            }
            (false, None) => {}
        }
    }
    // Arm after the compile checks and before the first constructor: it too can call exit.
    if plain_test && !harness {
        if let Some(save) = test_save {
            let subject = &g.crates[subject_ci];
            let name = units.roots.iter().map(|&i| &units.units[i]).find(|u| u.src_path == subject.src_path)
                .map_or(&subject.name, |u| &u.name);
            crate::harness::live::start_plain(name.clone(), save);
        }
    }
    // the platform's start code runs the program's constructors before its entry (sections.rs)
    if !entry_defs.is_empty() || harness || !exports_mode && !HAL_RUN.load(Ordering::Acquire) {
        // the program's own code runs on this thread from here (its constructors, then its
        // main): the boot is over, and a restart's end meets that code as it meets any of it
        boot_over();
        if let Err(e) = unsafe { crate::sections::run_constructors(up, root, None) } {
            eprintln!("relax: {e}");
            return crate::check::finish_test_deps(1);
        }
    }
    for (k, d) in entry_defs.iter().enumerate() {
        // speculative workers may be compiling (they add slots): the owner thread around fn_id
        let en = crate::owner::call(crate::owner::Class::Program, || {
            let id = u.fn_id(FnKey::Inst(*d, Vec::new()));
            u.entry(id)
        });
        let r = {
            let _program = crate::os::program_thread();
            unsafe { jit::call_jit(up, en, 0) }
        };
        flush_errors(true);
        match r {
            Ok(v) => verbose!("relax: entry {} returned {:#x} (t={:.0} ms)", entries[k], v, crate::clock::ms_since_start()),
            Err(p) => {
                let rep = crate::owner::call(crate::owner::Class::Program, || u.report(&p));
                eprintln!("relax: entry {} {}: {}\n  report: {}", entries[k], p.kind, p.message, rep);
            }
        }
    }
    if !entry_defs.is_empty() {
        return 0;
    }
    if exports_mode {
        // the exported fns' permanent addresses (lazy stubs: each compiles on its first call, on
        // whatever thread calls it); the unit outlives this call as it does for `main`
        let mut addrs = crate::zone_alloc::kept_with(|| Vec::with_capacity(export_defs.len()));
        for (name, d) in &export_defs {
            let en = crate::owner::call(crate::owner::Class::Program, || {
                let id = u.fn_id(FnKey::Inst(*d, Vec::new()));
                crate::wasm_export::export(id, name);
                u.entry_direct(id)
            });
            crate::zone_alloc::kept_with(|| addrs.push((name.clone(), en)));
        }
        *EXPORTS.lock().unwrap() = addrs;
        // the host calls these from its own threads, not through call_jit
        unsafe { jit::set_runtime_unit(up) };
        return 0;
    }
    if harness {
        if live_tests { crate::owner::call(crate::owner::Class::Program, || u.patch_gen = crate::harness::live::group()); }
        // the root crate and, in an integration test graph, every test target
        let pkg_dir = &g.pkg[g.root].0;
        let label = |ci: usize| {
            let p = &g.crates[ci].src_path;
            let rel = p.strip_prefix(pkg_dir.as_str()).map_or(p.as_str(), |r| r.trim_start_matches(['/', '\\']));
            let is_test_target = units.units.iter().any(|u| &u.src_path == p && u.kind.iter().any(|k| k == "test"));
            if is_test_target { rel.to_string() } else { format!("unittests {rel}") }
        };
        #[cfg(unix)]
        if let Some(sources) = served_sources {
            return unsafe { crate::test_serve::serve(u, up, root, &label(subject_ci), sources) };
        }
        let code = crate::harness::run(u, up, &[(label(subject_ci), root)]);
        let code = crate::check::finish_test_deps(code);
        flush_errors(true);
        failed_bodies_line();
        return code;
    }
    let main_def = main_def.expect("a run without --exports has main");
    if HAL_RUN.load(Ordering::Acquire) {
        unsafe { jit::set_runtime_unit(up) };
        // The app domain is this very graph, resolved, verified and built a moment ago in this
        // process: it takes it instead of resolving the package again (domain.rs start_prepared).
        let handoff = Handoff::Resolved(Resolved { units, g, order, cfgs, live_inputs: domain_inputs.map(crate::reload::PendingInputs::ready), scripts: None, pending_script_crates, profile_checks, host_checks, app_roots: resolved_app_roots }, desktop_write);
        let spec = crate::domain::AppSpec { package, cargo_flags, units_json, argv: Some(prog_args), ..Default::default() };
        // the boot goes on in the app domain's load, which ends it (before it can, as it starts)
        let result = start_hosted(spec, handoff);
        if result.is_ok() && !domain_packages.is_empty() { crate::domain::run_vehicle(up, domain_packages); }
        return match result {
            Ok(()) => 0,
            Err(e) => { eprintln!("relax: {e}"); 1 }
        };
    }
    if !domain_packages.is_empty() { crate::domain::run_vehicle(up, domain_packages); }
    let r = match main_call(u, main_def, entry) {
        Ok((target, arg)) => {
            let _program = crate::os::program_thread();
            if let Some(write) = desktop_write { write.start(); }
            unsafe { jit::call_jit(up, target, arg) }
        }
        Err(e) => {
            eprintln!("relax: {e}");
            return crate::check::finish_test_deps(1);
        }
    };
    let code = match r {
        Ok(_) => 0,
        Err(p) => {
            // The message now, on this thread (it needs no compiler state): a panic is
            // never silent, whatever the exit's cleanup gets to. Its report (backtrace
            // on the owner thread) is the cleanup worker's, after the compilers stopped.
            eprintln!("relax: main {}: {}", p.kind, p.message);
            let _ = RUN_PANIC.set(p);
            101
        }
    };
    // (threads the program spawned may still run, and compile, until the process exits, as under
    // rustc where returning from main exits with detached threads still running: the unit stays)
    crate::check::finish_test_deps(code)
}

/// The booted program's crates: (crate name, package dir), in graph order.
static CRATE_DIRS: relax_session::sync::Mutex<Vec<(String, String)>> = relax_session::sync::Mutex::new(Vec::new());

/// The crates of the program `cmd_run` booted, by name, with their package directories (a host
/// serving the program's resources: the web trace host maps `/<crate>/<path>` to them).
pub fn crate_dirs() -> Vec<(String, String)> {
    CRATE_DIRS.lock().unwrap().clone()
}

/// What `--exports` published: (symbol, address) of each exported fn, in program order.
static EXPORTS: relax_session::sync::Mutex<Vec<(String, u64)>> = relax_session::sync::Mutex::new(Vec::new());

/// The symbols (and their callable addresses) a `cmd_run` with `--exports` published.
pub fn exports() -> Vec<(String, u64)> {
    EXPORTS.lock().unwrap().clone()
}

/// The last boot phase that finished ("unit graph", "build scripts", ...), for a host's progress
/// display, and how many crates the front end has loaded of how many (tui.rs counters).
pub fn progress() -> (String, u32, u32) {
    let phase = PHASES.lock().unwrap().last().map(|p| p.0.split(" (").next().unwrap_or(&p.0).to_string()).unwrap_or_default();
    (phase, crate::tui::LOAD_DONE.load(Ordering::Relaxed), crate::tui::LOAD_TOTAL.load(Ordering::Relaxed))
}

/// The C-ABI fns carrying `#[no_mangle]` (symbol = the fn's name) or `#[export_name = ".."]` whose
/// symbol starts with one of `prefixes`. A symbol defined twice is an error: the host would bind
/// one of the two silently.
pub(crate) fn exported_fns(prog: &crate::program::Program, prefixes: &[String]) -> Result<Vec<(String, DefId)>, String> {
    let mut out: Vec<(String, DefId)> = Vec::new();
    for (di, d) in prog.defs.iter().enumerate() {
        if d.kind != DefKind::Fn {
            continue;
        }
        let f = &prog.files[d.file as usize];
        let mut symbol = None;
        for a in f.ast.list(f.ast.item(d.item).attrs) {
            let toks: Vec<&str> = (a.toks.lo..a.toks.hi).map(|t| f.tok_text(t)).collect();
            // `#[no_mangle]`, `#[unsafe(no_mangle)]`, `#[export_name = ".."]`, `#[unsafe(export_name = "..")]`
            if toks.contains(&"no_mangle") {
                symbol = Some(prog.name(DefId(di as u32)).to_string());
            } else if let Some(k) = toks.iter().position(|t| *t == "export_name") {
                if let (Some(&"="), Some(lit)) = (toks.get(k + 1), toks.get(k + 2)) {
                    symbol = Some(crate::lit::unescape_str(lit));
                }
            }
        }
        let Some(symbol) = symbol else { continue };
        if !prefixes.iter().any(|p| symbol.starts_with(p.as_str())) {
            continue;
        }
        if let Some((_, other)) = out.iter().find(|(s, _)| *s == symbol) {
            return Err(format!("`{symbol}` is defined twice ({} and {})", prog.def_path(*other), prog.def_path(DefId(di as u32))));
        }
        out.push((symbol, DefId(di as u32)));
    }
    if out.is_empty() {
        return Err(format!("no exported fn starts with {}", prefixes.join(" or ")));
    }
    Ok(out)
}

/// native::Resolvable for this process: the libraries loaded, which of the symbols the
/// dynamic loader binds (what a native library's import resolves to without the program),
/// searched as the program's own foreign calls are (proc::find_any). A library is the one the
/// linker took: `lib<name>.so` (`.dylib`) of the first of the scripts' search folders that holds
/// one, else the one the loader finds by its name. A library loaded from a search folder is given
/// back after the lookup: the search folders are the linker's, and the run loads the library
/// where the loader finds it (the program's rpath, the loader's path), as the rustc-built binary
/// does. Kept loaded, it answered a native library's `@rpath` dependency on macOS (dyld matches a
/// loaded image by its install name) where the rustc-built binary cannot load it.
fn native_resolvable(names: &[String], dylibs: &[String], frameworks: &[String], search: &[String]) -> Vec<bool> {
    let ext = if cfg!(target_os = "macos") { "dylib" } else { "so" };
    let mut linked_only = Vec::new();
    for l in dylibs {
        let linked = search.iter().map(|d| format!("{d}/lib{l}.{ext}")).find(|p| std::path::Path::new(p).is_file());
        match linked.map(|p| crate::os::proc::load_path(&p)) {
            Some(Ok(handle)) => linked_only.push(handle),
            _ => {
                let _ = crate::os::proc::load_library(l, false) || crate::os::proc::load_library_versioned(l);
            }
        }
    }
    for f in frameworks {
        let _ = crate::os::proc::load_library(f, true);
    }
    let found = names.iter().map(|n| {
        let Ok(c) = std::ffi::CString::new(n.as_str()) else { return false };
        unsafe { !crate::os::proc::find_any(c.as_ptr().cast()).is_null() }
    }).collect();
    for handle in linked_only {
        crate::os::proc::unload(handle);
    }
    found
}

#[cfg(test)]
mod native_tests {
    /// A symbol the process provides (libc's) is no callback of the program; an unknown one is.
    #[test]
    fn native_resolvable_finds_process_symbols() {
        let names = ["strlen", "malloc", "relax_native_no_such_symbol"].map(String::from);
        assert_eq!(super::native_resolvable(&names, &[], &[], &[]), [true, true, false]);
    }

    /// Domain 2 of an edited package (its `#[no_mangle]` fn another DefId) does not take the
    /// slots live domain 1 bound; the same code, a restart and a binder that ended do.
    #[test]
    fn an_edited_relaunch_does_not_rebind_a_live_domains_callbacks() {
        use crate::program::DefId;
        let (slot, old_fn, new_fn) = (0x1000usize, DefId(7), DefId(9));
        let owners = [(slot, Some(1), old_fn)];
        let live = |o: Option<u32>| o == Some(1);
        assert_eq!(super::slot_conflict(&owners, Some(2), &[(slot, new_fn)], live), Some((slot, Some(1), old_fn)));
        assert_eq!(super::slot_conflict(&owners, Some(2), &[(slot, old_fn)], live), None);
        assert_eq!(super::slot_conflict(&owners, Some(1), &[(slot, new_fn)], live), None);
        assert_eq!(super::slot_conflict(&owners, Some(2), &[(slot, new_fn)], |_| false), None);
        assert_eq!(super::slot_conflict(&owners, Some(2), &[(0x2000, new_fn)], live), None);
    }
}

/// The callback stubs of an `--allow-c` native library (front native_stub.rs): the library and
/// its crates, and per symbol its C code calls into the program the stub's pointer slot, the
/// `#[no_mangle]` fn it goes to and the symbol.
#[derive(Default)]
pub(crate) struct NativeCallbacks {
    lib: String,
    crates: String,
    slots: Vec<(usize, DefId, String)>,
    stub_count: usize,
}

/// --allow-c's native libraries (handle, file, load base once a symbol of theirs was found): the
/// program's own C, whose definitions its extern blocks bind to first.
static NATIVE_BUNDLES: std::sync::Mutex<Vec<(usize, std::path::PathBuf, usize)>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn note_native_bundle(handle: usize, path: &str) {
    let file = std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path));
    let mut bundles = NATIVE_BUNDLES.lock().unwrap_or_else(|e| e.into_inner());
    if !bundles.iter().any(|b| b.0 == handle) {
        crate::zone_alloc::kept_with(|| bundles.push((handle, file, 0)));
    }
}

/// (tests) The native libraries noted so far (reload_host's test of the next run, unix only).
#[cfg(all(test, unix))]
pub(crate) fn native_bundle_count() -> usize {
    NATIVE_BUNDLES.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// `name`'s address when an --allow-c native library defines it itself: what the system linker
/// binds first for a static library the program links. A process-wide lookup (RTLD_DEFAULT) finds
/// the first image that defines the name, which can be a system library the host loaded before
/// (macOS: libsqlite3 behind its frameworks, so a bundled SQLite ran as the system's; relax issue
/// 78). A name the library only imports resolves in the library it comes from, not here.
pub(crate) fn native_definition(name: &str) -> Option<u64> {
    let mut bundles = NATIVE_BUNDLES.lock().unwrap_or_else(|e| e.into_inner());
    for (handle, file, base) in bundles.iter_mut() {
        let p = crate::os::proc::symbol_in(*handle, name);
        if p == 0 {
            continue;
        }
        let Some((image, image_file)) = crate::os::proc::image_of(p) else { continue };
        if *base == 0 && std::fs::canonicalize(&image_file).is_ok_and(|f| f == *file) {
            *base = image;
        }
        if *base != 0 && image == *base {
            return Some(p as u64);
        }
    }
    None
}

pub(crate) fn native_receipt() -> Option<&'static str> { TESTS_NATIVE.get().map(String::as_str) }

fn read_stub_name(at: &mut *const u8) -> String {
    // SAFETY: native_stub emits a table of consecutive NUL-terminated names.
    let s = unsafe { std::ffi::CStr::from_ptr(*at as *const std::ffi::c_char) };
    *at = unsafe { at.add(s.to_bytes().len() + 1) };
    s.to_string_lossy().into_owned()
}

fn native_stubs(handle: usize) -> Option<(usize, Vec<String>, *const u8)> {
    let names = crate::os::proc::symbol_in(handle, crate::native_stub::NAMES);
    let slots = crate::os::proc::symbol_in(handle, crate::native_stub::SLOTS);
    if names == 0 || slots == 0 {
        return None;
    }
    let mut at = names as *const u8;
    let mut stubs = Vec::new();
    loop {
        let name = read_stub_name(&mut at);
        if name.is_empty() {
            break;
        }
        stubs.push(name);
    }
    Some((slots, stubs, at))
}

/// The stubs of the library `handle`, each matched to the program's fn of its name (one of the
/// loader's crates, `crates`: a domain's own, None: any); a symbol no fn defines is the error a
/// linker would report, except in a program that links only some of the library's packages
/// (`partial`): there the C that calls it is a package's the program does not link, and its slot
/// stays unbound (relax issue 174). So does a symbol only archive members call that a linker
/// would not take for the program: the library links every member, the program's imports pick
/// the ones it needs as a linker's do (native_stub member_table, relax issue 197).
fn native_callbacks(prog: &crate::program::Program, n: &crate::native::NativeLib, handle: usize, crates: Option<&std::collections::HashSet<u32>>) -> Result<NativeCallbacks, String> {
    let Some((slots, stubs, mut at)) = native_stubs(handle) else { return Ok(NativeCallbacks::default()) };
    let in_crates = |k: u32| crates.is_none_or(|c| c.contains(&k));
    let exports = crate::global_asm::exported_fns_of(prog, in_crates);
    let mut out = Vec::new();
    let mut needed: Option<std::collections::HashSet<String>> = None;
    for (i, name) in stubs.iter().enumerate() {
        let here = slots + 8 * i;
        if let Some(&d) = exports.get(name) {
            out.push((here, d, name.clone()));
            continue;
        }
        if n.partial {
            continue;
        }
        // read once, at the first symbol no fn defines: a library linked before the table has
        // every callback needed
        let needed = needed.get_or_insert_with(|| {
            let magic = crate::native_stub::MEMBERS.as_bytes();
            // compared byte by byte: after an old library's names come the traps' messages, which have no NUL
            let has_table = (0..=magic.len()).all(|k| unsafe { *at.add(k) } == magic.get(k).copied().unwrap_or(0));
            if !has_table {
                return stubs.iter().cloned().collect();
            }
            read_stub_name(&mut at);
            let mut table = Vec::new();
            loop {
                let t = read_stub_name(&mut at);
                if t.is_empty() {
                    break;
                }
                table.push(t);
            }
            let imports = crate::global_asm::foreign_names_of(prog, in_crates);
            crate::native_stub::needed_callbacks(&table, &stubs, &|s| imports.contains(s))
        });
        if needed.contains(name) {
            return Err(format!("cannot load {} (--allow-c native library of {}): its C code calls `{}`, which no library and no `#[no_mangle]` fn of the program defines", n.path, n.crates.join(", "), name));
        }
    }
    Ok(NativeCallbacks { lib: n.path.clone(), crates: n.crates.join(", "), stub_count: stubs.len(), slots: out })
}

/// Who bound each callback slot of the process's native libraries: (slot, the run (None) or a
/// domain, the fn). The run's (`reset_statics`): its binders end with the run and its fns are the
/// ended program's, so to the next run an entry names a domain id that may be another app's and
/// a fn of no program it has. The slots themselves stay with the library (loaded for the process),
/// and the next run binds them again before its first call into it.
static SLOT_OWNERS: relax_session::sync::Mutex<Vec<(usize, Option<crate::domain::DomainId>, DefId)>> = relax_session::sync::Mutex::new(Vec::new());

/// The first of `slots` (slot, fn) that `owner` must not take: one another binder that is still
/// `live` holds with a different fn (slot, that binder, its fn). One library serves every
/// domain, so its slots are one table: a domain of the same code binds the same fns, a restart
/// (the same binder) and a binder that ended rebind.
fn slot_conflict(owners: &[(usize, Option<crate::domain::DomainId>, DefId)], owner: Option<crate::domain::DomainId>, slots: &[(usize, DefId)], live: impl Fn(Option<crate::domain::DomainId>) -> bool) -> Option<(usize, Option<crate::domain::DomainId>, DefId)> {
    slots.iter().find_map(|&(slot, d)| owners.iter().find(|o| o.0 == slot && o.1 != owner && o.2 != d && live(o.1)).copied())
}

/// Points the native library's callback stubs at the unit's fns (their callable addresses, as a
/// fn pointer handed to C has them) before the program's first call into the library, for
/// `owner` (None: the run, else a domain). A domain of an edited package whose fns differ from
/// those a live domain bound is refused: the library's C code would call the other's fns.
pub(crate) fn bind_native_callbacks(u: &Unit, cb: &NativeCallbacks, owner: Option<crate::domain::DomainId>) -> Result<(), String> {
    let _k = crate::zone_alloc::kept();
    let mut owners = SLOT_OWNERS.lock().unwrap_or_else(|e| e.into_inner());
    let slots: Vec<(usize, DefId)> = cb.slots.iter().map(|s| (s.0, s.1)).collect();
    let live = |o: Option<crate::domain::DomainId>| o.is_none_or(|id| crate::domain::info(id).is_some_and(|i| matches!(i.state, crate::domain::DomainState::Compiling(_) | crate::domain::DomainState::Running)));
    if let Some((slot, other, was)) = slot_conflict(&owners, owner, &slots, live) {
        let &(_, d, ref name) = cb.slots.iter().find(|s| s.0 == slot).expect("a conflicting slot is one of these");
        if was == crate::program::NO_DEF { return Err(format!("native callback {name} is bound to the running pool image")); }
        let who = |o: Option<crate::domain::DomainId>| o.map_or("the run".to_string(), |id| format!("domain {id}"));
        return Err(format!(
            "cannot bind {} (--allow-c native library of {}) for {}: its C code calls `{}`, which {} bound to its own `{}` (this one is `{}`); one library serves both, so restart {} to pick up the edit",
            cb.lib, cb.crates, who(owner), name, who(other), u.prog.def_path(was), u.prog.def_path(d), who(other)
        ));
    }
    for &(slot, d) in &slots {
        let addr = crate::global_asm::fn_addr(u, d)?;
        unsafe { (*(slot as *const std::sync::atomic::AtomicU64)).store(addr, Ordering::Release) };
        owners.retain(|o| o.0 != slot);
        owners.push((slot, owner, d));
    }
    Ok(())
}

/// Load the libraries selected by a domain. The calling compile job keeps
/// the live unit at `up` valid through callback discovery.
pub(crate) unsafe fn link_domain_libraries(up: *mut Unit, root: u32, g: &crate::unitgraph::Graph) -> Result<(usize, Vec<String>, NativeCallbacks), String> {
    let (crates, attrs) = {
        let read = jit::front_read("domain link attributes");
        let prog = read.unit(up).0;
        if prog.session.options.no_codegen { return Ok((0, Vec::new(), NativeCallbacks::default())); }
        let crates = crate::domain::domain_crates(prog, root);
        let attrs = link_attr_libs(prog, Some(&crates));
        (crates, attrs)
    };
    // Loading a native library can run arbitrary initializers. No compiler
    // lock is held for the OS call or the search through library paths.
    link_libraries(&g.link_libs, &g.link_search, g.native.as_ref(), attrs, |n, handle| {
        let read = jit::front_read("domain native exports");
        native_callbacks(read.unit(up).0, n, handle, Some(&crates))
    })
}

/// Loads the libraries the build scripts link (one a confined script named never from the working
/// folder: os/proc.rs `load_library_outside_cwd`) and the ones `#[link]` blocks of the files of
/// `crates` name (None: every crate): (how many, the optional ones not found, the native library's callbacks
/// to bind once the unit is made). A native bundle's load failure is fatal, with the loader's
/// diagnostic and the crates it carries, and so is a callback the program does not define.
/// The native library's callbacks are the fns of `crates` (a domain's; None: any).
pub(crate) fn link_libraries_collected(prog: &crate::program::Program, link_libs: &[(String, bool, bool)], link_search: &[String], native: Option<&crate::native::NativeLib>, crates: Option<&std::collections::HashSet<u32>>, collected: Option<&crate::cache::CollectedCache>) -> Result<(usize, Vec<String>, NativeCallbacks), String> {
    // no-codegen mode: nothing is linked at run time -- native code is the host binary's, and
    // the program reaches only the symbols the host exports (jit.rs foreign_addr)
    if prog.session.options.no_codegen {
        return Ok((0, Vec::new(), NativeCallbacks::default()));
    }
    let t_scan = Instant::now();
    let attr_libs = link_attr_libs_collected(prog, crates, collected);
    if crate::preload::trace() {
        eprintln!("boot-trace: link scan of {} crate(s) {:.2} ms ({} libraries)", crates.map_or(prog.crates.len(), |c| c.len()), t_scan.elapsed().as_secs_f64() * 1e3, attr_libs.len());
    }
    link_libraries(link_libs, link_search, native, attr_libs, |n, handle| native_callbacks(prog, n, handle, crates))
}

fn link_libraries(link_libs: &[(String, bool, bool)], link_search: &[String], native: Option<&crate::native::NativeLib>,
    attr_libs: Vec<(String, bool)>, bind: impl FnOnce(&crate::native::NativeLib, usize) -> Result<NativeCallbacks, String>,
) -> Result<(usize, Vec<String>, NativeCallbacks), String> {
    let mut missing = Vec::new();
    // load_library looks for Windows import libraries in the build scripts' folders.
    crate::os::proc::add_link_search(link_search);
    // `--allow-c`: the native dependencies' library (front native.rs), its symbols global
    let mut callbacks = NativeCallbacks::default();
    if let Some(n) = native {
        let loaded = crate::os::proc::load_path(&n.path).map_err(|error| {
            format!("cannot load {} (--allow-c native library of {}): {}", n.path, n.crates.join(", "), error)
        }).and_then(|handle| bind(n, handle).inspect(|_| note_native_bundle(handle, &n.path)));
        // a library that does not load is not kept: what its link found (the libraries, which of
        // its imports are the program's callbacks) can be what changed since, and the next run
        // links it again
        callbacks = loaded.inspect_err(|_| { let _ = std::fs::remove_file(&n.path); })?;
    }
    let provided_static = |name: &str| native.is_some_and(|n| n.statics.iter().any(|s| s == name));
    for (name, fw, outside_cwd) in link_libs {
        let loaded = if *outside_cwd { crate::os::proc::load_library_outside_cwd(name, *fw) } else { crate::os::proc::load_library(name, *fw) };
        if !loaded && (*fw || !crate::os::proc::load_library_versioned(name)) {
            missing.push(name.clone());
        }
    }
    // what the system linker would have linked: every library an active extern block names
    // with #[link] (frameworks register their Objective-C classes and protocols on load, and
    // the program looks those up by name at run time)
    let mut n_link = link_libs.len();
    for (name, fw) in attr_libs {
        if link_libs.iter().any(|l| l.0 == name && l.1 == fw) || provided_static(&name) {
            continue;
        }
        n_link += 1;
        if !crate::os::proc::load_library(&name, fw) && (fw || !crate::os::proc::load_library_versioned(&name)) {
            missing.push(name);
        }
    }
    Ok((n_link, missing, callbacks))
}

/// The native run host: the OS loop starts before compilation, the graph opens a host window,
/// and the compiled program starts as an ordinary domain. No HAL dependency in the compiler.
pub struct MainHost {
    /// Android lends the Activity directly to the process app until the WM hosts child domains.
    pub domain_zero: bool,
    pub run: fn(Box<dyn FnMut() -> i32 + Send>) -> i32,
    pub open: fn(&str, &str) -> Result<(), String>,
    pub start: fn(crate::domain::AppSpec) -> Result<(), String>,
    /// The program turned out to draw nothing (first_frame): its load screen closes, the run goes on.
    pub batch: fn(),
    /// What an app's start does before its compile (`cmd_run_app`: getting its source), in its window.
    pub status: fn(&str),
    /// A run's threads have ended (`run_end`): the app's session goes, with what it held of the
    /// GPU, and the window back to the host.
    pub end_app: fn(),
    /// A run ended in place (`run_end`): the host starts the next one, its window stays; after a
    /// run that failed its app check (`run_end::take_check_failure`), one that waits for the next
    /// save or the window's Restart, as a failed build's does. False: it started none (it has no
    /// run window).
    pub next_run: fn() -> bool,
    /// The host has no run and waits for a fix: a build that failed before the app started, or a
    /// run that failed its app check. The next save or relaunch starts the next one.
    pub held: fn() -> bool,
}

/// The host's half of a batch program (`MainHost::batch`).
pub(crate) fn batch_program() {
    if let Some(host) = MAIN_HOST.get() { (host.batch)(); }
}

static MAIN_HOST: std::sync::OnceLock<MainHost> = std::sync::OnceLock::new();
static HOSTED_RUN: AtomicBool = AtomicBool::new(false);
/// The host's UI thread (its OS id): the one `cmd_run` hands to the host's main loop (`MainHost::run`)
/// in a hosted run, the process's main thread, which runs the window: its drawing, its input, the
/// run's own screens. 0: no run is hosted.
static HOST_THREAD: AtomicU64 = AtomicU64::new(0);

/// The host's UI thread ([`HOST_THREAD`]); 0 when no run is hosted.
pub(crate) fn host_thread() -> u64 {
    HOST_THREAD.load(Ordering::Acquire)
}
/// The path dependencies of `makepad test`'s crates under test (`subjects`), of `path_crates` (the
/// graph's crates that are no registry package's): what its run checks whole beside the tests
/// (check.rs start_test_deps) and validates as a run validates the app's own crates. Not the
/// subjects, a proc macro or Relax's std; a test graph's other targets are not a subject's.
fn test_dep_crates(prog: &crate::program::Program, path_crates: &[u32], subjects: &[u32]) -> Vec<u32> {
    use crate::vfs::canonical as canon;
    let std_dir = format!("{}/", canon(&crate::std_dir()).trim_end_matches('/'));
    let seen: Vec<u32> = subjects.iter().flat_map(|&s| crate::check::dependency_closure(prog, s)).collect();
    let mut crates: Vec<u32> = path_crates.iter().copied().filter(|k| {
        let c = &prog.crates[*k as usize];
        !subjects.contains(k) && seen.contains(k) && !c.proc_macro
            && !matches!(prog.syms.str(c.name), "core" | "alloc" | "std" | "proc_macro")
            && !canon(c.root_path()).starts_with(&std_dir)
    }).collect();
    crates.sort_unstable();
    crates.dedup();
    crates
}

/// `makepad run --harness` (`makepad test`): the program is a test harness.
static HARNESS_RUN: AtomicBool = AtomicBool::new(false);
pub(crate) static TEST_HARNESS_MODE: AtomicBool = AtomicBool::new(false);

/// A package binary its integration test started (CARGO_BIN_EXE_<name>): the receipt of the native
/// build the test's run made (unitgraph `Inherit::Binary`, relax issue 151).
static TESTS_NATIVE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// `makepad run --harness` over targets that link different global allocators: each test or bin
/// target of the graph again in a run of its own (this command line with that one target
/// selected), one after the other; their combined verdict. The root lib (an integration test
/// graph's plain lib) has no tests of its own and is not run.
/// `makepad test`: the crates under test (the lib or bins built cfg(test), the integration test
/// targets) are type- and borrow-checked whole before any test runs, as `cargo test` compiles
/// them first: an unresolved import or a type error anywhere in them fails the run, not only the
/// test that reaches it (a test whose body did not compile used to fail alone at run time while
/// the others passed). Prints the errors as `makepad check` does and returns them.
pub(crate) fn check_test_subjects(u: &mut Unit, root: u32, subjects: &[u32], harness: bool, self_exec: bool) -> Vec<String> {
    use crate::borrowck::lazy::StoredVerdict;
    let t0 = Instant::now();
    u.tcx.check_coherence_of(&u.prog, Some(subjects));
    let mut pre: Vec<String> = Vec::new();
    let derive = crate::macro_reg::derive_failures();
    for &k in subjects {
        pre.extend(crate::check::own_errors(&u.prog, k, &u.prog.errors, "resolve"));
        pre.extend(crate::check::own_errors(&u.prog, k, &u.tcx.errors, "typeck"));
        pre.extend(crate::check::own_errors(&u.prog, k, &derive, "macro"));
    }
    // a test's run of its own binary (each child of a test that spawns itself) is the program its
    // parent's check passed before any test ran, as a test binary cargo built runs again with
    // nothing compiled: it checks nothing again, whatever lint level its environment names then
    // (a test sets one for a check of its own), and its load records no uses for the lints
    // (run.rs test_lints). Else subjects whose every input -- their every file, their
    // dependencies, the Relax build and its options -- is a clean check's (cache.rs
    // crate_check_key) are not checked again: a run after an edit elsewhere. Not with a
    // command-line lint level (not in the key).
    let mode = if harness { 2 } else { 1 };
    let keys: Option<Vec<u128>> = match u.cache.as_ref() {
        Some(c) if !self_exec && crate::check::BOOT_SKIPPED.get().is_some() && !relax_types::lint::cmdline_set() => {
            let c = unsafe { &mut *c.get() };
            subjects.iter().map(|&k| c.crate_check_key(k, crate::check::skipped_text_hash(k), mode)).collect()
        }
        _ => None,
    };
    let t1 = Instant::now();
    let files = u.prog.files.len();
    unsafe { jit::load_skipped_of(&mut *u, subjects) };
    let t2 = Instant::now();
    // (a check that passed with warnings stored them, as cargo replays a fresh crate's: printed
    // again here)
    let stored: Option<Vec<String>> = if !pre.is_empty() { None } else if self_exec { Some(Vec::new()) } else {
        keys.as_ref().zip(u.cache.as_ref()).and_then(|(keys, c)| {
            let c = unsafe { &*c.get() };
            if keys.iter().all(|&k| matches!(c.borrowck_stored(k), Some(StoredVerdict::Clean))) { Some(Vec::new()) } else { c.test_warnings(keys) }
        })
    };
    let (errors, warnings) = match &stored {
        Some(w) => (Vec::new(), w.clone()),
        None => crate::check::check_subjects(u, root, subjects, pre, harness),
    };
    // the summary on every run, a clean one too ("0 warnings"), so a run that checked and found
    // nothing reads differently from one that did not check (a stored verdict is a check's)
    if !self_exec {
        if !crate::diag::enabled() {
            for w in &warnings { stderr_line!("{}", w); }
        }
        match warnings.len() {
            1 => stderr_line!("relax test: 1 warning"),
            n => stderr_line!("relax test: {n} warnings"),
        }
    }
    verbose!("relax: test check: coherence {:.0} ms, skipped files' load {:.0} ms ({} files), check {:.0} ms{}",
        (t1 - t0).as_secs_f64() * 1e3, (t2 - t1).as_secs_f64() * 1e3, u.prog.files.len() - files, t2.elapsed().as_secs_f64() * 1e3,
        match &stored { Some(_) if self_exec => " (its parent's)", Some(w) if w.is_empty() => " (its crates' clean verdicts are stored)", Some(_) => " (its crates' verdicts are stored, with their warnings)", None => "" });
    if errors.is_empty() && stored.is_none() {
        if let (Some(keys), Some(c)) = (keys, u.cache.as_ref()) {
            let c = unsafe { &mut *c.get() };
            if warnings.is_empty() {
                for k in keys { c.record_borrowck(k, StoredVerdict::Clean); }
            } else {
                c.record_test_warnings(&keys, &warnings);
            }
        }
    }
    errors.into_iter().map(|d| format!("{}:{}:{}: error[{}]: {}", d.file, d.line, d.col, d.code, d.message)).collect()
}

/// The variables a run sets for its program that name that run: its start, when main was
/// called, its cache's state, its session log, the file its first frame is reported in, its
/// command line (whose first word is the run's own executable, a link in a folder named by its
/// pid: selfexe.rs) and whether it added `--silent` to it. A program's children inherit them (a
/// test's run of its own binary, a `makepad check` it starts); they steer no check
/// (check_reuse.rs env_key). With the per-run link in the key, a test's second run of its own
/// binary found no verdict the first stored (check_reuse_tests: 11 reds after the link landed).
/// A native build named by the environment (`name`), taken when it is a receipt of this run dir as
/// a run wrote it (native.rs receipt_in); else this run builds its own, said in one line. It
/// grants nothing: only a run with `--allow-c` uses it (relax issue 168).
fn run_dir_receipt(name: &str, receipt: String, run_dir: &str) -> Option<String> {
    match crate::native::receipt_in(&receipt, run_dir) {
        Ok(()) => Some(receipt),
        Err(why) => {
            eprintln!("relax run: {name} is not taken ({why}); this run builds its own native packages");
            None
        }
    }
}

pub(crate) const RUN_STATE_VARS: [&str; 8] = ["RELAX_STARTUP_T0", "RELAX_MAIN_MS", "RELAX_CACHE_STATE", "RELAX_LIVE_LOG", "RELAX_REPORT_TO", "RELAX_SELF_EXEC", "RELAX_SELF_EXEC_SILENT_ADDED", "RELAX_RUN_NATIVE"];

/// Locations only: the keys hold the workspace's, the run dir's and std's paths in their anchored
/// spelling (a crate's root and files, std's among them), VFS content hashes cover edits, the read
/// log changes no checked input, RELAX_STD_AUTO is RELAX_STD's spelling of an automatic choice, and
/// the loader's executable is where its build lies (codegen_id is the build). Their spellings can
/// leave env_key.
pub(crate) const RUN_LOCATING_VARS: [&str; 7] = ["RELAX_WORKSPACE", "RELAX_EDITS", "RELAX_CACHE_DIR", "RELAX_READ_LOG", "RELAX_STD", "RELAX_STD_AUTO", "RELAX_LOADER"];

static HAL_RUN: AtomicBool = AtomicBool::new(false);
static APP_DOMAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn set_app_domain(id: u32) { APP_DOMAIN.store(id, Ordering::Release); }
pub fn app_domain() -> Option<u32> {
    let id = APP_DOMAIN.load(Ordering::Acquire);
    (id != 0).then_some(id)
}

/// Registers the host for programs that link the HAL (once, before `cmd_run`).
pub fn set_main_host(host: MainHost) {
    let _ = MAIN_HOST.set(host);
}

fn link_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_LINK_TRACE").is_some())
}

/// (name, framework) of every `#[link(name = .., kind = ..)]` on an extern block whose items
/// are active (got definitions), or an empty link-only block without a cfg, in the files of the
/// selected crates (None: every crate). A domain selects all of its crates, the ones another load
/// recorded included: a load stopped before its link leaves its recorded crates unlinked, and a
/// library loaded twice is the one already loaded.
pub(crate) fn link_attr_libs(prog: &crate::program::Program, crates: Option<&std::collections::HashSet<u32>>) -> Vec<(String, bool)> {
    link_attr_libs_collected(prog, crates, None)
}

pub(crate) fn link_attr_libs_collected(prog: &crate::program::Program, crates: Option<&std::collections::HashSet<u32>>, collected: Option<&crate::cache::CollectedCache>) -> Vec<(String, bool)> {
    if !link_trace() {
        if let Some(libs) = crate::cache::cached_link_attr_libs(prog, crates, collected) {
            return libs;
        }
    }
    link_attr_libs_live(prog, crates)
}

pub(crate) fn link_attr_libs_live(prog: &crate::program::Program, crates: Option<&std::collections::HashSet<u32>>) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for (fi, f) in prog.files.iter().enumerate() {
        let Some(&k) = prog.file_crate.get(fi) else { continue };
        if crates.is_some_and(|selected| !selected.contains(&k)) { continue; }
        let Some(cfg) = prog.crates.get(k as usize).map(|c| &c.cfg) else { continue };
        scan_file_link_attrs(prog, fi, f, cfg, &mut out);
    }
    out
}

pub(crate) fn scan_file_link_attrs(prog: &crate::program::Program, fi: usize, f: &crate::parser::ParsedFile, cfg: &crate::cfg::CfgSet, out: &mut Vec<(String, bool)>) {
    let src = f.src_view();
    // Every item of the file's arena, as before: it also holds the items of macro expansions
    // the collector dropped (libc's cfg_if! branches for other targets carry no #[cfg] of
    // their own), so an empty `#[link] extern "C" {}` of another target's branch still
    // reaches here (root, network, bsd, rt); the collector would have to record the extern
    // blocks it keeps to tell them apart. The `cfg(..)` of `#[link(.., cfg(..))]` is honoured.
    for it in &f.ast.items {
        let active = match &it.kind {
            // an extern block without items: its own #[cfg]s decide, as for any item
            crate::ast::ItemKind::ForeignMod(r) if f.ast.row(*r).items.is_empty() => crate::cfg::active(src, f.ast.list(it.attrs), cfg),
            crate::ast::ItemKind::ForeignMod(r) => f.ast.list(f.ast.row(*r).items).iter().any(|si| prog.item_defs.contains_key(&(fi as u32, si.0))),
            _ => false,
        };
        if !active {
            continue;
        }
        for a in crate::cfg::expand_cfg_attr_list(src, f.ast.list(it.attrs), cfg) {
            if a.toks.hi <= a.toks.lo || f.tok_text(a.toks.lo) != "link" {
                continue;
            }
            let mut name = String::new();
            let mut fw = false;
            let mut holds = true;
            let mut k = a.toks.lo;
            while k + 2 < a.toks.hi {
                if f.tok_text(k + 1) == "=" {
                    let v = f.tok_text(k + 2).trim_matches('"').to_string();
                    match f.tok_text(k) {
                        "name" => name = v,
                        "kind" => fw = v == "framework",
                        _ => {}
                    }
                } else if f.tok_text(k) == "cfg" && f.tok_text(k + 1) == "(" {
                    // `#[link(name = "x", cfg(pred))]` (link_cfg): the library only when
                    // the predicate holds (libc's crt-static variants)
                    let mut depth = 0;
                    let mut end = k + 1;
                    while end < a.toks.hi {
                        match f.tok_text(end) { "(" => depth += 1, ")" => { depth -= 1; if depth == 0 { break; } } _ => {} }
                        end += 1;
                    }
                    holds &= crate::cfg::eval_tokens(src, k as usize + 2, end as usize, cfg);
                    k = end;
                    continue;
                }
                k += 1;
            }
            if link_trace() {
                let item_attrs: Vec<String> = f.ast.list(it.attrs).iter().map(|x| (x.toks.lo..x.toks.hi).map(|t| f.tok_text(t)).collect::<Vec<_>>().join(" ")).collect();
                eprintln!("relax link: {} holds={} in {} (item attrs {:?})", name, holds, prog.file_paths[fi], item_attrs);
            }
            if holds && !name.is_empty() && !out.iter().any(|l| l.0 == name && l.1 == fw) {
                out.push((name, fw));
            }
        }
    }
}

/// The shortest `lib<name>.so.<N>` in the usual library dirs.
/// `fn main` at the root of crate `root`.
/// `main` as rustc's resolver finds it (rustc_resolve lib.rs: `main` resolved in the crate root's
/// value namespace, imports and globs included -- `pub use app::*;` brings it in), then entry.rs:
/// it must be a fn.
/// What to call to run `main` (whose lazy stub is `entry`): (target, argument) for `call_jit`.
/// `fn main() -> T` (T != ()): rustc's lang_start runs `main().report()` (Termination) and exits
/// with its code; std::process::__relax_lang_start::<T>(main) does the same.
/// (a `#[no_main]` crate's `extern "C" fn main(argc, argv) -> c_int` is called as before)
pub(crate) fn main_call(u: &mut Unit, main_def: DefId, entry: u64) -> Result<(u64, u64), String> {
    Ok(match lang_start_slot(u, main_def)? {
        Some(sid) => (u.entry(sid), entry),
        None => (entry, 0),
    })
}

/// The slot of std's start for a `main` that returns a value (it takes main as a fn value and
/// reports an error); None for a main that returns nothing (it is entered itself).
pub(crate) fn lang_start_slot(u: &mut Unit, main_def: DefId) -> Result<Option<u32>, String> {
    let main_ret = u.tcx.fn_sig(&u.prog, main_def).filter(|s| !s.header.abi.is_c_like()).map(|s| s.ret);
    match main_ret {
        Some(ret) if ret != u.tcx.tys.unit => {
            let start = (0..u.prog.defs.len() as u32)
                .map(DefId)
                // std::process re-exports its OS half (`pub use imp::*`: process_unix.rs /
                // process_windows.rs), so the fn's own path is std::process::imp::...
                .find(|d| {
                    u.prog.def(*d).kind == DefKind::Fn
                        && matches!(u.prog.def_path(*d).as_str(), "std::process::__relax_lang_start" | "std::process::imp::__relax_lang_start")
                });
            match start {
                Some(sd) => Ok(Some(u.fn_id(FnKey::Inst(sd, vec![ret])))),
                None => Err("`fn main` returns a value but std has no process::__relax_lang_start".to_string()),
            }
        }
        _ => Ok(None),
    }
}

pub(crate) fn find_main(prog: &crate::program::Program, root: u32) -> Option<DefId> {
    let sym = prog.syms.get("main")?;
    let m = prog.crates[root as usize].root_mod;
    let d = prog.lookup_in_module(m, sym, false, &mut Vec::new())?;
    if prog.def(d).kind == DefKind::Fn {
        Some(d)
    } else {
        None
    }
}

/// The compile errors this process reported, by `reported_key`: a failed build's stub install and
/// the run's flushes (each error once), the background check (typeck_bg.rs), and the launcher
/// report of a compile error a test met (jit.rs rt_catch_panic; its own key space).
static REPORTED: relax_session::sync::Mutex<Option<std::collections::HashSet<u64>>> = relax_session::sync::Mutex::new(None);

/// An error's key: its diagnostic's first line, without the `compile error in <fn>: ` a failed
/// build's note puts before it, so the stub's note and the background check's report of one body
/// meet.
fn reported_key(space: u8, text: &str) -> u64 {
    let line = text.lines().next().unwrap_or("");
    let line = line.strip_prefix("compile error in ").and_then(|r| r.split_once(": ").map(|(_, d)| d)).unwrap_or(line);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(space, line), &mut h);
    std::hash::Hasher::finish(&h)
}

/// Whether `text` is reported for the first time in this process (and from now on it is).
/// `space` 0: the error itself; 1: its launcher `report:` line.
pub(crate) fn first_report(space: u8, text: &str) -> bool {
    let key = reported_key(space, text);
    let _k = crate::zone_alloc::kept();
    REPORTED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(std::collections::HashSet::new).insert(key)
}

/// Bodies whose build failed and got the stub that panics when called (jit.rs install_error), in
/// order: a test run's end names each once.
static FAILED_BODIES: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

pub(crate) fn note_failed_body(name: &str) {
    let mut v = FAILED_BODIES.lock().unwrap_or_else(|p| p.into_inner());
    if !v.iter().any(|n| n == name) {
        let _k = crate::zone_alloc::kept();
        v.push(name.to_string());
    }
}

/// Code of this run did not compile: its errors are printed once in a process.
#[cfg(unix)]
pub(crate) fn bodies_failed() -> bool {
    ERRORS_SEEN.load(Ordering::Relaxed) != 0 || !FAILED_BODIES.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
}

/// The compile errors a test run met, as its end prints them.
#[cfg(unix)]
pub(crate) fn run_errors() {
    flush_errors(true);
    failed_bodies_line();
}

/// A test run's last line about its compile errors (each printed in full when it happened): the
/// bodies that did not compile, each once.
fn failed_bodies_line() {
    let v = FAILED_BODIES.lock().unwrap_or_else(|p| p.into_inner());
    if !v.is_empty() {
        eprintln!("relax: {} bod{} did not compile (the error{} above): {}", v.len(), if v.len() == 1 { "y" } else { "ies" }, if v.len() == 1 { " is" } else { "s are" }, v.join(", "));
    }
}

/// Launcher reports of errors printed on the owner (`print_new_errors`), written by the next flush.
static PENDING_REPORTS: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());

/// Prints the run unit's compile errors noted since the last print, each once (`first_report`); on
/// the owner. What the launcher is to get is returned (the report file may be a FIFO a slow
/// reader drains: written off the owner).
fn print_errors_since(u: &mut Unit) -> Vec<String> {
    let seen = ERRORS_SEEN.load(Ordering::Relaxed) as usize;
    if u.errors.iter().skip(seen).any(|e| e.contains("internal compiler error")) {
        crate::tui::keep_log();
    }
    // printed with --quiet as well: an error no call ever panics on (a constant's, which the
    // program reads as a stand-in value) reaches the user only here
    let mut new = Vec::new();
    for e in u.errors.iter().skip(seen) {
        if first_report(0, e) {
            eprintln!("relax: [t={:.0} ms] {}", crate::clock::ms_since_start(), e);
            new.push(e.to_string());
        }
    }
    ERRORS_SEEN.store(u.errors.len() as u64, Ordering::Relaxed);
    if reporting() || crate::run_state::observed() { new } else { Vec::new() }
}

/// A failed build's stub was installed (jit.rs install_error, on the owner): its error is printed
/// now, not at the run's end.
pub(crate) fn print_new_errors(u: &mut Unit) {
    // (a proc-macro host's or a build script's unit: not the run's)
    if !std::ptr::eq(u as *const Unit, unsafe { RUN_UNIT } as *const Unit) {
        return;
    }
    let reports = print_errors_since(u);
    if !reports.is_empty() {
        let _k = crate::zone_alloc::kept();
        PENDING_REPORTS.lock().unwrap_or_else(|p| p.into_inner()).extend(reports);
    }
}

/// Prints new compile errors as they happen (each failed fn panics only if it is called).
fn flush_errors(block: bool) {
    let up = unsafe { RUN_UNIT };
    if up.is_null() {
        return;
    }
    // errors come from unit work, which the owner serves: no request served since the last
    // flush (its own), nothing new to print -- no owner request from an idle run's monitor
    static FLUSHED: AtomicU64 = AtomicU64::new(u64::MAX);
    if !block && FLUSHED.load(Ordering::Relaxed) == crate::owner::SERVED.load(Ordering::Relaxed) {
        return;
    }
    let body = || {
        // (on the owner, this request already counted: later ones make the next flush look)
        FLUSHED.store(crate::owner::SERVED.load(Ordering::Relaxed), Ordering::Relaxed);
        let u = unsafe { &mut *up };
        u.flush_query_errors(false);
        print_errors_since(u)
    };
    let mut to_report = if block {
        crate::owner::call(crate::owner::Class::Program, body)
    } else {
        crate::owner::publish(body)
    };
    // the report file may be a FIFO a slow reader drains: written after the owner thread releases it
    to_report.splice(0..0, std::mem::take(&mut *PENDING_REPORTS.lock().unwrap_or_else(|p| p.into_inner())));
    for e in to_report {
        report("error", &e);
    }

}

/// Writes the disk cache's recorded entries once RELAX_CACHE_SPILL_MB (default 16; 0 = only at
/// exit) of them are pending: taken on the owner thread (only if free now), written
/// off the unit. A large app's cold run held ~200 MB of recorded code until the exit flush.
fn spill_cache() {
    static LIM: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let lim = *LIM.get_or_init(|| std::env::var("RELAX_CACHE_SPILL_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(16) << 20);
    let up = unsafe { RUN_UNIT };
    if lim == 0 || up.is_null() {
        return;
    }
    // nothing recorded since the last look: no owner request (an idle run's monitor asked the
    // owner ten times a second)
    static SEEN: AtomicU64 = AtomicU64::new(u64::MAX);
    let records = crate::cache::RECORDS.load(Ordering::Relaxed);
    if SEEN.swap(records, Ordering::Relaxed) == records {
        return;
    }
    let Some(spill) = Some(crate::owner::publish(|| {
        let u = unsafe { &mut *up };
        if u.hydrate.pool_bridge().is_some() || u.prog.codedb_generation().is_some() {
            if let Some(c) = u.cache.as_mut() { c.discard_legacy_pending(); }
            return None;
        }
        match u.cache.as_mut() {
            Some(c) if c.pending_bytes() >= lim => c.spill_take(),
            _ => None,
        }
    })) else { return };
    if let Some(s) = spill {
        // its own thread: the monitor loop's other duties (errors, trims) do not wait for the disk
        { let _k = crate::zone_alloc::kept();
        let _ = crate::run_threads::spawn("run-spill", move || { let _z = crate::zone_alloc::compiler_thread();
            let t = Instant::now();
            let r = s.write();
            if let Err(e) = &r { verbose!("relax cache: spill: {}", e); }
            if crate::memstat::enabled() || crate::preload::trace() {
                verbose!("relax cache: spilled {:?} entries in {:.1} ms at t={:.0} ms", r, t.elapsed().as_secs_f64() * 1e3, crate::clock::ms_since_start());
            }
        });
        }
    }
}

static SETTLE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Armed when `app check` finishes before the first present (or during a UI burst) so the monitor
/// runs an early settle right after startup presents instead of waiting for 1 s quiet / 5 s trickle.
static APP_CHECK_SETTLE_DUE: AtomicBool = AtomicBool::new(false);
/// Armed when `typeck_bg` finishes so `run-monitor` flushes queued verdicts promptly
/// even if JIT compile counts have stopped changing.
static TYPECK_BG_FLUSH_DUE: AtomicBool = AtomicBool::new(false);
/// Queued background verdicts that make a mid-run write due while compiles go on (`verdicts_flush_due`).
const VERDICT_FLUSH_BATCH: usize = 64;
/// Tracked resident bytes, LRU epoch, and cached `RELAX_PREP_SHARED_MB` override for `jit::optimize`
/// (`PREP_SHARED`), kept here so `run::reset_statics` resets them cleanly.
pub(crate) static PREP_SHARED_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static PREP_SHARED_EPOCH: AtomicU64 = AtomicU64::new(0);
pub(crate) static PREP_SHARED_CAP_OVERRIDE: AtomicU64 = AtomicU64::new(u64::MAX);
static FIRST_PRESENT_WALL: AtomicU64 = AtomicU64::new(0);
/// A domain's first frame re-arms settlement even when its code was already installed.
static DOMAIN_PRESENT_WALL: AtomicU64 = AtomicU64::new(0);
/// ... and which domain that was (its package and id), for the settle rebuild's give-up line
static DOMAIN_PRESENT_NAME: relax_session::sync::Mutex<String> = relax_session::sync::Mutex::new(String::new());

/// The latest start a settle round follows: the program's first present, a domain's, or the
/// quiet start of a program that never presents (jit::QUIET_START_NS); 0 before any.
fn latest_present() -> u64 {
    FIRST_PRESENT_WALL.load(Ordering::Acquire).max(DOMAIN_PRESENT_WALL.load(Ordering::Acquire)).max(jit::QUIET_START_NS.load(Ordering::Acquire))
}

/// A program that never presents rebuilds (the settle rebuild) only once it has lived this long past
/// its quiet start: a CLI tool or a test run that ends soon after it would pay the rebuild's encode
/// and restore (0.1 s off the program's threads for a small program, 1-2.5 s for a large one) just
/// before its exit gives the memory back anyway. The wait only delays a rebuild, it never refuses one.
const HEADLESS_REBUILD_AFTER_NS: u64 = 5_000_000_000;

/// A program that never presents, quiet at its start since `quiet_start` (0: not yet), is too young
/// at `now` to rebuild (HEADLESS_REBUILD_AFTER_NS).
fn headless_too_young(quiet_start: u64, now: u64) -> bool {
    quiet_start == 0 || now < quiet_start.saturating_add(HEADLESS_REBUILD_AFTER_NS)
}

pub(crate) fn domain_present(name: String) {
    *DOMAIN_PRESENT_NAME.lock().unwrap_or_else(|e| e.into_inner()) = name;
    DOMAIN_PRESENT_WALL.fetch_max(jit::wall_ns().max(1), Ordering::Release);
}

/// The settle rebuild of this round stopped trying (every try said not now, or a costly one failed
/// as the last one had: settle_rebuild::Round): the run goes on with its state as it is. Logged and in the flight recorder, with the domain whose first frame
/// started the round.
fn settle_gave_up(tries: u32, why: &str) {
    let domain = if DOMAIN_PRESENT_WALL.load(Ordering::Acquire) > FIRST_PRESENT_WALL.load(Ordering::Acquire) {
        format!("domain {}", DOMAIN_PRESENT_NAME.lock().unwrap_or_else(|e| e.into_inner()))
    } else {
        "the program".to_string()
    };
    crate::inspect::flightrec::event("settle.gave-up", &format!("{domain}: no settle rebuild after {tries} tries (last: {why})"), tries as u64, 0);
    eprintln!("relax settle rebuild gave up for {domain} after {tries} tries (last: {why}); the run goes on with its state as it is");
}

static PRESENT_PATH: relax_session::sync::Mutex<Option<std::path::PathBuf>> = relax_session::sync::Mutex::new(None);

/// Observe the platform's existing `present\n` report, independently of whether a launcher
/// requested progress. Only this small report goes through the private rendezvous; progress
/// still goes directly to the launcher (which may be a FIFO).
fn present_report() -> std::io::Result<std::fs::File> {
    let path = std::env::temp_dir().join(format!("relax-present-{}-{}", std::process::id(), jit::wall_ns()));
    let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    *PRESENT_PATH.lock().unwrap() = Some(crate::zone_alloc::kept_with(|| path.clone()));
    unsafe { std::env::set_var("RELAX_REPORT_TO", path); }
    Ok(file)
}

fn remove_present_report() {
    if let Some(path) = PRESENT_PATH.lock().unwrap().take() {
        let _ = std::fs::remove_file(path);
    }
}

/// Embedders may signal that boot has settled before the automatic quiet detector fires.
/// Nonblocking and safe from a JIT callback / CTFE: the monitor performs the drops outside
/// compilation, retrying until the unit and front locks are available. RELAX_SETTLE_DROP=0
/// disables explicit requests too. This applies to the unit launched by run::cmd_run.
pub fn settle() {
    SETTLE_REQUESTED.store(true, Ordering::Release);
    monitor_wake();
}

/// How long a settle that holds back the front's readers waits for the owner to take it.
const SETTLE_OWNER_MS: u64 = 100;

/// Retires transient type-side query/solver caches during or right after cold `app check`,
/// immediately yielding if a foreground `Program` request or collected capture is active so
/// cold time-to-first-frame does not regress.
pub(crate) fn retire_app_check(up: *mut Unit, trim: bool) -> Option<(usize, usize)> {
    if up.is_null() || capture_running() || jit::QUIT_SEEN.load(Ordering::Relaxed) || crate::preempt::is_stopped() || crate::owner::program_waiting() {
        return None;
    }
    // Briefly signal WriterWaiting off the owner so preemptible background readers (`typeck_bg`,
    // `gandalf`) yield at their next preemption point instead of starving the retire. Stop
    // immediately if a foreground `Program` request or collected capture arrives.
    let _waiting = crate::preempt::WriterWaiting::new();
    let deadline = Instant::now() + std::time::Duration::from_millis(25);
    while jit::front_try_write().is_none() {
        if crate::owner::program_waiting() || capture_running() || jit::QUIT_SEEN.load(Ordering::Relaxed) || crate::preempt::is_stopped() || Instant::now() >= deadline {
            return None;
        }
        crate::lifeline::beat();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // (withdrawn as try_settle's)
    let retired = crate::owner::call_within(crate::owner::Class::Program, SETTLE_OWNER_MS, || unsafe {
        jit::retire_type_side_unless(up, 20)
    }).flatten();
    drop(_waiting);
    if let Some((values, entries)) = retired {
        if trim && (values > 0 || entries > 0) {
            crate::memstat::trim();
        }
        if crate::memstat::enabled() || crate::preload::trace() || VERBOSE.load(Ordering::Relaxed) {
            verbose!("relax mem: app-check early retire: {values} query values + {entries} solver entries");
        }
    }
    retired
}

/// Called when `start_app_check` finishes cleanly: triggers a full settle immediately if the app
/// has already presented and left its UI burst, otherwise arms an early post-present settle.
pub(crate) fn note_app_check_done() {
    if latest_present() != 0 && !jit::ui_burst() {
        settle();
    } else {
        APP_CHECK_SETTLE_DUE.store(true, Ordering::Release);
        monitor_wake();
    }
}

/// Called by `typeck_bg` right before clearing `RUNNING`: arms prompt verdict persistence
/// if any verdict keys are queued.
pub(crate) fn arm_typeck_bg_flush() {
    if crate::borrowck::lazy::pending_verdict_keys() > 0 {
        TYPECK_BG_FLUSH_DUE.store(true, Ordering::Release);
    }
}

/// Wakes `run-monitor` immediately after `typeck_bg::RUNNING` drops to false so both
/// verdict flush and `settle_rebuild` run without waiting out `MONITOR_IDLE`.
pub(crate) fn wake_monitor() {
    monitor_wake();
}

/// Whether queued background verdicts (`borrowck::lazy::VERDICT_KEYS`) make a mid-run
/// cache write due even when JIT compile counts have not changed: at once when the background
/// check is done (`bg_done`), else at most every 5 s once compiles are quiet or a batch is queued.
fn verdicts_flush_due(pending: usize, bg_done: bool, mid_still: bool, since_ms: u64) -> bool {
    if pending == 0 { return false; }
    bg_done || (since_ms >= 5_000 && (mid_still || pending >= VERDICT_FLUSH_BATCH))
}

/// The run monitor's thread, for `monitor_wake`.
static MONITOR: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

/// The run monitor looks now (a settle request; it may be in its idle period).
fn monitor_wake() {
    if let Some(t) = MONITOR.get() { t.unpark(); }
}

/// The run monitor's period: 100 ms while anything moves (compiles, installs, cache records,
/// verdicts, a present), MONITOR_IDLE once nothing has moved for MONITOR_QUIET ticks after the
/// first present. Every duty of the loop is either driven by those counters or time-based at
/// a second or more, so an idle app's monitor wakes once a second, not ten times.
const MONITOR_TICK: std::time::Duration = std::time::Duration::from_millis(100);
const MONITOR_IDLE: std::time::Duration = std::time::Duration::from_secs(1);
const MONITOR_QUIET: u32 = 50;

/// What the monitor's duties follow: when none of it changes, there is nothing to do soon.
fn monitor_activity() -> [u64; 10] {
    [
        jit::COMPILED_FNS.load(Ordering::Relaxed) + jit::TIER1_INSTALLS.load(Ordering::Relaxed),
        jit::reclaim_generation(),
        jit::demand_compiled(),
        FIRST_PRESENT_WALL.load(Ordering::Relaxed),
        DOMAIN_PRESENT_WALL.load(Ordering::Relaxed),
        jit::QUIET_START_NS.load(Ordering::Relaxed),
        crate::cache::RECORDS.load(Ordering::Relaxed),
        crate::borrowck::lazy::checked(),
        crate::borrowck::lazy::verdict_keys_gen(),
        u64::from(crate::typeck_bg::running()),
    ]
}

/// A run that goes on reaching new code a few fns at a time (a game being played
/// compiled 1-2 fns a second for minutes) is settled too: at most TRICKLE_MAX first compiles in
/// the last TRICKLE_NS. With "no compile for 1 s" alone such a run never settled, so its
/// compiler generation was never swapped (race, 13 min: RSS 9.5 GB vs 4 GB once swapped).
const TRICKLE_NS: u64 = 5_000_000_000;
const TRICKLE_MAX: u64 = 10;

#[derive(Default)]
struct SettleWatch {
    seen: Option<u64>,
    quiet_since: u64,
    settled: Option<u64>,
    /// (wall ns, compile count) once per TRICKLE_NS / 8, the last 9: the trickle test's window
    marks: [(u64, u64); 9],
    marks_n: usize,
}

impl SettleWatch {
    /// Records the count; whether at most TRICKLE_MAX compiles happened in the last TRICKLE_NS.
    fn trickle(&mut self, now: u64, compiled: u64) -> bool {
        let step = TRICKLE_NS / 8;
        if self.marks_n == 0 || now.saturating_sub(self.marks[(self.marks_n - 1) % 9].0) >= step {
            self.marks[self.marks_n % 9] = (now, compiled);
            self.marks_n += 1;
        }
        if self.marks_n < 9 {
            return false;
        }
        // the oldest mark is 8 steps back (at least TRICKLE_NS ago)
        self.slow(compiled)
    }

    fn ready(&mut self, now: u64, first_present: u64, compiled: u64) -> bool {
        if self.seen != Some(compiled) {
            self.seen = Some(compiled);
            self.quiet_since = now;
        }
        let trickle = self.trickle(now, compiled);
        if first_present == 0 {
            return false;
        }
        let quiet = now.saturating_sub(first_present.max(self.quiet_since)) >= 1_000_000_000;
        let slow = trickle && now.saturating_sub(first_present) >= TRICKLE_NS;
        // a trickle settles again only once it compiled more than TRICKLE_MAX since the last
        // settle (each settle retires the type side: recomputing it after every fn costs CPU)
        (quiet && self.settled != Some(compiled)) || (slow && self.settled.map_or(true, |n| compiled > n + TRICKLE_MAX))
    }

    /// Compiles since the oldest mark of the window (None before the window is covered).
    fn window_delta(&self, compiled: u64) -> Option<u64> {
        (self.marks_n >= 9).then(|| compiled.saturating_sub(self.marks[self.marks_n % 9].1))
    }

    /// At most a trickle of compiles in the last window (as of the last `trickle` mark).
    fn slow(&self, compiled: u64) -> bool {
        self.window_delta(compiled).is_some_and(|d| d <= TRICKLE_MAX)
    }

    /// Settled, and still at most a trickle of compiles since: the swap may go.
    fn settled_now(&self, compiled: u64) -> Option<u64> {
        let n = self.settled?;
        (n == compiled || self.slow(compiled)).then_some(n)
    }
}

// The checker reuses the query tables across bodies. Only retire them mid-check under pressure.
fn defer_type_retire(checking: bool, memory: impl FnOnce() -> (u64, u64)) -> bool {
    checking && {
        let (rss, ram) = memory();
        rss < ram * 3 / 4
    }
}

/// `defer_type_retire` for this run: the background type check and the process's memory.
fn settle_deferred() -> bool {
    defer_type_retire(crate::typeck_bg::running(), || {
        (crate::memstat::process_rss().0, crate::stack::physical_memory() as u64)
    })
}

/// Takes a settle request (`flag`) only when a settle can retire the type side: while
/// `deferred` (the background type check, settle_deferred) it stays pending, and the check's end
/// wakes the monitor for it. Taken and handed back every tick, it bypassed the sweep's cadence
/// and walked every slot at the monitor's 10 Hz for the whole check.
fn take_settle_request(flag: &AtomicBool, deferred: impl FnOnce() -> bool) -> bool {
    flag.load(Ordering::Acquire) && !deferred() && flag.swap(false, Ordering::AcqRel)
}

/// Whether the monitor's settle sweep runs this tick: at most every SETTLE_DROP_EVERY_NS while
/// the reclaim generation moved (`current`: it did not), at once for a request.
fn settle_sweep_due(now_ns: u64, last_drop_ns: u64, current: bool, requested: bool) -> bool {
    !current && now_ns.saturating_sub(last_drop_ns) >= SETTLE_DROP_EVERY_NS || requested
}

/// A successful settle takes pending cache entries even below the normal spill threshold.
/// Disk IO and allocator relief run off the monitor and never hold the unit/front locks.
/// False: a checker held FRONT_RW (the type side was not retired; nothing is trimmed).
fn try_settle(drops: &mut jit::SettleDrops, trim: bool) -> bool {
    let _active = jit::SettleSweepGuard::enter();
    let up = unsafe { RUN_UNIT };
    if up.is_null() { return false; }
    // The type side is retired under a front write. In a big app the readers (type checks ahead,
    // Gandalf, the background type check, coherence) overlap without a gap, so a write that only
    // tried never won (a large app's cold start: 201 settles in 90 s, every retire refused and every one
    // trimmed, 37 s of trims): a writer waits from here on, so the readers stop at their next preemption
    // point, and the wait for the front to come free runs here, off the owner, which goes on
    // serving meanwhile (the main thread's requests, the questions the readers wait on).
    // Not while the collected program is captured: the capture holds its front read for seconds
    // and starts over for a waiting writer, and the monitor asks this again next round (settles
    // every 330 ms under RELAX_SETTLE_STRESS had a 2.6 s capture start over 183 times, and the
    // run's collected image, so its settle rebuild, waited for the whole run).
    if jit::QUIT_SEEN.load(Ordering::Acquire) || capture_running() || settle_deferred() { return false; }
    // the deferred cache records first, in bounded publishes (the type side they are keyed from
    // is retired below: what installs add meanwhile is flushed in the request)
    jit::drain_records_bounded();
    let _waiting = crate::preempt::WriterWaiting::new();
    while jit::front_try_write().is_none() {
        if jit::QUIT_SEEN.load(Ordering::Relaxed) || crate::preempt::is_stopped() || capture_running() { return false; }
        crate::lifeline::beat();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // a front write: structural work, a program-class request (rule I-PUB: no publish). Withdrawn
    // when the owner is not free soon: a live patch there waits for its fronts on other threads,
    // which give way for as long as this writer waits.
    let Some(Some((drops, pending, spill, at, landmark, retired))) = crate::owner::call_within(crate::owner::Class::Program, SETTLE_OWNER_MS, || {
        // A request already in the owner queue can outlive the window.
        // The exit writer needs the compiler tables for its final calls.
        if jit::QUIT_SEEN.load(Ordering::Acquire) { return None; }
        // Immediate releases must be reported even when an ahead checker kept FRONT_RW busy.
        let completed = jit::take_completed_drops();
        drops.fns += completed.fns;
        drops.rir += completed.rir;
        drops.typeck += completed.typeck;
        let drops = std::mem::take(drops);
        unsafe { (&mut *up).flush_cache_records() };
        // (with the memos outside the query tables: a session whose settle rebuild is refused
        // after its first edit has nothing else that lets them go)
        let retired = unsafe { jit::retire_type_side_and_memos_unless(up, 50) };
        let u = unsafe { &mut *up };
        let pending = u.cache.as_ref().map_or(0, |c| c.pending_bytes());
        let spill = if u.hydrate.pool_bridge().is_some() || u.prog.codedb_generation().is_some() {
            if let Some(c) = u.cache.as_mut() { c.discard_legacy_pending(); }
            None
        } else { u.cache.as_mut().and_then(|c| c.spill_take()) };
        let at = crate::clock::ms_since_start();
        let present = latest_present();
        let landmark = if present == 0 { "before first present".to_owned() } else {
            let what = if jit::presented() { "latest first present" } else { "quiet start (no present)" };
            format!("{what} +{:.0} ms", jit::wall_ns().saturating_sub(present) as f64 / 1e6)
        };
        Some((drops, pending, spill, at, landmark, retired))
    }) else { return false };
    // a retire refused (a reader that does not stop got in first) frees nothing to trim: the next
    // tick settles again
    let trim = trim && retired.is_some();
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-settle-spill", move || { let _z = crate::zone_alloc::compiler_thread();
        let result = spill.map(|s| s.write());
        // Borrowck already releases its body-owned queries at each completed check.
        let before = crate::memstat::process_rss();
        let trim_start = Instant::now();
        if trim { crate::zone_alloc::compiler_hand_back_idle(); crate::memstat::trim(); crate::pack::release_resident(); }
        let trim_ms = trim_start.elapsed().as_secs_f64() * 1e3;
        let after = crate::memstat::process_rss();
        crate::boot_stats::settle_done(before.0, after.0);
        if crate::memstat::enabled() || crate::preload::trace() || VERBOSE.load(Ordering::Relaxed) {
            let mb = |n: u64| n as f64 / 1048576.0;
            eprintln!("relax mem: settle at t={:.0} ms ({}): completed-body drops RIR of {} fns ({:.1} MB), typeck {:.1} MB, lower {:.1} MB, spec {:.1} MB (max sweep {:.1} ms), cache spill {:.1} MB ({:?}); retired {} query values + {} solver entries (recomputed since: {} values); trim{} rss {:.1} -> {:.1} MB in {:.1} ms; before [{}], after [{}]{}",
                at, landmark, drops.fns, mb(drops.rir), mb(drops.typeck), mb(drops.lower), mb(drops.spec),
                drops.max_sweep_ns as f64 / 1e6, mb(pending as u64), result, retired.map_or(0, |r| r.0), retired.map_or(0, |r| r.1), crate::query::RECOMPUTED_VALUES.load(Ordering::Relaxed), if trim { "" } else if retired.is_none() { " skipped (the type side was not retired)" } else { " disabled" }, mb(before.0), mb(after.0), trim_ms, before.2, after.2,
                if crate::memstat::enabled() { "" } else { " (RIR estimated; other heap bytes require RELAX_MEM_REPORT)" });
        }
    });
    }
    // a checker kept FRONT_RW busy: the type side was not retired, so this compile count is not
    // settled yet (the next quiet period tries again)
    retired.is_some()
}

/// The warm record's pass (start_monitor) goes once the UI thread waited on the JIT for at most
/// RECORD_UI_WAIT_NS in the last RECORD_UI_WINDOW_NS, and does not wait now: a page's first visit
/// waits for seconds in a row; after it a frame reaches a new fn now and then (a large app: one or two
/// sub-ms waits a second, for seconds after its burst).
const RECORD_UI_WINDOW_NS: u64 = 500_000_000;
const RECORD_UI_WAIT_NS: u64 = 5_000_000;

/// One observation of the queued startup builds. Later UI work can
/// finish them, but cannot move the goal or re-open an empty queue.
struct StartupWave {
    goal: [u64; 2],
    done: [u64; 2],
    changed: u64,
}

impl StartupWave {
    fn new(done: [u64; 2], pending: [u64; 2], now: u64) -> Self {
        let goal = std::array::from_fn(|i| done[i] + pending[i]);
        Self { goal, done, changed: now }
    }

    fn progressing(&mut self, done: [u64; 2], pending: [u64; 2], now: u64) -> bool {
        let mut waiting = false;
        for i in 0..self.goal.len() {
            if self.done[i] >= self.goal[i] { continue; }
            if done[i] != self.done[i] { self.changed = now; }
            self.done[i] = done[i];
            // A dropped build can leave no worker to reach the goal.
            if pending[i] == 0 { self.goal[i] = done[i]; }
            waiting |= done[i] < self.goal[i];
        }
        waiting && now.saturating_sub(self.changed) < RECORD_UI_WINDOW_NS
    }
}

/// A cold record's startup calls have one background consumer. Hot tier
/// builds can otherwise occupy the entire speculative budget until close.
/// The monitor is the only sender. Each physical slot enters at most once.
#[derive(Default)]
pub(crate) struct StartupWorker {
    driver: std::sync::Mutex<Option<StartupDriver>>,
    state: std::sync::Arc<StartupState>,
    /// The monitor's traversal. The close takes it on the owner to finish it.
    traversal: std::sync::Mutex<Option<StartupCalls>>,
}

/// The monitor locks it briefly or inside its own owner turns, never across an owner request.
type StartupCalls = std::sync::Arc<std::sync::Mutex<crate::cache::pool_record::DesktopCalls>>;

#[derive(Default)]
struct StartupState {
    stopping: AtomicBool,
    pending: AtomicU64,
    cancelled: AtomicU64,
}

struct StartupDriver {
    sender: Option<std::sync::mpsc::Sender<StartupBatch>>,
    worker: std::thread::ThreadId,
    finished: std::sync::mpsc::Receiver<()>,
    offered: u64,
}

/// Keep each reservation until its build returns, even if the worker
/// unwinds or disconnects with batches still in its inbox.
struct StartupBatch {
    state: std::sync::Arc<StartupState>,
    seeds: std::vec::IntoIter<jit::PoolSeed>,
}

impl StartupBatch {
    fn new(state: &std::sync::Arc<StartupState>, seeds: Vec<jit::PoolSeed>) -> Self {
        state.pending.fetch_add(seeds.len() as u64, Ordering::Release);
        Self { state: state.clone(), seeds: seeds.into_iter() }
    }

    fn run(&mut self, mut build: impl FnMut(&jit::PoolSeed) -> bool) -> bool {
        while let Some(seed) = self.seeds.as_slice().first() {
            if self.state.stopping.load(Ordering::Acquire) || !build(seed) { return false; }
            let _ = self.seeds.next();
            self.state.pending.fetch_sub(1, Ordering::Release);
        }
        true
    }
}

impl Drop for StartupBatch {
    fn drop(&mut self) {
        let left = self.seeds.len() as u64;
        if left == 0 { return; }
        if self.state.stopping.load(Ordering::Acquire) {
            self.state.cancelled.fetch_add(left, Ordering::Relaxed);
        } else {
            for seed in self.seeds.by_ref() { seed.defer(); }
        }
        self.state.pending.fetch_sub(left, Ordering::Release);
    }
}

impl StartupWorker {
    fn start(&self) -> bool {
        let mut driver = self.driver.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.stopping.load(Ordering::Acquire) || jit::QUIT_SEEN.load(Ordering::Acquire) { return false; }
        if driver.is_some() { return true; }
        let _keep = crate::zone_alloc::kept();
        let (sender, jobs) = std::sync::mpsc::channel::<StartupBatch>();
        let (active, finished) = std::sync::mpsc::channel::<()>();
        let worker = crate::run_threads::spawn("run-pool-seed", move || {
            // Disconnect after releasing all reservations, also on unwind.
            let _active = active;
            let jobs = jobs;
            let _z = crate::zone_alloc::compiler_thread();
            jit::ensure_altstack();
            makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
            for mut batch in jobs {
                if !batch.run(jit::PoolSeed::run) { return; }
            }
        });
        let Ok(worker) = worker else { return false };
        *driver = Some(StartupDriver { sender: Some(sender), worker: worker.thread().id(), finished, offered: 0 });
        true
    }

    fn submit(&self, batch: Vec<jit::PoolSeed>) {
        if batch.is_empty() { return; }
        let n = batch.len() as u64;
        let mut driver = self.driver.lock().unwrap_or_else(|e| e.into_inner());
        let batch = StartupBatch::new(&self.state, batch);
        let Some(driver) = driver.as_mut() else { return };
        let Some(sender) = &driver.sender else { return };
        if crate::zone_alloc::kept_with(|| sender.send(batch)).is_ok() { driver.offered += n; }
    }

    fn cancel(&self) {
        self.state.stopping.store(true, Ordering::Release);
        if let Some(driver) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            driver.sender.take();
        }
    }

    fn progress(&self) -> (u64, u64) {
        let driver = self.driver.lock().unwrap_or_else(|e| e.into_inner());
        let Some(driver) = driver.as_ref() else { return (0, 0) };
        let pending = self.state.pending.load(Ordering::Acquire);
        (driver.offered - pending, pending)
    }

    /// Only at exit, before asking the owner for teardown alternatives.
    /// Let an active build finish, subject to the same guard as the owner.
    fn finish(&self, timeout: std::time::Duration) -> bool {
        self.cancel();
        let driver = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(driver) = driver else { return true };
        let finished = driver.worker != std::thread::current().id()
            && !matches!(driver.finished.recv_timeout(timeout), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        verbose!("relax pool: {} startup calls offered, {} unfinished at close, worker ended {}",
            driver.offered, self.state.pending.load(Ordering::Acquire) + self.state.cancelled.load(Ordering::Acquire), finished);
        if !finished { *self.driver.lock().unwrap_or_else(|e| e.into_inner()) = Some(driver); }
        finished
    }

    pub(crate) fn share(&self, calls: StartupCalls) {
        *self.traversal.lock().unwrap_or_else(|e| e.into_inner()) = Some(calls);
    }

    /// The close finishes what the workers left (pool_record PoolRecorder::finish_startup).
    pub(crate) fn take_traversal(&self) -> Option<crate::cache::pool_record::DesktopCalls> {
        let calls = self.traversal.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let mut calls = calls.lock().unwrap_or_else(|e| e.into_inner());
        Some(std::mem::take(&mut *calls))
    }
}

/// One optional promotion after the startup graph and settle tiers drain.
/// The settle sweep increments its round before issuing its builds on
/// the owner. Confirm the empty queues on the next monitor pass.
#[derive(Default)]
enum StartupCheckpoint {
    #[default]
    Building,
    Drained,
    Requested,
}

impl StartupCheckpoint {
    fn request(&mut self, drained: impl FnOnce() -> bool) -> bool {
        if matches!(self, Self::Requested) { return false; }
        let drained = drained();
        match self {
            Self::Drained if drained => {
                *self = Self::Requested;
                return true;
            }
            _ => *self = if drained { Self::Drained } else { Self::Building },
        }
        false
    }
}

/// A failed spawn or a writer unwind must also release the monitor.
struct MidWrite(std::sync::Arc<AtomicBool>);

impl Drop for MidWrite {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

#[derive(Default)]
struct PoolStartup {
    calls: StartupCalls,
    worker: Option<std::sync::Arc<StartupWorker>>,
    prefix: usize,
    early: (usize, std::time::Duration),
    wave: Option<StartupWave>,
    roots_closed: bool,
    responses: Option<u64>,
    recovery: Option<std::collections::VecDeque<u32>>,
    recovered: usize,
    checkpoint: StartupCheckpoint,
}

impl PoolStartup {
    fn calls(&self) -> std::sync::MutexGuard<'_, crate::cache::pool_record::DesktopCalls> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn report_calls(&self) {
        let calls = self.calls();
        let [drops, neighbors, marked, callbacks, helpers, held, owned] = calls.origins();
        let direct = self.worker.as_ref().map_or(0, |w| w.state.pending.load(Ordering::Acquire));
        verbose!("relax pool: startup alternatives {drops} direct drops, {owned} returned or escaped drop calls, {neighbors} other neighbors, {marked} marked descendants, {callbacks} callbacks, {helpers} helpers, {held} held records processed ({} alternate implementation slots, {} virtual targets, {direct} worker pending)", calls.fallbacks(), calls.virtual_targets());
    }

    fn close_roots(&mut self) {
        self.roots_closed = true;
        let revisit = self.calls().revisit_changed();
        if revisit { self.offer_calls(false); }
        self.report_calls();
        let mut calls = self.calls();
        if calls.pending() == 0 { return; }
        calls.close_roots();
        drop(calls);
        self.responses = Some(0);
    }

    fn progress(&self) -> (u64, u64) {
        // Includes first-code builds held by a worker even when they
        // did not lead to an optimized candidate.
        let direct = self.worker.as_ref().map_or(0, |w| w.state.pending.load(Ordering::Acquire));
        (jit::COMPILED_FNS.load(Ordering::Relaxed), crate::postframe::ahead_progress().1 + direct)
    }

    /// Once the queues drain, try each unserved direct reservation once.
    /// An owner busy with the app gets the next turn. A close picks up
    /// any remaining direct calls from the startup roots.
    fn recover_calls(&mut self, up: *mut jit::Unit) -> bool {
        let calls = &self.calls;
        let slots = self.recovery.get_or_insert_with(|| calls.lock().unwrap_or_else(|e| e.into_inner()).unserved());
        if slots.is_empty() || up.is_null() { return false; }
        let Some(session) = pool_session() else { return false };
        if session.recording.get().is_some_and(|r| r.pending()) { return true; }
        let mut built = 0;
        while !slots.is_empty() && !jit::QUIT_SEEN.load(Ordering::Acquire) && !crate::run_threads::ending() {
            let _job = jit::compile_job();
            let Some(count) = crate::owner::call_within(crate::owner::Class::Background, 0, || {
                // SAFETY: this monitor belongs to the pinned unit and
                // accesses its compiler state only inside this owner turn.
                session.recover_startup(unsafe { &mut *up }, slots)
            }) else { break };
            built += count;
        }
        self.recovered += built;
        built != 0 || !slots.is_empty()
    }

    fn offer_calls(&mut self, before_present: bool) {
        if jit::ahead_level() == crate::options::AheadLevel::Minimal { return; }
        if let Some(last) = self.responses {
            // Only a worker finishing can expose a new call. An empty
            // queue also gets a last pass for dropped or overtaken builds.
            let (done, pending) = self.progress();
            if done == last && pending != 0 { return; }
            self.responses = Some(done);
        }
        let mut end = jit::ORDER_PRESENT_LEN.load(Ordering::Acquire);
        // A lazy install precedes its thread's first-call mark. Only take
        // the previous drain's prefix while main is still compiling.
        if before_present { end = std::mem::replace(&mut self.prefix, end); }
        else { self.calls().after_present(); }
        let mut remaining = self.calls().pending();
        let t = Instant::now();
        let up = unsafe { RUN_UNIT };
        let mut seeds = 0;
        while self.calls().more(end, remaining) && !up.is_null() && !jit::QUIT_SEEN.load(Ordering::Acquire) && !crate::run_threads::ending() {
            let _job = jit::compile_job();
            let (count, direct) = crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: this run's monitor pins the unit through the owner
                // turn. Speculation runs on the JIT pool.
                let u = unsafe { &mut *up };
                let mut work = self.calls();
                if u.prog.has_edit_versions() {
                    *work = Default::default();
                    end = 0;
                    remaining = 0;
                    return (0, Vec::new());
                }
                end = end.min(u.start_order.len());
                let mut calls = work.batch(u, end, &mut remaining);
                if self.worker.is_some() && !calls.is_empty() {
                    // Keep direct calls ahead of their speculative helpers
                    // in each bounded turn. A helper queued on the shared
                    // workers can otherwise wait for all their other work.
                    calls.sort_by_key(|&id| !work.direct(id));
                    let batch = jit::PoolSeed::reserve(u, &calls);
                    (batch.len(), batch)
                } else {
                    for seed in jit::PoolSeed::reserve(u, &calls) { seed.defer(); }
                    (calls.len(), Vec::new())
                }
            });
            seeds += count;
            if let Some(worker) = &self.worker { worker.submit(direct); }
        }
        if before_present {
            self.early.0 += seeds;
            self.early.1 += t.elapsed();
        } else if seeds != 0 || self.early.0 != 0 {
            let (early, elapsed) = std::mem::take(&mut self.early);
            if early != 0 {
                verbose!("relax pool: {early} early startup calls offered during cold drains in {:.1} ms", elapsed.as_secs_f64() * 1e3);
            }
            verbose!("relax pool: {seeds} cold startup calls offered to the workers in {:.1} ms, {} pending", t.elapsed().as_secs_f64() * 1e3, self.calls().pending());
        }
        if let Some(last) = self.responses {
            if self.calls().pending() == 0 || seeds == 0 && self.progress() == (last, 0) {
                if self.recover_calls(up) { return; }
                let age = jit::wall_ns().saturating_sub(jit::started_ns());
                let seeds = jit::SEED_QUEUED.load(Ordering::Relaxed);
                verbose!("relax pool: startup workers drained at +{:.1} ms, {seeds} seeds, {} recovered on owner, {} O3 finished",
                    age as f64 / 1e6, self.recovered, jit::o3_finished());
                self.report_calls();
                self.responses = None;
            }
        }
    }

    fn ready(&mut self, ui_light: bool, starting: bool) -> bool {
        if self.roots_closed { return true; }
        if crate::postframe::image_window_open() { return false; }
        let (queued, active) = jit::live_tier_queues();
        let o3 = (queued + active) as u64;
        let done = jit::o3_finished();
        let (built, ahead) = { let calls = self.calls(); (calls.completed(), calls.pending()) };
        let (direct_done, direct) = self.worker.as_deref().map_or((0, 0), StartupWorker::progress);
        let age = jit::wall_ns().saturating_sub(jit::started_ns());
        // Keep watching this window's calls until its first O3 builds
        // and alternatives finish. An earlier publication can freeze
        // the observed startup order while those builds still run.
        let completed = [direct_done, done];
        let pending = [direct, o3];
        let wave = self.wave.get_or_insert_with(|| {
            let seeds = jit::SEED_QUEUED.load(Ordering::Relaxed);
            verbose!("relax pool: startup window at +{:.1} ms, {seeds} seeds queued, {built} answered, {ahead} outstanding, {direct} worker pending, {done} O3 finished, {o3} pending", age as f64 / 1e6);
            StartupWave::new(completed, pending, age)
        });
        let waiting = wave.progressing(completed, pending, age);
        if !ui_light && (age < RECORD_UI_WINDOW_NS || crate::postframe::ui_in_episode()) { return false; }
        if !waiting { self.close_roots(); }
        if starting {
            let age = jit::wall_ns().saturating_sub(jit::started_ns());
            verbose!("relax pool: startup write at +{:.1} ms, {built} answered, {ahead} outstanding, {direct} worker pending, {done} O3 finished, {o3} pending", age as f64 / 1e6);
        }
        true
    }
}

/// The background loop's reclamation pass (jit::settle_drop) runs at most this often after the
/// first present.
const SETTLE_DROP_EVERY_NS: u64 = 2_000_000_000;

const DEHYDRATE_QUIET: std::time::Duration = std::time::Duration::from_secs(10);
const RESTART_QUIET: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Default)]
struct PoolQuiet(Option<(u64, bool, Instant)>);

impl PoolQuiet {
    fn due(&mut self, now: Instant, generation: u64, restart: bool) -> bool {
        let since = match self.0 {
            Some((n, pending, since)) if n == generation && pending == restart => since,
            _ => {
                self.0 = Some((generation, restart, now));
                return false;
            }
        };
        now.duration_since(since) >= if restart { RESTART_QUIET } else { DEHYDRATE_QUIET }
    }
}

fn try_dehydrate_pool_front(gate: &jit::HydrateGate, generation: u64, mid_busy: &AtomicBool) -> bool {
    let up = running_unit();
    if up.is_null() || !gate.is_ready() || mid_busy.load(Ordering::Acquire) || !jit::pool_front_idle() { return false; }
    let Some(session) = pool_session().filter(|s| s.upgrading()) else { return false };
    // A periodic snapshot can miss the last few installs. Wait off-owner
    // for the writer, and require every receipt to have been acknowledged.
    store_in_pool(PoolWrite::Required);
    if !session.upgrades_flushed() { return false; }
    let weak = std::sync::Arc::downgrade(&session);
    drop(session);
    // SAFETY: the run joins its monitor before releasing RUN_UNIT. All
    // mutable access and the final admission check run on its owner.
    unsafe { jit::retire_pool_front(up, gate, generation, || {
        let mut live = POOL_SESSION.try_lock().ok()?;
        let current = live.as_ref()?;
        if mid_busy.load(Ordering::Acquire) || std::sync::Arc::as_ptr(current) != weak.as_ptr()
            || !current.upgrades_flushed() { return None; }
        live.take()
    }) }
}

#[cfg(test)]
pub(crate) fn test_retire_pool(u: &mut Unit, live: std::sync::Arc<crate::cache::pool_runtime::LivePoolSession>) {
    assert!(running_unit().is_null());
    // SAFETY: the isolated test pins its unit for this monitor turn and
    // removes the registration before returning it to the caller.
    unsafe { set_running_unit(u); }
    assert!(POOL_SESSION.lock().unwrap().replace(live).is_none());
    let generation = jit::reclaim_generation();
    let busy = AtomicBool::new(true);
    assert!(!try_dehydrate_pool_front(&u.hydrate, generation, &busy));
    busy.store(false, Ordering::Release);
    assert!(!try_dehydrate_pool_front(&u.hydrate, generation.wrapping_add(1), &busy));
    assert!(u.hydrate.is_ready() && u.cache.is_some() && pool_session().is_some());
    if !u.hydrate.edits().is_empty() {
        assert!(!try_dehydrate_pool_front(&u.hydrate, generation, &busy));
        assert!(u.hydrate.park_watch(true));
    }
    assert!(try_dehydrate_pool_front(&u.hydrate, generation, &busy));
    assert!(!u.hydrate.park_watch(false));
    assert!(pool_session().is_none());
    assert_eq!(take_run_unit(), u as *mut Unit);
    assert_eq!(u.hydrate.state(), jit::HydrateState::Deferred);
    assert!(u.hydrate.runtime_missing() && u.cache.is_none() && u.prog.files.is_empty());
    assert_eq!(u.hydrate.first_demand(), None);
    assert_eq!(u.hydrate.snapshot().permille, 0);
}

#[test]
fn desktop_pool_quiet_restarts_on_new_work_and_shortens_for_restart() {
    let now = Instant::now();
    let mut quiet = PoolQuiet::default();
    assert!(!quiet.due(now, 1, false));
    assert!(!quiet.due(now + DEHYDRATE_QUIET, 2, false));
    assert!(quiet.due(now + DEHYDRATE_QUIET * 2, 2, false));
    let now = now + DEHYDRATE_QUIET * 2;
    assert!(!quiet.due(now, 2, true));
    assert!(!quiet.due(now + RESTART_QUIET / 2, 2, true));
    assert!(quiet.due(now + RESTART_QUIET, 2, true));
}

fn start_monitor(runtime: &crate::options::RuntimeOptions, options: &crate::options::Options, hydrate: std::sync::Arc<jit::HydrateGate>) {
    let present_forward = std::env::var_os("RELAX_REPORT_TO");
    let mut present = match present_report() {
        Ok(file) => Some(file),
        Err(e) => { eprintln!("relax: first-present report: {}", e); None }
    };
    let (runtime, options, present_forward) = crate::zone_alloc::kept_with(|| (runtime.clone(), options.clone(), present_forward.clone()));
    let _k = crate::zone_alloc::kept();
    { let _k = crate::zone_alloc::kept();
    // named: inspect lists it as makepad run's, not the program's
    // a panic here ended every later settle, swap and trim of the run without a word: the loop
    // runs under the lifeline (reported with its position, restarted with fresh round state)
    crate::lifeline::spawn("run-monitor".into(), crate::lifeline::OnPanic::Restart, None, move || {
        let runtime = &runtime;
        let options = &options;
        // A measurement harness requests an allocator snapshot at its own landmark
        // (for example first present + 20 s), before it reads smaps and stops the app.
        let mut mem_snapshot = std::env::var_os("RELAX_MEM_SNAPSHOT").map(std::path::PathBuf::from);
        let mut last = u64::MAX;
        let (mut reported_present, mut reported_settle) = (false, false);
        let settle_on = runtime.settle_drop;
        let mut memos_pending = true;
        let mut settle_watch = SettleWatch::default();
        let mut pool_quiet = PoolQuiet::default();
        // --quit-after-present: the run's own quiet-after-present watch (the settle's is off with
        // RELAX_SETTLE_DROP=0)
        let mut quit_watch = QUIT_AFTER_PRESENT.load(Ordering::Relaxed).then(SettleWatch::default);
        let mut settle_present = 0;
        let mut drops = jit::SettleDrops::default();
        let mut reclaimed = None;
        let mut last_drop_ns = 0u64;
        let mut reclaim_requested = false;
        let mut last_settle_rss = crate::memstat::resident();
        let mut last_settle_at = Instant::now().checked_sub(std::time::Duration::from_secs(5)).unwrap_or_else(Instant::now);
        // RELAX_SETTLE_STRESS=<ms>: a settle (drops, retire, trim) is requested that often,
        // whatever compiles run meanwhile (tools/run/fixture/settle_stress.sh)
        let settle_stress = std::env::var("RELAX_SETTLE_STRESS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|&ms| ms > 0);
        let mut last_stress = Instant::now();
        // the settle rebuild (jit settle_rebuild.rs): once per first present, retried while its
        // preconditions fail (settle_rebuild::Round: how often)
        let (mut rebuild_over, mut rebuild_round, mut rebuild_done) = (!legacy_stores() || !jit::settle_rebuild::enabled(), None, false);
        let (mut rebuild_next, mut rebuild, mut rebuild_said) = (Instant::now(), jit::settle_rebuild::Round::default(), String::new());
        let mut boot_compiler_bytes = 0u64;
        let mut warm_skip_at: Option<u64> = None;
        let mut present_bytes = Vec::new();
        let (mut quiet, mut seen, mut trimmed) = (0u32, 0u64, 0u64);
        // growth relief (below): the resident size after the last trim and when it ran
        // burst relief (below): the compile count at the last pass, and when it ran
        let (mut burst_seen, mut burst_at) = (0u64, Instant::now());
        let mut densify_at = Instant::now();
        let (mut grown_from, mut grown_at) = (0u64, std::time::Instant::now().checked_sub(std::time::Duration::from_millis(500)).unwrap_or_else(std::time::Instant::now));
        // mid-run cache writes once main ran 3 s and something new was compiled: after 2 s without
        // compiles (5 s after the last write), or every 10 s while compiles go on
        let (mut mid_quiet, mut mid_seen, mut mid_flushed, mut mid_last) = (0u32, u64::MAX, 0u64, 0u64);
        let mid_busy = std::sync::Arc::new(AtomicBool::new(false));
        // (wall ns, the UI thread's JIT wait ns so far) per tick: its waits over the last
        // RECORD_UI_WINDOW_NS, which the warm record's pass waits on
        let mut ui_marks: std::collections::VecDeque<(u64, u64)> = std::collections::VecDeque::new();
        let recording = pool_session().filter(|s| s.recording.get().is_some() && !jit::test_harness_mode());
        let mut recorded = false;
        let presents = recording.as_ref().and_then(|s| s.recording.get()).is_some_and(|r| r.presents());
        let mut pool_startup = PoolStartup::default();
        if presents && jit::ahead_level() != crate::options::AheadLevel::Minimal {
            if let Some(r) = recording.as_ref().and_then(|s| s.recording.get()) {
                if r.seeds.start() {
                    r.seeds.share(pool_startup.calls.clone());
                    pool_startup.worker = Some(r.seeds.clone());
                }
            }
        }
        let _ = MONITOR.set(std::thread::current());
        crate::run_threads::on_end(monitor_wake);
        let (mut activity, mut still) = (monitor_activity(), 0u32);
        loop {
            // idle: one look a second (a settle request wakes it at once)
            let idle = still >= MONITOR_QUIET && present.is_none() && mem_snapshot.is_none() && settle_stress.is_none()
                && !mid_busy.load(Ordering::Relaxed) && latest_present() != 0 && !TYPECK_BG_FLUSH_DUE.load(Ordering::Acquire);
            if idle { std::thread::park_timeout(MONITOR_IDLE) } else { std::thread::sleep(MONITOR_TICK) }
            if crate::run_threads::ending() {
                if let Some(worker) = &pool_startup.worker { worker.cancel(); }
                if pool_startup.responses.is_some() { pool_startup.report_calls(); }
                return;
            }
            // inspect's timeline names the monitor's work (its owner requests and its own time)
            let _tick = crate::inspect::timeline::span("run-monitor tick");
            let now = monitor_activity();
            if now == activity { still = still.saturating_add(1) } else { (activity, still) = (now, 0) }
            crate::lifeline::beat();
            jit::poll_settled();
            if !reported_present && jit::FIRST_PRESENT.load(Ordering::Acquire) {
                reported_present = true;
                if let Some(ms) = crate::inspect::snapshot::first_present_ms() {
                    jit::jit_obs().record_timing_ms(jit::ObsTiming::FirstPresent, ms);
                }
                jit::jit_obs().mark_first_present();
                desktop_obs("first_present");
                pool_presented();
            }
            if !reported_settle && jit::live_startup_done() {
                reported_settle = true;
                jit::jit_obs().mark_settled();
                desktop_obs("settled");
                pool_presented();
            }
            if present.is_some() && FIRST_PRESENT_WALL.load(Ordering::Acquire) != 0 {
                // the loader reported the present itself (`report_present`): nothing to forward
                present = None;
                remove_present_report();
            }
            if let Some(file) = present.as_mut() {
                use std::io::{Read, Write};
                let _ = file.read_to_end(&mut present_bytes);
                // (under the report's lock: `report_present` and this forward never both write)
                let mut report = REPORT_FILE.lock().unwrap();
                if present_bytes.windows(8).any(|b| b == b"present\n")
                    && FIRST_PRESENT_WALL.compare_exchange(0, jit::wall_ns(), Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    present = None;
                    remove_present_report();
                    // Forward the unchanged protocol line, off the rendering thread.
                    if let Some(file) = report.as_mut() {
                        let _ = file.write_all(b"present\n");
                    } else if let Some(path) = &present_forward {
                        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) {
                            let _ = file.write_all(b"present\n");
                        }
                    }
                }
            }
            if latest_present() != 0 && boot_compiler_bytes == 0 {
                boot_compiler_bytes = crate::zone_alloc::compiler_stats().1 as u64;
            }
            if let Some(path) = &mem_snapshot {
                if path.exists() {
                    let mut report = crate::memstat::report("harness snapshot");
                    // structure sizes too (who holds the tags' bytes), when accounting is on
                    let up = unsafe { RUN_UNIT };
                    if crate::memstat::enabled() && !up.is_null() {
                        crate::owner::call(crate::owner::Class::Program, || {
                            for (k, v) in crate::memreport::unit_sizes(unsafe { &*up }) {
                                report.push_str(&format!("relax mem: harness snapshot:   size {:<40} {:>9.1} MB\n", k, v as f64 / 1048576.0));
                            }
                        });
                    }
                    let _ = std::fs::write(path.with_extension("report"), report);
                    mem_snapshot = None;
                }
            }
            let n = jit::COMPILED_FNS.load(Ordering::Relaxed) + jit::TIER1_INSTALLS.load(Ordering::Relaxed);
            let compiled = n != mid_seen;
            if compiled {
                mid_seen = n;
                mid_quiet = 0;
            } else {
                mid_quiet += 1;
            }
            let main_ms = (jit::wall_ns().saturating_sub(MAIN_START_WALL.load(Ordering::Relaxed))) / 1_000_000;
            let start = MAIN_START_WALL.load(Ordering::Relaxed);
            let since = main_ms.saturating_sub(mid_last);
            // also with no new code: the manifest whose window closed, the collected program
            let left = !MID_MANIFEST_DONE.load(Ordering::Relaxed) && jit::manifest_window_closed()
                || !COLLECTED_CURRENT.load(Ordering::Relaxed) && !MID_COLLECTED_TRIED.load(Ordering::Relaxed)
                || jit::live_startup_done() && crate::cache::front_graph_pending();
            // the warm record (manifest, front graph, collected program) is written as soon
            // as its pieces are ready after the first present (a program that never presents:
            // once its startup went quiet, jit::live_startup_done), not after seconds of quiet
            // (a cold run compiles O3 code for long after it): users close apps quickly, and
            // a killed run that wrote nothing left every relaunch unrestored. At most once a
            // second; the collected program's encode makes a unit call only when free.
            // A one-shot suite writes its warm record at exit so capture does not compete with tests.
            let record = left && jit::live_startup_done() && since >= 1_000 && !jit::test_harness_mode();
            let (wall, ui_waited) = (jit::wall_ns(), crate::postframe::ui_wait_ns());
            ui_marks.push_back((wall, ui_waited));
            while ui_marks.len() > 1 && ui_marks[1].0 + RECORD_UI_WINDOW_NS <= wall { ui_marks.pop_front(); }
            let ui_light = ui_marks.front().is_some_and(|&(t, w)| t + RECORD_UI_WINDOW_NS <= wall && ui_waited.saturating_sub(w) <= RECORD_UI_WAIT_NS)
                && crate::postframe::ui_idle_ns() != 0;
            // a trickle of first compiles counts as quiet (SettleWatch: a game keeps reaching code)
            let mid_still = mid_quiet >= 20 || settle_watch.slow(jit::demand_compiled());
            // verdicts the background type check queued: written at once when it is done (it arms
            // TYPECK_BG_FLUSH_DUE), else with the next write or after 5 s (a killed run keeps them)
            let pending_verdicts = crate::borrowck::lazy::pending_verdict_keys();
            if pending_verdicts == 0 {
                TYPECK_BG_FLUSH_DUE.store(false, Ordering::Release);
            }
            let bg_verdicts = TYPECK_BG_FLUSH_DUE.load(Ordering::Acquire) && pending_verdicts > 0;
            let verdicts_periodic = verdicts_flush_due(pending_verdicts, false, mid_still, since);
            let due = !jit::test_harness_mode() && (n != mid_flushed && ((mid_still && since >= 5_000) || since >= 10_000) || left && mid_still && since >= 5_000
                || mid_still && since >= 2_000 && IMAGE_REFRESH_WANTED.load(Ordering::Relaxed) && !jit::queue_tier_busy()
                || verdicts_periodic);
            // not while the UI thread is in a burst of lazy compiles after the present (one write
            // held the owner 620 ms in front of a tab's first visit): it goes in the next pause.
            // The warm record's pass does not wait for 2 s without a UI wait (jit::ui_burst), only
            // for the burst's end (ui_light): its owner requests stop at their checks for a
            // waiting request, and a frame now and then reaching a new fn held it for
            // seconds (a large app: 10 s after the present)
            // A linked desktop unit has no compiler tables to flush, trim
            // or prepare for teardown until an actual miss restores them.
            let ready = hydrate.is_ready();
            // After a successful desktop recording, legacy manifest and
            // verifier notifications do not require another publication.
            // A settled graph can be promoted once before the quit delta.
            // Check for a committed publication after observing the writer idle.
            let writing = mid_busy.load(Ordering::Acquire);
            if !recorded && !writing { recorded = recording.as_ref().is_some_and(|s| s.published()); }
            if recorded && bg_verdicts {
                TYPECK_BG_FLUSH_DUE.store(false, Ordering::Release);
            }
            let startup = recording.is_some() && reported_present;
            let first = startup && !recorded;
            let recording_now = ready && start != 0 && !jit::QUIT_SEEN.load(Ordering::Acquire);
            let cold_records = recording_now && !recorded && compiled && !jit::started() && recording.is_some();
            // Follow answers while waiting for the first O3 wave. This
            // work never extends the fixed goal for the first write.
            let discover = startup && !pool_startup.roots_closed && (pool_startup.wave.is_none()
                || !jit::manifest_window_closed() || compiled && pool_startup.calls().pending() != 0)
                || cold_records && presents;
            if recording_now && (pool_startup.responses.is_some() || discover) {
                pool_startup.offer_calls(!reported_present);
            }
            let starting = first && !writing && since >= 1_000;
            let ready_to_record = recording_now && startup && (starting || !pool_startup.roots_closed)
                && pool_startup.ready(ui_light, starting);
            let checkpoint = recorded && recording_now && !writing && pool_startup.roots_closed
                && pool_startup.checkpoint.request(|| ui_light && pool_startup.responses.is_none() && jit::desktop_tiers_drained());
            let flush = checkpoint || recording_now && !recorded && !writing && if first {
                starting && ready_to_record
            } else {
                (record || bg_verdicts || main_ms >= 3000 && due) && (if record { ui_light } else { !jit::ui_burst() })
            };
            if flush && !jit::QUIT_SEEN.load(Ordering::Acquire) && !mid_busy.swap(true, Ordering::SeqCst) {
                if bg_verdicts {
                    TYPECK_BG_FLUSH_DUE.store(false, Ordering::Release);
                }
                mid_flushed = n;
                mid_last = main_ms;
                let busy = MidWrite(mid_busy.clone());
                let kind = if first || checkpoint { PoolWrite::Startup } else if record { PoolWrite::Required } else { PoolWrite::Periodic };
                if checkpoint {
                    verbose!("relax pool: startup checkpoint at +{:.1} ms", jit::wall_ns().saturating_sub(jit::started_ns()) as f64 / 1e6);
                }
                if let Err(e) = crate::run_threads::spawn("run-cache-write", move || {
                    let _busy = busy;
                    let _z = crate::zone_alloc::compiler_thread();
                    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
                    let t = Instant::now();
                    let r = mid_flush(kind);
                    if crate::memstat::enabled() || crate::cache::trace_on() {
                        verbose!("relax cache: mid-run write at t={:.0} ms: {:?} (entries, front images) in {:.1} ms", crate::clock::ms_since_start(), r, t.elapsed().as_secs_f64() * 1e3);
                    }
                }) {
                    verbose!("relax pool: background write unavailable ({e}), retaining the pending records");
                }
            }
            let _job = jit::compile_job();
            jit::reassert_signals();
            { let _s = crate::inspect::timeline::span("run-monitor flush errors"); flush_errors(false); }
            // A cold desktop compile can leave the entire startup's record
            // queue for the first frame. Use the same yielding batches as the
            // startup writer, interleaved with this run's demand builds.
            // After the present, the JIT pool and the first writer both
            // drain records. A third drain here delays the write trigger.
            if !jit::QUIT_SEEN.load(Ordering::Acquire) && (cold_records || !first && jit::records_due()) {
                let _s = crate::inspect::timeline::span("run-monitor cache records");
                jit::drain_records_bounded();
            }
            if ready && settle_on && !jit::QUIT_SEEN.load(Ordering::Acquire) {
                let present = latest_present();
                if present != settle_present {
                    settle_present = present;
                    settle_watch.settled = None;
                }
                if let Some(ms) = settle_stress {
                    if last_stress.elapsed().as_millis() as u64 >= ms {
                        last_stress = Instant::now();
                        SETTLE_REQUESTED.store(true, Ordering::Release);
                        // and a rebuild after it
                        rebuild_done = false;
                    }
                }
                // (sampled once a tick, only when a settle would run)
                let deferred_now = std::cell::OnceCell::new();
                let deferred = || *deferred_now.get_or_init(settle_deferred);
                let mut requested = take_settle_request(&SETTLE_REQUESTED, deferred);
                if present != 0 && !jit::ui_burst() && take_settle_request(&APP_CHECK_SETTLE_DUE, deferred) {
                    requested = true;
                }
                // Even if demand compiles trickle faster than SettleWatch's 10-per-5s threshold,
                // trigger a settle once RSS grows by `compile_settle_growth` so cold peak never
                // stacks unchecked for tens of seconds.
                if present != 0 && !jit::ui_burst() && !capture_running() && last_settle_at.elapsed() >= std::time::Duration::from_secs(5) {
                    let rss = crate::memstat::resident();
                    if rss > 0 && (last_settle_rss == 0 || rss < last_settle_rss) {
                        last_settle_rss = rss;
                    } else if rss.saturating_sub(last_settle_rss) > jit::compile_settle_growth(crate::stack::physical_memory() as u64) && !deferred() {
                        requested = true;
                    }
                }
                reclaim_requested |= requested;
                // the program's own first compiles: the ahead workers' speculation goes on for
                // minutes after the present (an app: never 10 in 5 s) and is no reason to wait
                let compiled = jit::demand_compiled();
                let n = jit::reclaim_generation();
                // Installations release their own finished bodies. Shared inline/template
                // inputs stay through the startup frame: evicting them earlier just makes
                // subsequent startup callers rebuild them. After present, retry shared
                // reclamation as compilation progresses, without a global quiet gate.
                // at most every SETTLE_DROP_EVERY_NS (a request goes at once): each pass scans every
                // slot, and an O3 tail bumped the generation with every install. The pass runs in
                // steps, each its own owner request (jit::SettleSweep): the owner serves a waiting
                // main-thread request between two of them. None once the run quits: the process
                // gives its memory back as it ends, and the app's shutdown has the owner
                let now_ns = jit::wall_ns();
                // (a request kept from before the background type check waits for its end too)
                let settled_d = if !jit::QUIT_SEEN.load(Ordering::Relaxed) && (latest_present() != 0 || reclaim_requested)
                    && settle_sweep_due(now_ns, last_drop_ns, reclaimed == Some(n), reclaim_requested && !deferred()) {
                    last_drop_ns = now_ns;
                    let _s = crate::inspect::timeline::span("run-monitor settle sweep");
                    let _active = jit::SettleSweepGuard::enter();
                    let mut sweep = jit::SettleSweep::default();
                    while !crate::owner::call(crate::owner::Class::Program, || unsafe { sweep.step(RUN_UNIT, jit::SETTLE_STEP) }) {}
                    Some(sweep.drops)
                } else { None };
                if let Some(mut d) = settled_d {
                    { let _s = crate::inspect::timeline::span("run-monitor settle release"); d.release(); }
                    drops.fns += d.fns;
                    drops.rir += d.rir;
                    drops.typeck += d.typeck;
                    drops.lower += d.lower;
                    drops.spec += d.spec;
                    drops.max_sweep_ns = drops.max_sweep_ns.max(d.max_sweep_ns);
                    if d.fns != 0 || !d.front_pending || d.typeck != 0 || d.lower != 0 || d.spec != 0 {
                        // A reader may finish after the last installation was trimmed.
                        // Re-arm allocator relief for pages released at this boundary.
                        quiet = 0;
                        trimmed = u64::MAX;
                    }
                    if !d.front_pending {
                        reclaimed = Some(n);
                        reclaim_requested = false;
                    }
                }
                // (a one-shot test run's quiet is no reason to settle: only requests, memory)
                let quiet = settle_watch.ready(jit::wall_ns(), present, compiled) && !jit::test_harness_mode();
                if (quiet && (!first || mid_busy.load(Ordering::Acquire)) || requested) && !deferred() {
                    let _s = crate::inspect::timeline::span("run-monitor settle");
                    if try_settle(&mut drops, runtime.mem_trim) {
                        settle_watch.settled = Some(compiled);
                        last_settle_at = Instant::now();
                        last_settle_rss = crate::memstat::resident();
                    } else if requested {
                        SETTLE_REQUESTED.store(true, Ordering::Release);
                    }
                }
                // once the settle ran and this run's collected image is written: the heap tables
                // it was encoded from become views of it (what a warm run maps), then the freed
                // pages go back
                let mut converged = false;
                if settle_watch.settled.is_some() && runtime.mem_trim {
                    if memos_pending {
                        if COLLECTED_RESTORED.load(Ordering::Relaxed) { memos_pending = false; }
                        else if unsafe { drop_program_memos(RUN_UNIT) } { memos_pending = false; converged = true; }
                    }
                    if COLLECTED_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).is_some() && adopt_collected_tables() { converged = true; }
                }
                if converged {
                    crate::memstat::trim();
                    // RELAX_MEM_AT_TRIM=1 (with RELAX_MEM_REPORT): the report after the adoption's trim
                    let up = unsafe { RUN_UNIT };
                    if runtime.mem_at_trim && crate::memstat::enabled() && !up.is_null() {
                        crate::owner::call(crate::owner::Class::Program, || {
                            crate::memstat::print("after the settle and the adoption", &crate::memreport::unit_sizes(unsafe { &*up }));
                        });
                    }
                }
            }
            // the startup's first compiles went quiet after the first present (1 s without one, or
            // a trickle 5 s on): the run ends as an outside SIGTERM would end it, through the
            // platform's termination path and the quit write, so its cache is committed
            if let Some(watch) = quit_watch.as_mut() {
                if watch.ready(jit::wall_ns(), latest_present(), jit::demand_compiled())
                    && (crate::check::audit_dir().is_none() || !crate::typeck_bg::running()) {
                    quit_watch = None;
                    eprintln!("makepad: quitting after the first present (--quit-after-present)");
                    crate::serve_os::stop(std::process::id());
                }
            }
            if hydrate.pool_bridge().is_some() && reported_present && hydrate.is_ready()
                && !mid_busy.load(Ordering::Acquire) && jit::pool_front_idle() {
                let generation = jit::reclaim_generation();
                if pool_quiet.due(Instant::now(), generation, crate::reload::restart_pending_since().is_some()) {
                    if try_dehydrate_pool_front(&hydrate, generation, &mid_busy) {
                        verbose!("relax pool: dehydrated, RSS {} bytes", crate::memstat::resident());
                    }
                    pool_quiet = PoolQuiet::default();
                }
            } else {
                pool_quiet = PoolQuiet::default();
            }
            // one rebuild per first present (the run's, then each domain's) once its compiles have
            // settled: a later burst (tier-up) does not rebuild again (RELAX_SETTLE_STRESS does)
            let settled = settle_watch.settled_now(jit::demand_compiled());
            if settled.is_some() && rebuild_round != Some(settle_present) {
                rebuild_round = Some(settle_present);
                warm_skip_at = None;
                rebuild_done = false;
                rebuild = jit::settle_rebuild::Round::default();
                rebuild_next = Instant::now();
            }
            let rebuild_block: Option<&'static str> = if hydrate.pool_bridge().is_some() || rebuild_over || rebuild_done || Instant::now() < rebuild_next { Some("") }
                else if settled.is_none() { Some("not settled") }
                else if COLLECTED_RESTORED.load(Ordering::Relaxed) && settle_stress.is_none() && warm_skip_at == settled { Some("") }
                else if !jit::presented() && headless_too_young(jit::QUIET_START_NS.load(Ordering::Acquire), jit::wall_ns()) { Some("under 5 s since the quiet start of a program that never presents") }
                else if !(COLLECTED_CURRENT.load(Ordering::Relaxed) || COLLECTED_RESTORED.load(Ordering::Relaxed)) { Some("the collected image is not current") }
                else if COLLECTED_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).is_some() { Some("the collected image's tables are not adopted yet") }
                else if !MID_MANIFEST_DONE.load(Ordering::Relaxed) { Some("the mid-run manifest is not written") }
                else if crate::cache::front_graph_pending() { Some("front graphs are pending") }
                else if crate::typeck_bg::running() { Some("the background type check is running") }
                else if mid_busy.load(Ordering::SeqCst) { Some("a mid-run cache write is running") }
                else if jit::QUIT_SEEN.load(Ordering::Relaxed) { Some("the run is quitting") }
                else { None };
            if let Some(why) = rebuild_block.filter(|w| !w.is_empty()) {
                if rebuild_said != why { verbose!("relax settle rebuild waits: {why}"); rebuild_said = why.to_string(); }
            }
            if rebuild_block.is_none() {
                let up = unsafe { RUN_UNIT };
                if !up.is_null() {
                    let skip_warm = if COLLECTED_RESTORED.load(Ordering::Relaxed) && settle_stress.is_none() {
                        let (worthy, added_crates, fresh_builds, live_bytes) = jit::settle_rebuild::warm_worthwhile_stats(up, boot_compiler_bytes);
                        if !worthy {
                            warm_skip_at = settled;
                            if runtime.mem_trim {
                                crate::memstat::trim();
                                crate::pack::release_resident();
                            }
                            verbose!("relax settle rebuild skipped (warm restore, small growth: builds={fresh_builds}, live={:.1}->{:.1} MB)",
                                boot_compiler_bytes as f64 / 1048576.0, live_bytes as f64 / 1048576.0);
                            true
                        } else {
                            verbose!("relax settle rebuild warm-worthy (added_crates={added_crates}, builds={fresh_builds}, live={:.1}->{:.1} MB)",
                                boot_compiler_bytes as f64 / 1048576.0, live_bytes as f64 / 1048576.0);
                            false
                        }
                    } else {
                        false
                    };
                    if !skip_warm {
                        rebuild.tries += 1;
                        let tries = rebuild.tries;
                        let _s = crate::inspect::timeline::span("run-monitor settle rebuild");
                        match jit::settle_rebuild::run(up, settle_stress.is_none() && tries <= jit::settle_rebuild::TAIL_WAIT) {
                            jit::settle_rebuild::Outcome::Done => rebuild_done = true,
                            jit::settle_rebuild::Outcome::Refused(why) => {
                                crate::inspect::flightrec::event("settle.refused", &why, tries as u64, 0);
                                verbose!("relax settle rebuild refused: {why}");
                                rebuild_over = true;
                            }
                            retry => {
                                let why = retry.why();
                                match rebuild.wait(&retry) {
                                    Some(wait) => rebuild_next = Instant::now() + wait,
                                    None => {
                                        rebuild_done = true;
                                        settle_gave_up(tries, why);
                                    }
                                }
                                if why != rebuild_said {
                                    // each new reason once: why a run's rebuild waits shows without --verbose
                                    crate::inspect::flightrec::event("settle.deferred", why, tries as u64, 0);
                                    verbose!("relax settle rebuild deferred (try {tries}): {why}");
                                    rebuild_said = why.to_string();
                                }
                            }
                        }
                    }
                }
            }
            // speculative results nobody called within the TTL go (memory: jit::expire_spec)
            jit::expire_spec(options);
            jit::ahead_complete_tick();
            // recorded disk-cache entries are written out as they pile up, not held to the exit
            { let _s = crate::inspect::timeline::span("run-monitor cache spill"); spill_cache(); }
            // Independent allocator relief for later O3 bursts and non-GUI programs.
            // After 1 s without new compiles (O1 or O3), the malloc allocator's free
            // pages go back to the system, once per compile burst: compile working sets (O3
            // register allocation of a big fn holds 100s of MB for a moment) otherwise stay
            // resident as free-but-held heap (counter warm, x64: 10 s RSS 1,050 -> 892 MB;
            // 2-5 ms on this thread). RELAX_MEM_TRIM=0: off.
            // Growth relief while compiles go on (cold main -> first present never goes quiet for
            // the trim below): the loader's freed parse memory and earlier compile working sets
            // stay in the malloc arenas of the threads that freed them, where other threads'
            // allocations cannot reuse them, so a cold run's footprint adds them up. Whenever the
            // resident size grew RELAX_MEM_TRIM_GROWTH_MB (256) since the last trim -- the first
            // check is at main start, right after the load -- and at most every 500 ms, the free
            // pages go back to the system (Calculator cold, 165: 350 MB at main start in 23 ms).
            // Burst relief: the scratch arena's chunks hold the few blocks that outlived their
            // compile (thread-kept buffers, results moved out), and a detached chunk's free slots
            // are never handed out again; every 5 s in which something was compiled, the free
            // granules around them go back (a walk of the chunk headers under each chunk's lock,
            // a few ms; a large app's cold start: 450 MB that waited for a quiet trim the O3 tail never gave)
            // the program heaps' pass (arena.rs `densify`), once a second on every platform: it
            // starts the heaps' next trim epoch, so each thread settles its current chunks again
            // (their remote lists drained, a sparse one's free pages back) and the monitor settles
            // those of waiting threads; with transparent huge pages (Linux) dense chunks get huge
            // pages and sparse ones lose them, at most 64 collapses per heap. (It ran on Linux
            // only: elsewhere the epoch never moved, and a large app on macOS kept 169 MB of whole free
            // pages and 68 MB of other threads' frees in its threads' current chunks at rest;
            // with the pass 108 and 0 MB, footprint 2499 -> 2220 MB.)
            if densify_at.elapsed() >= std::time::Duration::from_secs(1) {
                densify_at = Instant::now();
                crate::zone_alloc::domain::densify_all(64);
            }
            if runtime.mem_trim && burst_at.elapsed() >= std::time::Duration::from_secs(5) {
                let n = jit::COMPILED_FNS.load(Ordering::Relaxed) + jit::TIER1_INSTALLS.load(Ordering::Relaxed);
                if n != burst_seen {
                    burst_seen = n;
                    crate::zone_alloc::burst_trim();
                    crate::zone_alloc::slots_trim();
                }
                burst_at = Instant::now();
            }
            // (a warm start's boot growth waits for the first present: the trim takes the
            // allocator's locks while the start's threads allocate; a cold start's compiles
            // trim as they grow)
            let trim_now = latest_present() != 0 || jit::COMPILED_FNS.load(Ordering::Relaxed) >= 512;
            if runtime.mem_trim && trim_now && grown_at.elapsed() >= std::time::Duration::from_millis(500) {
                static STEP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
                let step = *STEP.get_or_init(|| std::env::var("RELAX_MEM_TRIM_GROWTH_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(256u64)) << 20;
                let rss = crate::memstat::resident();
                if step > 0 && rss >= grown_from + step {
                    let t = Instant::now();
                    crate::memstat::trim();
                    let after = crate::memstat::resident();
                    if crate::memstat::enabled() || crate::preload::trace() {
                        eprintln!("relax mem: growth trim at t={:.0} ms: rss {} -> {} MB in {:.1} ms", crate::clock::ms_since_start(), rss >> 20, after >> 20, t.elapsed().as_secs_f64() * 1e3);
                    }
                    grown_from = after;
                    grown_at = std::time::Instant::now();
                } else if rss < grown_from {
                    grown_from = rss;
                }
            }
            if runtime.mem_trim {
                // Demand may touch many pack and index pages after the
                // first present without compiling a single function.
                let linked = jit::jit_obs().direct_installs();
                let n = if latest_present() != 0 {
                    jit::reclaim_generation() + linked
                } else {
                    jit::COMPILED_FNS.load(Ordering::Relaxed) + jit::TIER1_INSTALLS.load(Ordering::Relaxed)
                };
                if n != seen {
                    seen = n;
                    quiet = 0;
                } else {
                    quiet += 1;
                    if quiet == 10 && n != trimmed {
                        trimmed = n;
                        let show = crate::memstat::enabled() || crate::preload::trace();
                        let r0 = if show { crate::memstat::resident() } else { 0 };
                        let t = Instant::now();
                        if linked != 0 && !ready { crate::pack::release_resident(); }
                        crate::memstat::trim();
                        if show {
                            let r1 = crate::memstat::resident();
                            eprintln!("relax mem: trim at t={:.0} ms: rss {} -> {} MB in {:.1} ms", crate::clock::ms_since_start(), r0 >> 20, r1 >> 20, t.elapsed().as_secs_f64() * 1e3);
                        }
                    }
                }
            }
            // compile progress, read off the unit (the owner thread may be busy)
            let n = jit::COMPILED_FNS.load(Ordering::Relaxed);
            if n != last && reporting() {
                last = n;
                report("fns", &n.to_string());
            }
        }
    });
    }
}

static RUN_DIAGNOSTICS: relax_session::sync::Mutex<Option<relax_types::infer::diagnostics::DiagCtxt>> = relax_session::sync::Mutex::new(None);

/// The diagnostics context the run reports through (a settle rebuild installs its new one).
pub(crate) fn set_diagnostics(dcx: relax_types::infer::diagnostics::DiagCtxt) {
    *RUN_DIAGNOSTICS.lock().unwrap_or_else(|e| e.into_inner()) = Some(dcx);
}


extern "C" fn at_exit() {
    // Windows: a native std::process::exit is ExitProcess, which ends every other thread and only
    // then, in the C runtime's DLL detach, calls this. The exit worker is gone, so the wait for it
    // could only run into its hang guard (a closed app's process stayed 30 s on a GNU build).
    // os::proc::exit comes here with the threads alive.
    #[cfg(windows)]
    if unsafe { crate::os::win32::RtlDllShutdownInProgress() } != 0 {
        return;
    }
    if jit::QUIT_SEEN.load(Ordering::Relaxed) {
        verbose!("relax quit: {} lazy compiles after the quit request, {:.0} ms",
            jit::QUIT_COMPILES[0].load(Ordering::Relaxed), jit::QUIT_COMPILES[1].load(Ordering::Relaxed) as f64 / 1e6);
    }
    finish_run("exit", EXIT_SUMMARY.get().and_then(|exit| exit.code.get().copied()));
    // the run's exit work is done: its endpoint's socket and discovery file go now. Their own
    // atexit cleanup was registered before this handler, so it runs after it and after every exit
    // handler registered in between (the GPU driver's, loaded with the window), which can hold
    // the exit for seconds: a window manager's stop killed aichat in there (SIGKILL at the end of
    // its grace), and the node's hub read the discovery file left behind as a crash
    makepad_remote::carrier::unix::withdraw();
}

struct ExitSummary {
    /// The thread to begin exit for after planning, or zero if it already began exit.
    request: std::sync::mpsc::SyncSender<(&'static str, Option<i32>, u64)>,
    worker: std::thread::JoinHandle<()>,
    code: std::sync::OnceLock<i32>,
}
static EXIT_SUMMARY: std::sync::OnceLock<ExitSummary> = std::sync::OnceLock::new();
static RUN_PANIC: std::sync::OnceLock<jit::PanicInfo> = std::sync::OnceLock::new();
/// The exit worker's cache write: not begun (0), under way (1), done (2). finish_run waits for
/// it to begin and to end: a worker not yet scheduled when a fixed wait ran out lost the whole
/// write (the quit's last code: an app's ~4,000 teardown fns, built again by every session).
static EXIT_STAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// The exit worker waits for the boot's demand plans before exit begins.
/// The hang guard in finish_run excludes this wait.
static EXIT_PLAN_WAIT: AtomicBool = AtomicBool::new(false);
/// While the exit waits for a demand plan, it says so this often: a plan that never finishes
/// shows at quit instead of a silent hang (the wait itself has no limit).
const EXIT_PLAN_REPORT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long the exit waits for background compiles to finish (they are abandoned
/// at their next safe point). Not getting it means no cache write at all.
const EXIT_QUIESCE_MS: u64 = 200;
/// The thread ending the process runs a unit call itself (a program error in a build or
/// a link called exit): its compile is half done, the exit worker can never intervene, and
/// waiting for it would only delay the exit.
static EXIT_CALLER_HOLDS: AtomicBool = AtomicBool::new(false);
pub(crate) fn exit_caller_holds_owner() -> bool {
    EXIT_CALLER_HOLDS.load(Ordering::SeqCst) || crate::owner::is_owner() || crate::owner::serving_request()
}
fn exit_quiesce_ms() -> u64 {
    if EXIT_CALLER_HOLDS.load(Ordering::SeqCst) { 0 } else { EXIT_QUIESCE_MS }
}

fn start_exit_summary() {
    let _k = crate::zone_alloc::kept();
    let (request, receive) = std::sync::mpsc::sync_channel::<(&'static str, Option<i32>, u64)>(1);
    let worker = std::thread::Builder::new().name("run-exit".into()).spawn(move || {
        let Ok((why, code, exiting)) = receive.recv() else { return };
        if exiting != 0 {
            let t = Instant::now();
            if crate::owner::call_within(crate::owner::Class::Program, EXIT_QUIESCE_MS, || ()).is_some() {
                crate::cache::settle_front_plans(Some((EXIT_PLAN_REPORT, &mut |plan: &crate::preload::DemandPlan, waited: std::time::Duration| {
                    eprintln!("relax: {}", crate::cache::front_plan_wait_line(plan, waited));
                })));
            }
            EXIT_PLAN_WAIT.store(false, Ordering::SeqCst);
            jit::begin_exit_for(exiting);
            verbose!("relax: the exit waited {:.1} ms for the boot's demand plan before taking the owner thread", t.elapsed().as_secs_f64() * 1e3);
        }
        EXIT_STAGE.store(1, Ordering::SeqCst);
        exit_mark("start");
        remove_present_report();
        if let Some(code) = code { report("exit", &code.to_string()); }
        // this thread works for the exiting one: its unit calls are served (the owner serves only
        // the exit's from now on); the errors, the panic's report and the summary below are unit
        // calls, made only if the owner answers in time
        crate::owner::exit_helper();
        let up = unsafe { RUN_UNIT };
        let got = !up.is_null() && crate::owner::call_within(crate::owner::Class::Program, exit_quiesce_ms(), || ()).is_some();
        flush_errors(false);
        if let Some(p) = RUN_PANIC.get() {
            // the message itself was printed when main returned
            let rep = if got { crate::owner::call(crate::owner::Class::Program, || unsafe { (&*up).report(p) }) } else { "compiler busy; backtrace unavailable at exit".to_string() };
            eprintln!("relax: main {} report: {}", p.kind, rep);
            report("panic", &format!("main {}: {} -- report: {}", p.kind, p.message, rep));
        }
        if let Some(code) = code {
            crate::why::event("boundary", "run-exit", 0, "", Some(crate::why::Cause::new("", 0, "exit", &code.to_string())));
        }
        exit_mark("errors");
        summary_inner(why);
        EXIT_STAGE.store(2, Ordering::SeqCst);
        if let Some(dcx) = RUN_DIAGNOSTICS.lock().unwrap().as_ref() { dcx.flush_delayed(); }
        exit_mark("summary tail");
        exit_report();
        // (a run's end in place: the terminal's display goes on with the next run)
        if !crate::run_end::restarting() {
            crate::tui::finish(false);
        }
    });
    // Failure to start optional cleanup must not turn a successful run into a failure.
    if let Ok(worker) = worker { let _ = EXIT_SUMMARY.set(ExitSummary { request, worker, code: std::sync::OnceLock::new() }); }
}

// Only the first caller requests cleanup. In particular the later atexit hook
// does not spend a second budget after a JIT exit hook ran.
static DONE: AtomicBool = AtomicBool::new(false);

fn finish_run(why: &'static str, code: Option<i32>) {
    jit::exec_check();
    let Some(exit) = EXIT_SUMMARY.get() else { crate::borrowck::lazy::stop(); return };
    if DONE.swap(true, Ordering::AcqRel) { crate::borrowck::lazy::stop(); return; }
    verbose!("{}", jit::Stats::drains_line());
    // ending on the owner thread itself (an initializer's process::exit): it cannot serve the
    // exit worker while it waits for it
    EXIT_CALLER_HOLDS.store(crate::owner::is_owner(), Ordering::SeqCst);
    // A large app can spend longer than the stall guard across compilation,
    // snapshot and publication. Measure inactivity, not their combined time.
    let pool = pool_session();
    let prepare = why != "failed run" && !exit_caller_holds_owner();
    if prepare {
        if let Some(r) = pool.as_ref().and_then(|s| s.recording.get()) { r.wait(); }
    }
    let seeds_done = pool.as_ref().and_then(|s| s.recording.get()).is_none_or(|recording|
        recording.seeds.finish(std::time::Duration::from_millis(if prepare { exit_quiesce_ms() } else { 0 })));
    let progress = || pool.as_ref().map(|p| (
        p.write_progress.load(Ordering::Relaxed), jit::COMPILED_FNS.load(Ordering::Relaxed),
        jit::jit_obs().dep_records_materialized(),
    ));
    let mut previous = progress();
    let mut advanced = || {
        let now = progress();
        std::mem::replace(&mut previous, now) != now
    };
    // the quit write ends before the exit stops the keys and takes the owner thread: the window is
    // gone and the app's shutdown compiles are over, so what its passes gave way to them for (the
    // whole session's manifest -- at exit no slot key can be made, and the exit keeps the manifest
    // it has -- and the crate records) is written now, not dropped, and no pass of it runs beside
    // the exit's write (the hang guard of the exit's write below; not by the thread the owner serves)
    if QUIT_WRITE_RUNNING.load(Ordering::SeqCst) && !exit_caller_holds_owner() {
        QUIT_WRITE_FINISHING.store(true, Ordering::SeqCst);
        let start = Instant::now();
        let mut last = start;
        while QUIT_WRITE_RUNNING.load(Ordering::SeqCst) && last.elapsed().as_secs() < 30 {
            if advanced() { last = Instant::now(); }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        verbose!("relax quit: the quit write's last passes before the exit took {:.1} ms", start.elapsed().as_secs_f64() * 1e3);
    }
    if legacy_stores() && !QUIT_WRITE_RUNNING.load(Ordering::SeqCst) && !exit_caller_holds_owner() && IMAGE_REFRESH_WANTED.load(Ordering::Relaxed) {
        QUIT_WRITE_FINISHING.store(true, Ordering::SeqCst);
        mid_flush(PoolWrite::Required);
    }
    // Keep the teardown's conditional calls available on the next launch.
    // It is too late to hydrate a missing compiler from an exit handler.
    if prepare && seeds_done && jit::QUIT_SEEN.load(Ordering::Acquire) {
        let up = unsafe { RUN_UNIT };
        if let Some(session) = pool.as_ref().filter(|s| s.recording.get().is_some() && !up.is_null()) {
            // A quick close can overtake the first post-present drain. Encode
            // the backlog off the owner before recovering final calls there.
            jit::drain_records_bounded();
            // SAFETY: the owner still holds the pinned unit. No background
            // worker is required to complete these first calls.
            while crate::owner::call_within(crate::owner::Class::Program, exit_quiesce_ms(),
                || session.prepare_shutdown(unsafe { &mut *up })).is_none() {
                if !advanced() {
                    verbose!("relax pool: owner unavailable for teardown alternatives");
                    break;
                }
            }
        }
    }
    // the background borrow checks stop after the quit write: their stop ends every preemptible
    // step (preempt::stop_all), and from then on the cache makes no slot key -- a last pass that
    // ran after it kept the startup manifest of the run's first seconds (record_manifest), so the
    // next launch linked the rest of the session on the UI thread at each first call
    crate::borrowck::lazy::stop();
    // A queued graph needs its finished plan. Discovery may need the owner, which serves
    // only the exit once it begins. The worker waits on the plans' condvars before then
    // because this thread may be the UI thread.
    let plans = !exit_caller_holds_owner() && crate::cache::front_plans_pending();
    if !plans { jit::begin_exit(); }
    jit::solver_work_report_at_exit();
    // a JIT thread that panicked during the run is said once more at its end (inspect threads has the rows)
    if let Some(l) = crate::lifeline::summary() {
        eprintln!("relax: {}", l);
    }
    EXIT_PLAN_WAIT.store(plans, Ordering::SeqCst);
    let exiting = if plans { crate::owner::current_thread() } else { 0 };
    if exit.request.try_send((why, code, exiting)).is_err() {
        if plans {
            EXIT_PLAN_WAIT.store(false, Ordering::SeqCst);
            jit::begin_exit();
        }
        return;
    }
    // 100 ms for the cleanup, counted from the end of the cache write; the write (and the
    // worker's start before it) only has a hang guard (a store on a stalled disk must not keep
    // the process forever)
    let mut start = Instant::now();
    let mut deadline = start + std::time::Duration::from_millis(100);
    while !exit.worker.is_finished() {
        let now = Instant::now();
        if EXIT_PLAN_WAIT.load(Ordering::SeqCst) || advanced() { start = now; }
        if EXIT_STAGE.load(Ordering::SeqCst) < 2 && now.duration_since(start).as_secs() < 30 {
            deadline = now + std::time::Duration::from_millis(100);
        }
        if now >= deadline { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// RELAX_EXIT_TRACE=1: wall ms of each part of the exit work (at_exit), one line at the end;
/// the CI leg bounds a close by this line, so it names its process (a WM's apps share its output).
fn exit_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_EXIT_TRACE").is_some())
}
static EXIT_MARKS: relax_session::sync::Mutex<Vec<(&'static str, u64)>> = relax_session::sync::Mutex::new(Vec::new());
/// Ends the exit-work part `name` (the time since the previous mark).
pub(crate) fn exit_mark(name: &'static str) {
    if exit_trace() {
        let mut marks = EXIT_MARKS.lock().unwrap_or_else(|e| e.into_inner());
        // a cache flush during the run also marks: the exit's parts start at its own start
        if name == "start" { marks.clear(); }
        crate::zone_alloc::kept_with(|| marks.push((name, jit::wall_ns())));
    }
}
fn exit_report() {
    if !exit_trace() { return; }
    let marks = std::mem::take(&mut *EXIT_MARKS.lock().unwrap_or_else(|e| e.into_inner()));
    let Some(&(_, t0)) = marks.first() else { return };
    let mut prev = t0;
    let parts: Vec<String> = marks.iter().skip(1).map(|&(n, t)| { let d = t.saturating_sub(prev); prev = t; format!("{}={:.1}", n.replace(' ', "_"), d as f64 / 1e6) }).collect();
    eprintln!("relax exit: pid={} total_ms={:.1} {} (thread {:?}, t={:.0} ms)", std::process::id(), prev.saturating_sub(t0) as f64 / 1e6, parts.join(" "), std::thread::current().name().unwrap_or("?"), crate::clock::ms_since_start());
}

/// The boot's collected program is restored or recorded: neither the mid-run writes nor the
/// exit encode it again. Encoding it took
/// 0.3-0.6 s of every exit (Calculator, Files) and rewrote the store whenever the run's type
/// interner had grown.
static COLLECTED_CURRENT: AtomicBool = AtomicBool::new(false);
/// This run's boot came from a collected image (a warm start): nothing converges.
static COLLECTED_RESTORED: AtomicBool = AtomicBool::new(false);

/// Run-time crates must not become part of the next boot's collected image. The caller
/// holds the front-end write lock on the owner thread, before appending the first such crate. Publication
/// still belongs to the post-present writer; an already-restored/written boot needs no copy.
pub(crate) fn preserve_collected_boot(u: &mut jit::Unit) {
    if needs_collected_boot() {
        if let Some(c) = u.cache.as_mut() { c.preserve_collected_boot(&u.prog, &u.tcx); }
    }
}
pub(crate) fn needs_collected_boot() -> bool {
    !COLLECTED_CURRENT.load(Ordering::Relaxed) && front_recordable()
}

/// The boot collected entry this run wrote mid-run (not one a warm restore mapped): the
/// settle makes the program's tables views of it (adopt_collected_tables).
static COLLECTED_WRITTEN: relax_session::sync::Mutex<Option<Box<crate::cache::CollectedWritten>>> = relax_session::sync::Mutex::new(None);

/// A cold run holds what a warm run maps: once the collected image is written and the program
/// is quiet, the heap tables it was encoded from become views of it, decoded entry by entry on
/// use as after a restore (Program::adopt_collected, Tcx::adopt_collected). Tables changed since
/// the encode stay. Retried while the locks are busy; true: done (adopted or nothing to adopt).
fn adopt_collected_tables() -> bool {
    let up = unsafe { RUN_UNIT };
    if up.is_null() { return true; }
    let Some(written) = COLLECTED_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()).as_deref().cloned() else { return true };
    let mut retired: Vec<Box<dyn Send>> = Vec::new();
    let mut notes: Vec<(&'static str, crate::collected::Adopt)> = Vec::new();
    let before = crate::memstat::live_total();
    let t = Instant::now();
    // a front write (try only): structural, a program-class request
    let Some(done) = crate::owner::call(crate::owner::Class::Program, || {
        let Some(_front) = jit::front_try_write() else { return None };
        let u = unsafe { &mut *up };
        if !front_recordable() { return Some(None); }
        let cache = u.cache.as_ref()?;
        Some(cache.adopt_collected(&mut u.prog, &mut u.tcx, &written, &mut retired, |name, how| notes.push((name, how))))
    }) else { return false };
    let held = t.elapsed().as_secs_f64() * 1e3;
    drop(retired);
    let after = crate::memstat::live_total();
    *COLLECTED_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    {
        use crate::collected::Adopt;
        let count = |f: fn(&Adopt) -> bool| notes.iter().filter(|(_, a)| f(a)).count();
        let entries: usize = notes.iter().map(|(_, a)| if let Adopt::Adopted(n) = a { *n } else { 0 }).sum();
        verbose!("relax mem: adopt collected tables at t={:.0} ms: {} adopted ({} entries), {} dirty, {} mismatch, {} already mapped, {} empty; counted heap {:.1} -> {:.1} MB; locks held {:.1} ms{}",
            crate::clock::ms_since_start(), count(|a| matches!(a, Adopt::Adopted(_))), entries, count(|a| matches!(a, Adopt::Dirty)),
            count(|a| matches!(a, Adopt::Mismatch)), count(|a| matches!(a, Adopt::Mapped)), count(|a| matches!(a, Adopt::Empty)),
            before as f64 / 1048576.0, after as f64 / 1048576.0, held,
            if done.is_none() { " (image not the one written: unchanged)" } else { "" });
        if crate::memstat::enabled() { for (name, how) in &notes { verbose!("relax mem:   adopt {} {:?}", name, how); } }
    }
    true
}

/// The settle drops the program's name-resolution memo tables (Program::detach_caches) and the
/// trait solver's caches (as a declaration edit does): what they held refills on use, as in a
/// warm run (which starts with none).
/// Retried while the locks are busy. The caller keeps the unit alive until return.
unsafe fn drop_program_memos(up: *mut Unit) -> bool {
    if up.is_null() { return true; }
    let mut retired: Vec<Box<dyn Send>> = Vec::new();
    let before = crate::memstat::live_total();
    let t = Instant::now();
    // a front write (try only): structural, a program-class request
    let Some(()) = crate::owner::call(crate::owner::Class::Program, || {
        let Some(_front) = jit::front_try_write() else { return None };
        let u = unsafe { &mut *up };
        unsafe { u.prog.detach_caches(&mut retired) };
        retired.push(u.tcx.retire_solver_cache());
        Some(())
    }) else { return false };
    let held = t.elapsed().as_secs_f64() * 1e3;
    drop(retired);
    verbose!("relax mem: dropped the name-resolution memos and solver caches at t={:.0} ms: counted heap {:.1} -> {:.1} MB; locks held {:.1} ms",
        crate::clock::ms_since_start(), before as f64 / 1048576.0, crate::memstat::live_total() as f64 / 1048576.0, held);
    true
}

/// A mid-run write tried to record the collected program (once per run; the exit tries again
/// only if it is still not current).
static MID_COLLECTED_TRIED: AtomicBool = AtomicBool::new(false);
/// A record of the collected program is under way, taken under its front read: its capture or,
/// past the read, its store write. The mid-run writes run on several threads (the periodic one,
/// the quit write, a self-spawn's on the spawning thread), and two that each found the program not
/// yet recorded wrote it twice (a cold scenario run of a large app on Linux: 666 MB, then 667 MB
/// 0.8 s later). Under a front write no capture runs, so one under way is in its store write,
/// which needs no lock: the exit's record waits for it (finish_run's cache write).
static COLLECTED_RECORDING: AtomicBool = AtomicBool::new(false);
/// COLLECTED_RECORDING for as long as it lives.
struct RecordingCollected;
impl RecordingCollected {
    /// None: another thread records the collected program now.
    fn take() -> Option<Self> {
        // (made only when taken: a guard made and dropped by a failed take ended the holder's claim)
        (!COLLECTED_RECORDING.swap(true, Ordering::AcqRel)).then(|| RecordingCollected)
    }
}
impl Drop for RecordingCollected {
    fn drop(&mut self) { COLLECTED_RECORDING.store(false, Ordering::Release); }
}
/// A mid-run write recorded the startup manifest (its window had closed).
static MID_MANIFEST_DONE: AtomicBool = AtomicBool::new(false);
/// Mid-run writes that gave the owner back to a waiting request before they were whole (their
/// manifest, crate records or collected program): a quit write's pass that saw one passes again.
static MID_YIELDS: AtomicU64 = AtomicU64::new(0);
fn mid_yielded() {
    MID_YIELDS.fetch_add(1, Ordering::Relaxed);
}
/// The install order's length when a mid-run write last recorded the manifest (or its tail): the
/// quit write records the session's later installs as its tail
static MID_MANIFEST_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The install order's length when the startup manifest's window closed, as the first write past
/// it found it (MAX: not yet): the startup manifest is that much of it, whichever try records it.
/// A cold run installs for minutes after its window; a manifest of the whole order so far was
/// another record each try, and a try that gave way left the next one more to do.
static MANIFEST_WINDOW_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

/// A test's startup manifest gives way this many times more, as to a waiting request.
#[cfg(test)]
pub(crate) static MANIFEST_GIVES_WAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
fn manifest_test_gives_way() -> bool {
    let mut n = MANIFEST_GIVES_WAY.load(Ordering::SeqCst);
    while n > 0 {
        match MANIFEST_GIVES_WAY.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

#[cfg(not(test))]
fn manifest_test_gives_way() -> bool {
    false
}
/// The last mid-run write found an in-session rebuild of the startup image due (cache
/// image_refresh_due): the next one opens the stores spills wrote first, as the image takes their
/// entries
static IMAGE_REFRESH_WANTED: AtomicBool = AtomicBool::new(false);

/// Compile totals since boot, the startup list for the aot levels, and the JSON report.
/// jit::wall_ns() when main was called (RELAX_MAIN_COMPILE_LOG's time base)
static MAIN_START_WALL: AtomicU64 = AtomicU64::new(0);

/// Wall ns (jit::wall_ns) the program's main began at (0: not yet).
pub(crate) fn main_start_wall() -> u64 {
    MAIN_START_WALL.load(Ordering::Relaxed)
}

/// Front images, crate records and the collected graph describe the sources the run booted
/// from. A live session records them too while no crate is edited: a kept edit's Program holds
/// reloaded file versions that are not the crate versions its stores are named after. (A refused
/// edit, or one that puts the boot text back, leaves no crate edited. Its versions stay in the
/// tables: the collected program is not recorded from them, cache capture_boot.)
pub(crate) fn front_recordable() -> bool {
    legacy_stores() && crate::reload::edited_crates().is_empty()
}

/// The app was asked to quit (SIGTERM, SIGINT, SIGHUP: platform termination_signal.rs): the
/// cache is written now, on its own thread, while the app shuts down -- the startup manifest
/// (its window closes here), this run's code and front images, and the collected program.
/// A cold app's shutdown compiles for seconds before the exit write; a harness that kills it
/// 5 s after SIGTERM left no manifest and no collected program, so every relaunch was cold.
/// The exit write still runs and adds what came after.
/// The host's quit request (a signal to the `makepad run` host process, whose app domain has no
/// termination handler of its own): the same quit write the platform's hook starts.
pub fn quit_requested() {
    relax_quit_requested();
}

/// The run ends (its window closed, the app quit, a signal).
pub fn quitting() {
    jit::QUIT_SEEN.store(true, Ordering::Relaxed);
}

/// std::relax::main_hosted: the runner's host has the process's main thread (the HAL's main loop
/// and window) and the program's `main` runs as a guest on a thread of its own. False under the
/// bare runner (`relax`: nothing hosts, the program's own HAL runs its main loop) and for a
/// program without the HAL.
pub(crate) extern "C" fn relax_main_hosted() -> bool {
    HOSTED_RUN.load(Ordering::Acquire)
}

pub(crate) extern "C" fn relax_quit_requested() {
    crate::tui::abnormal();
    quit_mark();
}

/// Returns the size of the NUL-terminated access/path rows. A short buffer is untouched.
pub(crate) unsafe extern "C" fn relax_confine_roots(out: *mut u8, cap: usize) -> usize {
    jit::host_boundary("relax_confine_roots", || {
        let mut roots = crate::dirs::confine_roots();
        let std = crate::std_dir();
        // A verified store std is read from the git store. A folder mount has a disk spelling.
        if !crate::vfs::in_store(&std) {
            roots.push((b'r', crate::vfs::folder_path(&std).unwrap_or_else(|| std.into())));
        }
        let loader = crate::dirs::loader_exe().and_then(std::path::absolute).unwrap_or_default();
        if let Some(dir) = loader.parent() {
            roots.push((b'x', dir.to_path_buf()));
        }
        roots.push((b'x', loader));

        let mut rows = Vec::new();
        for (access, path) in roots {
            rows.extend_from_slice(&[access, b':']);
            // An unresolvable path yields an empty field, which the platform refuses.
            // An embedded NUL must never introduce a second access rule.
            if let Ok(path) = std::path::absolute(path) {
                let bytes = path.as_os_str().as_encoded_bytes();
                if !bytes.contains(&0) {
                    rows.extend_from_slice(bytes);
                }
            }
            rows.push(0);
        }
        if !out.is_null() && rows.len() <= cap {
            // SAFETY: the host ABI caller supplies cap writable bytes at out.
            unsafe { std::ptr::copy_nonoverlapping(rows.as_ptr(), out, rows.len()) };
        }
        rows.len()
    })
}

/// The app's own shutdown starts (it quit, its last window closed, a remote quit: platform
/// cx.rs): the quit is marked from here, and the quit write starts, as for a signal.
pub(crate) extern "C" fn relax_quit_started() {
    // a child app of a window manager (a domain with a parent) quitting is not the run's end, nor
    // is an app of which the host has another run take over
    if crate::domain::current_app_domain().is_some_and(|id| crate::domain::replaced(id) || crate::domain::info(id).is_some_and(|i| i.parent.is_some())) {
        return;
    }
    quit_mark();
}

/// The quit write finished (its thread wrote the entries, front images and the collected program):
/// a host that exits the process after it (Android, backgrounded) waits for this.
static QUIT_WRITE_DONE: AtomicBool = AtomicBool::new(false);
pub fn quit_write_done() -> bool {
    QUIT_WRITE_DONE.load(Ordering::SeqCst)
}
/// The quit write's thread runs: finish_run lets it end before the exit's own write (a pass of it
/// beside the exit's write held what the exit needed until the exit's hang guard ended the process).
static QUIT_WRITE_RUNNING: AtomicBool = AtomicBool::new(false);
/// finish_run waits for the quit write: its passes come back to back, and the first whole one is
/// its last.
static QUIT_WRITE_FINISHING: AtomicBool = AtomicBool::new(false);
/// A write's manifest and crate records give the owner back to a waiting request -- except in the
/// quit write's last passes, which the exit waits for once the window is gone: a request then is
/// the end of a thread that outlives the window, and a pass that gave way to it was followed by the
/// exit, the whole session's manifest dropped.
fn quit_write_gives_way() -> bool {
    !QUIT_WRITE_FINISHING.load(Ordering::SeqCst) && crate::owner::request_waiting()
}
/// Ends QUIT_WRITE_RUNNING when the quit write's thread ends, however it ends.
struct QuitWriteEnds;
impl Drop for QuitWriteEnds {
    fn drop(&mut self) { QUIT_WRITE_RUNNING.store(false, Ordering::SeqCst); }
}

static ONCE: AtomicBool = AtomicBool::new(false);

fn quit_mark() {
    jit::QUIT_SEEN.store(true, Ordering::Relaxed);
    // nothing parked waits for a decision now, and a paused program goes on to its quit
    crate::inspect::events::quit_releases();
    if ONCE.swap(true, Ordering::SeqCst) || unsafe { RUN_UNIT }.is_null() { return; }
    if jit::started() {
        jit::close_manifest_window();
    }
    { let _k = crate::zone_alloc::kept();
    QUIT_WRITE_RUNNING.store(true, Ordering::SeqCst);
    let spawned = crate::run_threads::spawn("run-quit-write", || { let _ends = QuitWriteEnds; let _z = crate::zone_alloc::compiler_thread();
        let _mem = crate::memstat::tag(crate::memstat::Tag::CacheStore);
        let t = Instant::now();
        // the compiles queued and not started go (here, not on the thread that quits: the drop
        // takes the queue's lock in batches)
        if let Some(session) = pool_session() {
            if let Some(recording) = session.recording.get() { recording.seeds.cancel(); }
        }
        let dropped = jit::quit_compiles();
        verbose!("relax quit: {} queued compiles dropped in {:.1} ms", dropped, t.elapsed().as_secs_f64() * 1e3);
        // Desktop PoolV2 publishes once after teardown, so the final delta
        // includes shutdown calls and tier builds already in flight. A host
        // that exits after quit_write_done needs the publication here.
        let desktop = !cfg!(target_os = "android") && !legacy_stores();
        if desktop && pool_session().is_some() { jit::drain_records_bounded(); }
        let mut r = None;
        // The legacy writer yields to shutdown compiles and retries until
        // one whole pass, before finish_run lets the exit take the owner.
        while !desktop && EXIT_STAGE.load(Ordering::SeqCst) == 0 {
            let yields = MID_YIELDS.load(Ordering::Relaxed);
            let pass = mid_flush(PoolWrite::Required);
            r = pass.or(r);
            let whole = MID_YIELDS.load(Ordering::Relaxed) == yields;
            if whole && (QUIT_WRITE_FINISHING.load(Ordering::SeqCst)
                || r.is_some() && (COLLECTED_CURRENT.load(Ordering::Relaxed) || MID_COLLECTED_TRIED.load(Ordering::Relaxed))) { break; }
            // written, a part of it or the collected program still waiting: retried less often,
            // and at once while the exit waits for it
            let ms = if QUIT_WRITE_FINISHING.load(Ordering::SeqCst) { 1 } else if r.is_some() { 100 } else { 10 };
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        // the macro world alive now (kept by a live session, or built again for an edit or a
        // run-time module): what it compiled since the boot's flush (relax PR 222)
        crate::pmhost::flush_cache();
        // the generations the write replaced go now: the exit summary may never run (a harness
        // kills the app, a framework ends the process)
        if r.is_some() { crate::cache::retire_replaced_in_use(); }
        if !desktop { sweep_pool(); }
        verbose!("relax cache: quit write at t={:.0} ms: {:?} (entries, front images), collected {} in {:.1} ms",
            crate::clock::ms_since_start(), r, COLLECTED_CURRENT.load(Ordering::Relaxed), t.elapsed().as_secs_f64() * 1e3);
        // RELAX_CACHE_TRACE: written here too (the exit's write may never run)
        crate::cache::write_trace();
        QUIT_WRITE_DONE.store(true, Ordering::SeqCst);
    });
    if spawned.is_err() { QUIT_WRITE_RUNNING.store(false, Ordering::SeqCst); }
    }
}

/// (tests) One settle of unit `up`, as the run monitor tries it: whether it settled.
#[cfg(test)]
pub(crate) unsafe fn settle_pass(up: *mut Unit) -> bool {
    RUN_UNIT = up;
    let r = try_settle(&mut jit::SettleDrops::default(), false);
    RUN_UNIT = std::ptr::null_mut();
    r
}

/// (tests) One pass of the quit write over unit `up`, as quit_mark's thread runs it: the entries
/// and front images it wrote.
#[cfg(test)]
pub(crate) unsafe fn quit_write_pass(up: *mut Unit) -> Option<(usize, usize)> {
    RUN_UNIT = up;
    let r = mid_flush(PoolWrite::Required);
    RUN_UNIT = std::ptr::null_mut();
    r
}

/// `__relax_self_spawn` (Relax std process.rs, before a spawn or an exec that runs this program
/// again: a test's child, a re-exec): what this process compiled so far is written to the disk
/// cache, so the new process -- the same program, under the same cache -- starts from it rather
/// than cold (a self-spawning test's first child type-checked and compiled the whole test crate
/// again while its parent's code sat unwritten: 20 s of relax-compiler's 37 s first run).
pub(crate) extern "C" fn relax_self_spawn() {
    let _kept = crate::zone_alloc::kept();
    static ONE: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
    if unsafe { RUN_UNIT }.is_null() {
        return;
    }
    // a forked child on its way to exec writes nothing (forkexec.rs). Windows makes the new
    // process without a fork: the spawning process is always the program itself, and writes.
    #[cfg(unix)]
    if crate::forkexec::exec_child() {
        return;
    }
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let t = Instant::now();
    let r = mid_flush(PoolWrite::Required);
    if legacy_stores() { store_in_pool(PoolWrite::Required); }
    verbose!("relax cache: written before a run of this program again: {:?} (entries, front images) in {:.1} ms", r, t.elapsed().as_secs_f64() * 1e3);
}

/// A write of the disk cache while the program runs (front images, code, borrowck verdicts):
/// programs that never reach Relax's exit summary (killed, or a framework ends the process
/// with _exit) keep what they compiled. The owner thread is called only to take things out of the
/// cache; images are encoded and stores written off the unit. Ok(None): the owner thread was busy.
/// The front images of the program's files the store does not have yet (front.rs), queued
/// for the next spill; the count.
/// `makepad check`: this load's files written as front images and its crate records, as a run's
/// boot does (`push_front_images` + `record_front_crates` + the front graph), so the next check
/// maps them. Only when the cache is on and some file was parsed (nothing new otherwise).
/// The cache of a check that records its collected image, opened before the bodies with the
/// program's snapshot taken then (Cache::preserve_collected_boot): record_check_front encodes it, so
/// the image holds no type the bodies made (the next check makes the ones it needs again).
fn check_boot_cache(u: &mut Unit, options: &crate::options::Options, collected: Option<&crate::cache::CollectedCache>) -> Option<crate::cache::Cache> {
    if !front_recordable() || !CHECK_RECORDS_COLLECTED.load(Ordering::Relaxed) { return None; }
    let mode = crate::cache::mode_from_env(options)?;
    let mut c = crate::cache::Cache::open_collected(u, mode, collected).ok()?;
    c.preserve_collected_boot(&u.prog, &u.tcx);
    verbose!("relax check: boot snapshot of {} types for the collected image", u.tcx.tys.len());
    Some(c)
}

fn cache_unavailable(reason: &str) {
    if !silent() {
        eprintln!("relax cache: off ({reason}). Set RELAX_CACHE_DIR to a new path so Relax can create a private directory.");
    }
}

fn record_check_front(u: &mut Unit, options: &crate::options::Options, boot: Option<crate::cache::Cache>, collected_cache: Option<&crate::cache::CollectedCache>) {
    if !front_recordable() { return; }
    // the loader's front graph write runs on its own thread from load finish: a check ends
    // sooner than a run's first present, so it waits for that write here (else the process
    // exited under it, no graph certificate was ever recorded, and every check validated each
    // crate image again -- or re-parsed, when a selection could not be proven without it)
    let collected = CHECK_RECORDS_COLLECTED.load(Ordering::Relaxed);
    if u.prog.front_restored.iter().all(|r| *r) && !collected {
        let r = crate::cache::Cache::flush_front_graphs();
        verbose!("relax check: front graph {:?}", r.err());
        return;
    }
    let Some(mode) = crate::cache::mode_from_env(options) else { return };
    let t = Instant::now();
    let mut c = match boot.map(Ok).unwrap_or_else(|| crate::cache::Cache::open_collected(u, mode, collected_cache)) {
        Ok(c) => c,
        Err(e) => { verbose!("relax check: front images not written: {}", e); return; }
    };
    let (n, _) = push_front_images(&u.prog, &mut c, &|| false);
    c.record_front_crates(&u.prog);
    c.record_link_meta(&u.prog);
    let written = match c.spill_take() {
        Some(s) => s.write().map(|_| ()),
        None => Ok(()),
    };
    let graph = crate::cache::Cache::flush_front_graphs();
    verbose!("relax check: {} front images written ({:?}, graph {:?}) in {:.0} ms", n, written.as_ref().err(), graph.as_ref().err(), t.elapsed().as_secs_f64() * 1e3);
    // the collected program (resolved and collected), after its graph: the next check restores
    // every crate before the checked ones from it (cmd_run_inner check_restore)
    if collected && written.is_ok() && graph.is_ok() {
        let t = Instant::now();
        let r = c.record_collected(&u.prog, &u.tcx);
        verbose!("relax check: collected program recorded ({:?}) in {:.0} ms; the program holds {} types", r.is_some(), t.elapsed().as_secs_f64() * 1e3, u.tcx.tys.len());
    } else if collected {
        verbose!("relax check: collected program not recorded: its crate records ({:?}) or graph ({:?}) were not written", written.as_ref().err(), graph.as_ref().err());
    }
    // the checks that waited for this first load restore from what it recorded
    crate::store::flight_landed();
}

/// The early record (check_reuse.rs Early) of a check that stored every verdict (`reuse`), under
/// the certificate of the graph its load just wrote: what the next check of the same inputs prints
/// with no load.
fn record_early(prog: &crate::program::Program, reuse: &crate::check_reuse::Reuse, pre: &[crate::preload::PreCrate], graph: u128, args: &[String]) {
    if !front_recordable() { return; }
    let Some(images) = crate::cache::FrontImages::open(&prog.session.options) else { return };
    match crate::check_reuse::Early::open(prog, &images, pre, graph, args) {
        Some(e) => e.record(reuse, &reuse.reused_texts(prog), prog.session.options.verbose),
        None => verbose!("relax check: early record not stored: no current graph certificate"),
    }
}

/// `makepad check`: this load parsed or collected a crate before the checked ones (the collected
/// image did not hold it): the check records the collected program for the next (record_check_front).
static CHECK_RECORDS_COLLECTED: AtomicBool = AtomicBool::new(false);

/// References to the images of the program's files (and their parts) that their crate stores
/// do not have yet (front.rs: each image was written when its file or part was published):
/// the count queued, and whether every file's were taken. Each file's images are taken once
/// (Cache::front_file_taken): a mid-run write made two keys for each of the program's files
/// every time, 16-43 ms on the owner while a frame's install waited. `stop`: a waiting request
/// goes first, and a later write takes the files left (false: not all were taken).
pub(crate) fn push_front_images(prog: &crate::program::Program, c: &mut crate::cache::Cache, stop: &dyn Fn() -> bool) -> (usize, bool) {
    let mut n = 0;
    let mut taken = 0u32;
    for i in 0..prog.files.len() {
        // (a live edit's version: an eager parse, whose ids are not a boot parse's -- cache enc_file)
        if prog.is_edit_version(i as u32) { continue; }
        let f = &prog.files[i];
        let (Some(path), Some(&krate)) = (prog.file_paths.get(i), prog.file_crate.get(i)) else { continue };
        let part = f.part.get().and_then(|p| p.image.as_ref());
        let images = f.image.is_some() as u8 | (part.is_some() as u8) << 1;
        if images == 0 || c.front_file_taken(i) & images == images { continue; }
        if taken % 16 == 15 && stop() { return (n, false); }
        taken += 1;
        n += c.push_front_refs(krate, path, f.source_hash(path), f.image.as_ref(), part);
        c.set_front_file_taken(i, images);
    }
    (n, true)
}

/// (verbose) a background owner request's longest stretch between two of its yield checks (the
/// longest the main thread could wait behind it), the sections of the checks that began and ended
/// it, how many checks there were, and the section of the last check
struct YieldProbe(std::sync::Mutex<(Option<Instant>, f64, &'static str, u32, &'static str, &'static str)>);
/// (YieldProbe) the section of a background owner request running now: a gap between two
/// checks is reported by the section it began in
pub(crate) static YIELD_SECTION: relax_session::sync::Mutex<&'static str> = relax_session::sync::Mutex::new("");
/// What an owner-thread step made and no longer needs (an image build's working set), freed by the
/// cache writer after it gave the owner back (drop_later_now): freeing it there held the owner
/// ~30 ms past the step's last yield check.
static DROP_LATER: std::sync::Mutex<Vec<Box<dyn std::any::Any + Send>>> = std::sync::Mutex::new(Vec::new());
pub(crate) fn drop_later(b: Box<dyn std::any::Any + Send>) {
    DROP_LATER.lock().unwrap_or_else(|e| e.into_inner()).push(b);
}
fn drop_later_now() {
    let v = std::mem::take(&mut *DROP_LATER.lock().unwrap_or_else(|e| e.into_inner()));
    drop(v);
}
/// Names the section of a background owner request running now (YieldProbe); a recording
/// timeline (`pf`, `timeline`) shows each section as a span inside the owner's service, so a
/// frame that waited for the owner names the section that held it.
pub(crate) fn yield_section(s: &'static str) {
    // (a capture off the owner thread holds no owner section: the settle rebuild's, record_collected)
    if !crate::owner::is_owner() { return; }
    let prev = std::mem::replace(&mut *YIELD_SECTION.lock().unwrap_or_else(|e| e.into_inner()), s);
    // (on the owner thread, inside its service span: every section is set and cleared there)
    if crate::owner::is_owner() && crate::inspect::timeline::recording() {
        if !prev.is_empty() { crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanEnd, prev, 0, 0); }
        if !s.is_empty() { crate::inspect::timeline::push(crate::inspect::timeline::Kind::SpanBegin, s, 0, 0); }
    }
}
impl YieldProbe {
    fn new() -> Self { Self(std::sync::Mutex::new((None, 0.0, "", 0, "", ""))) }
    fn start(&self) { self.0.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(Instant::now()); }
    fn tick(&self, at: &'static str) {
        let now = Instant::now();
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let section = *YIELD_SECTION.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = g.0 {
            let ms = (now - l).as_secs_f64() * 1e3;
            if ms > g.1 { g.1 = ms; g.2 = if g.4.is_empty() { at } else { g.4 }; g.5 = if section.is_empty() { at } else { section }; }
        }
        g.4 = section;
        g.0 = Some(now);
        g.3 += 1;
    }
    fn report(&self, what: &str) {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.1 >= 5.0 { verbose!("relax cache: {} held the owner up to {:.1} ms without a yield check (from a check in {} to the next, in {}; {} checks)", what, g.1, g.2, g.5, g.3); }
    }
}

static LAST: relax_session::sync::Mutex<&'static str> = relax_session::sync::Mutex::new("");

/// Why a mid-run pass did not record the collected program, said once per distinct reason (verbose).
fn collected_skip(why: &'static str) {
    let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *l != why { *l = why; verbose!("relax collected: not recorded: {why}"); }
}

/// The run cache's directory, as the last mid-run write's request saw it: the next write opens
/// the stores its spills wrote there before its own request (cache.rs open_written)
static MID_CACHE_DIR: relax_session::sync::Mutex<Option<std::path::PathBuf>> = relax_session::sync::Mutex::new(None);

fn set_mid_cache_dir(dir: &std::path::Path) {
    let mut d = MID_CACHE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    if d.as_deref() != Some(dir) { crate::zone_alloc::kept_with(|| *d = Some(dir.to_path_buf())); }
}

// the front images' line once the program presented (a process ended by its framework
// never prints the exit summary): files mapped, images not matching, arrays copied back
static FRONT_REPORTED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// this thread captures the collected program under a front read (record_collected): it
    /// makes no request the owner thread must serve (owner.rs request_dyn)
    static CAPTURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This thread captures the collected program under a front read now.
pub(crate) fn capturing() -> bool {
    CAPTURING.try_with(|c| c.get()).unwrap_or(false)
}

/// What stops the collected capture under its front read: a front writer waits (a load, a live
/// edit: it then waits for one stop interval), or the run ends. A settle does not wait while one
/// runs (try_settle).
pub(crate) fn capture_stop() -> bool {
    crate::preempt::writer_waiting() || crate::preempt::is_stopped()
}

/// Captures of the collected program or a desktop CodeDB generation still using type-side facts.
static CAPTURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A capture is under way (a settle gives way to it).
pub(crate) fn capture_running() -> bool {
    CAPTURES.load(Ordering::Acquire) != 0
}

/// A capture under way for as long as it lives.
pub(crate) struct CaptureLive(());
impl CaptureLive {
    pub(crate) fn enter() -> Self {
        CAPTURES.fetch_add(1, Ordering::AcqRel);
        CaptureLive(())
    }
}
impl Drop for CaptureLive {
    fn drop(&mut self) {
        // (never below zero: a run that ends in place resets the count)
        let mut n = CAPTURES.load(Ordering::Acquire);
        while n > 0 {
            match CAPTURES.compare_exchange_weak(n, n - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
    }
}

/// The collected program, recorded off the owner thread. One owner step takes the front images
/// of files loaded since this write took them (`imaged_files`: the program's file count they
/// cover), the encoder's inputs, and the front-write count all of it describes. On this thread a
/// front read then holds that program while it is encoded: the owner goes on compiling, and a
/// front writer (a load, a live edit) waits for at most one stop interval, which drops the
/// encode for a later write. The store write and the commit run with no lock. A front write
/// between the two steps, or a table changed under the read (the shape guard: a change made
/// without the front write), leaves the record to a later write.
fn record_collected(up: *mut Unit, wait: bool, imaged_files: usize, crates_left: bool) {
    let t = Instant::now();
    // the cache files' pages the run has resident go first (a settle's trim drops them too):
    // the record's copy of the program comes on top of what the process holds
    crate::pack::release_resident();
    // files the post-boot loader loaded since this write took its front images (a run that did
    // not restore loads for seconds after present): their images are taken in the owner step
    // (the front-write count read there says the program is still the one they are of)
    let late = wait && front_recordable() && crate::owner::publish(|| unsafe { (*up).prog.files.len() } != imaged_files);
    let step = || {
        let u = unsafe { &mut *up };
        let (mut imaged, mut left, mut late_spill) = (imaged_files, crates_left, None);
        if late {
            let stop = || crate::owner::request_waiting();
            if let Some(c) = u.cache.as_mut() {
                let (_, all_taken) = push_front_images(&u.prog, c, &stop);
                left = !(all_taken && c.record_front_crates_until(&u.prog, &stop) && c.record_link_meta_until(&u.prog, &stop));
                late_spill = c.spill_take();
                if !left { imaged = u.prog.files.len(); }
            }
        }
        (u.cache.as_ref().map(|c| c.collected_record_inputs()), late_spill, imaged, left, jit::front_epoch())
    };
    // (no late files: one bounded publish copies the encoder's inputs)
    let (inputs, late_spill, imaged, left, epoch) = if late { crate::owner::call(crate::owner::Class::Program, step) } else { crate::owner::publish(step) };
    let owner_ms = t.elapsed().as_secs_f64() * 1e3;
    let Some(inputs) = inputs else { return };
    if left { mid_yielded(); }
    // the late files' images are in the store before the record that maps them
    if late_spill.is_some_and(|s| s.write().is_err()) {
        collected_skip("the late files' front images were not written");
        return;
    }
    let t_capture = Instant::now();
    let record = {
        let _c = crate::zone_alloc::compiler();
        let _live = CaptureLive::enter();
        let read = jit::front_read("cache collected");
        // one record at a time: another thread's under way, or done since this write's check
        let Some(recording) = RecordingCollected::take() else {
            verbose!("relax collected: another thread records the program now");
            return;
        };
        if COLLECTED_CURRENT.load(Ordering::Relaxed) || MID_COLLECTED_TRIED.load(Ordering::Relaxed) { return; }
        // the program the front images were taken of, and it stays so while the read is held
        if jit::front_epoch() != epoch {
            collected_skip("a front write came after the front images were taken");
            return;
        }
        let (prog, tcx) = read.unit(up);
        if prog.files.len() != imaged {
            collected_skip(if left { "the crate records stopped for a waiting request" } else { "files were loaded since the front images were taken" });
            return;
        }
        if !front_recordable() || prog.has_edit_versions() {
            collected_skip("the session was edited live");
            return;
        }
        let _capturing = CapturingNow::enter();
        match inputs.capture(prog, tcx, &capture_stop) {
            Ok(record) => (record, inputs.crates(prog), recording),
            Err(why) => {
                crate::inspect::flightrec::event("cache.collected", &why, 0, 0);
                eprintln!("relax collected: not recorded: {why}");
                return;
            }
        }
    };
    let capture_ms = t_capture.elapsed().as_secs_f64() * 1e3;
    let (record, crates, recording) = record;
    let retired = match record {
        crate::cache::CollectedRecord::Ready(dest, payload) => {
            MID_COLLECTED_TRIED.store(true, Ordering::Relaxed);
            let report = VERBOSE.load(Ordering::Relaxed).then_some(crates);
            let Some(written) = crate::cache::Cache::commit_collected(report, dest, payload, &|| false) else { return };
            COLLECTED_CURRENT.store(true, Ordering::Relaxed);
            crate::zone_alloc::kept_with(|| *COLLECTED_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(written.clone())));
            // Tell settle_rebuild that the collected store already holds this program (only
            // interners may grow later, which replace() tops up in place), so settle_rebuild does
            // not re-encode and overwrite the compact boot graph with post-boot interned types.
            if jit::front_epoch() == epoch {
                let read = jit::front_read("cache collected remember");
                if jit::front_epoch() == epoch {
                    let (prog, tcx) = read.unit(up);
                    jit::settle_rebuild::remember_restored(prog, tcx);
                }
            }
            true
        }
        crate::cache::CollectedRecord::Current => {
            MID_COLLECTED_TRIED.store(true, Ordering::Relaxed);
            COLLECTED_CURRENT.store(true, Ordering::Relaxed);
            if jit::front_epoch() == epoch {
                let read = jit::front_read("cache collected remember");
                if jit::front_epoch() == epoch {
                    let (prog, tcx) = read.unit(up);
                    jit::settle_rebuild::remember_restored(prog, tcx);
                }
            }
            true
        }
        crate::cache::CollectedRecord::Yielded => {
            mid_yielded();
            verbose!("relax collected: record yielded to a front writer after {:.1} ms; retried later", capture_ms);
            false
        }
        crate::cache::CollectedRecord::Failed => {
            MID_COLLECTED_TRIED.store(true, Ordering::Relaxed);
            false
        }
    };
    // (before the owner publish: the exit waits for it on the owner thread)
    drop(recording);
    // (one bounded publish marks it; the retired boot snapshot is dropped here)
    if retired {
        let retired_boot = crate::owner::publish(|| unsafe { &mut *up }.cache.as_mut().map(|c| c.finish_collected()));
        drop(retired_boot);
    }
    // Wake the monitor immediately so any settle deferred while `capture_running()` was active
    // runs without waiting for the next idle tick.
    monitor_wake();
    verbose!("relax cache: collected record off the owner: the owner step {:.1} ms, the capture under a front read {:.1} ms, in all {:.1} ms", owner_ms, capture_ms, t.elapsed().as_secs_f64() * 1e3);
}

/// CAPTURING for as long as it lives.
struct CapturingNow;
impl CapturingNow {
    fn enter() -> Self { CAPTURING.with(|c| c.set(true)); CapturingNow }
}
impl Drop for CapturingNow {
    fn drop(&mut self) { let _ = CAPTURING.try_with(|c| c.set(false)); }
}

/// A startup record and a required flush wait for the owner thread.
/// Only a required pool flush must also wait for an earlier writer.
fn mid_flush(kind: PoolWrite) -> Option<(usize, usize)> {
    let wait = kind != PoolWrite::Periodic;
    // A code-only launch retains its own lease. Only the pool sink may publish.
    let up = unsafe { RUN_UNIT };
    if !up.is_null() && (!legacy_stores() || unsafe { (*up).hydrate.pool_bridge().is_some() }) {
        if pool_session().is_some() { store_in_pool(kind); }
        MID_COLLECTED_TRIED.store(true, Ordering::Relaxed);
        if jit::manifest_window_closed() { MID_MANIFEST_DONE.store(true, Ordering::Relaxed); }
        return Some((0, 0));
    }
    // the first write comes after the start: what the opened stores hold of an earlier boot's is
    // sealed now (the background pass)
    crate::cache::background_seal();
    let up = unsafe { RUN_UNIT };
    // one unit call: waits for the unit when `wait`, else only if it is free now
    fn unit_call<R>(wait: bool, f: impl FnOnce() -> R) -> Option<R> {
        // (front writes and whole-cache encodes: structural, a program-class request -- the main
        // thread's requests go first; bounded record publishes are step 4 of OWNERARCH.DESIGN.md)
        let _ = wait;
        Some(crate::owner::call(crate::owner::Class::Program, f))
    }
    if up.is_null() {
        return None;
    }
    // the deferred cache records in bounded publishes (a program thread waits for one batch);
    // the request below holds only what installs add meanwhile
    let t_drain = Instant::now();
    jit::drain_records_bounded();
    let drain_ms = t_drain.elapsed().as_secs_f64() * 1e3;
    // the stores earlier spills wrote, opened here when the startup manifest may be recorded below
    // (cache.rs open_written): its image takes their entries, and the request only indexes them
    if jit::manifest_window_closed()
        && (!MID_MANIFEST_DONE.load(Ordering::Relaxed) || jit::QUIT_SEEN.load(Ordering::Relaxed) || IMAGE_REFRESH_WANTED.load(Ordering::Relaxed)) {
        let dir = MID_CACHE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(dir) = dir { crate::cache::open_written(&dir); }
    }
    let mut parts = [0f64; 4];
    let mut n_imgs = 0;
    // the files whose front images this write holds: the collected program below is recorded
    // only if no file was loaded since (its restore maps every file from these images)
    let mut imaged_files = usize::MAX;
    // the crate records stopped for a waiting request (record_front_crates_until)
    let mut crates_left = false;
    let probe = YieldProbe::new();
    let asked = Instant::now();
    let behind = (crate::owner::queued_in(crate::owner::Class::Program), crate::owner::SERVED.load(Ordering::Relaxed), crate::owner::MAIN_AHEAD.load(Ordering::Relaxed));
    let mut passed = (0, 0);
    let Some(Some((held, elapsed, spill))) = unit_call(wait, || {
    let held = Instant::now();
    passed = (crate::owner::SERVED.load(Ordering::Relaxed).saturating_sub(behind.1 + 1), crate::owner::MAIN_AHEAD.load(Ordering::Relaxed).saturating_sub(behind.2));
    probe.start();
    yield_section("mid write");
    let spill = {
        let u = unsafe { &mut *up };
        if let Some(c) = u.cache.as_ref() { set_mid_cache_dir(c.dir()); }
        u.flush_cache_records();
        parts[3] = held.elapsed().as_secs_f64() * 1e3;
        probe.tick("records");
        yield_section("manifest");
        // the startup manifest, once its window has closed (first present + 5 s after main):
        // what the exit recorded before, so a killed or force-quit app starts warm too. Later in
        // the session tier activity coalesces image rebuilds. At quit, refresh the startup
        // window while slot keys are available, then record later installs as its tail.
        let done = MID_MANIFEST_DONE.load(Ordering::Relaxed);
        let quit = jit::QUIT_SEEN.load(Ordering::Relaxed) || DONE.load(Ordering::Acquire);
        let refresh = done && u.cache.as_ref().is_some_and(|c| {
            if quit { c.image_needs_quit_refresh() } else { c.image_refresh_due() }
        });
        let tail = quit && done && u.start_order.len() > MID_MANIFEST_LEN.load(Ordering::Relaxed);
        if u.cache.is_some() && jit::manifest_window_closed() && (!done || tail || refresh) {
            MID_MANIFEST_DONE.store(true, Ordering::Relaxed);
            // the startup manifest: the install order as the first write past its window found it,
            // whichever try records it (a refresh and a manifest the quit records first included);
            // the session's later installs are its tail, which the quit records after it
            // (record_tail). A cold run installs for minutes after its window: a manifest of the
            // whole order so far was more to record, and to build an image of, at every try.
            if MANIFEST_WINDOW_LEN.load(Ordering::Relaxed) == usize::MAX {
                MANIFEST_WINDOW_LEN.store(u.start_order.len(), Ordering::Relaxed);
            }
            let session_len = u.start_order.len();
            let window_len = MANIFEST_WINDOW_LEN.load(Ordering::Relaxed).min(session_len);
            let mut write_order = |len, tail| {
                u.fold_linked_copies();
                yield_section("manifest order");
                let (order, present) = jit::manifest_order(u, u.start_order[..len].to_vec(), jit::ORDER_PRESENT_LEN.load(Ordering::Relaxed));
                let mut c = u.cache.take().unwrap();
                // a waiting request (a frame's lazy compile, a live patch, a back end's Job) goes
                // first: the manifest is made again by a later write
                let stop = || { probe.tick("manifest"); quit_write_gives_way() || manifest_test_gives_way() };
                let root = crate::layout::root_crate();
                let t_made = Instant::now();
                let made = if tail { c.record_tail(u, root, &order, &stop) } else { c.record_manifest(u, root, &order, present, &stop) };
                verbose!("relax cache: {} of {} slots ({} after the recorded manifest's) {} in {:.1} ms", if tail { "manifest tail" } else { "startup manifest" }, order.len(), len.saturating_sub(MID_MANIFEST_LEN.load(Ordering::Relaxed)), if made { "recorded" } else { "yielded" }, t_made.elapsed().as_secs_f64() * 1e3);
                u.cache = Some(c);
                if made {
                    MID_MANIFEST_LEN.store(len, Ordering::Relaxed);
                } else {
                    MID_MANIFEST_DONE.store(done, Ordering::Relaxed);
                    mid_yielded();
                    verbose!("relax cache: startup manifest yielded to a waiting request; retried later");
                }
                made
            };
            let manifest_ready = (done && !refresh) || write_order(window_len, false);
            if manifest_ready && tail { write_order(session_len, true); }
        }
        IMAGE_REFRESH_WANTED.store(!quit && u.cache.as_ref().is_some_and(|c| c.image_needs_idle_refresh()), Ordering::Relaxed);
        parts[0] = held.elapsed().as_secs_f64() * 1e3;
        let Some(c) = u.cache.as_mut() else {
            // (no cache: the queued verdicts go nowhere, and stay no write's reason)
            let _ = crate::borrowck::lazy::take_verdict_keys();
            yield_section("");
            return None;
        };
        yield_section("borrowck keys");
        probe.tick("manifest end");
        for (k, v) in crate::borrowck::lazy::take_verdict_keys() {
            c.record_borrowck(k, v);
        }
        probe.tick("borrowck keys");
        if front_recordable() {
            yield_section("front images");
            let stop = || { probe.tick("front images"); quit_write_gives_way() };
            let (pushed, all_taken) = push_front_images(&u.prog, c, &stop);
            n_imgs += pushed;
            parts[1] = held.elapsed().as_secs_f64() * 1e3;
            yield_section("crate records");
            probe.tick("front images");
            let stop = || { probe.tick("crate records"); quit_write_gives_way() };
            // (front images left for a later write: a request waits, the crate records wait too)
            let complete = all_taken && c.record_front_crates_until(&u.prog, &stop) && c.record_link_meta_until(&u.prog, &stop);
            parts[2] = held.elapsed().as_secs_f64() * 1e3;
            yield_section("spill take");
            probe.tick("crate records");
            // (the collected program is recorded once every crate's record is: a later write
            // records the rest)
            if complete { imaged_files = u.prog.files.len(); } else { crates_left = true; mid_yielded(); }
        }
        let s = c.spill_take();
        probe.tick("spill take");
        s
    };
    yield_section("");
    Some((held, held.elapsed(), spill))
    }) else { yield_section(""); drop_later_now(); return None };
    drop_later_now();
    probe.report("mid write");
    let held1 = elapsed.as_secs_f64() * 1e3;
    let owner_wait_ms = held.saturating_duration_since(asked).as_secs_f64() * 1e3;
    // (before the manifest of it: a run killed between the two has code its manifest does not name)
    store_in_pool(if jit::QUIT_SEEN.load(Ordering::Relaxed) { PoolWrite::Required } else { PoolWrite::Periodic });
    let t_spill = Instant::now();
    let n = match spill {
        Some(s) => s.write().ok()?,
        None => 0,
    };
    if n > 0 { crate::cache::retire_replaced_unused_in_use(); }
    let spill_ms = t_spill.elapsed().as_secs_f64() * 1e3;
    if jit::FIRST_PRESENT.load(Ordering::Acquire) && !FRONT_REPORTED.swap(true, Ordering::Relaxed) {
        if let Some(s) = crate::front::summary() { verbose!("{} (after the first present)", s); }
    }
    // a session edited live holds reloaded files its stores are not named after: no collected
    // program this run (the quit write retried it every 100 ms until the exit, and remade the
    // startup manifest each time: 1.1-1.6 s on the owner per pass)
    if !front_recordable() && !MID_COLLECTED_TRIED.swap(true, Ordering::Relaxed) {
        collected_skip("the session was edited live");
    }
    let graph_ready = jit::live_startup_done()
        && crate::cache::Cache::flush_front_graphs().is_ok();
    // the collected program, once per run, as soon as its pieces are in the stores: recorded off
    // the owner thread (record_collected), so it does not wait for the program to go quiet (a
    // cold run compiles for minutes after its present, and its quit recorded it, seconds long)
    if graph_ready && !COLLECTED_CURRENT.load(Ordering::Relaxed) && !MID_COLLECTED_TRIED.load(Ordering::Relaxed) {
        record_collected(up, wait, imaged_files, crates_left);
    }
    verbose!("relax cache: mid write held the owner {:.1} ms (records to {:.1}, manifest to {:.1}, front images to {:.1}, crate records to {:.1}, then spill); before it the record drain took {:.1} ms and the wait for the owner {:.1} ms (behind {} queued program requests; meanwhile it served {} requests, {} of them the main thread's ahead of the queue), the spill's write {:.1} ms; front writes so far {}", held1, parts[3], parts[0], parts[1], parts[2], drain_ms, owner_wait_ms, behind.0, passed.0, passed.1, spill_ms, jit::front_epoch());
    crate::inspect::flightrec::event("cache.write", &format!("mid write: {} records, {} images; held the owner {:.1} ms (manifest {:.1}, front images {:.1}, crate records {:.1})", n, n_imgs, held1, parts[0], parts[1], parts[2]), (held1 * 1e6) as u64, 0);
    // All temporary encoders and retired boot arrays are now outside compiler locks.
    crate::memstat::trim();
    Some((n, n_imgs))
}

pub(crate) fn summary(why: &'static str) {
    if why == "stats" { summary_inner(why); }
    else { finish_run(why, None); }
}

fn summary_inner(why: &str) {
    relax_codegen::fncost::mark("summary");
    // Independent of owner thread state: still emit when exit quiescence times out.
    if why != "stats" { crate::exec_profile::report(false); }
    if why != "stats" {
        crate::store::note_checks("by the exit");
        // the run is ending: background borrow checks stop at their next preemption point
        // (nothing waits for them; finished verdicts are stored below)
        crate::borrowck::lazy::stop();
        relax_codegen::warm::finish();
        if let Some(console) = GANDALF_CONSOLE.lock().unwrap_or_else(|e| e.into_inner()).take() { console.detach(); }
        exit_mark("warm+console");
    }
    if why != "stats" && std::env::var_os("RELAX_CACHE_FP").is_some() {
        let late = crate::sip::late_inputs();
        for (c, k, n, h) in &late {
            verbose!("relax cache: late {} {}{} {} {:032x}", c, crate::sip::late_kind_name(*k), if *k & crate::sip::LATE_HOLE != 0 { " body" } else if *k & crate::sip::LATE_ITEMS != 0 { " items" } else { "" }, n, h);
        }
        verbose!("relax cache: {} late inputs", late.len());
    }
    let up = unsafe { RUN_UNIT };
    if up.is_null() {
        return;
    }
    desktop_obs(why);
    if why != "stats" { exit_mark("observations"); }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    // at the end of the run the background compilers stop (a mid-run
    // "stats" summary keeps them going); the summary reads the owner thread
    let holder = crate::owner::serving_note();
    let t_wait = std::time::Instant::now();
    // the end of the run never waits on compiles: other threads' builds are abandoned at their next
    // safe point (jit::quiesce); a holder still busy after EXIT_QUIESCE_MS costs this run's
    // summary + cache pack
    let preamble = |got: bool| -> bool {
        if got && holder != "idle" && t_wait.elapsed().as_micros() > 100 && !silent() {
            verbose!("relax: {}: waited {:.1} ms for the owner thread (serving {})", why, t_wait.elapsed().as_secs_f64() * 1e3, holder);
        }
        if why != "stats" { exit_mark("quiesce"); jit::tier1_stats_report(); }
        if !got && why != "stats" {
            // never silent: what the earlier writes (the quit write's passes) stored stays valid on
            // its own, and the next launch loads it; only what came after them is cold
            let section = *YIELD_SECTION.lock().unwrap_or_else(|e| e.into_inner());
            eprintln!("relax: {}: the exit's cache write is skipped: the owner thread was held past {} ms by {}{}, {:.0} ms so far; the next launch loads what earlier writes stored",
                why, exit_quiesce_ms(), crate::owner::serving_detail(), if section.is_empty() { String::new() } else { format!(" (a cache write's section `{section}`)") }, crate::owner::serving_ns() as f64 / 1e6);
        }
        if !got {
            verbose!("relax: {}: no summary -- the owner thread is still serving {}", why, crate::owner::serving_note());
            return false;
        }
        true
    };
    let rest = || {
        if why != "stats" {
            let (ms, site) = jit::main_post_present_wait();
            verbose!("relax: main thread's longest unit-call wait after first present: {:.1} ms ({})", ms, site);
            verbose!("{}", crate::postframe::summary());
        }
        verbose!("relax: startup seeds skipped: {} initializers (demand evaluation required), {} recursive builds", jit::SEED_INITIALIZERS_SKIPPED.load(Ordering::Relaxed), jit::SEED_RECURSIVE_SKIPPED.load(Ordering::Relaxed));
        // borrowck lane: the background checker's summary, with or without the disk cache; checker
        // panics are counted and named, never silent
        if why != "stats" {
            crate::borrowck::lazy::print_summary(options);
        }
        if let Some(line) = crate::reload::session_summary() {
            verbose!("{}", line);
        }
        if why != "stats" { exit_mark("reports"); }
        // the disk cache: this run's new entries become a pack (on the owner thread: no compiles)
        let mut clean_warm = false;
        let mut verdicts = Vec::new();
        if why != "stats" {
            {
                let u = unsafe { &mut *up };
                u.flush_cache_records();
            }
            if pool_session().is_some() {
                store_in_pool(PoolWrite::Required);
                sweep_pool();
                exit_mark("pool");
            }
            let u = unsafe { &mut *up };
            verdicts = crate::borrowck::lazy::take_verdict_keys();
            // A one-shot test run that linked everything from the cache and added nothing has
            // nothing to write: no entry recorded or missed, no verdict, the collected program
            // restored current, no front plan pending, and a start order the loaded manifest
            // already covers (its slots past the prelinked image are at most 2% of it, so
            // record_manifest's `new * 50 <= len` keeps the manifest). The 50k-slot manifest
            // walk and the flush are skipped; the next run that changes anything writes as ever.
            let prelinked = jit::prelinked_order_len();
            let extra = u.start_order.len().saturating_sub(prelinked);
            clean_warm = !legacy_stores() || u.hydrate.pool_bridge().is_some() || u.prog.codedb_generation().is_some()
                || HARNESS_RUN.load(Ordering::Acquire)
                && !crate::harness::live::enabled()
                && !crate::run_end::restarting()
                && !crate::memstat::enabled()
                && COLLECTED_CURRENT.load(Ordering::Relaxed)
                && !crate::cache::front_plans_pending()
                && verdicts.is_empty()
                && u.cache.as_ref().is_some_and(|c| {
                    c.mode != crate::cache::Mode::Verify
                        && c.stats.recorded == 0
                        && c.stats.misses == 0
                        && c.stats.packs_rejected == 0
                        && c.stats.prelink_rekeyed == 0
                        && c.stats.prelink_changed == 0
                        && !c.has_pending_consts()
                        && c.startup_manifest_valid()
                        && c.has_startup_image()
                        && !c.image_needs_refresh()
                        && extra * 50 <= u.start_order.len()
                });
            if clean_warm {
                exit_mark("clean-warm-skip");
            }
        }
        if why != "stats" && !clean_warm {
            let u = unsafe { &mut *up };
            u.fold_linked_copies();
            let order = std::mem::take(&mut u.start_order);
            let (order, present) = jit::manifest_order(&*u, order, jit::ORDER_PRESENT_LEN.load(Ordering::Relaxed));
            let mut cache = u.cache.take();
            if let Some(c) = cache.as_mut() {
                c.record_manifest(u, crate::layout::root_crate(), &order, present, &|| false);
            }
            u.cache = cache;
            exit_mark("manifest");
            if let Some(c) = u.cache.as_mut() {
                // borrowck lane: clean verdicts found in the background are remembered
                for (k, v) in std::mem::take(&mut verdicts) {
                    c.record_borrowck(k, v);
                }

                // front images of the files the store does not have yet (front.rs) and the crate
                // records: a run quit before its first mid-run write has all of them left
                if front_recordable() {
                    push_front_images(&u.prog, c, &|| false);
                    c.record_front_crates(&u.prog);
                    c.record_link_meta(&u.prog);
                }
                exit_mark("front images");
                let t = std::time::Instant::now();
                // The graph writer opens the crate records just queued above.
                // Flush them first, as the mid-run writer does, then publish the
                // demand parts/graph and finally its collected image. Trying the
                // graph first can fail on a missing crate store and skip the very
                // flush that would make it recordable (also on boot-only exits).
                // The macro world alive at the exit (a run-time module's load built it again and
                // keeps it) is never dropped: what it compiled since the boot's flush is written
                // here (relax PR 222; on the owner already, so its requests run inline).
                crate::pmhost::flush_cache();
                let r = c.flush().and_then(|written| {
                    crate::cache::Cache::flush_front_graphs()?;
                    Ok(written)
                });
                exit_mark("flush");
                // the generations the writes replaced go now: the rest of the exit can be cut short
                if r.is_ok() { crate::cache::retire_replaced_in_use(); }
                // the collected program, unless restored whole or written mid-run; never waits long
                // for a reader: an app thread parked for good (EXITING) may hold one
                if r.is_ok() && front_recordable() && !COLLECTED_CURRENT.load(Ordering::Relaxed) {
                    if let Some(_front) = jit::front_write_within(2000) {
                        exit_mark("front lock");
                        // a mid-run record past its capture (the front write excludes one in it)
                        // ends its store write first: it needs no lock, and may record the program
                        while COLLECTED_RECORDING.load(Ordering::Acquire) {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        if !COLLECTED_CURRENT.load(Ordering::Relaxed) && c.record_collected(&u.prog, &u.tcx).is_some() {
                            COLLECTED_CURRENT.store(true, Ordering::Relaxed);
                        }
                        exit_mark("collected");
                    } else {
                        verbose!("relax collected: not recorded at exit: the front end is still read by another thread");
                    }
                }
                if let Err(e) = &r { verbose!("relax cache: write: {}", e); }
                let st = &c.stats;
                verbose!(
                    "relax cache: {} hits, {} misses, {} link failures, {} refused by their dependency certificate (per-item cpu: body digests {:.1} ms, certificates written {:.1} ms, checked {:.1} ms) (link {:.1} ms wall with the lock; by speculative workers {} hits {:.1} ms), {} recorded ({} in a wider crate's store, {} made from the program's {} sealed crates alone; shared stores: {} recorded, {} linked, {} kept out by a late input; {} not recorded for the checkout's path in their data), {} not storable {:?}; written {:?} in {:.1} ms",
                    st.hits, st.misses, st.link_fail, st.cert_rejects, st.body_ns as f64 / 1e6, st.cert_write_ns as f64 / 1e6, st.cert_check_ns as f64 / 1e6, st.link_ns as f64 / 1e6, st.spec_hits, st.spec_link_ns as f64 / 1e6, st.recorded, st.wider_store, st.sealed_records, st.sealed_crates, st.shared_records, st.shared_hits, st.shared_kept_out, st.checkout_text, st.unencodable, c.why_unencodable, r, t.elapsed().as_secs_f64() * 1e3
                );
                if let Some(s) = crate::front::summary() {
                    verbose!("{}", s);
                }
                if c.mode == crate::cache::Mode::Verify {
                    let st = &c.stats;
                    verbose!("relax cache: verify: {} same, {} DIFFERENT ({} with other recorded inputs, {} code from the same inputs, {} only a relocation), {} of another tier, {} provisional (not compared), outside the rule (not compared): {} O2, {} O3; {} purity breaches", st.verify_same, st.verify_diff, st.verify_diff_inputs, st.verify_diff_code, st.verify_diff_reloc, st.verify_other_tier, st.verify_provisional, st.verify_outside[0], st.verify_outside[1], st.purity_breaches);
                }
            }
        }
        if why != "stats" {
            crate::mainprof::write(unsafe { &*up });
            crate::cache::write_trace();
            exit_mark("profiles");
        }
        let u = unsafe { &*up };
        if crate::memstat::enabled() {
            crate::memstat::print(why, &crate::memreport::unit_sizes(u));
            let lp = |i: usize| crate::parser::LAZY_PARSED[i].load(Ordering::Relaxed);
            eprintln!("relax mem: lazy fn bodies: {} files parsed their skipped bodies ({} bodies)", lp(0), lp(1));
            let w = crate::parser::LAZY_WHY_PARSED.lock().unwrap();
            if !w.is_empty() {
                eprintln!("relax mem: lazy parts parsed by: {}", w.iter().map(|(k, v)| format!("{} {}", k, v)).collect::<Vec<_>>().join(", "));
            }
            if let Some(set) = crate::typeck::CHECKED_DEFS.lock().unwrap().as_ref() {
                // a lazy parse by item parses the checked defs' bodies; by file, every body of the files they are in
                let mut files = std::collections::HashSet::new();
                let mut item_exprs = 0usize;
                for &d in set {
                    let df = u.prog.def(crate::program::DefId(d));
                    files.insert(df.file);
                    let it = u.prog.files[df.file as usize].ast.item(df.item);
                    item_exprs += (it.ranges[1] - it.ranges[0]) as usize;
                }
                let all: usize = u.prog.files.iter().map(|f| f.ast.exprs.len()).sum();
                let touched: usize = files.iter().map(|f| u.prog.files[*f as usize].ast.exprs.len()).sum();
                eprintln!("relax mem: lazy-body need: {} defs checked ({} exprs of {} = {:.0}%); {} of {} files touched ({:.0}% of exprs)", set.len(), item_exprs, all, 100.0 * item_exprs as f64 / all as f64, files.len(), u.prog.files.len(), 100.0 * touched as f64 / all as f64);
            }
        }
        let s = &u.stats;
        let now = crate::clock::ms_since_start();
        if !silent() {
        verbose!(
            "relax: {} at t={:.0} ms (main from t={} ms): compiled {} fns, {} KB code, {} compile errors; cpu typeck {:.0} ms, lower {:.0} ms, opt {:.0} ms, codegen {:.0} ms",
            why,
            now,
            MAIN_START_MS.load(Ordering::Relaxed),
            s.compiled,
            s.code_bytes / 1024,
            u.errors.len(),
            s.typeck_ns as f64 / 1e6,
            s.lower_ns as f64 / 1e6,
            s.opt_ns as f64 / 1e6,
            s.codegen_ns as f64 / 1e6
        );
        }
        crate::tui::print_slowest();
        // wall clocks are jit::wall_ns() (started at the first call of it, at boot)
        verbose!(
            "relax: compile wall {:.0} ms (lock held); last compile ended at {:.0} ms after the clock start",
            s.compile_wall_ns as f64 / 1e6,
            s.last_compile_end_ns as f64 / 1e6
        );
        let rt = jit::RT_LAZY.load(Ordering::Relaxed);
        if rt > 0 {
            verbose!("relax: real-time threads compiled {} fns lazily, stalled {:.1} ms in all", rt, jit::RT_LAZY_NS.load(Ordering::Relaxed) as f64 / 1e6);
        }
        {
            let n: Vec<f64> = jit::SPLIT_NS.iter().map(|x| x.load(Ordering::Relaxed) as f64 / 1e6).collect();
            let (mut built, mut used) = (0, 0);
            for f in u.fns.iter() {
                if f.meta().spec_state > 0 {
                    built += 1;
                }
                if f.meta().spec_state == 2 {
                    used += 1;
                }
            }
            if built > 0 || n[0] > 0.0 {
                let dropped = jit::spec_drops_summary();
                verbose!(
                    "relax: pipelined compile: callers front {:.0} ms locked, back {:.0} ms unlocked, relock wait {:.0} ms, in-flight waits {:.0} ms; speculative {} built ({} called, {} unused; {} expired after RELAX_SPEC_TTL_MS, {:.0} MB freed{}), workers front {:.0} ms back {:.0} ms",
                    n[0], n[1], n[2], n[3], built, used, built - used, jit::SPEC_EXPIRED[0].load(Ordering::Relaxed), jit::SPEC_EXPIRED[1].load(Ordering::Relaxed) as f64 / 1048576.0, if dropped.is_empty() { String::new() } else { format!("; dropped: {dropped}") }, n[4], n[5]
                );
            }
        }
        if !silent() {
            let h = |i: usize| crate::owner::BUSY_NS[i].load(Ordering::Relaxed) as f64 / 1e6;
            verbose!("relax: owner thread busy: job {:.0} ms, publish {:.0} ms, program {:.0} ms (t={:.0} ms)", h(0), h(1), h(2), crate::clock::ms_since_start());
            let b = |i: usize| crate::owner::BAILS[i].load(Ordering::Relaxed);
            let pf = |i: usize| jit::PREFRONTS[i].load(Ordering::Relaxed);
            let fail: Vec<String> = (1..jit::PREFRONT_FAIL.len()).map(|i| format!("{} {}", jit::PREFRONT_FAIL_NAMES[i], jit::PREFRONT_FAIL[i].load(Ordering::Relaxed))).collect();
            verbose!("relax: background takes (rule I-PURE): {} fronts run off the owner ({:.0} ms cpu, type checks {:.0} ms; {} distinct instance slots, {} found the body checked; made nothing: {}); bails: front {}, initializer {}, jit {}, wait {}; builds dropped {}",
                pf(0), pf(1) as f64 / 1e6, pf(2) as f64 / 1e6, pf(3), pf(4), fail.join(", "), b(0), b(1), b(2), b(3), b(crate::owner::BAIL_DROPPED));
            let m = |i: usize| crate::owner::MAIN_ACC[i].load(Ordering::Relaxed);
            verbose!("relax: main thread's {} owner requests: waited {:.0} ms (queue delay before service {:.0} ms, wake delay after completion {:.0} ms); by wait length <20us {} ({:.0} ms), <200us {} ({:.0} ms), <2ms {} ({:.0} ms), longer {} ({:.0} ms)",
                m(0), m(1) as f64 / 1e6, m(2) as f64 / 1e6, m(3) as f64 / 1e6, m(4), m(5) as f64 / 1e6, m(6), m(7) as f64 / 1e6, m(8), m(9) as f64 / 1e6, m(10), m(11) as f64 / 1e6);
            verbose!("relax: owner by site: {}", crate::owner::sites_summary(14));
            verbose!("relax: publish O1 on the owner by kind: {}", jit::publish_opt_summary());
            verbose!("relax: O3 candidate takes: {}", jit::cand_skip_summary());
            verbose!("relax: build trees off the owner (one body per take): {}", jit::tree_summary());
            verbose!("relax: O1 inline candidates by callee RIR (callers baseline/O1/full): {}", jit::inline_state_summary());
            verbose!("relax: fronts off the owner by job: {}", jit::prefront_site_summary());
            verbose!("relax: O3 install records on the owner: {}x {:.0} ms", jit::O3_INSTALL_REC[0].load(std::sync::atomic::Ordering::Relaxed), jit::O3_INSTALL_REC[1].load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6);
            verbose!("relax: O3 owner cpu by part: {}", jit::o3_owner_summary());
        }
        if !silent() {
            let b = |i: usize| crate::owner::PURE_BAILS[i].load(Ordering::Relaxed);
            let p = |i: usize| crate::owner::PURE_AT_PRESENT[i].load(Ordering::Relaxed);
            use crate::owner::{PURE_AHEAD_BAIL, PURE_BG_EVAL, PURE_BG_FRONT, PURE_BG_JIT, PURE_BG_JOB};
            verbose!("relax: pure-or-bail census (total / before the present): background fronts on the owner {} / {}, background initializer runs {} / {}, background JIT calls {} / {}, const requests of Relax threads {} / {}, lowering-ahead NeedsUnit bails {} / {}",
                b(PURE_BG_FRONT), p(PURE_BG_FRONT), b(PURE_BG_EVAL), p(PURE_BG_EVAL), b(PURE_BG_JIT), p(PURE_BG_JIT), b(PURE_BG_JOB), p(PURE_BG_JOB), b(PURE_AHEAD_BAIL), p(PURE_AHEAD_BAIL));
        }
        let ah = |i: usize| jit::AHEAD_STATS[i].load(Ordering::Relaxed);
        if ah(0) + ah(2) > 0 && !silent() {
            verbose!("relax: type checks ahead (off the lock): {} bodies ({} taken by builds, {} with errors), cpu callers {:.0} ms, workers {:.0} ms", ah(0), ah(1), ah(2), ah(3) as f64 / 1e6, ah(4) as f64 / 1e6);
        }
        if ah(0) > 0 && !silent() {
            let p = |i: usize| jit::AHEAD_AT_PRESENT[i].load(Ordering::Relaxed);
            verbose!("relax: ahead until the first present: {} bodies checked, workers cpu {:.0} ms; {} lowered ({} taken by builds), cpu {:.0} ms", p(0), p(4) as f64 / 1e6, p(5), p(6), p(7) as f64 / 1e6);
        }
        if s.ctfe_data + s.ctfe_code > 0 && !silent() {
            let (twins, bytes, ms) = crate::ctfe_twin::census(u);
            verbose!("relax: constant initializers: {} evaluated to data, {} compiled and run ({} constant-evaluation twins, {:.1} KB, built in {:.1} ms); evaluation cpu {:.1} ms", s.ctfe_data, s.ctfe_code, twins, bytes as f64 / 1024.0, ms, s.ctfe_ns as f64 / 1e6);
        }
        // RELAX_MAIN_COMPILE_LOG=<path>: the main thread's compiles, ms since main started: app
        // execution vs compile on the critical path. Per line: start end slot how typeck_ahead
        // lock_wait front back relock inflight_wait (ms) slot-key name (spaces as `~`), then `cpu` front opt codegen (thread cpu ms) `insts` entering opt / codegen; `slot` indexes RELAX_COMPILE_REPORT's rows
        if let Ok(path) = std::env::var("RELAX_MAIN_COMPILE_LOG") {
            let base = MAIN_START_WALL.load(Ordering::Relaxed);
            let born = std::mem::take(&mut *jit::SLOT_BORN.lock().unwrap());
            let lowered = std::mem::take(&mut *jit::SLOT_LOWERED.lock().unwrap());
            // ms since main started, -1: none
            let at = |ns: u64| if ns == 0 { -1.0 } else { (ns as f64 - base as f64) / 1e6 };
            let mut out = format!("# package {}\n", ROOT_DIR.lock().unwrap());
            let ms = |ns: u64| ns as f64 / 1e6;
            for r in jit::MAIN_COMPILES.lock().unwrap().iter() {
                let how = jit::MAIN_HOW_NAMES.get(r.how as usize).copied().unwrap_or("?");
                let (name, hint) = if (r.slot as usize) < u.fns.len() {
                    let f = &u.fns[r.slot as usize];
                    let hint = jit::slot_key(u, r.slot);
                    (f.name(), hint)
                } else {
                    ("-", "-".to_string())
                };
                out.push_str(&format!(
                    "{:.3} {:.3} {} {} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {} {}  cpu {:.3} {:.3} {:.3} insts {} {}{}\n",
                    ms(r.start.saturating_sub(base)), ms(r.end.saturating_sub(base)), r.slot, how, ms(r.ns[0]), ms(r.ns[1]), ms(r.ns[2]), ms(r.ns[3]), ms(r.ns[4]), ms(r.ns[5]), hint.replace(' ', "~"), name.replace(' ', "~"), ms(r.cpu[0]), ms(r.cpu[1]), ms(r.cpu[2]), r.insts[0], r.insts[1],
                    {
                        // the front's and the back's splits, the preparation's shape, the epochs, and
                        // the slot's birth and lowering ahead (ms since main; -1: none)
                        let l = lowered.get(r.slot as usize).copied().unwrap_or_default();
                        // (behind: main's longest owner-queue wait in it, what the owner served
                        // when it asked -- class, requester thread, call site -- and the take)
                        let class = match (r.behind, r.behind_own) { (0, 1) => "own-rt", (0, 2) => "own-consts", (0, 3) => "own-leftout", (0, _) => "idle", (c, _) => crate::owner::CLASS_NAMES.get(c as usize - 1).copied().unwrap_or("?") };
                        let site = r.behind_site.map_or("-".to_string(), |s| format!("{}:{}", s.file().rsplit('/').next().unwrap_or(s.file()), s.line()));
                        let from = if r.behind_from == 0 { "-".to_string() } else { crate::os::thread::name(r.behind_from).replace(' ', "~") };
                        format!(" front {:.3} {:.3} {:.3} {:.3} prep {} {} {} back {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} epoch {} {} born {:.3} lowered {:.3} by {} lins {} taken {:.3} take {:.3} {:.3} behind {:.3} {} {} {} gap {:.3} {:.3} {:.3} {:.3} {:.3} fin {:.3} {:.3} {:.3} {:.3} inst {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} prest {:.3} {:.3} aft {:.3} {:.3}",
                            ms(r.front[0]), ms(r.front[1]), ms(r.front[2]), ms(r.front[3]), r.prep[0], r.prep[1], r.prep[2],
                            ms(r.back[0]), ms(r.back[1]), ms(r.back[2]), ms(r.back[3]), ms(r.back[4]), ms(r.back[5]), ms(r.back[6]), r.epoch[0], r.epoch[1],
                            at(born.get(r.slot as usize).copied().unwrap_or(0)), at(l.0), l.1, l.2, at(l.3),
                            ms(r.take[0]), ms(r.take[1]), ms(r.behind_ns), if r.behind_ns == 0 { "-" } else { class }, from, site,
                            ms(r.gap[0]), ms(r.gap[1]), ms(r.gap[2]), ms(r.gap[3]), ms(r.gap[4]),
                            ms(r.fin[0]), ms(r.fin[1]), ms(r.fin[2]), ms(r.fin[3]),
                            ms(r.inst[0]), ms(r.inst[1]), ms(r.inst[2]), ms(r.inst[3]), ms(r.inst[4]), ms(r.inst[5]), ms(r.inst[6]), ms(r.inst[7]),
                            ms(r.prest[0]), ms(r.prest[1]), ms(r.aft[0]), ms(r.aft[1]))
                    }
                ));
            }
            // every lowering ahead: `L slot ready by insts taken born` (ms since main; -1: none)
            for (id, l) in lowered.iter().enumerate().filter(|(_, l)| l.0 != 0) {
                out.push_str(&format!("L {} {:.3} {} {} {:.3} {:.3}\n", id, at(l.0), l.1, l.2, at(l.3), at(born.get(id).copied().unwrap_or(0))));
            }
            let _ = std::fs::write(path, out);
        }
        // (rwbench's run.py reads this line)
        if VERBOSE.load(Ordering::Relaxed) && u.tier1.is_some() {
            let stuck = jit::tier_stuck(u);
            let why: Vec<String> = jit::tier_stuck_reasons(&stuck).iter().take(4).map(|(w, ids)| format!("{} x {} (e.g. {})", ids.len(), w, u.fns[ids[0] as usize].name())).collect();
            verbose!("relax: O3 stuck: {} hot fns below O3 with nothing pending{}{}", stuck.len(), if why.is_empty() { "" } else { ": " }, why.join("; "));
        }
        if VERBOSE.load(Ordering::Relaxed) {
            verbose!("{}", jit::busy::report());
            // the late tier-up that keeps a warm run from settling: slots first queued after 5 s
            let mut late = crate::inspect::tierlog::queued_after(0);
            let mut installed = 0;
            let mut distinct = 0;
            for (_, h) in &late {
                let n = h.n[crate::inspect::tierlog::ev::O3_INSTALLED as usize];
                installed += n;
                distinct += u32::from(n > 0);
            }
            if installed > 0 { verbose!("relax: queued O3 {installed} installs on {distinct} distinct slots"); }
            late.retain(|(_, h)| h.first_ms[crate::inspect::tierlog::ev::QUEUE as usize] >= 5000);
            if !late.is_empty() {
                let mut how: std::collections::BTreeMap<&str, u32> = Default::default();
                for (_, h) in &late {
                    *how.entry(crate::inspect::tierlog::outcome(h)).or_default() += 1;
                }
                let join = |m: Vec<(String, u32)>| m.into_iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ");
                let eg: Vec<String> = late.iter().take(6).map(|(id, h)| format!("{} at {:.1} s ({})", crate::inspect::short(&u.fns[*id as usize].name(), 70), h.first_ms[crate::inspect::tierlog::ev::QUEUE as usize] as f64 / 1e3, crate::inspect::tierlog::outcome(h))).collect();
                verbose!("relax: first queued for O3 after 5 s: {} slots; became: {}; first: {}", late.len(),
                    join(how.into_iter().map(|(k, n)| (k.to_string(), n)).collect()), eg.join("; "));
            }
        }
        let q = jit::TIER_QUEUED.load(Ordering::Relaxed);
        if q > 0 {
            verbose!(
                "relax: O3 (ahead {}): {} queued, {} installed ({} rebuild requests), {} dropped {:?}; {} RIRs rebuilt ({:.0} ms); snapshots {:.0} ms cpu on the owner (root {:.0}, candidates {:.0}, take tails {:.0}, singles + counts {:.0} ms; callee scans {:.0}, assembly {:.0} ms off it; {} inline candidates built there, {:.0} ms; {} fronts off it, {:.0} ms cpu; {} optimised off it, {:.0} ms cpu, {} panics, {} bails), back ends {:.0} ms cpu off it; bottom-up preparation {:.0} ms cpu ({} bodies simplified, {} kept, {} shared, {} of the simplified had disagreeing shared ones: body {} attrs {} presence {} preparation {} single {}); {} code bytes",
                jit::ahead_level().name(),
                q,
                s.tier1_installed,
                s.tier1_retier,
                s.tier1_dropped,
                s.tier1_drop_why,
                jit::TIER1_RIR_REBUILT[0].load(Ordering::Relaxed),
                jit::TIER1_RIR_REBUILT[1].load(Ordering::Relaxed) as f64 / 1e6,
                s.tier1_locked_ns as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[0].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[1].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[3].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[4].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[2].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_TAKE_PARTS[5].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_SNAP_BUILT[0].load(Ordering::Relaxed),
                jit::TIER1_SNAP_BUILT[1].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_SNAP_FRONTS[0].load(Ordering::Relaxed),
                jit::TIER1_SNAP_FRONTS[1].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_SNAP_OFF[0].load(Ordering::Relaxed),
                jit::TIER1_SNAP_OFF[1].load(Ordering::Relaxed) as f64 / 1e6,
                jit::O3_OPT_PANICS[0].load(Ordering::Relaxed),
                jit::O3_OPT_PANICS[1].load(Ordering::Relaxed),
                s.tier1_free_ns as f64 / 1e6,
                jit::TIER1_PREP[0].load(Ordering::Relaxed) as f64 / 1e6,
                jit::TIER1_PREP[1].load(Ordering::Relaxed),
                jit::TIER1_PREP[2].load(Ordering::Relaxed),
                jit::TIER1_PREP[3].load(Ordering::Relaxed),
                jit::TIER1_PREP[4].load(Ordering::Relaxed),
                jit::TIER1_PREP[5].load(Ordering::Relaxed),
                jit::TIER1_PREP[6].load(Ordering::Relaxed),
                jit::TIER1_PREP[7].load(Ordering::Relaxed),
                jit::TIER1_PREP[8].load(Ordering::Relaxed),
                jit::TIER1_PREP[9].load(Ordering::Relaxed),
                s.tier1_code_bytes,
            );
        }
        let mut tl = String::new();
        for (i, (n, w)) in s.timeline.iter().enumerate() {
            if *n > 0 {
                tl.push_str(&format!(" {}s:{}fns/{}ms", i as f64 / 10.0, n, w / 1_000_000));
            }
        }
    if !silent() {     verbose!("relax: compile timeline (100 ms buckets):{}", tl); }
        if std::env::var("RELAX_PASS_TIMES").is_ok() {
            let mut passes = String::new();
            for i in 0..relax_backend::stats::PASS_NAMES.len() {
                passes.push_str(&format!("{} {:.0}  ", relax_backend::stats::PASS_NAMES[i], relax_backend::stats::PASS_NS[i].load(Ordering::Relaxed) as f64 / 1e6));
            }
    if !silent() {         verbose!("relax: opt passes (cpu ms): {}", passes); }
            verbose!("relax: invokes {} seen, {} made plain calls", relax_codegen::opt::INVOKES_SEEN.load(Ordering::Relaxed), relax_codegen::opt::INVOKES_DEMOTED.load(Ordering::Relaxed));
        }
        if relax_backend::dbgloc::stats_on() {
            let st = &relax_backend::dbgloc::STATS;
            let g = |k: usize| st[k].load(Ordering::Relaxed);
            eprintln!(
                "relax: variable tables: {} of {} bodies, {} KB of tables, {} KB in pc maps (+{:.1}% on the code entries' {} KB), {:.0} B per body with a table",
                g(0), g(1), g(2) / 1024, g(3) / 1024, 100.0 * g(3) as f64 / g(4).max(1) as f64, g(4) / 1024, g(3) as f64 / g(0).max(1) as f64
            );
        }
        if relax_backend::rir::unwind_stats_on() {
            let st = &relax_backend::rir::UNWIND_STATS;
            verbose!("relax: unwind bytes: pads {} KB, landing stubs {} KB, trailers {} KB; invokes emitted {}", st[0].load(Ordering::Relaxed) / 1024, st[1].load(Ordering::Relaxed) / 1024, st[2].load(Ordering::Relaxed) / 1024, st[3].load(Ordering::Relaxed));
        }
        // per-slot compile report: kind, crate, generic, compiled (= entered: compiles happen on
        // the first call through the lazy stub), RIR built, times inlined, cpu ns; last column
        // `spec`: 0 not built ahead, 1 built ahead and never called (wasted), 2 built ahead and
        // installed by its first call; `spec_depth`: speculation depth it was queued at (-1 none)
        if let Ok(p) = std::env::var("RELAX_COMPILE_REPORT") {
            let mut out = format!("# build: {}\n", crate::jit::PROVENANCE);
            out.push_str("kind\tcrate\tgeneric\tcompiled\trir\tinlined_into\tbuild_ns\tcg_ns\tsrc\tname\tspec\tspec_depth\torigin\ttrait\tself\thint\tcode_bytes\tO3\tframe0\tframe1\tslots0\tslots1\n");
            let frames = jit::FRAMES.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let fslots = jit::FRAME_SLOTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for (idx, f) in u.fns.iter().enumerate() {
                let (kind, krate, generic) = match f.key() {
                    FnKey::Inst(d, args) => ("inst", u.prog.syms.str(u.prog.crates[u.prog.def(*d).krate as usize].name).to_string(), !args.is_empty()),
                    FnKey::Closure(..) => ("closure", "-".to_string(), false),
                    FnKey::Shim(_) => ("shim", "-".to_string(), true),
                    FnKey::Glue(g, _) => (if jit::is_drop_glue(*g) { "drop" } else { "glue" }, "-".to_string(), true),
                    FnKey::Sandbox(_) => ("sandbox", "-".to_string(), false),
                    FnKey::Plain(_) => ("plain", "-".to_string(), false),
                    FnKey::Ctfe(_) => ("ctfe", "-".to_string(), false),
                };
                let src = jit::src_size(u, idx as u32);
                let (origin, tr, selfty) = report_origin(u, f.key());
                // def path of a non-generic fn instance (jit::slot_key has every slot's full key)
                let hint = match f.key() {
                    FnKey::Inst(d, args) if args.is_empty() => crate::program::hint_path(&u.prog, *d),
                    _ => "-".to_string(),
                };
                out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", kind, krate, generic as u8, f.is_compiled() as u8, (f.meta().rir.is_some() || f.meta().build_ns > 0) as u8, u.copies_of(idx as u32).len(), f.meta().build_ns, f.meta().cg_ns, src as i64, f.name(), f.meta().spec_state, if f.meta().spec_depth == u8::MAX { -1 } else { f.meta().spec_depth as i32 }, origin, tr, selfty, hint, if f.is_compiled() { f.code_len } else { 0 }, !f.history().retired.is_empty() as u8, frames.get(idx).map_or(0, |x| x.0), frames.get(idx).map_or(0, |x| x.1), fslots.get(idx).map_or(0, |x| x.0), fslots.get(idx).map_or(0, |x| x.1)));
            }
            let _ = std::fs::write(&p, out);
            // code-size sanity: the largest O3 functions (an inliner gone wild shows here first;
            // R13's parser function was 1.9 MB)
            let mut t1: Vec<(u32, &str)> = u.fns.iter().filter(|f| f.is_compiled() && !f.history().retired.is_empty()).map(|f| (f.code_len, f.name())).collect();
            t1.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
            let top: Vec<String> = t1.iter().take(5).map(|(n, name)| format!("{} {} KB", name, n / 1024)).collect();
            verbose!("relax: largest O3 functions: {}", if top.is_empty() { "none".to_string() } else { top.join(", ") });
            // stack sanity: the largest frames (O1 and O3)
            let mut fr: Vec<(u32, &str, &str)> = Vec::new();
            for (idx, f) in u.fns.iter().enumerate() {
                if let Some(&(a, b)) = frames.get(idx) {
                    if a > 0 {
                        fr.push((a, "t0", f.name()));
                    }
                    if b > 0 {
                        fr.push((b, "t1", f.name()));
                    }
                }
            }
            fr.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(b.2)));
            let top: Vec<String> = fr.iter().take(8).map(|(n, t, name)| format!("{} ({}) {} KB", name, t, n / 1024)).collect();
            verbose!("relax: largest frames: {}", top.join(", "));
        }
        let rp = REPORT_PATH.lock().unwrap().clone();
        if !rp.is_empty() {
            let mut j = String::from("{\"phases\":{");
            for (i, (n, ms)) in PHASES.lock().unwrap().iter().enumerate() {
                if i > 0 {
                    j.push(',');
                }
                j.push_str(&format!("\"{}\":{:.1}", n.replace('"', ""), ms));
            }
            j.push_str(&format!(
                "}},\"main_ms\":{},\"end_ms\":{:.0},\"end\":\"{}\",\"compiled\":{},\"compile_errors\":{},\"typeck_ms\":{:.1},\"lower_ms\":{:.1},\"opt_ms\":{:.1},\"codegen_ms\":{:.1}}}\n",
                MAIN_START_MS.load(Ordering::Relaxed),
                now,
                why,
                s.compiled,
                u.errors.len(),
                s.typeck_ns as f64 / 1e6,
                s.lower_ns as f64 / 1e6,
                s.opt_ns as f64 / 1e6,
                s.codegen_ns as f64 / 1e6
            ));
            let _ = std::fs::write(&rp, j);
        }
    };
    if why == "stats" {
        if crate::owner::call_within(crate::owner::Class::Program, 0, || { if preamble(true) { rest(); } }).is_none() {
            preamble(false);
        }
    } else if crate::owner::call_within(crate::owner::Class::Program, exit_quiesce_ms(), || { if preamble(true) { rest(); } }).is_none() {
        preamble(false);
    }
}

/// Compile report columns `origin`, `trait`, `self` of a slot: where its body's source is
/// (`s` the file itself, `r` a macro_rules expansion, `x` a proc-macro / built-in expansion such
/// as a derive), the trait of its impl (or the trait whose default method it instantiates) and
/// its first type argument (the Self of a default method instance).
fn report_origin(u: &jit::Unit, key: &FnKey) -> (&'static str, String, String) {
    let pos_origin = |file: u32, lo: u32| -> &'static str {
        let pf = &u.prog.files[file as usize];
        if lo < pf.src_len {
            "s"
        } else if pf.rules_exp.iter().any(|r| lo >= r.0 && lo <= r.1) {
            "r"
        } else {
            "x"
        }
    };
    match key {
        FnKey::Inst(d, args) => {
            let def = u.prog.def(*d);
            if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
                return ("-", String::new(), String::new());
            }
            let it = u.prog.files[def.file as usize].ast.item(def.item);
            let origin = pos_origin(def.file, it.lo);
            let mut tr = String::new();
            if def.parent != crate::program::NO_DEF {
                let p = u.prog.def(def.parent);
                match p.kind {
                    DefKind::Trait => tr = format!("T:{}", u.prog.syms.str(p.name)),
                    DefKind::Impl => {
                        tr = "I:".to_string();
                        let pf = &u.prog.files[p.file as usize];
                        if let Some(path) = pf.ast.as_impl(&pf.ast.item(p.item).kind).and_then(|im| im.trait_.get()) {
                            if let Some(seg) = pf.ast.segs(path.segs).last() {
                                tr.push_str(pf.seg_text(*seg));
                            }
                        }
                    }
                    _ => {}
                }
            }
            let selfty = args.first().map(|t| crate::typeck::type_name(&u.prog, &u.tcx, *t)).unwrap_or_default();
            (origin, tr, selfty)
        }
        FnKey::Closure(file, ce, parent) => {
            let e = u.prog.files[*file as usize].ast.expr(crate::ast::ExprId(*ce));
            let origin = pos_origin(*file, e.lo);
            let (_, tr, selfty) = if (*parent as usize) < u.fns.len() && !matches!(*u.fns[*parent as usize].key(), FnKey::Closure(..)) {
                report_origin(u, u.fns[*parent as usize].key())
            } else {
                ("-", String::new(), String::new())
            };
            (origin, tr, selfty)
        }
        FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => ("-", String::new(), String::new()),
    }
}

/// The workspace (dirs.rs): RELAX_WORKSPACE, else the current folder.
pub fn workspace_dir() -> String {
    crate::dirs::workspace_dir()
}

#[cfg(test)]
mod build_script_streaming_tests {
    use super::*;
    use std::{fs, path::{Path, PathBuf}, process::Command, sync::Arc};

    #[test]
    fn pool_identity_streaming_waits_for_transitive_script_inputs() {
        let unit = |name: &str, deps: Vec<(usize, String)>| unitgraph::GraphUnit {
            pkg_id: format!("path+file:///fixture/{name}#{name}@1.0.0"), name: name.into(),
            src_path: format!("fixture/{name}/lib.rs"), kind: vec!["lib".into()], deps, ..Default::default()
        };
        let units = unitgraph::Units { roots: vec![0], units: vec![
            unit("app", vec![(1, "mid".into())]), unit("mid", vec![(2, "leaf".into())]), unit("leaf", vec![]),
        ], ..Default::default() };
        let session = Arc::new(crate::Session::default());
        let mut g = unitgraph::load(&units, false, false).unwrap();
        let nodes = pending_nodes(&g, &[2, 1, 0], &[true, false, true], &[None; 3]);
        let mut ids = [None; 3];
        let mut publish = |k: usize, node: &PendingNode, cfgs: Vec<String>, vars: Vec<(String, String)>| {
            let cfg = build_crate_cfg(&session, &node.unit.features, &cfgs, node.checks);
            let n = crate::crates::CrateNode::target(&node.unit, &cfg.set, &vars);
            let deps: Vec<_> = n.deps.iter().map(|(d, _)| ids[*d].unwrap()).collect();
            ids[k] = Some(crate::crates::CrateEnv::new(&n, &deps, &[])?.node());
            Ok(())
        };
        let app = unitgraph::CrateScriptDelta { cfgs: vec!["configured".into()], ..Default::default() };
        let leaf = unitgraph::CrateScriptDelta { env: vec![("SCRIPT_VALUE".into(), "".into())], ..Default::default() };
        script_completed(&nodes, 0, &app, &mut publish).unwrap();
        script_completed(&nodes, 2, &leaf, &mut publish).unwrap();
        g.cfgs[0].extend(app.cfgs);
        g.env[2].extend(leaf.env);
        let cfgs: Vec<_> = g.crates.iter().zip(&g.cfgs).map(|(c, cfg)| build_crate_cfg(&session, &c.features, cfg, None)).collect();
        let sync = g.crate_envs(&cfgs, &[]).unwrap();
        for i in 0..3 { assert_eq!(ids[i], Some(sync[i].node())); }
    }

    // The test executable also serves as the fixture's build-script executable.
    // Compile the very same body that the resolver reads from each package.
    macro_rules! script {
        ($($body:tt)*) => {
            const SOURCE: &str = stringify!(fn main() { $($body)* });
            fn run_fixture_script() { $($body)* }
        }
    }
    script! {
        if std::fs::read_to_string("input").unwrap() == "fail" {
            eprintln!("requested fixture script failure");
            std::process::exit(1);
        }
        let name = std::env::var("CARGO_PKG_NAME").unwrap();
        let value = if name == "metadata_dep" {
            println!("cargo::metadata=VALUE=from_links");
            "from_links".to_string()
        } else {
            std::env::var("DEP_STREAM_VALUE").expect("predecessor metadata")
        };
        println!("cargo:rerun-if-changed=input");
        println!("cargo:rustc-cfg=configured");
        println!("cargo:rustc-env=SCRIPT_VALUE={value}");
        println!("cargo:rustc-link-lib=static={name}");
        println!("cargo:rustc-link-lib={name}");
        println!("cargo:rustc-link-search=native=lib/{name}");
        let file = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("generated.rs");
        if !file.exists() { std::fs::write(file, "pub const GENERATED: u32 = 42;").unwrap(); }
    }

    #[test]
    fn fixture_script_process() {
        if std::env::var_os("STREAM_FIXTURE_CHILD").is_some() { run_fixture_script(); }
    }

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("relax-stream-{}-{}", std::process::id(), crate::clock::wall_ns()));
            for (name, extra) in [("metadata_dep", "links = \"stream\""), ("app_pkg", "")] {
                let pkg = dir.join(name);
                fs::create_dir_all(&pkg).unwrap();
                let dep = if name == "app_pkg" { "[dependencies]\nmetadata_dep = { path = \"../metadata_dep\" }\n[workspace]" } else { "" };
                fs::write(pkg.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}\n[package.metadata.relax]\nbuild-script = \"keep\"\n[lib]\npath = \"lib.rs\"\n{dep}\n")).unwrap();
                fs::write(pkg.join("build.rs"), SOURCE).unwrap();
                fs::write(pkg.join("input"), "first").unwrap();
                fs::write(pkg.join("lib.rs"), "#[cfg(configured)] include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\npub const VALUE: u32 = GENERATED;\npub const META: &str = env!(\"SCRIPT_VALUE\");\n").unwrap();
            }
            // libtest has its own argument parser. This launcher selects the
            // compiled build.rs body and preserves cargo's cwd and environment.
            let name = "run::build_script_streaming_tests::fixture_script_process";
            let script = if cfg!(windows) {
                format!("@set STREAM_FIXTURE_CHILD=1\r\n@\"%STREAM_FIXTURE_EXE%\" --exact {name} --nocapture --format=terse\r\n")
            } else {
                format!("#!/bin/sh\nexport STREAM_FIXTURE_CHILD=1\nexec \"$STREAM_FIXTURE_EXE\" --exact {name} --nocapture --format=terse\n")
            };
            let this = Self(dir);
            fs::write(this.loader(), script).unwrap();
            #[cfg(unix)] {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(this.loader(), fs::Permissions::from_mode(0o700)).unwrap();
            }
            this
        }

        fn loader(&self) -> PathBuf { self.0.join(if cfg!(windows) { "script.cmd" } else { "script" }) }
        fn cache(&self) -> PathBuf { self.0.join("run") }
        fn app(&self) -> PathBuf { self.0.join("app_pkg") }

        fn check(&self, expected: i32) -> String {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "run::build_script_streaming_tests::warm_script_rerun_preserves_collected_restore_and_early_replay", "--nocapture", "--format=terse"])
                .env("STREAM_FIXTURE_EXE", std::env::current_exe().unwrap()).env("STREAM_FIXTURE_LOADER", self.loader())
                .env("STREAM_FIXTURE_CHECK", self.app()).env("RELAX_CACHE_DIR", self.cache())
                .env("RELAX_STREAM_BUILD_SCRIPTS", "1").env("RELAX_BOOT_TRACE", "1").env("RELAX_CHECK_TIMES", "1")
                .env_remove("RELAX_WORKSPACE").env_remove("RELAX_CACHE").env_remove("RELAX_LINT_FLAGS");
            if expected != 0 { cmd.env("RELAX_CHECK_EAGER", "0"); }
            let out = crate::test_child::output(&mut cmd);
            let log = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && log.contains(&format!("app child exit {expected}")), "{log}");
            log.into_owned()
        }
    }

    #[test]
    fn build_script_streaming_matches_sync_env_and_cfgs() {
        isolated_test!(build_script_streaming_matches_sync_env_and_cfgs);
        let fixture = Fixture::new();
        let session = Arc::new(crate::Session::default());
        let target = fixture.cache();
        std::env::set_var("STREAM_FIXTURE_EXE", std::env::current_exe().unwrap());
        std::env::set_var("RELAX_CACHE_DIR", &target);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        if !cfg!(relax) { unitgraph::set_self_exe(fixture.loader()); }
        let resolve = |stream: bool| {
            std::env::set_var("RELAX_STREAM_BUILD_SCRIPTS", if stream { "1" } else { "0" });
            resolve_package(&session, fixture.app().to_str().unwrap(), "app_pkg", &[], "", target.to_str().unwrap(),
                &crate::std_dir(), ResolveFor::Boot { session: false, subject: None }, true, None)
                .unwrap_or_else(|e| match e { ResolveError::Failed(e) => panic!("{e}"), _ => panic!("fixture sources changed") })
        };
        let mut streamed = resolve(true);
        let stream = streamed.scripts.take().expect("two cold scripts stream");
        let (ready, received) = std::sync::mpsc::channel();
        stream.set_callbacks(Arc::new(move |ci, delta| { ready.send((ci, delta.env.clone())).unwrap(); }), None, Arc::new(|_| {}));
        stream.wait_macro_closure().unwrap();
        for &ci in &streamed.order {
            stream.wait_crate(&mut streamed.g, ci).unwrap();
            stream.wait_crate(&mut streamed.g, ci).unwrap();
            assert!(streamed.g.env[ci].iter().any(|(k, v)| k == "SCRIPT_VALUE" && v == "from_links"));
            let (_, out) = streamed.g.env[ci].iter().find(|(k, _)| k == "OUT_DIR").unwrap();
            assert!(Path::new(out).join("generated.rs").is_file());
            streamed.cfgs[ci] = build_crate_cfg(&session, &streamed.g.crates[ci].features, &streamed.g.cfgs[ci], streamed.profile_checks[ci]);
        }
        stream.finish(&mut streamed.g).unwrap();
        let mut seen: Vec<_> = received.into_iter().map(|(ci, env)| { assert!(env.iter().any(|(k, _)| k == "OUT_DIR")); ci }).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..streamed.g.crates.len()).collect::<Vec<_>>(), "one ready notification per slot");
        assert!(resolve(true).scripts.is_none(), "a cold graph with every script cached stays synchronous");
        fs::remove_dir_all(target.join("build")).unwrap();
        let sync = resolve(false);
        assert!(sync.scripts.is_none());
        let graph = |r: &Resolved| {
            let mut indices = vec![0; r.g.crates.len()];
            let mut pre = Vec::new();
            for &ci in &r.order {
                let c = &r.g.crates[ci];
                let deps: Vec<_> = c.deps.iter().map(|(d, name)| (name.clone(), r.g.crates[*d].name.clone())).collect();
                indices[ci] = pre.len();
                pre.push(crate::preload::PreCrate { name: c.name.clone(), root: c.src_path.clone(), edition: c.edition,
                    is_bin: c.bin, harness: c.harness, cfg: r.cfgs[ci].clone(), proc_macro: c.proc_macro, image_dep_names: deps.clone(),
                    deps, image_deps: c.deps.iter().map(|(d, _)| indices[*d]).collect() });
            }
            let recipe = crate::crate_image::GraphRecipe::new(&pre);
            (recipe.identity, recipe.set, crate::check_reuse::graph_key(&r.g))
        };
        assert_eq!(streamed.g.cfgs, sync.g.cfgs);
        assert_eq!(streamed.g.env, sync.g.env);
        assert_eq!(streamed.g.link_libs, sync.g.link_libs);
        assert_eq!(streamed.g.link_search, sync.g.link_search);
        assert_eq!(graph(&streamed), graph(&sync));
    }

    #[test]
    fn build_script_streaming_error_does_not_hang_preload() {
        let fixture = Fixture::new();
        fs::write(fixture.app().join("input"), "fail").unwrap();
        let log = fixture.check(1);
        assert!(log.contains("2 pending") && log.contains("requested fixture script failure"), "{log}");
    }

    #[test]
    fn warm_script_rerun_preserves_collected_restore_and_early_replay() {
        if let Some(app) = std::env::var_os("STREAM_FIXTURE_CHECK") {
            std::env::set_current_dir(app).unwrap();
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            if !cfg!(relax) { unitgraph::set_self_exe(std::env::var_os("STREAM_FIXTURE_LOADER").unwrap().into()); }
            let session = Arc::new(crate::Session::default());
            let code = cmd_run(&session, &["--verbose".into(), "--check".into(), "app_pkg".into()]);
            eprintln!("app child exit {code}");
            return;
        }
        let fixture = Fixture::new();
        // A changed OUT_DIR is a genuine late-input miss for a crate which
        // reads it. Only the unchanged dependency includes generated source.
        fs::write(fixture.app().join("lib.rs"), "pub const VALUE: u32 = metadata_dep::VALUE;\npub const META: &str = env!(\"SCRIPT_VALUE\");\n").unwrap();
        fixture.check(0);
        fs::write(fixture.app().join("input"), "changed").unwrap();
        // Cargo's new input selects a different OUT_DIR: a new graph key, but
        // the cfg recipe still restores the prefix from the previous check.
        let restored = fixture.check(0);
        assert!(restored.lines().any(|l| l.starts_with("relax collected: restored ") && l.contains(" crates,")), "{restored}");
        // Force a real rerun at that same OUT_DIR. Every graph input is now
        // identical, including the generated file's stamp, so early replay wins.
        for entry in fs::read_dir(fixture.cache().join("build")).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("app_pkg-") {
                let marker = entry.path().join("relax-rerun");
                if marker.is_file() { fs::remove_file(marker).unwrap(); }
            }
        }
        let replay = fixture.check(0);
        assert!(replay.lines().any(|l| l.starts_with("relax check: early record (") && l.ends_with(": current")), "{replay}");
    }
}

#[cfg(test)]
mod check_eager_tests {
    #[test]
    fn one_shot_check_and_run_load_eagerly_while_watch_and_lazy_opt_ins_plan() {
        let eager = super::loads_eagerly;
        assert!(eager(false, None, false, false), "ordinary check and run unify on eager parsing");
        assert!(!eager(false, Some("0"), false, false), "RELAX_CHECK_EAGER=0 opts out to planning");
        assert!(!eager(true, None, false, false) && !eager(true, Some("0"), false, false), "a watch session plans");
        assert!(eager(true, Some("1"), false, false), "a watch session asked to load eagerly");
        assert!(!eager(false, None, true, false) && !eager(false, Some("1"), true, false), "RELAX_LAZY_VERIFY keeps planning");
        assert!(!eager(false, None, false, true) && !eager(false, Some("1"), false, true), "RELAX_LAZY_DEFER keeps planning");
    }
}

#[cfg(test)]
mod o3_lines_tests {
    use super::O3Lines;

    /// A pass the sources moved under starts again from low counts. The report keeps what it
    /// said until the new pass passes it, runs on one clock, and after `o3_publish` takes only the
    /// `o3_done` of the same counts (the Runner refuses anything else).
    #[test]
    fn precompile_report_stays_monotonic_across_a_source_retry() {
        let mut lines = O3Lines::new();
        lines.retries = 1;
        assert_eq!(lines.line("o3", 10, 40, 1, 500, 4, 6).as_deref(), Some("o3\t10\t40\t1\t500\t4\t6\n"));
        assert_eq!(lines.line("o3", 30, 40, 1, 900, 4, 20).as_deref(), Some("o3\t30\t40\t1\t900\t4\t20\n"));
        assert_eq!(lines.line("o3", 31, 40, 1, 920, 4, 19), None, "what it reused never goes back either");
        assert_eq!(lines.next_pass(950), None, "no move, no next pass");
        assert!(lines.retry("desktop inputs changed: Stale"));
        assert!(!lines.retry("changed graph input main.rs"), "the last retry is spent");
        assert_eq!(lines.next_pass(1_000).as_deref(), Some("desktop inputs changed: Stale"));
        assert_eq!(lines.next_pass(1_000), None);
        // The next pass adopts what the last one checkpointed, counting from zero.
        assert_eq!(lines.line("o3", 5, 12, 0, 10, 4, 5), None);
        assert_eq!(lines.line("o3", 29, 40, 1, 20, 4, 29), None);
        let resumed = lines.line("o3", 31, 41, 1, 30, 4, 30).unwrap();
        let ms: u64 = resumed.split('\t').nth(4).unwrap().parse().unwrap();
        assert!(ms >= 1_000, "the clock goes on across passes: {resumed}");
        assert!(resumed.ends_with("\t4\t30\n"), "reused, last: {resumed}");
        assert!(lines.line("o3_publish", 40, 41, 1, 40, 4, 30).unwrap().starts_with("o3_publish\t40\t41\t1\t"));
        assert_eq!(lines.line("o3", 40, 41, 1, 50, 4, 30), None, "nothing between publication and its end");
        assert!(lines.line("o3_done", 40, 41, 1, 60, 4, 30).unwrap().starts_with("o3_done\t40\t41\t1\t"));
    }

    /// A launcher sees a boot stage's progress at once and then each 100 ms, never a line per crate.
    #[test]
    fn o3_lines_prep_throttles_each_stage() {
        let mut lines = super::PrepLines { last: None };
        assert_eq!(lines.line("load", 0, 108, 500).as_deref(), Some("prep\tload\t0\t108\t500\n"));
        assert_eq!(lines.line("load", 3, 108, 560), None);
        assert_eq!(lines.line("load", 47, 108, 600).as_deref(), Some("prep\tload\t47\t108\t600\n"));
        assert_eq!(lines.line("codedb", 1, 94, 610).as_deref(), Some("prep\tcodedb\t1\t94\t610\n"), "a new stage at once");
        assert_eq!(lines.line("codedb", 2, 94, 709), None);
    }
}

#[cfg(test)]
mod report_present_tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The loader's own first-present report (`relax_report_present`): the platform's two lines in
    /// one write, once per run, and nothing without a launcher's report file or after the monitor
    /// forwarded the platform's own report.
    #[test]
    fn report_present_writes_pid_and_present_once() {
        let write = super::write_present::<Vec<u8>>;
        let mark = AtomicU64::new(0);
        assert!(!write(None, &mark, 7, 42), "no report file: the platform reports as it always did");
        assert_eq!(mark.load(Ordering::Acquire), 0, "and the run is not marked reported");
        let mut report = Vec::new();
        assert!(write(Some(&mut report), &mark, 7, 42), "the first present is reported");
        assert_eq!(report, b"pid\t42\t0\npresent\n", "the platform's bytes: the pid line, then present");
        assert_eq!(mark.load(Ordering::Acquire), 7, "marked at the present: the monitor's watch ends");
        assert!(!write(Some(&mut report), &mark, 9, 42), "a second call reports nothing");
        assert_eq!(report.iter().filter(|b| **b == b'\n').count(), 2, "exactly one present line");
        assert_eq!(mark.load(Ordering::Acquire), 7);
        let (forwarded, mut late) = (AtomicU64::new(5), Vec::new());
        assert!(!write(Some(&mut late), &forwarded, 9, 42) && late.is_empty(), "the monitor forwarded it already: nothing is added");
    }
}

#[cfg(test)]
mod settle_owner_tests {
    use crate::{jit, owner::{call, pump_wait, Class}, preempt};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A live patch waits on the owner for its fronts on other threads, which give way while a
    /// writer waits: a settle that comes meanwhile withdraws, else neither ends.
    #[test]
    fn a_settle_withdraws_from_an_owner_whose_work_gives_way_to_it() {
        isolated_test!(a_settle_withdraws_from_an_owner_whose_work_gives_way_to_it);
        let session = std::sync::Arc::new(crate::Session::default());
        let mut u = jit::Unit::new(crate::program::Program::new(&session), crate::tcx::Tcx::new(), 0);
        let up = &mut *u as *mut jit::Unit;
        let settle: [fn(*mut jit::Unit) -> bool; 2] = [|up| unsafe { super::settle_pass(up) }, |up| super::retire_app_check(up, false).is_some()];
        for settle in settle {
            let (patching, gave_way, settled, fronted) = (AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false));
            std::thread::scope(|s| {
                s.spawn(|| call(Class::Program, || {
                    patching.store(true, Ordering::Release);
                    pump_wait(&|| fronted.load(Ordering::Acquire));
                }));
                s.spawn(|| {
                    let pause = || std::thread::sleep(std::time::Duration::from_micros(100));
                    while !preempt::writer_waiting() && !settled.load(Ordering::Acquire) { pause(); }
                    gave_way.store(preempt::writer_waiting(), Ordering::Release);
                    while preempt::writer_waiting() { pause(); }
                    fronted.store(true, Ordering::Release);
                });
                while !patching.load(Ordering::Acquire) { std::thread::yield_now(); }
                let took = settle(up);
                settled.store(true, Ordering::Release);
                assert!(!took, "the owner was not free");
            });
            assert!(gave_way.load(Ordering::Acquire), "the settle waited for the owner as a writer");
        }
    }
}

#[cfg(test)]
mod verdict_flush_tests {
    use super::verdicts_flush_due as due;

    #[test]
    fn desktop_pool_worker_unwind_returns_unserved_reservations() {
        isolated_test!(desktop_pool_worker_unwind_returns_unserved_reservations);
        use crate::{jit, owner::{call, Class}};
        use std::sync::atomic::Ordering;
        crate::borrowck::lazy::disable_gandalf();
        jit::stop_queue_workers(std::time::Duration::from_secs(1));
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.spec = true;
        jit::enable_pipelining(&session.options);
        let (mut u, ids) = jit::tests::unit_of_session("desktop_unwind",
            "#![no_std] pub fn first() {} pub fn second() {}", &["first", "second"], session);
        let seeds = call(Class::Program, || jit::PoolSeed::reserve(&mut u, &ids));
        assert_eq!(seeds.len(), 2);
        let state = std::sync::Arc::new(super::StartupState::default());
        let queued = jit::ahead_queued();
        let failed = std::panic::catch_unwind(|| {
            let mut batch = super::StartupBatch::new(&state, seeds);
            batch.run(|_| panic!("interrupted startup worker"));
        });
        assert!(failed.is_err());
        assert_eq!(state.pending.load(Ordering::Acquire), 0);
        assert_eq!(state.cancelled.load(Ordering::Acquire), 0);
        assert_eq!(jit::ahead_queued(), queued + 2, "both the active and queued reservations return");
    }

    #[test]
    fn desktop_pool_quit_keeps_inflight_seed_and_cancels_the_queue() {
        isolated_test!(desktop_pool_quit_keeps_inflight_seed_and_cancels_the_queue);
        use crate::{jit, owner::{call, Class}};
        use std::sync::atomic::Ordering;
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.spec = true;
        jit::enable_pipelining(&session.options);
        let (mut u, ids) = jit::tests::unit_of_session("desktop_quit", "#![no_std]
            pub fn first(x: u32) -> u32 { x }
            pub fn second(x: u32) -> u32 { x }", &["first", "second"], session);
        let worker = super::StartupWorker::default();
        assert!(worker.start());
        let seeds = call(Class::Program, || {
            let seeds = jit::PoolSeed::reserve(&mut u, &ids);
            assert!(jit::PoolSeed::reserve(&mut u, &ids).is_empty(), "one job per slot");
            seeds
        });
        assert_eq!(seeds.len(), 2);
        jit::hold_back_ends(true);
        worker.submit(seeds);
        jit::wait_back_end_held();
        let inflight = worker.progress();
        let stalled = !worker.finish(std::time::Duration::ZERO);
        jit::hold_back_ends(false);
        assert!(worker.finish(std::time::Duration::from_millis(super::EXIT_QUIESCE_MS)));
        assert!(stalled, "a watchdog must be able to leave a blocked worker");
        assert_eq!(inflight, (0, 2));
        assert_eq!(worker.state.pending.load(Ordering::Acquire), 0);
        assert_eq!(worker.state.cancelled.load(Ordering::Acquire), 1);
        assert!(!worker.start(), "quit cannot re-open the queue");
        call(Class::Program, || {
            let first = &u.fns[ids[0] as usize];
            assert!(!first.is_inflight(Ordering::Acquire));
            assert!(!first.is_compiled() && first.meta().spec.is_some(), "the active build publishes without executing");
            let second = &u.fns[ids[1] as usize];
            assert!(second.is_baseline_hint(Ordering::Relaxed) && second.meta().spec.is_none(), "close can recover the unserved call");
        });
    }

    #[test]
    fn desktop_pool_startup_wave_has_a_fixed_goal_and_releases_stalls() {
        use super::{StartupWave, RECORD_UI_WINDOW_NS as WINDOW};
        let mut wave = StartupWave::new([1, 3], [3, 1], 0);
        assert!(wave.progressing([1, 3], [3, 1], 0));
        assert!(wave.progressing([2, 4], [2, 3], WINDOW / 2));
        assert!(wave.progressing([3, 4], [2, 3], WINDOW), "the first queue is advancing");
        assert!(!wave.progressing([4, 4], [2, 3], WINDOW), "later work cannot extend either wave");
        let mut dropped = StartupWave::new([1, 2], [3, 1], 0);
        assert!(dropped.progressing([2, 2], [2, 0], WINDOW / 2));
        assert!(!dropped.progressing([4, 2], [2, 9], WINDOW), "new O3 jobs cannot reopen a dropped wave");
        let mut stalled = StartupWave::new([0; 2], [0, 1], 0);
        assert!(!stalled.progressing([200, 0], [1, 1], WINDOW), "later queues cannot hide a stall");
    }

    #[test]
    fn desktop_pool_checkpoint_waits_for_the_settle_builds_once() {
        use super::StartupCheckpoint;
        let mut checkpoint = StartupCheckpoint::default();
        assert!(!checkpoint.request(|| true), "the owner may still be issuing builds");
        assert!(!checkpoint.request(|| false), "a new build reopens the gate");
        assert!(!checkpoint.request(|| true));
        assert!(checkpoint.request(|| true));
        assert!(!checkpoint.request(|| panic!("subsequent updates remain for the final flush")));
        let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let writer = super::MidWrite(busy.clone());
        drop(writer);
        assert!(!busy.load(std::sync::atomic::Ordering::Acquire), "an unstarted write releases the monitor");
    }

    /// Queued background verdicts make a mid-run write due at once when the background check is
    /// done, after 5 s with quiet compiles or a batch queued, never with none queued.
    #[test]
    fn verdicts_flush_due_fires_immediately_on_bg_done_and_periodically_on_batch() {
        assert!(!due(0, true, true, 10_000), "nothing queued (a warm run): no write");
        assert!(due(1, true, false, 0), "the background check is done: written at once");
        assert!(due(64, false, false, 5_000), "a batch queued while compiles go on");
        assert!(!due(63, false, false, 5_000), "below a batch while compiles go on: with the next write");
        assert!(due(1, false, true, 5_000), "compiles quiet: any queued verdict");
        assert!(!due(100, false, true, 4_999), "at most every 5 s");
    }
}

#[cfg(test)]
mod settle_tests {
    use super::SettleWatch;

    #[test]
    fn try_settle_defers_type_side_retire_while_typeck_bg_runs_under_ram_cap() {
        use super::defer_type_retire;
        assert!(defer_type_retire(true, || (749, 1000)), "keep the active checker's queries");
        assert!(!defer_type_retire(true, || (750, 1000)), "retire at the RAM threshold");
        assert!(!defer_type_retire(true, || (751, 1000)), "retire under memory pressure");
        assert!(!defer_type_retire(false, || panic!("idle checker should not sample RSS")));
    }

    /// While the background type check defers the retire, a settle request stays pending and the
    /// sweep keeps its 2 s cadence: taken and handed back every tick, the request swept every
    /// slot at the monitor's 10 Hz for the whole check.
    #[test]
    fn deferred_settle_request_keeps_the_sweep_cadence_without_a_10hz_spin() {
        use super::{take_settle_request, settle_sweep_due, MONITOR_TICK, SETTLE_DROP_EVERY_NS};
        use std::sync::atomic::{AtomicBool, Ordering};
        let flag = AtomicBool::new(true);
        let tick = MONITOR_TICK.as_nanos() as u64;
        let (mut last_drop, mut sweeps, mut reclaim_requested) = (0u64, 0u32, false);
        // 4 s of ticks while deferred: the generation keeps moving (installs), nothing settles
        for t in 1..=4_000_000_000 / tick {
            let now = t * tick;
            let deferred = || true;
            let requested = take_settle_request(&flag, deferred);
            assert!(!requested, "a deferred request was taken at tick {t}");
            reclaim_requested |= requested;
            if settle_sweep_due(now, last_drop, false, reclaim_requested && !deferred()) {
                last_drop = now;
                sweeps += 1;
            }
        }
        assert_eq!(sweeps as u64, 4_000_000_000 / SETTLE_DROP_EVERY_NS, "the sweep keeps its cadence while deferred");
        assert!(flag.load(Ordering::Acquire), "the request stays pending for the check's end");
        // the check ends: the request is taken once and sweeps at once
        assert!(take_settle_request(&flag, || false), "the pending request is taken");
        assert!(!flag.load(Ordering::Acquire) && !take_settle_request(&flag, || false), "taken once");
        assert!(settle_sweep_due(last_drop + tick, last_drop, true, true), "a request sweeps at once");
        // no request, the generation current: no sweep however long it waits
        assert!(!settle_sweep_due(u64::MAX, 0, true, false));
        // an idle request flag never samples memory
        assert!(!take_settle_request(&AtomicBool::new(false), || panic!("sampled with no request")));
    }

    #[test]
    fn settle_waits_for_present_and_quiet_then_rearms_after_a_burst() {
        let mut w = SettleWatch::default();
        let sec = 1_000_000_000;
        assert!(!w.ready(sec, 0, 0));
        assert!(!w.ready(2 * sec, 0, 10));
        assert!(!w.ready(3 * sec, 3 * sec, 10));
        assert!(w.ready(4 * sec, 3 * sec, 10));
        w.settled = Some(10);
        assert!(!w.ready(8 * sec, sec, 10));
        assert!(!w.ready(9 * sec, sec, 11));
        assert!(w.ready(10 * sec, sec, 11));
    }

    #[test]
    fn a_trickle_of_compiles_settles_once_then_again_after_more_than_the_trickle() {
        let mut w = SettleWatch::default();
        let tick = 100_000_000;
        let present = tick;
        // one compile every 700 ms: never 1 s quiet
        let mut settled_at = None;
        for t in 1..200u64 {
            let compiled = t / 7;
            if w.ready(t * tick, present, compiled) {
                settled_at = Some(t);
                w.settled = Some(compiled);
                break;
            }
        }
        let t0 = settled_at.expect("a trickle settles");
        assert!(t0 * tick >= present + super::TRICKLE_NS);
        assert!(w.settled_now(t0 / 7 + 1).is_some());
        // the next settle needs more than TRICKLE_MAX new compiles
        let n0 = w.settled.unwrap();
        for t in t0 + 1..t0 + 40 {
            assert!(!w.ready(t * tick, present, t / 7) || t / 7 > n0 + super::TRICKLE_MAX);
        }
        // a burst: not slow, the swap waits
        assert!(w.settled_now(n0 + 500).is_none());
    }
}

/// The memory-throttled compile mode, for devices with little memory (phones): RELAX_MEM_BUDGET_MB
/// set. The cold preload then scans and parses at most one crate past the one the load has taken
/// (preload's `through`), so the front ends written to their images and mapped one by one bound
/// the peak.
/// Desktop default: unset, full parallelism -- the cold preload then runs ahead over all crates
/// and write-then-map only frees each crate's front end after its load.
fn mem_budget_mode() -> bool {
    std::env::var("RELAX_MEM_BUDGET_MB").map_or(false, |v| v.parse::<u64>().map_or(false, |n| n > 0))
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    RUN_UNIT = std::ptr::null_mut();
    reset(&APP_DIRS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PHASES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&MAIN_START_MS, AtomicU64::new(0));
    reset(&ERRORS_SEEN, AtomicU64::new(0));
    reset(&REPORTED, relax_session::sync::Mutex::new(None));
    reset(&FAILED_BODIES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PENDING_REPORTS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&LIVE_SESSION, AtomicBool::new(false));
    reset(&EDITS_PUSHED, AtomicBool::new(false));
    reset(&VERBOSE, AtomicBool::new(false));
    reset(&ROOT_DIR, relax_session::sync::Mutex::new(String::new()));
    reset(&GANDALF_CONSOLE, relax_session::sync::Mutex::new(None));
    reset(&BOOT_CANDIDATE, relax_session::sync::Mutex::new(None));
    reset(&POOL_PRESENTED, relax_session::sync::Mutex::new(None));
    reset(&WARM_BOOT, AtomicBool::new(false));
    reset(&PRESENTS_HINT, std::sync::atomic::AtomicU8::new(0));
    reset(&BOOT_UNITS, relax_session::sync::Mutex::new(None));
    reset(&PENDING_WINDOW, relax_session::sync::Mutex::new(None));
    reset(&WINDOW_AWAITED, AtomicBool::new(false));
    reset(&WINDOW_WAIT, relax_session::sync::Mutex::new(None));
    reset(&HANDOFF, relax_session::sync::Mutex::new(None));
    reset(&CRATE_DIRS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&EXPORTS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&HAL_RUN, AtomicBool::new(false));
    reset(&TEST_HARNESS_MODE, AtomicBool::new(false));
    reset(&APP_DOMAIN, std::sync::atomic::AtomicU32::new(0));
    reset(&SLOT_OWNERS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SETTLE_REQUESTED, AtomicBool::new(false));
    reset(&APP_CHECK_SETTLE_DUE, AtomicBool::new(false));
    reset(&TYPECK_BG_FLUSH_DUE, AtomicBool::new(false));
    reset(&PREP_SHARED_BYTES, AtomicU64::new(0));
    reset(&PREP_SHARED_EPOCH, AtomicU64::new(0));
    reset(&PREP_SHARED_CAP_OVERRIDE, AtomicU64::new(u64::MAX));
    reset(&FIRST_PRESENT_WALL, AtomicU64::new(0));
    reset(&DOMAIN_PRESENT_WALL, AtomicU64::new(0));
    reset(&DOMAIN_PRESENT_NAME, relax_session::sync::Mutex::new(String::new()));
    remove_present_report();
    reset(&PRESENT_PATH, relax_session::sync::Mutex::new(None));
    reset(&MONITOR, std::sync::OnceLock::new());
    reset(&RUN_DIAGNOSTICS, relax_session::sync::Mutex::new(None));
    reset(&EXIT_SUMMARY, std::sync::OnceLock::new());
    reset(&RUN_PANIC, std::sync::OnceLock::new());
    reset(&EXIT_STAGE, std::sync::atomic::AtomicU8::new(0));
    reset(&EXIT_PLAN_WAIT, AtomicBool::new(false));
    reset(&EXIT_CALLER_HOLDS, AtomicBool::new(false));
    reset(&DONE, AtomicBool::new(false));
    reset(&EXIT_MARKS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&COLLECTED_CURRENT, AtomicBool::new(false));
    reset(&CAPTURES, std::sync::atomic::AtomicUsize::new(0));
    reset(&COLLECTED_RESTORED, AtomicBool::new(false));
    reset(&COLLECTED_WRITTEN, relax_session::sync::Mutex::new(None));
    reset(&MID_COLLECTED_TRIED, AtomicBool::new(false));
    reset(&COLLECTED_RECORDING, AtomicBool::new(false));
    reset(&MID_MANIFEST_DONE, AtomicBool::new(false));
    reset(&MID_MANIFEST_LEN, std::sync::atomic::AtomicUsize::new(0));
    reset(&MANIFEST_WINDOW_LEN, std::sync::atomic::AtomicUsize::new(usize::MAX));
    reset(&IMAGE_REFRESH_WANTED, AtomicBool::new(false));
    reset(&POOL_SESSION, relax_session::sync::Mutex::new(None));
    reset(&MID_CACHE_DIR, relax_session::sync::Mutex::new(None));
    reset(&MAIN_START_WALL, AtomicU64::new(0));
    reset(&QUIT_WRITE_DONE, AtomicBool::new(false));
    reset(&QUIT_WRITE_RUNNING, AtomicBool::new(false));
    reset(&QUIT_WRITE_FINISHING, AtomicBool::new(false));
    reset(&ONCE, AtomicBool::new(false));
    reset(&LAST, relax_session::sync::Mutex::new(""));
    reset(&FRONT_REPORTED, AtomicBool::new(false));
    // a restart in place compiles the edited inputs: the native build this run took stands for no
    // next run (reload.rs NATIVE_RECEIPTS: its hand-over names none), and the libraries this run
    // loaded stay loaded but define nothing for it: their entries came first, so the next run's
    // extern blocks bound the ended run's C after an edit to a native package
    reset(&TESTS_NATIVE, std::sync::OnceLock::new());
    reset(&NATIVE_BUNDLES, std::sync::Mutex::new(Vec::new()));
    // an image build's working set the cache writer had not freed yet (drop_later_now): the run's,
    // freed here with the run's other statics (the owner thread has stopped)
    reset(&DROP_LATER, std::sync::Mutex::new(Vec::new()));
}
